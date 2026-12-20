use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use russh::client;
use russh::keys::{key::PrivateKeyWithHashAlg, load_secret_key, HashAlg, PublicKeyBase64};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, FileType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::bookmarks::{config_dir, set_restrictive_perms};
use crate::models::{
    join_remote_path, normalize_remote_path, ConnectionProfile, EntryKind, RemoteEntry,
};
use crate::protocols::{sort_entries, ProgressCallback, StorageClient};

const SFTP_IO_BUFFER_SIZE: usize = 256 * 1024;

struct SshHandler {
    host_id: String,
}

impl SshHandler {
    fn verify_tofu_host_key(&self, server_public_key: &russh::keys::PublicKey) -> Result<bool> {
        let dir = config_dir();
        fs::create_dir_all(&dir)?;
        set_restrictive_perms(&dir, 0o700);
        let kh_path = dir.join("known_hosts");

        let alg = server_public_key.algorithm().as_str().to_string();
        let b64 = server_public_key.public_key_base64();

        if let Ok(contents) = fs::read_to_string(&kh_path) {
            for line in contents.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let mut parts = trimmed.split_whitespace();
                let (Some(h), Some(a), Some(k)) = (parts.next(), parts.next(), parts.next()) else {
                    continue;
                };
                if h == self.host_id && a == alg {
                    if k == b64 {
                        return Ok(true);
                    }
                    bail!(
                        "SSH host key changed for '{}' ({alg})! Connection blocked to protect against MITM attacks. If the server was legitimately reinstalled, remove its entry from '{}'.",
                        self.host_id,
                        kh_path.display()
                    );
                }
            }
        }

        // First time seeing this host+algorithm: record it (TOFU)
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&kh_path)?;
        set_restrictive_perms(&kh_path, 0o600);
        writeln!(file, "{} {} {}", self.host_id, alg, b64)?;
        Ok(true)
    }
}

#[async_trait]
impl client::Handler for SshHandler {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKey,
    ) -> Result<bool, Self::Error> {
        self.verify_tofu_host_key(server_public_key)
    }
}

pub struct SftpStorage {
    profile: ConnectionProfile,
    handle: Mutex<client::Handle<SshHandler>>,
    browse_sftp: Mutex<SftpSession>,
    start_dir: String,
}

impl SftpStorage {
    pub async fn connect(profile: ConnectionProfile) -> Result<Self> {
        let host = profile.host.trim();
        if host.is_empty() {
            bail!("Enter the SFTP server address.");
        }
        let port = if profile.port == 0 { 22 } else { profile.port };
        let user = if profile.username.trim().is_empty() {
            whoami_fallback()
        } else {
            profile.username.trim().to_string()
        };

        let mut cfg = client::Config::default();
        cfg.inactivity_timeout = Some(Duration::from_secs(300));
        cfg.keepalive_interval = Some(Duration::from_secs(30));

        let host_id = if port == 22 {
            host.to_ascii_lowercase()
        } else {
            format!("[{}]:{}", host.to_ascii_lowercase(), port)
        };

        let mut handle = tokio::time::timeout(
            Duration::from_secs(15),
            client::connect(Arc::new(cfg), (host, port), SshHandler { host_id }),
        )
        .await
        .context("SSH connection timeout (15s)")?
        .with_context(|| format!("Unable to connect to {host}:{port}"))?;

        let authenticated = Self::authenticate(&mut handle, &user, &profile).await?;
        if !authenticated {
            bail!("SSH authentication rejected for user '{user}'. Check your password or private key.");
        }

        let sftp = Self::open_sftp_channel(&handle).await?;

        let requested = profile.remote_path.trim();
        let start_dir = if requested.is_empty() || requested == "~" {
            sftp.canonicalize(".")
                .await
                .unwrap_or_else(|_| "/".to_string())
        } else {
            normalize_remote_path(requested)
        };

        Ok(Self {
            profile,
            handle: Mutex::new(handle),
            browse_sftp: Mutex::new(sftp),
            start_dir,
        })
    }

    async fn authenticate(
        handle: &mut client::Handle<SshHandler>,
        user: &str,
        profile: &ConnectionProfile,
    ) -> Result<bool> {
        // 1. Explicit private key path
        if let Some(raw_key_path) = profile
            .private_key_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let expanded = expand_tilde(raw_key_path);
            let passphrase = profile
                .private_key_passphrase
                .as_deref()
                .filter(|s| !s.is_empty());
            let key = load_secret_key(&expanded, passphrase).with_context(|| {
                format!(
                    "Unable to load SSH key '{}'",
                    expanded.display()
                )
            })?;
            let hash_alg = if key.algorithm().is_rsa() {
                Some(HashAlg::Sha256)
            } else {
                None
            };
            let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg)?;
            if handle.authenticate_publickey(user, key_with_alg).await? {
                return Ok(true);
            }
        }

        // 2. Password authentication
        if let Some(pw) = profile.password.as_deref().filter(|s| !s.is_empty()) {
            if handle.authenticate_password(user, pw).await? {
                return Ok(true);
            }
        }

        // 3. Fallback to standard ~/.ssh/id_* unencrypted keys
        if let Some(home) = dirs::home_dir() {
            for candidate in ["id_ed25519", "id_ecdsa", "id_rsa"] {
                let path = home.join(".ssh").join(candidate);
                if path.is_file() {
                    if let Ok(key) = load_secret_key(&path, None) {
                        let hash_alg = if key.algorithm().is_rsa() {
                            Some(HashAlg::Sha256)
                        } else {
                            None
                        };
                        if let Ok(k) = PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg) {
                            if let Ok(true) = handle.authenticate_publickey(user, k).await {
                                return Ok(true);
                            }
                        }
                    }
                }
            }
        }

        Ok(false)
    }

    async fn open_sftp_channel(handle: &client::Handle<SshHandler>) -> Result<SftpSession> {
        let channel = handle
            .channel_open_session()
            .await
            .context("Failed to open SSH channel")?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .context("Server failed to start SFTP subsystem")?;
        let sftp = SftpSession::new(channel.into_stream())
            .await
            .context("Failed to initialize SFTP session")?;
        sftp.set_timeout(30);
        Ok(sftp)
    }

    async fn dedicated_sftp(&self) -> Result<SftpSession> {
        let guard = self.handle.lock().await;
        Self::open_sftp_channel(&guard).await
    }

    async fn remove_dir_recursive_inner(sftp: &SftpSession, dir_path: &str) -> Result<()> {
        let entries = sftp.read_dir(dir_path).await?;
        for entry in entries {
            let child_path = join_remote_path(dir_path, &entry.file_name());
            if entry.file_type().is_dir() {
                Box::pin(Self::remove_dir_recursive_inner(sftp, &child_path)).await?;
            } else {
                sftp.remove_file(&child_path).await?;
            }
        }
        sftp.remove_dir(dir_path).await?;
        Ok(())
    }
}

#[async_trait]
impl StorageClient for SftpStorage {
    async fn initial_dir(&self) -> Result<String> {
        Ok(self.start_dir.clone())
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        let norm = normalize_remote_path(path);
        let sftp = self.browse_sftp.lock().await;
        let read_dir = sftp
            .read_dir(&norm)
            .await
            .with_context(|| format!("Unable to list SFTP directory '{norm}'"))?;

        let mut out = Vec::new();
        for item in read_dir {
            let name = item.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let meta = item.metadata();
            let kind = match meta.file_type() {
                FileType::Dir => EntryKind::Directory,
                FileType::Symlink => EntryKind::Symlink,
                _ => EntryKind::File,
            };
            let prefix_char = match kind {
                EntryKind::Directory => 'd',
                EntryKind::Symlink => 'l',
                EntryKind::File => '-',
            };
            let perms = meta.permissions.map(|raw| {
                let octal = raw & 0o777;
                format!("{prefix_char}{} ({octal:04o})", meta.permissions())
            });
            let (modified, modified_ts) = match meta.mtime {
                Some(ts) if ts > 0 => {
                    let ts_i64 = i64::from(ts);
                    let formatted = Utc
                        .timestamp_opt(ts_i64, 0)
                        .single()
                        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string());
                    (formatted, Some(ts_i64))
                }
                _ => (None, None),
            };
            let owner = meta
                .user
                .clone()
                .or_else(|| meta.uid.map(|u| u.to_string()));

            out.push(RemoteEntry {
                path: join_remote_path(&norm, &name),
                name,
                kind,
                size: meta.size.unwrap_or(0),
                modified,
                modified_ts,
                permissions: perms,
                owner,
            });
        }
        sort_entries(&mut out);
        Ok(out)
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        let norm = normalize_remote_path(path);
        let sftp = self.browse_sftp.lock().await;
        sftp.create_dir(&norm)
            .await
            .with_context(|| format!("Failed to create folder '{norm}'"))?;
        Ok(())
    }

    async fn delete(&self, path: &str, kind: EntryKind) -> Result<()> {
        let norm = normalize_remote_path(path);
        let sftp = self.browse_sftp.lock().await;
        match kind {
            EntryKind::Directory => Self::remove_dir_recursive_inner(&sftp, &norm).await?,
            EntryKind::File | EntryKind::Symlink => {
                sftp.remove_file(&norm)
                    .await
                    .with_context(|| format!("Failed to delete '{norm}'"))?;
            }
        }
        Ok(())
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let from_norm = normalize_remote_path(from);
        let to_norm = normalize_remote_path(to);
        let sftp = self.browse_sftp.lock().await;
        sftp.rename(&from_norm, &to_norm)
            .await
            .with_context(|| format!("Failed to rename '{from_norm}' -> '{to_norm}'"))?;
        Ok(())
    }

    async fn chmod(&self, path: &str, mode: u32) -> Result<()> {
        let norm = normalize_remote_path(path);
        let sftp = self.browse_sftp.lock().await;
        let mut attrs = FileAttributes::default();
        attrs.permissions = Some(mode & 0o7777);
        sftp.set_metadata(&norm, attrs)
            .await
            .with_context(|| format!("Failed to change permissions on '{norm}'"))?;
        Ok(())
    }

    async fn share_url(&self, path: &str, _expires_secs: u32) -> Result<String> {
        let mut copy = self.profile.clone();
        copy.remote_path = normalize_remote_path(path);
        Ok(copy.connection_url())
    }

    async fn download_file(
        &self,
        remote_path: &str,
        local_path: &Path,
        expected_size: u64,
        on_progress: ProgressCallback,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64> {
        let norm = normalize_remote_path(remote_path);
        let sftp = self.dedicated_sftp().await?;
        let total = if expected_size > 0 {
            expected_size
        } else {
            sftp.metadata(&norm)
                .await
                .ok()
                .and_then(|m| m.size)
                .unwrap_or(0)
        };

        if let Some(parent) = local_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let mut remote_file = sftp
            .open(&norm)
            .await
            .with_context(|| format!("Failed to open remote file '{norm}'"))?;
        let mut local_file = tokio::fs::File::create(local_path)
            .await
            .with_context(|| format!("Failed to create local file '{}'", local_path.display()))?;

        let mut buf = vec![0u8; SFTP_IO_BUFFER_SIZE];
        let mut downloaded: u64 = 0;
        on_progress(0, total);

        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = tokio::fs::remove_file(local_path).await;
                return Err(anyhow!("Transfer cancelled"));
            }
            let n = remote_file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            local_file.write_all(&buf[..n]).await?;
            downloaded += n as u64;
            on_progress(downloaded, total.max(downloaded));
        }
        local_file.flush().await?;
        let _ = sftp.close().await;
        Ok(downloaded)
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_path: &str,
        on_progress: ProgressCallback,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64> {
        let norm = normalize_remote_path(remote_path);
        let meta = tokio::fs::metadata(local_path)
            .await
            .with_context(|| format!("Local file '{}' not found", local_path.display()))?;
        let total = meta.len();

        let sftp = self.dedicated_sftp().await?;
        let mut local_file = tokio::fs::File::open(local_path).await?;
        let mut remote_file = sftp
            .create(&norm)
            .await
            .with_context(|| format!("Failed to create remote file '{norm}'"))?;

        let mut buf = vec![0u8; SFTP_IO_BUFFER_SIZE];
        let mut uploaded: u64 = 0;
        on_progress(0, total);

        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = sftp.remove_file(&norm).await;
                return Err(anyhow!("Transfer cancelled"));
            }
            let n = local_file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            remote_file.write_all(&buf[..n]).await?;
            uploaded += n as u64;
            on_progress(uploaded, total);
        }
        remote_file.flush().await?;
        remote_file.shutdown().await?;
        let _ = sftp.close().await;
        Ok(uploaded)
    }
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

fn whoami_fallback() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "root".to_string())
}
