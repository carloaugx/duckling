use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;

use crate::bookmarks::{config_dir, set_restrictive_perms, write_file_secure};

const APP_ATTR: &str = "duckling";
const VAULT_FILE: &str = "secrets.enc";
const VAULT_KEY_FILE: &str = ".vault.key";

static VAULT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static SECRET_TOOL_OK: OnceLock<bool> = OnceLock::new();

fn vault_lock() -> &'static Mutex<()> {
    VAULT_LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Debug, Clone, Copy)]
pub enum SecretKind {
    Password,
    SshPassphrase,
}

impl SecretKind {
    fn as_str(self) -> &'static str {
        match self {
            SecretKind::Password => "password",
            SecretKind::SshPassphrase => "ssh_passphrase",
        }
    }
}

/// Checks whether the Linux Freedesktop Secret Service CLI (`secret-tool`) is installed.
fn has_secret_tool() -> bool {
    *SECRET_TOOL_OK.get_or_init(|| {
        Command::new("secret-tool")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

/// Secret storage is always available: uses the Linux system keyring (`secret-tool`)
/// when available and working, with an automatic AES-256-GCM encrypted local vault fallback.
pub fn is_keyring_available() -> bool {
    true
}

fn secret_tool_store(bookmark_id: &str, label: &str, kind: SecretKind, secret: &str) -> bool {
    let full_label = format!("Duckling: {} ({})", label, kind.as_str());
    let Ok(mut child) = Command::new("secret-tool")
        .args([
            "store",
            "--label",
            &full_label,
            "application",
            APP_ATTR,
            "bookmark_id",
            bookmark_id,
            "secret_type",
            kind.as_str(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };

    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(secret.as_bytes()).is_err() {
            return false;
        }
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

fn secret_tool_lookup(bookmark_id: &str, kind: SecretKind) -> Option<String> {
    let output = Command::new("secret-tool")
        .args([
            "lookup",
            "application",
            APP_ATTR,
            "bookmark_id",
            bookmark_id,
            "secret_type",
            kind.as_str(),
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

fn secret_tool_delete(bookmark_id: &str, kind: SecretKind) {
    let _ = Command::new("secret-tool")
        .args([
            "clear",
            "application",
            APP_ATTR,
            "bookmark_id",
            bookmark_id,
            "secret_type",
            kind.as_str(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

// --- Local AES-256-GCM Encrypted Vault Fallback ---

fn vault_path() -> PathBuf {
    config_dir().join(VAULT_FILE)
}

fn vault_key_path() -> PathBuf {
    config_dir().join(VAULT_KEY_FILE)
}

fn vault_entry_key(bookmark_id: &str, kind: SecretKind) -> String {
    format!("{}:{}", bookmark_id, kind.as_str())
}

fn load_or_create_vault_key() -> Option<[u8; 32]> {
    let key_path = vault_key_path();
    if let Ok(raw) = fs::read_to_string(&key_path) {
        if let Ok(bytes) = BASE64.decode(raw.trim()) {
            if bytes.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&bytes);
                return Some(key);
            }
        }
    }

    let dir = config_dir();
    fs::create_dir_all(&dir).ok()?;
    set_restrictive_perms(&dir, 0o700);

    let mut key = [0u8; 32];
    getrandom::getrandom(&mut key).ok()?;
    let encoded = BASE64.encode(key);
    write_file_secure(&key_path, encoded.as_bytes()).ok()?;
    Some(key)
}

fn encrypt_vault_blob(key: &[u8; 32], plaintext: &[u8]) -> Option<String> {
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let mut nonce_bytes = [0u8; 12];
    getrandom::getrandom(&mut nonce_bytes).ok()?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher.encrypt(nonce, plaintext).ok()?;
    let mut blob = Vec::with_capacity(12 + ciphertext.len());
    blob.extend_from_slice(&nonce_bytes);
    blob.extend_from_slice(&ciphertext);
    Some(BASE64.encode(blob))
}

fn decrypt_vault_blob(key: &[u8; 32], encoded: &str) -> Option<Vec<u8>> {
    let blob = BASE64.decode(encoded.trim()).ok()?;
    if blob.len() < 12 {
        return None;
    }
    let (nonce_bytes, ciphertext) = blob.split_at(12);
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let nonce = Nonce::from_slice(nonce_bytes);
    cipher.decrypt(nonce, ciphertext).ok()
}

fn read_vault_map() -> HashMap<String, String> {
    let path = vault_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return HashMap::new();
    };
    let Some(key) = load_or_create_vault_key() else {
        return HashMap::new();
    };
    let Some(plaintext) = decrypt_vault_blob(&key, &raw) else {
        return HashMap::new();
    };
    serde_json::from_slice(&plaintext).unwrap_or_default()
}

fn write_vault_map(map: &HashMap<String, String>) -> bool {
    let Some(key) = load_or_create_vault_key() else {
        return false;
    };
    let Ok(plaintext) = serde_json::to_vec(map) else {
        return false;
    };
    let Some(encoded) = encrypt_vault_blob(&key, &plaintext) else {
        return false;
    };

    let dir = config_dir();
    if fs::create_dir_all(&dir).is_err() {
        return false;
    }
    set_restrictive_perms(&dir, 0o700);

    let path = vault_path();
    let tmp_path = dir.join(format!("{VAULT_FILE}.tmp"));
    if write_file_secure(&tmp_path, encoded.as_bytes()).is_err() {
        return false;
    }
    if fs::rename(&tmp_path, &path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return false;
    }
    set_restrictive_perms(&path, 0o600);
    true
}

fn vault_store(bookmark_id: &str, kind: SecretKind, secret: &str) -> bool {
    let _guard = vault_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut map = read_vault_map();
    map.insert(vault_entry_key(bookmark_id, kind), secret.to_string());
    write_vault_map(&map)
}

fn vault_lookup(bookmark_id: &str, kind: SecretKind) -> Option<String> {
    let _guard = vault_lock().lock().unwrap_or_else(|e| e.into_inner());
    let map = read_vault_map();
    map.get(&vault_entry_key(bookmark_id, kind))
        .filter(|s| !s.is_empty())
        .cloned()
}

fn vault_delete(bookmark_id: &str, kind: SecretKind) {
    let _guard = vault_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut map = read_vault_map();
    if map.remove(&vault_entry_key(bookmark_id, kind)).is_some() {
        let _ = write_vault_map(&map);
    }
}

/// Stores a secret in the Linux system keyring (`secret-tool`) when available,
/// falling back to the local AES-256-GCM encrypted vault (`~/.config/duckling/secrets.enc`).
pub fn store_secret(bookmark_id: &str, label: &str, kind: SecretKind, secret: &str) -> bool {
    if bookmark_id.is_empty() || secret.is_empty() {
        return false;
    }
    if has_secret_tool() && secret_tool_store(bookmark_id, label, kind, secret) {
        vault_delete(bookmark_id, kind);
        return true;
    }
    vault_store(bookmark_id, kind, secret)
}

/// Looks up a secret from the Linux system keyring, falling back to the local encrypted vault.
pub fn lookup_secret(bookmark_id: &str, kind: SecretKind) -> Option<String> {
    if bookmark_id.is_empty() {
        return None;
    }
    if has_secret_tool() {
        if let Some(val) = secret_tool_lookup(bookmark_id, kind) {
            return Some(val);
        }
    }
    vault_lookup(bookmark_id, kind)
}

/// Removes a secret from both the system keyring (if present) and the local encrypted vault.
pub fn delete_secret(bookmark_id: &str, kind: SecretKind) {
    if bookmark_id.is_empty() {
        return;
    }
    if has_secret_tool() {
        secret_tool_delete(bookmark_id, kind);
    }
    vault_delete(bookmark_id, kind);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vault_aes_gcm_roundtrip_and_tamper_detection() {
        let key = [0x42u8; 32];
        let secret = br#"{"bm-1:password":"super-secret-s3-key"}"#;
        let enc1 = encrypt_vault_blob(&key, secret).expect("encryption should succeed");
        let enc2 = encrypt_vault_blob(&key, secret).expect("second encryption should succeed");
        // Fresh random nonce every write
        assert_ne!(enc1, enc2);

        let dec = decrypt_vault_blob(&key, &enc1).expect("decryption should succeed");
        assert_eq!(dec, secret);

        // Wrong key must fail
        let wrong_key = [0x99u8; 32];
        assert!(decrypt_vault_blob(&wrong_key, &enc1).is_none());

        // Tampered ciphertext must fail authentication
        let mut raw = BASE64.decode(&enc1).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        let tampered = BASE64.encode(raw);
        assert!(decrypt_vault_blob(&key, &tampered).is_none());
    }
}
