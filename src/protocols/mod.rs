pub mod azure;
pub mod ftp;
pub mod s3;
pub mod sftp;

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::models::{ConnectionProfile, EntryKind, Protocol, RemoteEntry};

pub type ProgressCallback = Arc<dyn Fn(u64, u64) + Send + Sync>;

#[async_trait]
pub trait StorageClient: Send + Sync {
    async fn initial_dir(&self) -> Result<String>;
    async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>>;
    async fn mkdir(&self, path: &str) -> Result<()>;
    async fn delete(&self, path: &str, kind: EntryKind) -> Result<()>;
    async fn rename(&self, from: &str, to: &str) -> Result<()>;
    async fn chmod(&self, path: &str, mode: u32) -> Result<()>;
    async fn share_url(&self, path: &str, expires_secs: u32) -> Result<String>;

    async fn download_file(
        &self,
        remote_path: &str,
        local_path: &Path,
        expected_size: u64,
        on_progress: ProgressCallback,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64>;

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_path: &str,
        on_progress: ProgressCallback,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64>;
}

pub fn sort_entries(entries: &mut [RemoteEntry]) {
    entries.sort_by(|a, b| {
        let a_dir = matches!(a.kind, EntryKind::Directory);
        let b_dir = matches!(b.kind, EntryKind::Directory);
        b_dir
            .cmp(&a_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

pub async fn connect_client(profile: &ConnectionProfile) -> Result<Arc<dyn StorageClient>> {
    match profile.protocol {
        Protocol::Sftp => {
            let client = sftp::SftpStorage::connect(profile.clone()).await?;
            Ok(Arc::new(client))
        }
        Protocol::Ftp | Protocol::Ftps => {
            let client = ftp::FtpStorage::connect(profile.clone()).await?;
            Ok(Arc::new(client))
        }
        Protocol::S3 => {
            let client = s3::S3Storage::connect(profile.clone()).await?;
            Ok(Arc::new(client))
        }
        Protocol::Azure => {
            let client = azure::AzureBlobStorage::connect(profile.clone()).await?;
            Ok(Arc::new(client))
        }
    }
}
