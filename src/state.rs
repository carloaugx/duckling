use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Result};
use chrono::Local;
use serde::Serialize;
use tokio::sync::{RwLock, Semaphore};
use uuid::Uuid;

use crate::bookmarks::{
    delete_bookmark_secrets, load_bookmarks, save_bookmarks, set_restrictive_perms,
};
use crate::logger::ActivityLogger;
use crate::models::{
    join_remote_path, normalize_remote_path, ConnectionProfile, EntryKind, LiveEditItem,
    RemoteEntry, TransferDirection, TransferItem, TransferStatus,
};
use crate::protocols::{connect_client, ProgressCallback, StorageClient};

const MAX_CONCURRENT_TRANSFERS: usize = 4;

pub type EventEmitter = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

pub struct ActiveSession {
    pub profile: ConnectionProfile,
    pub client: Arc<dyn StorageClient>,
    pub current_path: String,
    pub entries: Vec<RemoteEntry>,
}

pub struct AppCore {
    pub bookmarks: RwLock<Vec<ConnectionProfile>>,
    pub session: RwLock<Option<ActiveSession>>,
    pub transfers: RwLock<Vec<TransferItem>>,
    pub transfer_cancels: RwLock<HashMap<String, Arc<AtomicBool>>>,
    pub transfer_semaphore: Arc<Semaphore>,
    pub live_edits: RwLock<Vec<LiveEditItem>>,
    pub live_edit_cancels: RwLock<HashMap<String, Arc<AtomicBool>>>,
    pub logger: ActivityLogger,
    emitter: EventEmitter,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSnapshot {
    pub connected: bool,
    pub profile: Option<ConnectionProfile>,
    pub current_path: String,
    pub connection_url: String,
    pub entries: Vec<RemoteEntry>,
}

impl AppCore {
    pub fn new(emitter: EventEmitter) -> Arc<Self> {
        let logger = ActivityLogger::new(emitter.clone());
        Arc::new(Self {
            bookmarks: RwLock::new(load_bookmarks()),
            session: RwLock::new(None),
            transfers: RwLock::new(Vec::new()),
            transfer_cancels: RwLock::new(HashMap::new()),
            transfer_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_TRANSFERS)),
            live_edits: RwLock::new(Vec::new()),
            live_edit_cancels: RwLock::new(HashMap::new()),
            logger,
            emitter,
        })
    }

    pub fn emit<T: Serialize>(&self, event: &str, payload: &T) {
        if let Ok(val) = serde_json::to_value(payload) {
            (self.emitter)(event, val);
        }
    }

    pub async fn snapshot(&self) -> SessionSnapshot {
        let guard = self.session.read().await;
        match guard.as_ref() {
            Some(sess) => {
                let mut safe_prof = sess.profile.clone();
                safe_prof.password = None;
                safe_prof.private_key_passphrase = None;
                let mut url_prof = safe_prof.clone();
                url_prof.remote_path = sess.current_path.clone();
                SessionSnapshot {
                    connected: true,
                    profile: Some(safe_prof),
                    current_path: sess.current_path.clone(),
                    connection_url: url_prof.connection_url(),
                    entries: sess.entries.clone(),
                }
            }
            None => SessionSnapshot {
                connected: false,
                profile: None,
                current_path: "/".to_string(),
                connection_url: String::new(),
                entries: Vec::new(),
            },
        }
    }

    pub async fn connect(&self, mut profile: ConnectionProfile, save_bookmark: bool) -> Result<SessionSnapshot> {
        if profile.id.trim().is_empty() {
            profile.id = Uuid::new_v4().to_string();
        }
        if profile.port == 0 {
            profile.port = profile.protocol.default_port();
        }

        let url_label = profile.connection_url();
        self.logger
            .log("INFO", "CONNECT", format!("Connecting to {url_label}..."));

        let client = match connect_client(&profile).await {
            Ok(c) => c,
            Err(e) => {
                self.logger
                    .log("ERROR", "CONNECT", format!("Connection to {url_label} failed: {e:#}"));
                return Err(e);
            }
        };
        let start_dir = client.initial_dir().await?;
        let entries = match client.list_dir(&start_dir).await {
            Ok(e) => e,
            Err(err) => {
                self.logger.log(
                    "ERROR",
                    "CONNECT",
                    format!("Connected to {url_label}, but listing '{start_dir}' failed: {err:#}"),
                );
                return Err(err);
            }
        };

        self.logger.log(
            "OK",
            "CONNECT",
            format!("Connected to {url_label} ({} items in {start_dir})", entries.len()),
        );

        if save_bookmark {
            self.upsert_bookmark(profile.clone()).await?;
        }

        {
            let mut guard = self.session.write().await;
            *guard = Some(ActiveSession {
                profile,
                client,
                current_path: start_dir,
                entries,
            });
        }
        Ok(self.snapshot().await)
    }

    pub async fn test_connection(&self, mut profile: ConnectionProfile) -> Result<usize> {
        if profile.port == 0 {
            profile.port = profile.protocol.default_port();
        }
        let url_label = profile.connection_url();
        self.logger
            .log("INFO", "TEST", format!("Testing connection to {url_label}..."));

        let client = match connect_client(&profile).await {
            Ok(c) => c,
            Err(e) => {
                self.logger
                    .log("ERROR", "TEST", format!("Test connection to {url_label} failed: {e:#}"));
                return Err(e);
            }
        };
        let start_dir = client.initial_dir().await?;
        let entries = match client.list_dir(&start_dir).await {
            Ok(e) => e,
            Err(err) => {
                self.logger.log(
                    "ERROR",
                    "TEST",
                    format!("Test listing '{start_dir}' on {url_label} failed: {err:#}"),
                );
                return Err(err);
            }
        };

        self.logger.log(
            "OK",
            "TEST",
            format!("Test connection to {url_label} succeeded ({} items)", entries.len()),
        );
        Ok(entries.len())
    }

    pub async fn disconnect(&self) -> SessionSnapshot {
        // Stop any active Live Edit watchers for the closing session
        {
            let mut cancels = self.live_edit_cancels.write().await;
            for (_, flag) in cancels.drain() {
                flag.store(true, Ordering::Relaxed);
            }
        }
        {
            let mut edits = self.live_edits.write().await;
            for ed in edits.drain(..) {
                cleanup_live_edit_temp(Path::new(&ed.local_path)).await;
            }
            self.emit("live_edits_updated", &*edits);
        }
        {
            let mut guard = self.session.write().await;
            if let Some(sess) = guard.take() {
                self.logger.log(
                    "INFO",
                    "CONNECT",
                    format!("Disconnected from {}", sess.profile.display_label()),
                );
            }
        }
        self.snapshot().await
    }

    pub async fn navigate(&self, path: &str) -> Result<SessionSnapshot> {
        let norm = normalize_remote_path(path);
        let client = {
            let guard = self.session.read().await;
            guard
                .as_ref()
                .map(|s| s.client.clone())
                .ok_or_else(|| anyhow!("No active connection."))?
        };
        let entries = match client.list_dir(&norm).await {
            Ok(e) => {
                self.logger.log(
                    "INFO",
                    "BROWSE",
                    format!("Listed '{norm}' ({} items)", e.len()),
                );
                e
            }
            Err(err) => {
                self.logger
                    .log("ERROR", "BROWSE", format!("Failed to list '{norm}': {err:#}"));
                return Err(err);
            }
        };
        {
            let mut guard = self.session.write().await;
            if let Some(sess) = guard.as_mut() {
                sess.current_path = norm;
                sess.entries = entries;
            }
        }
        Ok(self.snapshot().await)
    }

    pub async fn refresh(&self) -> Result<SessionSnapshot> {
        let current = {
            let guard = self.session.read().await;
            guard
                .as_ref()
                .map(|s| s.current_path.clone())
                .ok_or_else(|| anyhow!("No active connection."))?
        };
        self.navigate(&current).await
    }

    pub async fn create_folder(&self, name: &str) -> Result<SessionSnapshot> {
        let clean = sanitize_local_filename(name.trim().trim_matches('/'))
            .map_err(|_| anyhow!("Enter a valid folder name (no '/' or '..')."))?;
        let (client, target_path) = {
            let guard = self.session.read().await;
            let sess = guard
                .as_ref()
                .ok_or_else(|| anyhow!("No active connection."))?;
            (
                sess.client.clone(),
                join_remote_path(&sess.current_path, &clean),
            )
        };
        if let Err(err) = client.mkdir(&target_path).await {
            self.logger.log(
                "ERROR",
                "FILE",
                format!("Create folder '{target_path}' failed: {err:#}"),
            );
            return Err(err);
        }
        self.logger
            .log("OK", "FILE", format!("Created folder '{target_path}'"));
        self.refresh().await
    }

    pub async fn delete_entry(&self, remote_path: &str, kind: EntryKind) -> Result<SessionSnapshot> {
        let client = {
            let guard = self.session.read().await;
            guard
                .as_ref()
                .map(|s| s.client.clone())
                .ok_or_else(|| anyhow!("No active connection."))?
        };
        if let Err(err) = client.delete(remote_path, kind).await {
            self.logger.log(
                "ERROR",
                "FILE",
                format!("Delete '{remote_path}' failed: {err:#}"),
            );
            return Err(err);
        }
        self.logger
            .log("OK", "FILE", format!("Deleted '{remote_path}'"));
        self.refresh().await
    }

    pub async fn rename_entry(&self, remote_path: &str, new_name: &str) -> Result<SessionSnapshot> {
        let clean = sanitize_local_filename(new_name.trim().trim_matches('/'))
            .map_err(|_| anyhow!("Enter a valid new name (no '/' or '..')."))?;
        let (client, new_path) = {
            let guard = self.session.read().await;
            let sess = guard
                .as_ref()
                .ok_or_else(|| anyhow!("No active connection."))?;
            let parent = crate::models::parent_remote_path(remote_path);
            (sess.client.clone(), join_remote_path(&parent, &clean))
        };
        if let Err(err) = client.rename(remote_path, &new_path).await {
            self.logger.log(
                "ERROR",
                "FILE",
                format!("Rename '{remote_path}' -> '{new_path}' failed: {err:#}"),
            );
            return Err(err);
        }
        self.logger.log(
            "OK",
            "FILE",
            format!("Renamed '{remote_path}' -> '{new_path}'"),
        );
        self.refresh().await
    }

    pub async fn chmod_entry(&self, remote_path: &str, octal_str: &str) -> Result<SessionSnapshot> {
        let mode = u32::from_str_radix(octal_str.trim(), 8)
            .map_err(|_| anyhow!("Invalid octal mode (e.g. 0644 or 0755)"))?;
        let client = {
            let guard = self.session.read().await;
            guard
                .as_ref()
                .map(|s| s.client.clone())
                .ok_or_else(|| anyhow!("No active connection."))?
        };
        if let Err(err) = client.chmod(remote_path, mode).await {
            self.logger.log(
                "ERROR",
                "FILE",
                format!("chmod {octal_str} on '{remote_path}' failed: {err:#}"),
            );
            return Err(err);
        }
        self.logger.log(
            "OK",
            "FILE",
            format!("Changed permissions on '{remote_path}' to {octal_str}"),
        );
        self.refresh().await
    }

    pub async fn share_entry_url(&self, remote_path: &str) -> Result<String> {
        let client = {
            let guard = self.session.read().await;
            guard
                .as_ref()
                .map(|s| s.client.clone())
                .ok_or_else(|| anyhow!("No active connection."))?
        };
        let url = client.share_url(remote_path, 3600).await?;
        self.logger.log(
            "OK",
            "FILE",
            format!("Generated share URL for '{remote_path}'"),
        );
        Ok(url)
    }

    // --- Bookmarks ---

    pub async fn upsert_bookmark(&self, mut profile: ConnectionProfile) -> Result<Vec<ConnectionProfile>> {
        if profile.id.trim().is_empty() {
            profile.id = Uuid::new_v4().to_string();
        }
        if profile.nickname.trim().is_empty() {
            profile.nickname = profile.display_label();
        }
        let label = profile.display_label();
        let mut list = self.bookmarks.write().await;
        if let Some(existing) = list.iter_mut().find(|b| b.id == profile.id) {
            *existing = profile;
        } else {
            list.push(profile);
        }
        save_bookmarks(&list)?;
        self.logger
            .log("INFO", "BOOKMARK", format!("Saved bookmark '{label}'"));
        Ok(list.clone())
    }

    pub async fn delete_bookmark(&self, id: &str) -> Result<Vec<ConnectionProfile>> {
        let mut list = self.bookmarks.write().await;
        let label = list
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.display_label())
            .unwrap_or_else(|| id.to_string());
        list.retain(|b| b.id != id);
        delete_bookmark_secrets(id);
        save_bookmarks(&list)?;
        self.logger
            .log("INFO", "BOOKMARK", format!("Deleted bookmark '{label}'"));
        Ok(list.clone())
    }

    // --- Async Transfer Engine (Files & Recursive Folders) ---

    pub async fn enqueue_download(
        self: &Arc<Self>,
        remote_path: String,
        kind: EntryKind,
        size: u64,
        local_dest_dir: PathBuf,
    ) -> Result<()> {
        let (client, profile) = {
            let guard = self.session.read().await;
            let sess = guard
                .as_ref()
                .ok_or_else(|| anyhow!("No active connection."))?;
            (sess.client.clone(), sess.profile.clone())
        };

        let raw_base_name = remote_path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("download");
        let base_name = sanitize_local_filename(raw_base_name)?;

        if kind == EntryKind::Directory {
            let core = self.clone();
            tokio::spawn(async move {
                let target_root = local_dest_dir.join(&base_name);
                let _ = core
                    .enqueue_download_dir_recursive(client, profile, remote_path, target_root)
                    .await;
            });
            return Ok(());
        }

        let local_file = local_dest_dir.join(&base_name);
        self.spawn_single_transfer(
            client,
            profile,
            TransferDirection::Download,
            base_name,
            remote_path,
            local_file,
            size,
        )
        .await;
        Ok(())
    }

    async fn enqueue_download_dir_recursive(
        self: &Arc<Self>,
        client: Arc<dyn StorageClient>,
        profile: ConnectionProfile,
        remote_dir: String,
        local_dir: PathBuf,
    ) -> Result<()> {
        tokio::fs::create_dir_all(&local_dir).await?;
        let entries = client.list_dir(&remote_dir).await?;
        for entry in entries {
            let Ok(safe_name) = sanitize_local_filename(&entry.name) else {
                continue;
            };
            let child_local = local_dir.join(&safe_name);
            if entry.kind == EntryKind::Directory {
                Box::pin(self.enqueue_download_dir_recursive(
                    client.clone(),
                    profile.clone(),
                    entry.path,
                    child_local,
                ))
                .await?;
            } else {
                self.spawn_single_transfer(
                    client.clone(),
                    profile.clone(),
                    TransferDirection::Download,
                    safe_name,
                    entry.path,
                    child_local,
                    entry.size,
                )
                .await;
            }
        }
        Ok(())
    }

    pub async fn enqueue_upload_paths(self: &Arc<Self>, local_paths: Vec<PathBuf>) -> Result<()> {
        let (client, profile, remote_base) = {
            let guard = self.session.read().await;
            let sess = guard
                .as_ref()
                .ok_or_else(|| anyhow!("No active connection."))?;
            (
                sess.client.clone(),
                sess.profile.clone(),
                sess.current_path.clone(),
            )
        };

        for path in local_paths {
            let Some(name) = path.file_name().map(|s| s.to_string_lossy().to_string()) else {
                continue;
            };
            let target_remote = join_remote_path(&remote_base, &name);
            let meta = tokio::fs::metadata(&path).await?;
            if meta.is_dir() {
                let core = self.clone();
                let c = client.clone();
                let p = profile.clone();
                tokio::spawn(async move {
                    let _ = core
                        .enqueue_upload_dir_recursive(c, p, path, target_remote)
                        .await;
                });
            } else {
                self.spawn_single_transfer(
                    client.clone(),
                    profile.clone(),
                    TransferDirection::Upload,
                    name,
                    target_remote,
                    path,
                    meta.len(),
                )
                .await;
            }
        }
        Ok(())
    }

    async fn enqueue_upload_dir_recursive(
        self: &Arc<Self>,
        client: Arc<dyn StorageClient>,
        profile: ConnectionProfile,
        local_dir: PathBuf,
        remote_dir: String,
    ) -> Result<()> {
        let _ = client.mkdir(&remote_dir).await;
        let mut rd = tokio::fs::read_dir(&local_dir).await?;
        while let Some(entry) = rd.next_entry().await? {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let child_remote = join_remote_path(&remote_dir, &name);
            let meta = entry.metadata().await?;
            if meta.is_dir() {
                Box::pin(self.enqueue_upload_dir_recursive(
                    client.clone(),
                    profile.clone(),
                    path,
                    child_remote,
                ))
                .await?;
            } else {
                self.spawn_single_transfer(
                    client.clone(),
                    profile.clone(),
                    TransferDirection::Upload,
                    name,
                    child_remote,
                    path,
                    meta.len(),
                )
                .await;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_single_transfer(
        self: &Arc<Self>,
        client: Arc<dyn StorageClient>,
        profile: ConnectionProfile,
        direction: TransferDirection,
        file_name: String,
        remote_path: String,
        local_path: PathBuf,
        expected_size: u64,
    ) {
        let id = Uuid::new_v4().to_string();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let item = TransferItem {
            id: id.clone(),
            direction,
            file_name,
            remote_path: remote_path.clone(),
            local_path: local_path.to_string_lossy().to_string(),
            host_label: profile.display_label(),
            protocol: profile.protocol,
            bytes_transferred: 0,
            total_bytes: expected_size,
            speed_bps: 0,
            status: TransferStatus::Queued,
            error: None,
            started_at: Local::now().format("%H:%M:%S").to_string(),
        };

        {
            self.transfer_cancels
                .write()
                .await
                .insert(id.clone(), cancel_flag.clone());
            let mut list = self.transfers.write().await;
            list.insert(0, item);
            self.emit("transfers_updated", &*list);
        }

        let core = self.clone();
        tokio::spawn(async move {
            // Respect concurrency limit so recursive folder transfers do not overwhelm SSH/FTP servers
            let Ok(_permit) = core.transfer_semaphore.clone().acquire_owned().await else {
                return;
            };

            if cancel_flag.load(Ordering::Relaxed) {
                core.transfer_cancels.write().await.remove(&id);
                let mut list = core.transfers.write().await;
                if let Some(t) = list.iter_mut().find(|x| x.id == id) {
                    t.status = TransferStatus::Cancelled;
                    t.error = Some("Cancelled by user".to_string());
                }
                core.emit("transfers_updated", &*list);
                return;
            }

            {
                let mut list = core.transfers.write().await;
                if let Some(t) = list.iter_mut().find(|x| x.id == id) {
                    t.status = TransferStatus::InProgress;
                }
                core.emit("transfers_updated", &*list);
            }

            let started = Instant::now();
            let last_emit = Arc::new(StdMutex::new(Instant::now() - Duration::from_secs(1)));

            let core_progress = core.clone();
            let id_progress = id.clone();
            let last_emit_cb = last_emit.clone();

            let progress_cb: ProgressCallback = Arc::new(move |done, total| {
                let should_emit = {
                    let mut guard = last_emit_cb.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.elapsed() >= Duration::from_millis(120) || (total > 0 && done >= total) {
                        *guard = Instant::now();
                        true
                    } else {
                        false
                    }
                };
                if should_emit {
                    let elapsed = started.elapsed().as_secs_f64().max(0.05);
                    let speed = (done as f64 / elapsed) as u64;
                    let core_inner = core_progress.clone();
                    let tid = id_progress.clone();
                    tokio::spawn(async move {
                        let mut list = core_inner.transfers.write().await;
                        if let Some(t) = list.iter_mut().find(|x| x.id == tid) {
                            if matches!(t.status, TransferStatus::InProgress | TransferStatus::Queued) {
                                t.bytes_transferred = done;
                                t.total_bytes = total.max(done);
                                t.speed_bps = speed;
                            }
                        }
                        core_inner.emit("transfers_updated", &*list);
                    });
                }
            });

            let dir_label = match direction {
                TransferDirection::Download => "Download",
                TransferDirection::Upload => "Upload",
            };
            core.logger.log(
                "INFO",
                "TRANSFER",
                format!("{dir_label} started: '{remote_path}'"),
            );

            let result = match direction {
                TransferDirection::Download => {
                    client
                        .download_file(
                            &remote_path,
                            &local_path,
                            expected_size,
                            progress_cb,
                            cancel_flag.clone(),
                        )
                        .await
                }
                TransferDirection::Upload => {
                    client
                        .upload_file(&local_path, &remote_path, progress_cb, cancel_flag.clone())
                        .await
                }
            };

            core.transfer_cancels.write().await.remove(&id);
            {
                let mut list = core.transfers.write().await;
                if let Some(t) = list.iter_mut().find(|x| x.id == id) {
                    match &result {
                        Ok(final_bytes) => {
                            t.bytes_transferred = *final_bytes;
                            t.total_bytes = t.total_bytes.max(*final_bytes);
                            t.status = TransferStatus::Completed;
                            t.speed_bps = 0;
                            core.logger.log(
                                "OK",
                                "TRANSFER",
                                format!("{dir_label} completed: '{remote_path}' ({final_bytes} bytes)"),
                            );
                        }
                        Err(e) => {
                            if cancel_flag.load(Ordering::Relaxed) {
                                t.status = TransferStatus::Cancelled;
                                t.error = Some("Cancelled by user".to_string());
                                core.logger.log(
                                    "WARN",
                                    "TRANSFER",
                                    format!("{dir_label} cancelled: '{remote_path}'"),
                                );
                            } else {
                                t.status = TransferStatus::Failed;
                                t.error = Some(e.to_string());
                                core.logger.log(
                                    "ERROR",
                                    "TRANSFER",
                                    format!("{dir_label} failed for '{remote_path}': {e:#}"),
                                );
                            }
                            t.speed_bps = 0;
                        }
                    }
                }
                core.emit("transfers_updated", &*list);
            }

            if direction == TransferDirection::Upload {
                if let Ok(snap) = core.refresh().await {
                    core.emit("session_updated", &snap);
                }
            }
        });
    }

    pub async fn cancel_transfer(&self, transfer_id: &str) -> Vec<TransferItem> {
        if let Some(flag) = self.transfer_cancels.read().await.get(transfer_id) {
            flag.store(true, Ordering::Relaxed);
        }
        self.transfers.read().await.clone()
    }

    pub async fn clear_finished_transfers(&self) -> Vec<TransferItem> {
        let mut list = self.transfers.write().await;
        list.retain(|t| matches!(t.status, TransferStatus::InProgress | TransferStatus::Queued));
        list.clone()
    }

    // --- Live Edit (Edit With External Editor) ---

    pub async fn start_live_edit(
        self: &Arc<Self>,
        remote_path: String,
        expected_size: u64,
    ) -> Result<LiveEditItem> {
        let (client, profile) = {
            let guard = self.session.read().await;
            let sess = guard
                .as_ref()
                .ok_or_else(|| anyhow!("No active connection."))?;
            (sess.client.clone(), sess.profile.clone())
        };

        let raw_name = remote_path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Select a valid file to edit."))?;
        let file_name = sanitize_local_filename(raw_name)?;

        let edit_id = Uuid::new_v4().to_string();
        let base_tmp = if std::env::var_os("FLATPAK_ID").is_some() {
            dirs::cache_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("duckling-edit")
        } else {
            std::env::temp_dir().join("duckling-edit")
        };
        let temp_dir = base_tmp.join(&edit_id[..8]);
        tokio::fs::create_dir_all(&temp_dir).await?;
        set_restrictive_perms(&base_tmp, 0o700);
        set_restrictive_perms(&temp_dir, 0o700);
        let local_file = temp_dir.join(&file_name);

        let noop_cb: ProgressCallback = Arc::new(|_, _| {});
        client
            .download_file(
                &remote_path,
                &local_file,
                expected_size,
                noop_cb,
                Arc::new(AtomicBool::new(false)),
            )
            .await?;
        set_restrictive_perms(&local_file, 0o600);

        let initial_mtime = file_mtime(&local_file).await;

        // Open in user's default system editor
        open_in_external_editor(&local_file)?;

        let item = LiveEditItem {
            id: edit_id.clone(),
            file_name,
            remote_path: remote_path.clone(),
            local_path: local_file.to_string_lossy().to_string(),
            host_label: profile.display_label(),
            sync_count: 0,
            last_synced: None,
            status: "Watching for changes...".to_string(),
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        self.live_edit_cancels
            .write()
            .await
            .insert(edit_id.clone(), stop_flag.clone());
        {
            let mut edits = self.live_edits.write().await;
            edits.insert(0, item.clone());
            self.emit("live_edits_updated", &*edits);
        }

        self.logger
            .log("INFO", "EDIT", format!("Live Edit started for '{remote_path}'"));

        let core = self.clone();
        tokio::spawn(async move {
            let mut last_mtime = initial_mtime;
            while !stop_flag.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(800)).await;
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let current_mtime = file_mtime(&local_file).await;
                if current_mtime.is_some() && current_mtime != last_mtime {
                    last_mtime = current_mtime;
                    let noop: ProgressCallback = Arc::new(|_, _| {});
                    let upload_res = client
                        .upload_file(
                            &local_file,
                            &remote_path,
                            noop,
                            Arc::new(AtomicBool::new(false)),
                        )
                        .await;

                    {
                        let mut edits = core.live_edits.write().await;
                        if let Some(ed) = edits.iter_mut().find(|e| e.id == edit_id) {
                            match upload_res {
                                Ok(_) => {
                                    ed.sync_count += 1;
                                    ed.last_synced =
                                        Some(Local::now().format("%H:%M:%S").to_string());
                                    ed.status = format!("Synced (#{})", ed.sync_count);
                                    core.logger.log(
                                        "OK",
                                        "EDIT",
                                        format!("Live Edit synced '{remote_path}' (#{})", ed.sync_count),
                                    );
                                }
                                Err(err) => {
                                    ed.status = format!("Upload error: {err}");
                                    core.logger.log(
                                        "ERROR",
                                        "EDIT",
                                        format!("Live Edit upload error for '{remote_path}': {err:#}"),
                                    );
                                }
                            }
                        }
                        core.emit("live_edits_updated", &*edits);
                    }
                    if let Ok(snap) = core.refresh().await {
                        core.emit("session_updated", &snap);
                    }
                }
            }
        });

        Ok(item)
    }

    pub async fn stop_live_edit(&self, id: &str) -> Vec<LiveEditItem> {
        if let Some(flag) = self.live_edit_cancels.write().await.remove(id) {
            flag.store(true, Ordering::Relaxed);
        }
        let mut removed_path: Option<PathBuf> = None;
        let mut edits = self.live_edits.write().await;
        if let Some(ed) = edits.iter().find(|e| e.id == id) {
            removed_path = Some(PathBuf::from(&ed.local_path));
        }
        edits.retain(|e| e.id != id);
        let snapshot = edits.clone();
        drop(edits);
        if let Some(path) = removed_path {
            cleanup_live_edit_temp(&path).await;
        }
        snapshot
    }
}

fn sanitize_local_filename(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        bail!("Unsafe remote filename rejected: '{name}'");
    }
    Ok(trimmed.to_string())
}

async fn cleanup_live_edit_temp(local_file: &Path) {
    let _ = tokio::fs::remove_file(local_file).await;
    if let Some(parent) = local_file.parent() {
        let _ = tokio::fs::remove_dir(parent).await;
    }
}

async fn file_mtime(path: &Path) -> Option<SystemTime> {
    tokio::fs::metadata(path).await.ok()?.modified().ok()
}

fn open_in_external_editor(path: &Path) -> Result<()> {
    if let Ok(editor) = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")) {
        let trimmed = editor.trim();
        if !trimmed.is_empty() && !matches!(trimmed, "vi" | "vim" | "nvim" | "nano") {
            if std::process::Command::new(trimmed).arg(path).spawn().is_ok() {
                return Ok(());
            }
        }
    }
    open::that_detached(path)
        .map_err(|e| anyhow!("Failed to open default system editor: {e}"))
}
