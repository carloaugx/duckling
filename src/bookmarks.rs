use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use plist::{Dictionary, Value};
use url::Url;
use uuid::Uuid;

use crate::keyring::{delete_secret, is_keyring_available, lookup_secret, store_secret, SecretKind};
use crate::models::{normalize_remote_path, ConnectionProfile, Protocol};

pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("duckling")
}

pub fn bookmarks_file_path() -> PathBuf {
    config_dir().join("bookmarks.json")
}

#[cfg(unix)]
pub fn set_restrictive_perms(path: &Path, mode: u32) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
pub fn set_restrictive_perms(_path: &Path, _mode: u32) {}

/// Writes a file created directly with mode 0600 on Unix to avoid any TOCTOU permission window.
pub fn write_file_secure(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(path)?;
    file.write_all(content)?;
    set_restrictive_perms(path, 0o600);
    Ok(())
}

fn strip_secrets_for_disk(bookmarks: &[ConnectionProfile]) -> Vec<ConnectionProfile> {
    bookmarks
        .iter()
        .map(|b| {
            let mut clean = b.clone();
            clean.password = None;
            clean.private_key_passphrase = None;
            clean
        })
        .collect()
}

pub fn load_bookmarks() -> Vec<ConnectionProfile> {
    let path = bookmarks_file_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return default_sample_bookmarks();
    };
    let Ok(mut list) = serde_json::from_str::<Vec<ConnectionProfile>>(&raw) else {
        return default_sample_bookmarks();
    };

    let keyring_ok = is_keyring_available();
    let mut had_legacy_plaintext = false;

    for bm in &mut list {
        let label = bm.display_label();
        if let Some(pw) = bm.password.as_deref().filter(|s| !s.is_empty()) {
            had_legacy_plaintext = true;
            if keyring_ok {
                let _ = store_secret(&bm.id, &label, SecretKind::Password, pw);
            }
        } else if keyring_ok {
            bm.password = lookup_secret(&bm.id, SecretKind::Password);
        }

        if let Some(pp) = bm
            .private_key_passphrase
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            had_legacy_plaintext = true;
            if keyring_ok {
                let _ = store_secret(&bm.id, &label, SecretKind::SshPassphrase, pp);
            }
        } else if keyring_ok {
            bm.private_key_passphrase = lookup_secret(&bm.id, SecretKind::SshPassphrase);
        }
    }

    // Automatically scrub any legacy plaintext passwords from bookmarks.json on load
    if had_legacy_plaintext {
        let _ = save_bookmarks(&list);
    }

    list
}

pub fn save_bookmarks(bookmarks: &[ConnectionProfile]) -> Result<()> {
    let dir = config_dir();
    fs::create_dir_all(&dir)?;
    set_restrictive_perms(&dir, 0o700);

    if is_keyring_available() {
        for bm in bookmarks {
            let label = bm.display_label();
            match bm.password.as_deref().filter(|s| !s.is_empty()) {
                Some(pw) => {
                    let _ = store_secret(&bm.id, &label, SecretKind::Password, pw);
                }
                None => delete_secret(&bm.id, SecretKind::Password),
            }
            match bm
                .private_key_passphrase
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                Some(pp) => {
                    let _ = store_secret(&bm.id, &label, SecretKind::SshPassphrase, pp);
                }
                None => delete_secret(&bm.id, SecretKind::SshPassphrase),
            }
        }
    }

    // Never persist plaintext passwords or SSH passphrases to bookmarks.json
    let sanitized = strip_secrets_for_disk(bookmarks);
    let json = serde_json::to_string_pretty(&sanitized)?;
    let file_path = bookmarks_file_path();
    write_file_secure(&file_path, json.as_bytes())?;
    Ok(())
}

pub fn delete_bookmark_secrets(bookmark_id: &str) {
    if is_keyring_available() {
        delete_secret(bookmark_id, SecretKind::Password);
        delete_secret(bookmark_id, SecretKind::SshPassphrase);
    }
}

fn default_sample_bookmarks() -> Vec<ConnectionProfile> {
    vec![ConnectionProfile {
        id: Uuid::new_v4().to_string(),
        nickname: "Rebex Demo SFTP (Public Test)".to_string(),
        protocol: Protocol::Sftp,
        host: "test.rebex.net".to_string(),
        port: 22,
        username: "demo".to_string(),
        password: Some("password".to_string()),
        private_key_path: None,
        private_key_passphrase: None,
        remote_path: "/".to_string(),
        bucket: None,
        region: None,
        path_style: false,
        accept_invalid_certs: false,
        anonymous: false,
    }]
}

/// Parses a Quick Connect URL such as:
/// - `sftp://user@example.com:2222/var/www`
/// - `ftp://ftp.gnu.org/gnu`
/// - `ftps://user:secret@ftp.example.com/`
/// - `s3://s3.amazonaws.com/my-bucket/folder`
/// - or bare `user@host` (defaults to SFTP)
pub fn parse_quick_connect(input: &str) -> Result<ConnectionProfile> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("Enter a server URL or address (e.g. sftp://user@host/path).");
    }

    let normalized_url = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("sftp://{trimmed}")
    };

    let parsed = Url::parse(&normalized_url)
        .with_context(|| format!("Invalid connection URL: '{trimmed}'"))?;

    let protocol = Protocol::from_duck_str(parsed.scheme()).ok_or_else(|| {
        anyhow!(
            "Unsupported protocol '{}' (use sftp, ftp, ftps, s3, or azure)",
            parsed.scheme()
        )
    })?;

    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("Missing host in URL"))?
        .to_string();
    let port = parsed.port().unwrap_or_else(|| protocol.default_port());
    let username = percent_decode_simple(parsed.username());
    let password = parsed.password().map(percent_decode_simple);
    let raw_path = if parsed.path().is_empty() {
        "/".to_string()
    } else {
        normalize_remote_path(parsed.path())
    };

    let mut profile = ConnectionProfile {
        id: Uuid::new_v4().to_string(),
        nickname: String::new(),
        protocol,
        host,
        port,
        username: username.clone(),
        password,
        remote_path: raw_path.clone(),
        anonymous: protocol == Protocol::Ftp && username.is_empty(),
        ..ConnectionProfile::default()
    };

    if matches!(protocol, Protocol::S3 | Protocol::Azure) {
        let trimmed_path = raw_path.trim_start_matches('/');
        if !trimmed_path.is_empty() {
            if let Some((b, rest)) = trimmed_path.split_once('/') {
                profile.bucket = Some(b.to_string());
                profile.remote_path = normalize_remote_path(rest);
            } else {
                profile.bucket = Some(trimmed_path.to_string());
                profile.remote_path = "/".to_string();
            }
        }
        if protocol == Protocol::Azure && profile.password.is_none() {
            if let Some(q) = parsed.query().filter(|s| !s.is_empty()) {
                profile.password = Some(format!("?{q}"));
            }
        }
    }

    profile.nickname = profile.display_label();
    Ok(profile)
}

fn percent_decode_simple(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Imports an official Cyberduck `.duck` XML plist bookmark file.
pub fn import_duck_file(path: &Path) -> Result<ConnectionProfile> {
    let val = Value::from_file(path)
        .with_context(|| format!("Failed to read .duck file '{}'", path.display()))?;
    parse_duck_plist_value(&val)
}

pub fn parse_duck_plist_value(val: &Value) -> Result<ConnectionProfile> {
    let dict = val
        .as_dictionary()
        .ok_or_else(|| anyhow!("Invalid .duck format: expected plist dictionary"))?;

    let get_str = |key: &str| -> Option<String> {
        dict.get(key).and_then(|v| match v {
            Value::String(s) => Some(s.trim().to_string()),
            Value::Integer(n) => n.as_signed().map(|i| i.to_string()),
            _ => None,
        })
    };

    let proto_raw = get_str("Protocol").unwrap_or_else(|| "sftp".to_string());
    let protocol = Protocol::from_duck_str(&proto_raw).ok_or_else(|| {
        anyhow!("Cyberduck protocol '{proto_raw}' is not supported (supported: SFTP, FTP, FTPS, S3, Azure)")
    })?;

    let host = get_str("Hostname").unwrap_or_default();
    let port = get_str("Port")
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or_else(|| protocol.default_port());
    let username = get_str("Username").unwrap_or_default();
    let nickname = get_str("Nickname").unwrap_or_default();
    let uuid = get_str("UUID")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let raw_path = get_str("Path").unwrap_or_else(|| "/".to_string());
    let private_key_path = get_str("Private Key File").filter(|s| !s.is_empty());

    let (bucket, remote_path) = if matches!(protocol, Protocol::S3 | Protocol::Azure) {
        let norm = normalize_remote_path(&raw_path);
        let trimmed = norm.trim_start_matches('/');
        if trimmed.is_empty() {
            (None, "/".to_string())
        } else if let Some((b, rest)) = trimmed.split_once('/') {
            (Some(b.to_string()), normalize_remote_path(rest))
        } else {
            (Some(trimmed.to_string()), "/".to_string())
        }
    } else {
        (None, normalize_remote_path(&raw_path))
    };

    let is_truthy = |v: &Value| -> bool {
        match v {
            Value::Boolean(b) => *b,
            Value::String(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
            Value::Integer(n) => n.as_signed().map(|i| i != 0).unwrap_or(false),
            _ => false,
        }
    };

    let mut path_style = dict
        .get("s3.bucket.virtualhost.disable")
        .map(&is_truthy)
        .unwrap_or(false);

    if !path_style {
        if let Some(Value::Dictionary(custom)) = dict.get("Custom") {
            if let Some(v) = custom.get("s3.bucket.virtualhost.disable") {
                path_style = is_truthy(v);
            }
        }
    }

    if !path_style {
        if let Some(Value::Array(props)) = dict.get("Properties") {
            for item in props {
                if let Value::String(s) = item {
                    if let Some((k, v)) = s.split_once('=') {
                        if k.trim() == "s3.bucket.virtualhost.disable"
                            && matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
                        {
                            path_style = true;
                            break;
                        }
                    }
                }
            }
        }
    }

    let mut profile = ConnectionProfile {
        id: uuid,
        nickname,
        protocol,
        host,
        port,
        username: username.clone(),
        password: None,
        private_key_path,
        private_key_passphrase: None,
        remote_path,
        bucket,
        region: get_str("Region").or_else(|| Some("eu-central-1".to_string())),
        path_style,
        accept_invalid_certs: false,
        anonymous: username == "anonymous",
    };

    if profile.nickname.is_empty() {
        profile.nickname = profile.display_label();
    }
    Ok(profile)
}

/// Exports a `ConnectionProfile` as an official Cyberduck-compatible `.duck` XML plist file.
pub fn export_duck_file(profile: &ConnectionProfile, path: &Path) -> Result<()> {
    let val = to_duck_plist_value(profile);
    plist::to_file_xml(path, &val)
        .with_context(|| format!("Failed to save .duck file to '{}'", path.display()))?;
    Ok(())
}

pub fn to_duck_plist_value(profile: &ConnectionProfile) -> Value {
    let mut dict = Dictionary::new();
    dict.insert(
        "Protocol".to_string(),
        Value::String(profile.protocol.scheme().to_string()),
    );
    dict.insert(
        "Nickname".to_string(),
        Value::String(profile.display_label()),
    );
    dict.insert("UUID".to_string(), Value::String(profile.id.clone()));
    dict.insert(
        "Hostname".to_string(),
        Value::String(if profile.host.is_empty() && profile.protocol == Protocol::S3 {
            "s3.amazonaws.com".to_string()
        } else {
            profile.host.clone()
        }),
    );
    dict.insert(
        "Port".to_string(),
        Value::String(profile.port.to_string()),
    );
    if !profile.username.is_empty() {
        dict.insert(
            "Username".to_string(),
            Value::String(profile.username.clone()),
        );
    }

    let duck_path = if matches!(profile.protocol, Protocol::S3 | Protocol::Azure) {
        if let Some(ref b) = profile.bucket.as_ref().filter(|s| !s.is_empty()) {
            let sub = normalize_remote_path(&profile.remote_path);
            if sub == "/" {
                format!("/{b}")
            } else {
                format!("/{b}{sub}")
            }
        } else {
            normalize_remote_path(&profile.remote_path)
        }
    } else {
        normalize_remote_path(&profile.remote_path)
    };
    dict.insert("Path".to_string(), Value::String(duck_path));

    if let Some(key) = profile.private_key_path.as_deref().filter(|s| !s.is_empty()) {
        dict.insert("Private Key File".to_string(), Value::String(key.to_string()));
    }
    if let Some(region) = profile.region.as_deref().filter(|s| !s.is_empty()) {
        if profile.protocol == Protocol::S3 {
            dict.insert("Region".to_string(), Value::String(region.to_string()));
        }
    }
    if profile.protocol == Protocol::S3 && profile.path_style {
        let mut custom = Dictionary::new();
        custom.insert(
            "s3.bucket.virtualhost.disable".to_string(),
            Value::String("true".to_string()),
        );
        dict.insert("Custom".to_string(), Value::Dictionary(custom));
    }
    Value::Dictionary(dict)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_duck_plist_roundtrip_sftp() {
        let original = ConnectionProfile {
            id: "test-uuid-1".to_string(),
            nickname: "Prod SFTP".to_string(),
            protocol: Protocol::Sftp,
            host: "prod.example.org".to_string(),
            port: 2222,
            username: "deploy".to_string(),
            private_key_path: Some("~/.ssh/id_ed25519".to_string()),
            remote_path: "/var/www/app".to_string(),
            ..ConnectionProfile::default()
        };

        let plist_val = to_duck_plist_value(&original);
        let restored = parse_duck_plist_value(&plist_val).expect("should parse .duck plist");

        assert_eq!(restored.protocol, Protocol::Sftp);
        assert_eq!(restored.host, "prod.example.org");
        assert_eq!(restored.port, 2222);
        assert_eq!(restored.username, "deploy");
        assert_eq!(restored.remote_path, "/var/www/app");
        assert_eq!(
            restored.private_key_path.as_deref(),
            Some("~/.ssh/id_ed25519")
        );
    }

    #[test]
    fn test_duck_plist_roundtrip_s3() {
        let original = ConnectionProfile {
            id: "test-uuid-s3".to_string(),
            nickname: "Media Bucket".to_string(),
            protocol: Protocol::S3,
            host: "s3.amazonaws.com".to_string(),
            port: 443,
            username: "AKIAIOSFODNN7EXAMPLE".to_string(),
            bucket: Some("company-assets".to_string()),
            remote_path: "/images/2026".to_string(),
            region: Some("eu-west-1".to_string()),
            path_style: true,
            ..ConnectionProfile::default()
        };

        let plist_val = to_duck_plist_value(&original);
        let restored = parse_duck_plist_value(&plist_val).expect("should parse S3 .duck");
        assert_eq!(restored.protocol, Protocol::S3);
        assert_eq!(restored.bucket.as_deref(), Some("company-assets"));
        assert_eq!(restored.remote_path, "/images/2026");
        assert_eq!(restored.region.as_deref(), Some("eu-west-1"));
        assert!(restored.path_style);
    }

    #[test]
    fn test_duck_plist_roundtrip_azure() {
        let original = ConnectionProfile {
            id: "test-uuid-azure".to_string(),
            nickname: "Azure Archive".to_string(),
            protocol: Protocol::Azure,
            host: "myacct.blob.core.windows.net".to_string(),
            port: 443,
            username: "myacct".to_string(),
            bucket: Some("backups".to_string()),
            remote_path: "/daily/2026".to_string(),
            ..ConnectionProfile::default()
        };

        let plist_val = to_duck_plist_value(&original);
        let restored = parse_duck_plist_value(&plist_val).expect("should parse Azure .duck");
        assert_eq!(restored.protocol, Protocol::Azure);
        assert_eq!(restored.host, "myacct.blob.core.windows.net");
        assert_eq!(restored.bucket.as_deref(), Some("backups"));
        assert_eq!(restored.remote_path, "/daily/2026");
    }

    #[test]
    fn test_quick_connect_parsing() {
        let p = parse_quick_connect("sftp://carlo@192.168.1.20:2222/home/carlo")
            .expect("valid sftp url");
        assert_eq!(p.protocol, Protocol::Sftp);
        assert_eq!(p.username, "carlo");
        assert_eq!(p.host, "192.168.1.20");
        assert_eq!(p.port, 2222);
        assert_eq!(p.remote_path, "/home/carlo");

        let s3p = parse_quick_connect("s3://play.min.io:9000/test-bucket/docs")
            .expect("valid s3 url");
        assert_eq!(s3p.protocol, Protocol::S3);
        assert_eq!(s3p.host, "play.min.io");
        assert_eq!(s3p.port, 9000);
        assert_eq!(s3p.bucket.as_deref(), Some("test-bucket"));
        assert_eq!(s3p.remote_path, "/docs");

        let azp = parse_quick_connect("azure://myacct.blob.core.windows.net/media/photos")
            .expect("valid azure url");
        assert_eq!(azp.protocol, Protocol::Azure);
        assert_eq!(azp.host, "myacct.blob.core.windows.net");
        assert_eq!(azp.port, 443);
        assert_eq!(azp.bucket.as_deref(), Some("media"));
        assert_eq!(azp.remote_path, "/photos");
    }

    #[test]
    fn test_strip_secrets_for_disk() {
        let bm = ConnectionProfile {
            id: "sec-1".to_string(),
            nickname: "Secret Server".to_string(),
            protocol: Protocol::Sftp,
            host: "example.com".to_string(),
            port: 22,
            username: "admin".to_string(),
            password: Some("super-secret-pw".to_string()),
            private_key_passphrase: Some("key-passphrase".to_string()),
            ..ConnectionProfile::default()
        };
        let sanitized = strip_secrets_for_disk(&[bm]);
        assert!(sanitized[0].password.is_none());
        assert!(sanitized[0].private_key_passphrase.is_none());
    }
}
