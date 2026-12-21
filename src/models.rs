use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Sftp,
    Ftp,
    Ftps,
    S3,
    Azure,
}

impl Protocol {
    pub fn default_port(self) -> u16 {
        match self {
            Protocol::Sftp => 22,
            Protocol::Ftp | Protocol::Ftps => 21,
            Protocol::S3 | Protocol::Azure => 443,
        }
    }

    pub fn scheme(self) -> &'static str {
        match self {
            Protocol::Sftp => "sftp",
            Protocol::Ftp => "ftp",
            Protocol::Ftps => "ftps",
            Protocol::S3 => "s3",
            Protocol::Azure => "azure",
        }
    }

    #[allow(dead_code)]
    pub fn display_name(self) -> &'static str {
        match self {
            Protocol::Sftp => "SFTP (SSH File Transfer Protocol)",
            Protocol::Ftp => "FTP (File Transfer Protocol)",
            Protocol::Ftps => "FTP-SSL (Explicit AUTH TLS)",
            Protocol::S3 => "Amazon S3 or compatible (Object Storage)",
            Protocol::Azure => "Azure Blob (Object Storage)",
        }
    }

    pub fn from_duck_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sftp" | "ssh" => Some(Protocol::Sftp),
            "ftp" => Some(Protocol::Ftp),
            "ftps" | "ftp-ssl" | "ftpes" => Some(Protocol::Ftps),
            "s3" => Some(Protocol::S3),
            "azure" | "az" | "azureblob" | "wasb" | "wasbs" => Some(Protocol::Azure),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionProfile {
    pub id: String,
    pub nickname: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Option<String>,
    pub private_key_path: Option<String>,
    pub private_key_passphrase: Option<String>,
    pub remote_path: String,
    pub bucket: Option<String>,
    pub region: Option<String>,
    pub path_style: bool,
    pub accept_invalid_certs: bool,
    pub anonymous: bool,
}

impl Default for ConnectionProfile {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            nickname: String::new(),
            protocol: Protocol::Sftp,
            host: String::new(),
            port: 22,
            username: String::new(),
            password: None,
            private_key_path: None,
            private_key_passphrase: None,
            remote_path: "/".to_string(),
            bucket: None,
            region: Some("eu-central-1".to_string()),
            path_style: false,
            accept_invalid_certs: false,
            anonymous: false,
        }
    }
}

impl ConnectionProfile {
    pub fn display_label(&self) -> String {
        if !self.nickname.trim().is_empty() {
            return self.nickname.trim().to_string();
        }
        match self.protocol {
            Protocol::S3 => {
                let bucket = self.bucket.as_deref().unwrap_or("bucket");
                if self.host.is_empty() || self.host.contains("amazonaws.com") {
                    format!("{bucket} – S3")
                } else {
                    format!("{bucket} ({})", self.host)
                }
            }
            Protocol::Azure => {
                let container = self.bucket.as_deref().filter(|s| !s.is_empty());
                let acct = if !self.username.trim().is_empty() {
                    self.username.trim()
                } else if !self.host.trim().is_empty() {
                    self.host.trim().split('.').next().unwrap_or(self.host.trim())
                } else {
                    "azure"
                };
                match container {
                    Some(c) => format!("{c} ({acct}) – Azure"),
                    None => format!("{acct} – Azure Blob"),
                }
            }
            _ => {
                if self.username.trim().is_empty() {
                    format!("{} – {}", self.host, self.protocol.scheme().to_uppercase())
                } else {
                    format!("{}@{}", self.username, self.host)
                }
            }
        }
    }

    pub fn connection_url(&self) -> String {
        let path = normalize_remote_path(&self.remote_path);
        match self.protocol {
            Protocol::S3 => {
                let bucket = self.bucket.as_deref().unwrap_or("");
                let host = if self.host.trim().is_empty() {
                    "s3.amazonaws.com"
                } else {
                    self.host.trim()
                };
                if bucket.is_empty() {
                    format!("s3://{host}{path}")
                } else {
                    format!("s3://{host}/{bucket}{path}")
                }
            }
            Protocol::Azure => {
                let container = self.bucket.as_deref().unwrap_or("");
                let host = if self.host.trim().is_empty() {
                    if !self.username.trim().is_empty() {
                        format!("{}.blob.core.windows.net", self.username.trim())
                    } else {
                        "account.blob.core.windows.net".to_string()
                    }
                } else {
                    self.host.trim().to_string()
                };
                if container.is_empty() {
                    format!("azure://{host}{path}")
                } else {
                    format!("azure://{host}/{container}{path}")
                }
            }
            _ => {
                let user_part = if self.anonymous {
                    "anonymous@".to_string()
                } else if !self.username.trim().is_empty() {
                    format!("{}@", self.username.trim())
                } else {
                    String::new()
                };
                let port_part = if self.port != 0 && self.port != self.protocol.default_port() {
                    format!(":{}", self.port)
                } else {
                    String::new()
                };
                format!(
                    "{}://{}{}{}{}",
                    self.protocol.scheme(),
                    user_part,
                    self.host.trim(),
                    port_part,
                    path
                )
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Directory,
    File,
    Symlink,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub modified: Option<String>,
    pub modified_ts: Option<i64>,
    pub permissions: Option<String>,
    pub owner: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransferDirection {
    Download,
    Upload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Queued,
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferItem {
    pub id: String,
    pub direction: TransferDirection,
    pub file_name: String,
    pub remote_path: String,
    pub local_path: String,
    pub host_label: String,
    pub protocol: Protocol,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    pub status: TransferStatus,
    pub error: Option<String>,
    pub started_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveEditItem {
    pub id: String,
    pub file_name: String,
    pub remote_path: String,
    pub local_path: String,
    pub host_label: String,
    pub sync_count: u32,
    pub last_synced: Option<String>,
    pub status: String,
}

pub fn normalize_remote_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

pub fn join_remote_path(dir: &str, name: &str) -> String {
    let base = normalize_remote_path(dir);
    let clean_name = name.trim_matches('/');
    if clean_name.is_empty() {
        return base;
    }
    if base == "/" {
        format!("/{clean_name}")
    } else {
        format!("{base}/{clean_name}")
    }
}

pub fn parent_remote_path(path: &str) -> String {
    let norm = normalize_remote_path(path);
    if norm == "/" {
        return "/".to_string();
    }
    match norm.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => norm[..idx].to_string(),
    }
}
