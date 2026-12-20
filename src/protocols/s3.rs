use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use s3::bucket::Bucket;
use s3::creds::Credentials;
use s3::Region;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::models::{
    join_remote_path, normalize_remote_path, ConnectionProfile, EntryKind, RemoteEntry,
};
use crate::protocols::{sort_entries, ProgressCallback, StorageClient};

pub struct S3Storage {
    profile: ConnectionProfile,
    region: Region,
    credentials: Credentials,
    fixed_bucket: Option<String>,
    start_dir: String,
}

impl S3Storage {
    pub async fn connect(profile: ConnectionProfile) -> Result<Self> {
        let access_key = profile.username.trim();
        let secret_key = profile.password.as_deref().unwrap_or("").trim();

        let credentials = if profile.anonymous || (access_key.is_empty() && secret_key.is_empty()) {
            Credentials::anonymous()?
        } else {
            Credentials::new(Some(access_key), Some(secret_key), None, None, None)
                .context("Invalid S3 credentials")?
        };

        let region_name = profile
            .region
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("us-east-1")
            .to_string();

        let host = profile.host.trim().trim_end_matches('/');
        let region = if host.is_empty() || host == "s3.amazonaws.com" {
            region_name
                .parse::<Region>()
                .unwrap_or(Region::Custom {
                    region: region_name.clone(),
                    endpoint: "https://s3.amazonaws.com".to_string(),
                })
        } else {
            let endpoint = if host.starts_with("http://") || host.starts_with("https://") {
                host.to_string()
            } else if profile.port != 0 && profile.port != 443 && profile.port != 80 {
                format!("https://{host}:{}", profile.port)
            } else if profile.port == 80 {
                format!("http://{host}")
            } else {
                format!("https://{host}")
            };
            Region::Custom {
                region: region_name,
                endpoint,
            }
        };

        let fixed_bucket = profile
            .bucket
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let start_dir = normalize_remote_path(&profile.remote_path);

        let storage = Self {
            profile,
            region,
            credentials,
            fixed_bucket,
            start_dir,
        };

        Ok(storage)
    }

    fn make_bucket(&self, bucket_name: &str) -> Result<Box<Bucket>> {
        let mut bucket = Bucket::new(bucket_name, self.region.clone(), self.credentials.clone())
            .with_context(|| format!("Failed to initialize S3 bucket '{bucket_name}'"))?;
        if self.profile.path_style {
            bucket.set_path_style();
        }
        bucket.set_listobjects_v2();
        Ok(bucket)
    }

    /// Resolves a UI virtual path into `(bucket_name, key_without_leading_slash)`.
    /// When `fixed_bucket` is None, `/` lists all buckets and `/my-bucket/foo/bar` maps to `("my-bucket", "foo/bar")`.
    fn resolve_target(&self, path: &str) -> Result<Option<(String, String)>> {
        let norm = normalize_remote_path(path);
        if let Some(ref b) = self.fixed_bucket {
            let key = norm.trim_start_matches('/').to_string();
            Ok(Some((b.clone(), key)))
        } else {
            let trimmed = norm.trim_start_matches('/');
            if trimmed.is_empty() {
                Ok(None)
            } else if let Some((b, rest)) = trimmed.split_once('/') {
                Ok(Some((b.to_string(), rest.to_string())))
            } else {
                Ok(Some((trimmed.to_string(), String::new())))
            }
        }
    }
}

struct ProgressReader<R> {
    inner: R,
    done: u64,
    total: u64,
    cb: ProgressCallback,
    cancel: Arc<AtomicBool>,
}

impl<R: AsyncRead + Unpin> AsyncRead for ProgressReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.cancel.load(Ordering::Relaxed) {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Transfer cancelled",
            )));
        }
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let added = (buf.filled().len() - before) as u64;
            if added > 0 {
                self.done += added;
                (self.cb)(self.done, self.total);
            }
        }
        poll
    }
}

struct ProgressWriter<W> {
    inner: W,
    done: u64,
    total: u64,
    cb: ProgressCallback,
    cancel: Arc<AtomicBool>,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ProgressWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.cancel.load(Ordering::Relaxed) {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Transfer cancelled",
            )));
        }
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &poll {
            if *n > 0 {
                self.done += *n as u64;
                let tot = self.total.max(self.done);
                (self.cb)(self.done, tot);
            }
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[async_trait]
impl StorageClient for S3Storage {
    async fn initial_dir(&self) -> Result<String> {
        Ok(self.start_dir.clone())
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        let norm = normalize_remote_path(path);
        match self.resolve_target(&norm)? {
            None => {
                // List top-level buckets just like Cyberduck
                let resp = Bucket::list_buckets(self.region.clone(), self.credentials.clone())
                    .await
                    .map_err(|e| {
                        format_s3_error(
                            "Unable to list S3 buckets (specify a Bucket name if IAM permissions are restricted to a single bucket)",
                            e,
                        )
                    })?;
                let mut entries: Vec<RemoteEntry> = resp
                    .buckets
                    .bucket
                    .into_iter()
                    .map(|b| RemoteEntry {
                        path: format!("/{}", b.name),
                        name: b.name,
                        kind: EntryKind::Directory,
                        size: 0,
                        modified: Some(b.creation_date.chars().take(16).collect::<String>().replace('T', " ")),
                        modified_ts: None,
                        permissions: Some("BUCKET".to_string()),
                        owner: None,
                    })
                    .collect();
                sort_entries(&mut entries);
                Ok(entries)
            }
            Some((bucket_name, key_prefix)) => {
                let bucket = self.make_bucket(&bucket_name)?;
                let prefix = if key_prefix.is_empty() {
                    String::new()
                } else {
                    format!("{}/", key_prefix.trim_end_matches('/'))
                };

                let pages = bucket
                    .list(prefix.clone(), Some("/".to_string()))
                    .await
                    .map_err(|e| {
                        format_s3_error(&format!("Error listing S3 bucket '{bucket_name}'"), e)
                    })?;

                let mut out = Vec::new();
                for page in pages {
                    if let Some(prefixes) = page.common_prefixes {
                        for cp in prefixes {
                            let rel = cp
                                .prefix
                                .strip_prefix(&prefix)
                                .unwrap_or(&cp.prefix)
                                .trim_end_matches('/');
                            if rel.is_empty() {
                                continue;
                            }
                            out.push(RemoteEntry {
                                path: join_remote_path(&norm, rel),
                                name: rel.to_string(),
                                kind: EntryKind::Directory,
                                size: 0,
                                modified: None,
                                modified_ts: None,
                                permissions: Some("PREFIX".to_string()),
                                owner: None,
                            });
                        }
                    }

                    for obj in page.contents {
                        if obj.key == prefix {
                            continue;
                        }
                        let rel = obj.key.strip_prefix(&prefix).unwrap_or(&obj.key);
                        if rel.is_empty() {
                            continue;
                        }
                        let is_folder_marker = rel.ends_with('/');
                        let clean_name = rel.trim_end_matches('/').to_string();
                        if clean_name.contains('/') {
                            continue;
                        }
                        let entry_path = join_remote_path(&norm, &clean_name);
                        if is_folder_marker && out.iter().any(|e| e.path == entry_path) {
                            continue;
                        }
                        let modified = Some(
                            obj.last_modified
                                .chars()
                                .take(16)
                                .collect::<String>()
                                .replace('T', " "),
                        );
                        out.push(RemoteEntry {
                            path: entry_path,
                            name: clean_name,
                            kind: if is_folder_marker {
                                EntryKind::Directory
                            } else {
                                EntryKind::File
                            },
                            size: obj.size,
                            modified,
                            modified_ts: None,
                            permissions: obj.storage_class,
                            owner: obj.owner.and_then(|o| o.display_name),
                        });
                    }
                }
                sort_entries(&mut out);
                Ok(out)
            }
        }
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        let Some((bucket_name, key)) = self.resolve_target(path)? else {
            bail!("Specify a bucket to create a folder.");
        };
        if key.is_empty() {
            bail!("Invalid S3 folder path.");
        }
        let bucket = self.make_bucket(&bucket_name)?;
        let folder_key = format!("{}/", key.trim_end_matches('/'));
        let resp = bucket
            .put_object(&folder_key, &[])
            .await
            .map_err(|e| format_s3_error(&format!("Failed to create S3 prefix '{folder_key}'"), e))?;
        ensure_s3_ok("Create folder", resp.status_code(), resp.bytes())?;
        Ok(())
    }

    async fn delete(&self, path: &str, kind: EntryKind) -> Result<()> {
        let Some((bucket_name, key)) = self.resolve_target(path)? else {
            bail!("Deleting entire buckets is disabled for safety.");
        };
        if key.is_empty() {
            bail!("Deleting bucket root is not allowed.");
        }
        let bucket = self.make_bucket(&bucket_name)?;
        match kind {
            EntryKind::File | EntryKind::Symlink => {
                let resp = bucket
                    .delete_object(&key)
                    .await
                    .map_err(|e| format_s3_error("Delete object", e))?;
                ensure_s3_ok("Delete object", resp.status_code(), resp.bytes())?;
            }
            EntryKind::Directory => {
                let prefix = format!("{}/", key.trim_end_matches('/'));
                let mut deleted_marker = false;
                let mut deleted_count = 0usize;

                if let Ok(pages) = bucket.list(prefix.clone(), None).await {
                    for page in pages {
                        for obj in page.contents {
                            let resp = bucket
                                .delete_object(&obj.key)
                                .await
                                .map_err(|e| format_s3_error("Delete object", e))?;
                            ensure_s3_ok("Delete object", resp.status_code(), resp.bytes())?;
                            if obj.key == prefix {
                                deleted_marker = true;
                            }
                            deleted_count += 1;
                        }
                    }
                }

                // Also remove the explicit folder marker key if not already deleted via listing
                if !deleted_marker {
                    match bucket.delete_object(&prefix).await {
                        Ok(resp) if deleted_count == 0 => {
                            ensure_s3_ok("Delete folder marker", resp.status_code(), resp.bytes())?;
                        }
                        Err(e) if deleted_count == 0 => {
                            return Err(format_s3_error("Delete folder marker", e));
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let (Some((src_bucket, src_key)), Some((dst_bucket, dst_key))) =
            (self.resolve_target(from)?, self.resolve_target(to)?)
        else {
            bail!("Cannot rename S3 root.");
        };
        if src_key.is_empty() || dst_key.is_empty() {
            bail!("Invalid S3 key for rename.");
        }
        if src_bucket != dst_bucket {
            bail!("Cross-bucket rename is not supported.");
        }

        let bucket = self.make_bucket(&src_bucket)?;
        let src_prefix = format!("{}/", src_key.trim_end_matches('/'));
        let dst_prefix = format!("{}/", dst_key.trim_end_matches('/'));

        // Check if this is a folder/prefix containing objects (or a folder marker)
        let mut folder_objects = Vec::new();
        if let Ok(pages) = bucket.list(src_prefix.clone(), None).await {
            for page in pages {
                for obj in page.contents {
                    folder_objects.push(obj);
                }
            }
        }

        if !folder_objects.is_empty() {
            for obj in folder_objects {
                let suffix = obj.key.strip_prefix(&src_prefix).unwrap_or("");
                let target_key = format!("{dst_prefix}{suffix}");
                if obj.key.ends_with('/') && obj.size == 0 {
                    let put_resp = bucket
                        .put_object(&target_key, &[])
                        .await
                        .map_err(|e| format_s3_error("Create renamed folder", e))?;
                    ensure_s3_ok("Create renamed folder", put_resp.status_code(), put_resp.bytes())?;
                } else {
                    copy_s3_object(&bucket, &obj.key, &target_key).await?;
                }
                let del_resp = bucket
                    .delete_object(&obj.key)
                    .await
                    .map_err(|e| format_s3_error("Remove old object", e))?;
                ensure_s3_ok("Remove old object", del_resp.status_code(), del_resp.bytes())?;
            }
            return Ok(());
        }

        // Single object rename
        copy_s3_object(&bucket, &src_key, &dst_key).await?;
        let del_resp = bucket
            .delete_object(&src_key)
            .await
            .map_err(|e| format_s3_error("Remove old object", e))?;
        ensure_s3_ok("Remove old object", del_resp.status_code(), del_resp.bytes())?;
        Ok(())
    }

    async fn chmod(&self, _path: &str, _mode: u32) -> Result<()> {
        bail!("POSIX chmod permissions do not apply to S3 objects.")
    }

    async fn share_url(&self, path: &str, expires_secs: u32) -> Result<String> {
        let Some((bucket_name, key)) = self.resolve_target(path)? else {
            bail!("Select an S3 object to generate a presigned URL.");
        };
        if key.is_empty() {
            bail!("Select an S3 file to generate a presigned URL.");
        }
        let bucket = self.make_bucket(&bucket_name)?;
        let url = bucket
            .presign_get(&key, expires_secs, None)
            .await
            .context("Failed to generate presigned S3 URL")?;
        Ok(url)
    }

    async fn download_file(
        &self,
        remote_path: &str,
        local_path: &Path,
        expected_size: u64,
        on_progress: ProgressCallback,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64> {
        let Some((bucket_name, key)) = self.resolve_target(remote_path)? else {
            bail!("Invalid S3 object path.");
        };
        let bucket = self.make_bucket(&bucket_name)?;
        if let Some(parent) = local_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let file = tokio::fs::File::create(local_path).await?;
        on_progress(0, expected_size);
        let mut writer = ProgressWriter {
            inner: file,
            done: 0,
            total: expected_size,
            cb: on_progress,
            cancel: cancel.clone(),
        };

        let status = match bucket.get_object_to_writer(&key, &mut writer).await {
            Ok(code) => code,
            Err(e) => {
                let _ = tokio::fs::remove_file(local_path).await;
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow!("Transfer cancelled"));
                }
                return Err(format_s3_error("S3 object download failed", e));
            }
        };

        if !(200..300).contains(&status) {
            let _ = tokio::fs::remove_file(local_path).await;
            bail!("S3 responded with HTTP status {status}");
        }
        writer.inner.flush().await?;
        Ok(writer.done)
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_path: &str,
        on_progress: ProgressCallback,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64> {
        let Some((bucket_name, key)) = self.resolve_target(remote_path)? else {
            bail!("Select a destination S3 bucket before uploading a file.");
        };
        let bucket = self.make_bucket(&bucket_name)?;
        let total = tokio::fs::metadata(local_path).await?.len();
        let file = tokio::fs::File::open(local_path).await?;

        on_progress(0, total);
        let mut reader = ProgressReader {
            inner: file,
            done: 0,
            total,
            cb: on_progress,
            cancel: cancel.clone(),
        };

        if let Err(e) = bucket.put_object_stream(&mut reader, &key).await {
            if cancel.load(Ordering::Relaxed) {
                return Err(anyhow!("Transfer cancelled"));
            }
            return Err(format_s3_error("S3 object upload failed", e));
        }
        Ok(reader.done)
    }
}

fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)?;
    let val = xml[start..start + end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

fn format_s3_error(op: &str, err: s3::error::S3Error) -> anyhow::Error {
    match err {
        s3::error::S3Error::HttpFailWithBody(status, body) => {
            let code = extract_xml_tag(&body, "Code");
            let msg = extract_xml_tag(&body, "Message");
            let region = extract_xml_tag(&body, "Region");
            match (code, msg) {
                (Some(c), Some(m)) => {
                    if let Some(r) = region {
                        anyhow!("{op} (HTTP {status} {c}): {m} (expected region: {r})")
                    } else {
                        anyhow!("{op} (HTTP {status} {c}): {m}")
                    }
                }
                (Some(c), None) => anyhow!("{op} (HTTP {status} {c})"),
                _ => {
                    let snippet: String = body
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(180)
                        .collect();
                    if snippet.is_empty() {
                        anyhow!("{op}: S3 responded with HTTP {status}")
                    } else {
                        anyhow!("{op} (HTTP {status}): {snippet}")
                    }
                }
            }
        }
        other => anyhow!("{op}: {other}"),
    }
}

fn ensure_s3_ok(op: &str, status: u16, body: &[u8]) -> Result<()> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(body);
    let snippet: String = detail.trim().chars().take(180).collect();
    if snippet.is_empty() {
        bail!("{op} failed: S3 responded with HTTP {status}");
    } else {
        bail!("{op} failed (HTTP {status}): {snippet}");
    }
}

async fn copy_s3_object(bucket: &Bucket, src_key: &str, dst_key: &str) -> Result<()> {
    if let Ok(code) = bucket.copy_object_internal(src_key, dst_key).await {
        if (200..300).contains(&code) {
            return Ok(());
        }
    }
    // Fallback to GetObject + PutObject (works on strict S3-compatible endpoints)
    let resp = bucket
        .get_object(src_key)
        .await
        .map_err(|e| format_s3_error(&format!("Failed to read S3 object '{src_key}' during rename"), e))?;
    ensure_s3_ok("Read source object", resp.status_code(), resp.bytes())?;
    let put_resp = bucket
        .put_object(dst_key, resp.bytes())
        .await
        .map_err(|e| format_s3_error(&format!("Failed to write S3 object '{dst_key}' during rename"), e))?;
    ensure_s3_ok("Write renamed object", put_resp.status_code(), put_resp.bytes())?;
    Ok(())
}
