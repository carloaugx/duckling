use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Uri};
use hyper::client::HttpConnector;
use hyper::{Body, Client};
use hyper_rustls::HttpsConnector;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::Deserialize;
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::models::{
    join_remote_path, normalize_remote_path, ConnectionProfile, EntryKind, RemoteEntry,
};
use crate::protocols::{sort_entries, ProgressCallback, StorageClient};

type HmacSha256 = Hmac<Sha256>;

const AZURE_API_VERSION: &str = "2023-11-03";
const SINGLE_UPLOAD_LIMIT: u64 = 64 * 1024 * 1024; // 64 MiB
const BLOCK_UPLOAD_SIZE: usize = 8 * 1024 * 1024; // 8 MiB per block

/// Percent-encoding set for Azure Blob path segments (keeps unreserved RFC 3986 chars + '/').
const PATH_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'/');

/// Percent-encoding set for query parameter values.
const QUERY_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

#[derive(Clone)]
enum AzureAuth {
    SharedKey { account: String, key: Vec<u8> },
    SasToken(String), // normalized query string without leading '?'
    Anonymous,
}

pub struct AzureBlobStorage {
    client: Client<HttpsConnector<HttpConnector>, Body>,
    base_url: String, // e.g. "https://myaccount.blob.core.windows.net" (no trailing slash)
    auth: AzureAuth,
    fixed_container: Option<String>,
    start_dir: String,
}

fn build_https_client() -> Result<Client<HttpsConnector<HttpConnector>, Body>> {
    let mut roots = rustls21::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs()
        .context("Failed to load system TLS root certificates")?;
    for cert in native {
        let _ = roots.add(&rustls21::Certificate(cert.0));
    }

    let config = rustls21::ClientConfig::builder()
        .with_safe_defaults()
        .with_root_certificates(roots)
        .with_no_client_auth();

    let mut http_connector = HttpConnector::new();
    http_connector.set_connect_timeout(Some(Duration::from_secs(15)));
    http_connector.enforce_http(false);
    let https_connector = HttpsConnector::from((http_connector, config));

    Ok(Client::builder().build::<_, Body>(https_connector))
}

fn is_sas_token(secret: &str) -> bool {
    let s = secret.trim();
    if s.is_empty() {
        return false;
    }
    if s.starts_with('?') {
        return true;
    }
    // Check if it looks like a SAS query string or full SAS URL
    let q = s.split_once('?').map(|(_, q)| q).unwrap_or(s);
    q.contains("sig=") && (q.contains("sv=") || q.contains("se=") || q.contains("sp="))
}

fn normalize_sas_token(secret: &str) -> String {
    let s = secret.trim();
    if let Some((_, query)) = s.split_once('?') {
        query.trim_start_matches('?').to_string()
    } else {
        s.trim_start_matches('?').to_string()
    }
}

fn extract_account_from_host(host: &str) -> Option<String> {
    let clean = host
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    // Handle Azurite path-style: 127.0.0.1:10000/devstoreaccount1
    if let Some((_, path_acct)) = clean.split_once('/') {
        let acct = path_acct.split('/').next().unwrap_or("").trim();
        if !acct.is_empty() {
            return Some(acct.to_string());
        }
    }
    // Standard Azure endpoint: <account>.blob.core.windows.net (or .core.usgovcloudapi.net / .core.chinacloudapi.cn)
    let hostname = clean.split(':').next().unwrap_or(clean);
    if hostname.contains(".blob.") {
        return hostname.split('.').next().filter(|s| !s.is_empty()).map(ToOwned::to_owned);
    }
    None
}

impl AzureBlobStorage {
    pub async fn connect(profile: ConnectionProfile) -> Result<Self> {
        let raw_host = profile.host.trim().trim_end_matches('/');
        let raw_user = profile.username.trim();
        let raw_secret = profile.password.as_deref().unwrap_or("").trim();

        let account_name = if !raw_user.is_empty() {
            raw_user.to_string()
        } else if let Some(acct) = extract_account_from_host(raw_host) {
            acct
        } else if !raw_host.is_empty() && !raw_host.contains('.') && !raw_host.contains(':') {
            raw_host.to_string()
        } else {
            String::new()
        };

        let base_url = if raw_host.is_empty() {
            if account_name.is_empty() {
                bail!("Enter an Azure Blob endpoint (e.g. myaccount.blob.core.windows.net) or Storage Account Name.");
            }
            format!("https://{account_name}.blob.core.windows.net")
        } else if raw_host.starts_with("http://") || raw_host.starts_with("https://") {
            raw_host.to_string()
        } else if !raw_host.contains('.') && !raw_host.contains(':') {
            // User entered bare storage account name as host
            format!("https://{raw_host}.blob.core.windows.net")
        } else if profile.port != 0 && profile.port != 443 && profile.port != 80 {
            format!("https://{raw_host}:{}", profile.port)
        } else if profile.port == 80 {
            format!("http://{raw_host}")
        } else {
            format!("https://{raw_host}")
        };

        let auth = if profile.anonymous || raw_secret.is_empty() {
            AzureAuth::Anonymous
        } else if is_sas_token(raw_secret) {
            AzureAuth::SasToken(normalize_sas_token(raw_secret))
        } else {
            if account_name.is_empty() {
                bail!("Storage Account Name is required when authenticating with an Access Key.");
            }
            let key = BASE64
                .decode(raw_secret)
                .context("Invalid Azure Storage Access Key (expected valid Base64 key, or a SAS token starting with '?sv=...')")?;
            AzureAuth::SharedKey {
                account: account_name.clone(),
                key,
            }
        };

        let fixed_container = profile
            .bucket
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let start_dir = normalize_remote_path(&profile.remote_path);
        let client = build_https_client()?;

        Ok(Self {
            client,
            base_url,
            auth,
            fixed_container,
            start_dir,
        })
    }

    /// Resolves a UI virtual path into `(container, blob_name_without_leading_slash)`.
    /// When `fixed_container` is None, `/` lists all containers and `/my-container/a/b` maps to `("my-container", "a/b")`.
    fn resolve_target(&self, path: &str) -> Option<(String, String)> {
        let norm = normalize_remote_path(path);
        if let Some(ref c) = self.fixed_container {
            let blob = norm.trim_start_matches('/').to_string();
            Some((c.clone(), blob))
        } else {
            let trimmed = norm.trim_start_matches('/');
            if trimmed.is_empty() {
                None
            } else if let Some((c, rest)) = trimmed.split_once('/') {
                Some((c.to_string(), rest.to_string()))
            } else {
                Some((trimmed.to_string(), String::new()))
            }
        }
    }

    /// Builds a signed HTTP request for the Azure Blob REST API.
    /// `rel_path` should start with `/` (e.g. `/` or `/mycontainer` or `/mycontainer/dir/file.txt`).
    fn build_request(
        &self,
        method: Method,
        rel_path: &str,
        query_params: &[(&str, String)],
        extra_headers: &[(&str, String)],
        content_length: u64,
        content_type: Option<&str>,
        body: Body,
    ) -> Result<Request<Body>> {
        let encoded_path = utf8_percent_encode(rel_path, PATH_ENCODE_SET).to_string();

        // Build query string
        let mut query_parts: Vec<String> = query_params
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    utf8_percent_encode(k, QUERY_ENCODE_SET),
                    utf8_percent_encode(v, QUERY_ENCODE_SET)
                )
            })
            .collect();

        if let AzureAuth::SasToken(ref sas) = self.auth {
            if !sas.is_empty() {
                query_parts.push(sas.clone());
            }
        }

        let full_url = if query_parts.is_empty() {
            format!("{}{}", self.base_url, encoded_path)
        } else {
            format!("{}{}?{}", self.base_url, encoded_path, query_parts.join("&"))
        };

        let safe_url_for_err = format!("{}{}", self.base_url, encoded_path);
        let uri: Uri = full_url
            .parse()
            .with_context(|| format!("Invalid Azure Blob request URL: '{safe_url_for_err}'"))?;

        let date_str = Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string();

        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-ms-date"),
            HeaderValue::from_str(&date_str)?,
        );
        headers.insert(
            HeaderName::from_static("x-ms-version"),
            HeaderValue::from_static(AZURE_API_VERSION),
        );

        if let Some(ct) = content_type {
            headers.insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_str(ct)?,
            );
        }

        // Send Content-Length on PUT/POST (required by Azure for PutBlob, PutBlock, PutBlockList, CreateDir)
        if matches!(method, Method::PUT | Method::POST) || content_length > 0 {
            headers.insert(
                http::header::CONTENT_LENGTH,
                HeaderValue::from_str(&content_length.to_string())?,
            );
        }

        for (k, v) in extra_headers {
            headers.insert(
                HeaderName::from_bytes(k.as_bytes())?,
                HeaderValue::from_str(v)?,
            );
        }

        if let AzureAuth::SharedKey {
            ref account,
            ref key,
        } = self.auth
        {
            // Canonicalized path must include any base_url path prefix (e.g. Azurite /devstoreaccount1)
            let url_path = uri.path();
            let auth_header = sign_shared_key(
                account,
                key,
                method.as_str(),
                url_path,
                query_params,
                &headers,
                content_length,
                content_type.unwrap_or(""),
            )?;
            headers.insert(
                http::header::AUTHORIZATION,
                HeaderValue::from_str(&auth_header)?,
            );
        }

        let mut req_builder = Request::builder().method(method).uri(uri);
        for (k, v) in headers.iter() {
            req_builder = req_builder.header(k, v);
        }
        req_builder
            .body(body)
            .context("Failed to construct Azure Blob HTTP request")
    }

    async fn send_and_collect(
        &self,
        op: &str,
        req: Request<Body>,
    ) -> Result<(u16, HeaderMap, Vec<u8>)> {
        let resp = self
            .client
            .request(req)
            .await
            .with_context(|| format!("{op}: network error contacting Azure Blob Storage"))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let bytes = hyper::body::to_bytes(resp.into_body())
            .await
            .with_context(|| format!("{op}: failed reading Azure response body"))?
            .to_vec();

        if !(200..300).contains(&status) {
            return Err(format_azure_error(op, status, &bytes));
        }
        Ok((status, headers, bytes))
    }

    async fn list_containers(&self) -> Result<Vec<RemoteEntry>> {
        let mut entries = Vec::new();
        let mut marker: Option<String> = None;

        loop {
            let mut query = vec![("comp", "list".to_string())];
            if let Some(ref m) = marker {
                query.push(("marker", m.clone()));
            }
            let req = self.build_request(Method::GET, "/", &query, &[], 0, None, Body::empty())?;
            let (_, _, body) = self
                .send_and_collect(
                    "Unable to list Azure containers (specify a Container name if your SAS token is scoped to a single container)",
                    req,
                )
                .await?;

            let parsed: ContainerListResponse = quick_xml::de::from_reader(body.as_slice())
                .context("Failed to parse Azure container list XML")?;

            if let Some(containers) = parsed.containers {
                for c in containers.items {
                    let modified = c
                        .properties
                        .and_then(|p| p.last_modified)
                        .map(|m| format_rfc1123_short(&m));
                    entries.push(RemoteEntry {
                        path: format!("/{}", c.name),
                        name: c.name,
                        kind: EntryKind::Directory,
                        size: 0,
                        modified,
                        modified_ts: None,
                        permissions: Some("CONTAINER".to_string()),
                        owner: None,
                    });
                }
            }

            marker = parsed.next_marker.filter(|m| !m.trim().is_empty());
            if marker.is_none() {
                break;
            }
        }

        sort_entries(&mut entries);
        Ok(entries)
    }

    async fn list_blobs_raw(
        &self,
        container: &str,
        prefix: &str,
        delimiter: Option<&str>,
    ) -> Result<(Vec<String>, Vec<BlobItem>)> {
        let mut prefixes = Vec::new();
        let mut blobs = Vec::new();
        let mut marker: Option<String> = None;
        let rel_path = format!("/{container}");

        loop {
            let mut query = vec![
                ("restype", "container".to_string()),
                ("comp", "list".to_string()),
            ];
            if !prefix.is_empty() {
                query.push(("prefix", prefix.to_string()));
            }
            if let Some(d) = delimiter {
                query.push(("delimiter", d.to_string()));
            }
            if let Some(ref m) = marker {
                query.push(("marker", m.clone()));
            }

            let req =
                self.build_request(Method::GET, &rel_path, &query, &[], 0, None, Body::empty())?;
            let (_, _, body) = self
                .send_and_collect(&format!("Error listing Azure container '{container}'"), req)
                .await?;

            let parsed: BlobListResponse = quick_xml::de::from_reader(body.as_slice())
                .context("Failed to parse Azure blob list XML")?;

            if let Some(blob_sec) = parsed.blobs {
                for bp in blob_sec.prefixes {
                    prefixes.push(bp.name);
                }
                for b in blob_sec.items {
                    blobs.push(b);
                }
            }

            marker = parsed.next_marker.filter(|m| !m.trim().is_empty());
            if marker.is_none() {
                break;
            }
        }

        Ok((prefixes, blobs))
    }

    async fn put_empty_blob(&self, container: &str, blob_name: &str) -> Result<()> {
        let rel_path = format!("/{container}/{blob_name}");
        let req = self.build_request(
            Method::PUT,
            &rel_path,
            &[],
            &[("x-ms-blob-type", "BlockBlob".to_string())],
            0,
            Some("application/octet-stream"),
            Body::empty(),
        )?;
        self.send_and_collect(&format!("Create Azure blob '{blob_name}'"), req)
            .await?;
        Ok(())
    }

    async fn delete_blob(&self, container: &str, blob_name: &str) -> Result<()> {
        let rel_path = format!("/{container}/{blob_name}");
        let req = self.build_request(Method::DELETE, &rel_path, &[], &[], 0, None, Body::empty())?;
        self.send_and_collect(&format!("Delete Azure blob '{blob_name}'"), req)
            .await?;
        Ok(())
    }

    async fn copy_blob(&self, container: &str, src_blob: &str, dst_blob: &str) -> Result<()> {
        let src_path = format!("/{container}/{src_blob}");
        let encoded_src = utf8_percent_encode(&src_path, PATH_ENCODE_SET).to_string();
        let copy_source = match self.auth {
            AzureAuth::SasToken(ref sas) if !sas.is_empty() => {
                format!("{}{}?{}", self.base_url, encoded_src, sas)
            }
            _ => format!("{}{}", self.base_url, encoded_src),
        };

        let rel_dst = format!("/{container}/{dst_blob}");
        let req = self.build_request(
            Method::PUT,
            &rel_dst,
            &[],
            &[("x-ms-copy-source", copy_source)],
            0,
            None,
            Body::empty(),
        )?;
        let (status, headers, _) = self
            .send_and_collect(&format!("Copy Azure blob '{src_blob}' -> '{dst_blob}'"), req)
            .await?;

        // If async copy (202 Accepted) is still pending, poll briefly via HEAD until completed
        if status == 202 {
            let copy_status = headers
                .get("x-ms-copy-status")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("success");
            if copy_status == "pending" {
                let mut completed = false;
                for _ in 0..40 {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    let head_req = self.build_request(
                        Method::HEAD,
                        &rel_dst,
                        &[],
                        &[],
                        0,
                        None,
                        Body::empty(),
                    )?;
                    let (_, h, _) = self.send_and_collect("Check Azure copy status", head_req).await?;
                    match h.get("x-ms-copy-status").and_then(|v| v.to_str().ok()) {
                        Some("pending") => continue,
                        Some("success") | None => {
                            completed = true;
                            break;
                        }
                        Some(other) => bail!("Azure copy failed with status: {other}"),
                    }
                }
                if !completed {
                    bail!("Azure server-side copy timed out while still pending; original blob was kept.");
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
impl StorageClient for AzureBlobStorage {
    async fn initial_dir(&self) -> Result<String> {
        Ok(self.start_dir.clone())
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        let norm = normalize_remote_path(path);
        match self.resolve_target(&norm) {
            None => self.list_containers().await,
            Some((container, key_prefix)) => {
                let prefix = if key_prefix.is_empty() {
                    String::new()
                } else {
                    format!("{}/", key_prefix.trim_end_matches('/'))
                };

                let (prefixes, blobs) = self
                    .list_blobs_raw(&container, &prefix, Some("/"))
                    .await?;

                let mut out = Vec::new();
                for p in prefixes {
                    let rel = p.strip_prefix(&prefix).unwrap_or(&p).trim_end_matches('/');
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

                for blob in blobs {
                    if blob.name == prefix {
                        continue;
                    }
                    let rel = blob.name.strip_prefix(&prefix).unwrap_or(&blob.name);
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

                    let props = blob.properties.unwrap_or_default();
                    let size = props.content_length.unwrap_or(0);
                    let modified = props.last_modified.as_deref().map(format_rfc1123_short);
                    let tier = props.access_tier.or(props.blob_type);

                    out.push(RemoteEntry {
                        path: entry_path,
                        name: clean_name,
                        kind: if is_folder_marker {
                            EntryKind::Directory
                        } else {
                            EntryKind::File
                        },
                        size,
                        modified,
                        modified_ts: None,
                        permissions: tier,
                        owner: None,
                    });
                }

                sort_entries(&mut out);
                Ok(out)
            }
        }
    }

    async fn mkdir(&self, path: &str) -> Result<()> {
        let Some((container, key)) = self.resolve_target(path) else {
            bail!("Select a container to create a folder.");
        };
        if key.is_empty() {
            bail!("Invalid Azure folder path.");
        }
        let folder_key = format!("{}/", key.trim_end_matches('/'));
        self.put_empty_blob(&container, &folder_key).await
    }

    async fn delete(&self, path: &str, kind: EntryKind) -> Result<()> {
        let Some((container, key)) = self.resolve_target(path) else {
            bail!("Deleting entire containers is disabled for safety.");
        };
        if key.is_empty() {
            bail!("Deleting container root is not allowed.");
        }

        match kind {
            EntryKind::File | EntryKind::Symlink => self.delete_blob(&container, &key).await,
            EntryKind::Directory => {
                let prefix = format!("{}/", key.trim_end_matches('/'));
                let (_, blobs) = self.list_blobs_raw(&container, &prefix, None).await?;
                let mut deleted_marker = false;
                let mut deleted_count = 0usize;

                for blob in blobs {
                    self.delete_blob(&container, &blob.name).await?;
                    if blob.name == prefix {
                        deleted_marker = true;
                    }
                    deleted_count += 1;
                }

                if !deleted_marker {
                    match self.delete_blob(&container, &prefix).await {
                        Ok(()) => {}
                        Err(e) if deleted_count == 0 => return Err(e),
                        Err(_) => {}
                    }
                }
                Ok(())
            }
        }
    }

    async fn rename(&self, from: &str, to: &str) -> Result<()> {
        let (Some((src_container, src_key)), Some((dst_container, dst_key))) =
            (self.resolve_target(from), self.resolve_target(to))
        else {
            bail!("Cannot rename Azure Storage root.");
        };
        if src_key.is_empty() || dst_key.is_empty() {
            bail!("Invalid Azure blob path for rename.");
        }
        if src_container != dst_container {
            bail!("Cross-container rename is not supported.");
        }

        let src_prefix = format!("{}/", src_key.trim_end_matches('/'));
        let dst_prefix = format!("{}/", dst_key.trim_end_matches('/'));

        let (_, folder_blobs) = self
            .list_blobs_raw(&src_container, &src_prefix, None)
            .await
            .unwrap_or_default();

        if !folder_blobs.is_empty() {
            for blob in folder_blobs {
                let suffix = blob.name.strip_prefix(&src_prefix).unwrap_or("");
                let target_key = format!("{dst_prefix}{suffix}");
                let size = blob
                    .properties
                    .as_ref()
                    .and_then(|p| p.content_length)
                    .unwrap_or(0);
                if blob.name.ends_with('/') && size == 0 {
                    self.put_empty_blob(&src_container, &target_key).await?;
                } else {
                    self.copy_blob(&src_container, &blob.name, &target_key)
                        .await?;
                }
                self.delete_blob(&src_container, &blob.name).await?;
            }
            return Ok(());
        }

        // Single blob rename
        self.copy_blob(&src_container, &src_key, &dst_key).await?;
        self.delete_blob(&src_container, &src_key).await?;
        Ok(())
    }

    async fn chmod(&self, _path: &str, _mode: u32) -> Result<()> {
        bail!("POSIX chmod permissions do not apply to Azure Blob Storage.")
    }

    async fn share_url(&self, path: &str, expires_secs: u32) -> Result<String> {
        let Some((container, blob)) = self.resolve_target(path) else {
            bail!("Select an Azure blob to generate a shared URL.");
        };
        if blob.is_empty() {
            bail!("Select an Azure file to generate a shared URL.");
        }

        let raw_path = format!("/{container}/{blob}");
        let encoded_path = utf8_percent_encode(&raw_path, PATH_ENCODE_SET).to_string();

        match &self.auth {
            AzureAuth::SharedKey { account, key } => {
                let now = Utc::now();
                let start = (now - ChronoDuration::minutes(5))
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string();
                let expiry = (now + ChronoDuration::seconds(expires_secs as i64))
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string();
                let sas = generate_blob_sas_token(account, key, &container, &blob, &start, &expiry)?;
                Ok(format!("{}{}?{}", self.base_url, encoded_path, sas))
            }
            AzureAuth::SasToken(sas) => {
                Ok(format!("{}{}?{}", self.base_url, encoded_path, sas))
            }
            AzureAuth::Anonymous => Ok(format!("{}{}", self.base_url, encoded_path)),
        }
    }

    async fn download_file(
        &self,
        remote_path: &str,
        local_path: &Path,
        expected_size: u64,
        on_progress: ProgressCallback,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64> {
        let Some((container, blob)) = self.resolve_target(remote_path) else {
            bail!("Invalid Azure blob path.");
        };
        if let Some(parent) = local_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let rel_path = format!("/{container}/{blob}");
        let req = self.build_request(Method::GET, &rel_path, &[], &[], 0, None, Body::empty())?;
        let resp = self
            .client
            .request(req)
            .await
            .context("Azure blob download failed")?;

        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let body = hyper::body::to_bytes(resp.into_body())
                .await
                .unwrap_or_default();
            return Err(format_azure_error("Azure blob download failed", status, &body));
        }

        let content_len = resp
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(expected_size);

        let mut file = tokio::fs::File::create(local_path).await?;
        on_progress(0, content_len);

        let mut done: u64 = 0;
        let mut body_stream = resp.into_body();
        while let Some(chunk_res) = body_stream.next().await {
            if cancel.load(Ordering::Relaxed) {
                drop(file);
                let _ = tokio::fs::remove_file(local_path).await;
                bail!("Transfer cancelled");
            }
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(local_path).await;
                    return Err(anyhow!("Azure download stream interrupted: {e}"));
                }
            };
            file.write_all(&chunk).await?;
            done += chunk.len() as u64;
            on_progress(done, content_len.max(done));
        }
        file.flush().await?;
        Ok(done)
    }

    async fn upload_file(
        &self,
        local_path: &Path,
        remote_path: &str,
        on_progress: ProgressCallback,
        cancel: Arc<AtomicBool>,
    ) -> Result<u64> {
        let Some((container, blob)) = self.resolve_target(remote_path) else {
            bail!("Select a destination Azure container before uploading a file.");
        };

        let total = tokio::fs::metadata(local_path).await?.len();
        let rel_path = format!("/{container}/{blob}");
        on_progress(0, total);

        if total <= SINGLE_UPLOAD_LIMIT {
            // Stream single PutBlob with live progress
            let file = tokio::fs::File::open(local_path).await?;
            let (mut tx, body) = Body::channel();

            let req = self.build_request(
                Method::PUT,
                &rel_path,
                &[],
                &[("x-ms-blob-type", "BlockBlob".to_string())],
                total,
                Some("application/octet-stream"),
                body,
            )?;

            let cancel_reader = cancel.clone();
            let cb_reader = on_progress.clone();
            let pump = tokio::spawn(async move {
                let mut reader = file;
                let mut buf = vec![0u8; 256 * 1024];
                let mut sent: u64 = 0;
                loop {
                    if cancel_reader.load(Ordering::Relaxed) {
                        tx.abort();
                        return Err(anyhow!("Transfer cancelled"));
                    }
                    let n = reader.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    tx.send_data(hyper::body::Bytes::copy_from_slice(&buf[..n]))
                        .await
                        .map_err(|_| anyhow!("Upload stream closed by server"))?;
                    sent += n as u64;
                    cb_reader(sent, total.max(sent));
                }
                Ok(sent)
            });

            let resp_res = self.send_and_collect("Azure blob upload failed", req).await;
            let sent = pump.await.map_err(|e| anyhow!("Upload task panicked: {e}"))?;
            if cancel.load(Ordering::Relaxed) {
                bail!("Transfer cancelled");
            }
            resp_res?;
            return sent;
        }

        // Large file (> 64 MiB): Put Block (8 MiB chunks) + Put Block List
        let mut file = tokio::fs::File::open(local_path).await?;
        let mut block_ids: Vec<String> = Vec::new();
        let mut buf = vec![0u8; BLOCK_UPLOAD_SIZE];
        let mut sent: u64 = 0;
        let mut idx: u32 = 0;

        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("Transfer cancelled");
            }
            // Fill up to BLOCK_UPLOAD_SIZE
            let mut filled = 0usize;
            while filled < buf.len() {
                let n = file.read(&mut buf[filled..]).await?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }

            let block_id = BASE64.encode(format!("blk-{idx:08}"));
            let chunk = buf[..filled].to_vec();
            let req = self.build_request(
                Method::PUT,
                &rel_path,
                &[("comp", "block".to_string()), ("blockid", block_id.clone())],
                &[],
                filled as u64,
                Some("application/octet-stream"),
                Body::from(chunk),
            )?;
            self.send_and_collect("Azure PutBlock failed", req).await?;

            block_ids.push(block_id);
            sent += filled as u64;
            idx += 1;
            on_progress(sent, total.max(sent));
        }

        // Commit block list
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><BlockList>");
        for id in &block_ids {
            xml.push_str("<Latest>");
            xml.push_str(id);
            xml.push_str("</Latest>");
        }
        xml.push_str("</BlockList>");

        let xml_bytes = xml.into_bytes();
        let req = self.build_request(
            Method::PUT,
            &rel_path,
            &[("comp", "blocklist".to_string())],
            &[],
            xml_bytes.len() as u64,
            Some("application/xml"),
            Body::from(xml_bytes),
        )?;
        self.send_and_collect("Azure PutBlockList failed", req)
            .await?;

        Ok(sent)
    }
}

/// Computes the Azure Blob Storage `Authorization: SharedKey <account>:<sig>` header.
#[allow(clippy::too_many_arguments)]
fn sign_shared_key(
    account: &str,
    key: &[u8],
    method: &str,
    url_path: &str,
    query_params: &[(&str, String)],
    headers: &HeaderMap,
    content_length: u64,
    content_type: &str,
) -> Result<String> {
    let cl = if content_length == 0 {
        String::new()
    } else {
        content_length.to_string()
    };

    // CanonicalizedHeaders: lowercase x-ms-* headers sorted lexicographically
    let mut xms: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, val) in headers.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if lower.starts_with("x-ms-") {
            if let Ok(v) = val.to_str() {
                xms.entry(lower).or_default().push(v.trim().to_string());
            }
        }
    }
    let mut canon_headers = String::new();
    for (k, vals) in xms {
        canon_headers.push_str(&k);
        canon_headers.push(':');
        canon_headers.push_str(&vals.join(","));
        canon_headers.push('\n');
    }

    // CanonicalizedResource: /<account><url_path> (avoid duplicating /<account> for Azurite)
    let mut canon_resource = if url_path.starts_with(&format!("/{account}/"))
        || url_path == format!("/{account}")
    {
        url_path.to_string()
    } else {
        format!("/{account}{url_path}")
    };

    let mut qmap: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in query_params {
        qmap.entry(k.to_ascii_lowercase())
            .or_default()
            .push(v.clone());
    }
    for (k, mut vals) in qmap {
        vals.sort();
        canon_resource.push('\n');
        canon_resource.push_str(&k);
        canon_resource.push(':');
        canon_resource.push_str(&vals.join(","));
    }

    let string_to_sign = format!(
        "{method}\n\n\n{cl}\n\n{content_type}\n\n\n\n\n\n\n{canon_headers}{canon_resource}"
    );

    let mut mac =
        HmacSha256::new_from_slice(key).map_err(|_| anyhow!("Invalid Azure SharedKey length"))?;
    mac.update(string_to_sign.as_bytes());
    let sig = BASE64.encode(mac.finalize().into_bytes());
    Ok(format!("SharedKey {account}:{sig}"))
}

/// Generates a Service SAS token (read-only `sp=r`) for a specific blob.
fn generate_blob_sas_token(
    account: &str,
    key: &[u8],
    container: &str,
    blob: &str,
    start: &str,
    expiry: &str,
) -> Result<String> {
    let permissions = "r";
    let canonicalized_resource = format!("/blob/{account}/{container}/{blob}");
    let protocol = "https";
    let version = AZURE_API_VERSION;
    let resource = "b";

    // Service SAS StringToSign (version 2020-12-06 and later)
    let string_to_sign = format!(
        "{permissions}\n{start}\n{expiry}\n{canonicalized_resource}\n\n\n{protocol}\n{version}\n{resource}\n\n\n\n\n\n\n"
    );

    let mut mac =
        HmacSha256::new_from_slice(key).map_err(|_| anyhow!("Invalid Azure SharedKey length"))?;
    mac.update(string_to_sign.as_bytes());
    let sig = BASE64.encode(mac.finalize().into_bytes());

    Ok(format!(
        "sv={version}&st={}&se={}&sr={resource}&sp={permissions}&spr={protocol}&sig={}",
        utf8_percent_encode(start, QUERY_ENCODE_SET),
        utf8_percent_encode(expiry, QUERY_ENCODE_SET),
        utf8_percent_encode(&sig, QUERY_ENCODE_SET),
    ))
}

fn format_rfc1123_short(raw: &str) -> String {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        return dt.format("%Y-%m-%d %H:%M").to_string();
    }
    raw.chars().take(20).collect()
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

fn format_azure_error(op: &str, status: u16, body: &[u8]) -> anyhow::Error {
    let text = String::from_utf8_lossy(body);
    let code = extract_xml_tag(&text, "Code");
    let msg = extract_xml_tag(&text, "Message")
        .map(|m| m.lines().next().unwrap_or(m).trim());

    match (code, msg) {
        (Some(c), Some(m)) => anyhow!("{op} (HTTP {status} {c}): {m}"),
        (Some(c), None) => anyhow!("{op} (HTTP {status} {c})"),
        _ => {
            let snippet: String = text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(180)
                .collect();
            if snippet.is_empty() {
                anyhow!("{op}: Azure responded with HTTP {status}")
            } else {
                anyhow!("{op} (HTTP {status}): {snippet}")
            }
        }
    }
}

// --- XML Response Models ---

#[derive(Debug, Deserialize)]
struct ContainerListResponse {
    #[serde(rename = "Containers")]
    containers: Option<ContainersSection>,
    #[serde(rename = "NextMarker")]
    next_marker: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ContainersSection {
    #[serde(rename = "Container", default)]
    items: Vec<ContainerItem>,
}

#[derive(Debug, Deserialize)]
struct ContainerItem {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Properties")]
    properties: Option<ContainerProperties>,
}

#[derive(Debug, Deserialize)]
struct ContainerProperties {
    #[serde(rename = "Last-Modified")]
    last_modified: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BlobListResponse {
    #[serde(rename = "Blobs")]
    blobs: Option<BlobsSection>,
    #[serde(rename = "NextMarker")]
    next_marker: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BlobsSection {
    #[serde(rename = "BlobPrefix", default)]
    prefixes: Vec<BlobPrefixItem>,
    #[serde(rename = "Blob", default)]
    items: Vec<BlobItem>,
}

#[derive(Debug, Deserialize)]
struct BlobPrefixItem {
    #[serde(rename = "Name")]
    name: String,
}

#[derive(Debug, Deserialize)]
struct BlobItem {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Properties")]
    properties: Option<BlobProperties>,
}

#[derive(Debug, Default, Deserialize)]
struct BlobProperties {
    #[serde(rename = "Content-Length")]
    content_length: Option<u64>,
    #[serde(rename = "Last-Modified")]
    last_modified: Option<String>,
    #[serde(rename = "AccessTier")]
    access_tier: Option<String>,
    #[serde(rename = "BlobType")]
    blob_type: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sas_detection_and_normalization() {
        assert!(is_sas_token("?sv=2022-11-02&ss=b&srt=sco&sp=rwdlac&se=2026-12-31T23:59:59Z&sig=abc%3D"));
        assert!(is_sas_token("sv=2022-11-02&sp=rl&sig=xyz"));
        assert!(!is_sas_token("Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw=="));
        assert_eq!(
            normalize_sas_token("?sv=2022-11-02&sig=abc"),
            "sv=2022-11-02&sig=abc"
        );
    }

    #[test]
    fn test_account_extraction() {
        assert_eq!(
            extract_account_from_host("myacct.blob.core.windows.net").as_deref(),
            Some("myacct")
        );
        assert_eq!(
            extract_account_from_host("https://myacct.blob.core.windows.net/").as_deref(),
            Some("myacct")
        );
        assert_eq!(
            extract_account_from_host("http://127.0.0.1:10000/devstoreaccount1").as_deref(),
            Some("devstoreaccount1")
        );
    }

    #[test]
    fn test_shared_key_signature_format() {
        let key = BASE64
            .decode("Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==")
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-ms-date"),
            HeaderValue::from_static("Sun, 20 Dec 2026 21:00:00 GMT"),
        );
        headers.insert(
            HeaderName::from_static("x-ms-version"),
            HeaderValue::from_static(AZURE_API_VERSION),
        );
        let auth = sign_shared_key(
            "devstoreaccount1",
            &key,
            "GET",
            "/",
            &[("comp", "list".to_string())],
            &headers,
            0,
            "",
        )
        .expect("should sign");
        assert!(auth.starts_with("SharedKey devstoreaccount1:"));
    }

    #[test]
    fn test_parse_blob_list_xml() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <EnumerationResults ContainerName="https://myacct.blob.core.windows.net/docs">
          <Blobs>
            <BlobPrefix><Name>reports/</Name></BlobPrefix>
            <Blob>
              <Name>readme.txt</Name>
              <Properties>
                <Last-Modified>Sun, 20 Dec 2026 20:15:00 GMT</Last-Modified>
                <Content-Length>1024</Content-Length>
                <BlobType>BlockBlob</BlobType>
                <AccessTier>Hot</AccessTier>
              </Properties>
            </Blob>
          </Blobs>
          <NextMarker />
        </EnumerationResults>"#;

        let parsed: BlobListResponse = quick_xml::de::from_str(xml).expect("valid XML");
        let sec = parsed.blobs.unwrap();
        assert_eq!(sec.prefixes.len(), 1);
        assert_eq!(sec.prefixes[0].name, "reports/");
        assert_eq!(sec.items.len(), 1);
        assert_eq!(sec.items[0].name, "readme.txt");
        assert_eq!(sec.items[0].properties.as_ref().unwrap().content_length, Some(1024));
    }
}
