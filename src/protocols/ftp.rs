use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use suppaftp::list::{File as FtpListFile, PosixPexQuery};
use suppaftp::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use suppaftp::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use suppaftp::rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use suppaftp::types::FileType;
use suppaftp::{FtpStream, Mode, RustlsConnector, RustlsFtpStream};
use tokio::sync::Mutex;

use crate::models::{
    join_remote_path, normalize_remote_path, parent_remote_path, ConnectionProfile, EntryKind,
    Protocol, RemoteEntry,
};
use crate::protocols::{sort_entries, ProgressCallback, StorageClient};

enum FtpSessionKind {
    Plain(FtpStream),
    Tls(RustlsFtpStream),
}

#[derive(Debug)]
struct InsecureCertVerifier;

impl ServerCertVerifier for InsecureCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, suppaftp::rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, suppaftp::rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, suppaftp::rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
        ]
    }
}

#[allow(deprecated)]
fn build_tls_connector(accept_invalid_certs: bool) -> RustlsConnector {
    let config = if accept_invalid_certs {
        ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureCertVerifier))
            .with_no_client_auth()
    } else {
        let mut root_store = RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth()
    };
    RustlsConnector::from(Arc::new(config))
}

impl FtpSessionKind {
    fn open(profile: &ConnectionProfile) -> Result<Self> {
        let host = profile.host.trim();
        if host.is_empty() {
            bail!("Enter the FTP server address.");
        }
        let port = if profile.port == 0 { 21 } else { profile.port };
        let addr = format!("{host}:{port}")
            .to_socket_addrs()
            .with_context(|| format!("Unable to resolve host '{host}:{port}'"))?
            .next()
            .ok_or_else(|| anyhow!("No IP address found for '{host}'"))?;

        let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(15))
            .with_context(|| format!("TCP connection to {host}:{port} failed"))?;
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(30)));

        let (user, pass) = if profile.anonymous || profile.username.trim().is_empty() {
            ("anonymous", "anonymous@duckling.app")
        } else {
            (
                profile.username.trim(),
                profile.password.as_deref().unwrap_or(""),
            )
        };

        if profile.protocol == Protocol::Ftps {
            let stream = RustlsFtpStream::connect_with_stream(tcp)
                .context("Initial FTPS handshake failed")?;
            let connector = build_tls_connector(profile.accept_invalid_certs);
            let mut secure = stream
                .into_secure(connector, host)
                .context("AUTH TLS negotiation failed (enable 'Accept self-signed certificates' if needed)")?;
            secure.set_mode(Mode::Passive);
            secure.set_passive_nat_workaround(true);
            secure
                .login(user, pass)
                .context("FTPS login rejected: check username and password")?;
            secure.transfer_type(FileType::Binary)?;
            Ok(Self::Tls(secure))
        } else {
            let mut stream =
                FtpStream::connect_with_stream(tcp).context("FTP handshake failed")?;
            stream.set_mode(Mode::Passive);
            stream.set_passive_nat_workaround(true);
            stream
                .login(user, pass)
                .context("FTP login rejected: check username and password")?;
            stream.transfer_type(FileType::Binary)?;
            Ok(Self::Plain(stream))
        }
    }

    fn pwd(&mut self) -> Result<String> {
        let p = match self {
            Self::Plain(s) => s.pwd()?,
            Self::Tls(s) => s.pwd()?,
        };
        Ok(normalize_remote_path(&p))
    }

    fn cwd(&mut self, path: &str) -> Result<()> {
        match self {
            Self::Plain(s) => s.cwd(path)?,
            Self::Tls(s) => s.cwd(path)?,
        }
        Ok(())
    }

    fn list_current(&mut self) -> Result<Vec<String>> {
        let lines = match self {
            Self::Plain(s) => s.list(None)?,
            Self::Tls(s) => s.list(None)?,
        };
        Ok(lines)
    }

    fn mkdir(&mut self, path: &str) -> Result<()> {
        match self {
            Self::Plain(s) => s.mkdir(path)?,
            Self::Tls(s) => s.mkdir(path)?,
        }
        Ok(())
    }

    fn rm(&mut self, path: &str) -> Result<()> {
        match self {
            Self::Plain(s) => s.rm(path)?,
            Self::Tls(s) => s.rm(path)?,
        }
        Ok(())
    }

    fn rmdir(&mut self, path: &str) -> Result<()> {
        match self {
            Self::Plain(s) => s.rmdir(path)?,
            Self::Tls(s) => s.rmdir(path)?,
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        match self {
            Self::Plain(s) => s.rename(from, to)?,
            Self::Tls(s) => s.rename(from, to)?,
        }
        Ok(())
    }

    fn site_chmod(&mut self, mode: u32, path: &str) -> Result<()> {
        let cmd = format!("CHMOD {:o} {}", mode & 0o7777, path);
        match self {
            Self::Plain(s) => {
                s.site(cmd)?;
            }
            Self::Tls(s) => {
                s.site(cmd)?;
            }
        }
        Ok(())
    }

    fn noop(&mut self) -> bool {
        match self {
            Self::Plain(s) => s.noop().is_ok(),
            Self::Tls(s) => s.noop().is_ok(),
        }
    }
}

pub struct FtpStorage {
    profile: ConnectionProfile,
    conn: Arc<Mutex<Option<FtpSessionKind>>>,
    start_dir: String,
}

impl FtpStorage {
    pub async fn connect(profile: ConnectionProfile) -> Result<Self> {
        let prof_clone = profile.clone();
        let (session, start_dir) = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut sess = FtpSessionKind::open(&prof_clone)?;
            let req = prof_clone.remote_path.trim();
            let dir = if req.is_empty() || req == "/" {
                sess.pwd().unwrap_or_else(|_| "/".to_string())
            } else {
                let norm = normalize_remote_path(req);
                let _ = sess.cwd(&norm);
                norm
            };
            Ok((sess, dir))
        })
        .await??;

        Ok(Self {
            profile,
            conn: Arc::new(Mutex::new(Some(session))),
            start_dir,
        })
    }

    async fn with_session<T, F>(&self, op: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut FtpSessionKind) -> Result<T> + Send + 'static,
    {
        let mut guard = self.conn.lock().await;
        let existing = guard.take();
        let profile = self.profile.clone();

        let (sess_back, res) = tokio::task::spawn_blocking(move || {
            let mut sess = match existing {
                Some(mut s) => {
                    if s.noop() {
                        s
                    } else {
                        match FtpSessionKind::open(&profile) {
                            Ok(fresh) => fresh,
                            Err(e) => return (None, Err(e)),
                        }
                    }
                }
                None => match FtpSessionKind::open(&profile) {
                    Ok(s) => s,
                    Err(e) => return (None, Err(e)),
                },
            };
            let result = op(&mut sess);
            (Some(sess), result)
        })
        .await?;

        *guard = sess_back;
        res
    }
}

fn parse_ftp_line(parent_dir: &str, line: &str) -> Option<RemoteEntry> {
    let parsed = FtpListFile::from_posix_line(line)
        .or_else(|_| FtpListFile::from_mlsx_line(line))
        .or_else(|_| FtpListFile::from_dos_line(line))
        .ok()?;
    let name = parsed.name().to_string();
    if name == "." || name == ".." || name.is_empty() {
        return None;
    }
    let kind = if parsed.is_directory() {
        EntryKind::Directory
    } else if parsed.is_symlink() {
        EntryKind::Symlink
    } else {
        EntryKind::File
    };

    let prefix = match kind {
        EntryKind::Directory => 'd',
        EntryKind::Symlink => 'l',
        EntryKind::File => '-',
    };
    let fmt_triad = |q: PosixPexQuery| -> String {
        format!(
            "{}{}{}",
            if parsed.can_read(q) { 'r' } else { '-' },
            if parsed.can_write(q) { 'w' } else { '-' },
            if parsed.can_execute(q) { 'x' } else { '-' },
        )
    };
    let perms = format!(
        "{prefix}{}{}{}",
        fmt_triad(PosixPexQuery::Owner),
        fmt_triad(PosixPexQuery::Group),
        fmt_triad(PosixPexQuery::Others)
    );

    let modified_st = parsed.modified();
    let (modified, modified_ts) = match modified_st.duration_since(UNIX_EPOCH) {
        Ok(dur) if dur.as_secs() > 0 => {
            let dt: DateTime<Utc> = modified_st.into();
            (
                Some(dt.format("%Y-%m-%d %H:%M").to_string()),
                Some(dur.as_secs() as i64),
            )
        }
        _ => (None, None),
    };

    Some(RemoteEntry {
        path: join_remote_path(parent_dir, &name),
        name,
        kind,
        size: parsed.size() as u64,
        modified,
        modified_ts,
        permissions: Some(perms),
        owner: parsed.uid().map(|u| u.to_string()),
    })
}

fn remove_ftp_dir_recursive(sess: &mut FtpSessionKind, dir_path: &str) -> Result<()> {
    sess.cwd(dir_path)?;
    let lines = sess.list_current()?;
    for line in &lines {
        if let Some(entry) = parse_ftp_line(dir_path, line) {
            match entry.kind {
                EntryKind::Directory => remove_ftp_dir_recursive(sess, &entry.path)?,
                EntryKind::File | EntryKind::Symlink => sess.rm(&entry.path)?,
            }
        }
    }
    sess.cwd(&parent_remote_path(dir_path))?;
    sess.rmdir(dir_path)?;
    Ok(())
}

#[async_trait]
impl StorageClient for FtpStorage {
    async fn initial_dir(&self) -> Result<String> {
        Ok(self.start_dir.clone())
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        let norm = normalize_remote_path(path);
        self.with_session(move |sess| {
            sess.cwd(&norm)
                .with_context(|| format!("Unable to open FTP directory '{norm}'"))?;
            let lines = sess.list_current()?;
            let mut entries: Vec<RemoteEntry> = lines
                .iter()
                .filter_map(|line| parse_ftp_line(&norm, line))
                .collect();
            sort_entries(&mut entries);
            Ok(entries)
        })
        .await
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        let norm = normalize_remote_path(path);
        self.with_session(move |sess| sess.mkdir(&norm)).await
    }

    async fn delete(&self, path: &str, kind: EntryKind) -> Result<()> {
        let norm = normalize_remote_path(path);
        self.with_session(move |sess| match kind {
            EntryKind::Directory => remove_ftp_dir_recursive(sess, &norm),
            EntryKind::File | EntryKind::Symlink => sess.rm(&norm),
        })
        .await
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let f = normalize_remote_path(from);
        let t = normalize_remote_path(to);
        self.with_session(move |sess| sess.rename(&f, &t)).await
    }

    async fn chmod(&self, path: &str, mode: u32) -> Result<()> {
        let norm = normalize_remote_path(path);
        self.with_session(move |sess| sess.site_chmod(mode, &norm))
            .await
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
        let local = local_path.to_path_buf();
        let profile = self.profile.clone();

        tokio::task::spawn_blocking(move || -> Result<u64> {
            if let Some(parent) = local.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let sess = FtpSessionKind::open(&profile)?;
            let dir = parent_remote_path(&norm);
            let file_name = norm
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("Invalid FTP file path"))?;

            let mut out = std::fs::File::create(&local)?;
            let mut downloaded: u64 = 0;
            on_progress(0, expected_size);

            macro_rules! stream_retr {
                ($s:expr) => {{
                    $s.cwd(&dir)?;
                    let total = if expected_size > 0 {
                        expected_size
                    } else {
                        $s.size(file_name).map(|v| v as u64).unwrap_or(0)
                    };
                    let mut reader = $s.retr_as_stream(file_name)?;
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            let _ = std::fs::remove_file(&local);
                            return Err(anyhow!("Transfer cancelled"));
                        }
                        let n = reader.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        out.write_all(&buf[..n])?;
                        downloaded += n as u64;
                        on_progress(downloaded, total.max(downloaded));
                    }
                    out.flush()?;
                    $s.finalize_retr_stream(reader)?;
                    let _ = $s.quit();
                }};
            }

            match sess {
                FtpSessionKind::Plain(mut s) => stream_retr!(s),
                FtpSessionKind::Tls(mut s) => stream_retr!(s),
            }
            Ok(downloaded)
        })
        .await?
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_path: &str,
        on_progress: ProgressCallback,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64> {
        let norm = normalize_remote_path(remote_path);
        let local = local_path.to_path_buf();
        let profile = self.profile.clone();

        tokio::task::spawn_blocking(move || -> Result<u64> {
            let total = std::fs::metadata(&local)?.len();
            let mut input = std::fs::File::open(&local)?;
            let sess = FtpSessionKind::open(&profile)?;
            let dir = parent_remote_path(&norm);
            let file_name = norm
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("Invalid FTP file path"))?;

            let mut uploaded: u64 = 0;
            on_progress(0, total);

            macro_rules! stream_put {
                ($s:expr) => {{
                    $s.cwd(&dir)?;
                    let mut writer = $s.put_with_stream(file_name)?;
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            return Err(anyhow!("Transfer cancelled"));
                        }
                        let n = input.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        writer.write_all(&buf[..n])?;
                        uploaded += n as u64;
                        on_progress(uploaded, total);
                    }
                    writer.flush()?;
                    $s.finalize_put_stream(writer)?;
                    let _ = $s.quit();
                }};
            }

            match sess {
                FtpSessionKind::Plain(mut s) => stream_put!(s),
                FtpSessionKind::Tls(mut s) => stream_put!(s),
            }
            Ok(uploaded)
        })
        .await?
    }
}
