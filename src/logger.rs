use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Mutex;

use chrono::Local;
use serde::Serialize;

use crate::bookmarks::{config_dir, set_restrictive_perms};
use crate::state::EventEmitter;

const MAX_SESSION_LOGS: usize = 500;
const MAX_LOG_FILE_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB rotation threshold
const LOG_FILE_NAME: &str = "duckling.log";

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub timestamp: String,
    pub level: String,
    pub category: String,
    pub message: String,
}

pub struct ActivityLogger {
    entries: Mutex<VecDeque<LogEntry>>,
    file_lock: Mutex<()>,
    log_path: PathBuf,
    emitter: EventEmitter,
}

impl ActivityLogger {
    pub fn new(emitter: EventEmitter) -> Self {
        let log_path = config_dir().join(LOG_FILE_NAME);
        let logger = Self {
            entries: Mutex::new(VecDeque::with_capacity(128)),
            file_lock: Mutex::new(()),
            log_path,
            emitter,
        };
        logger.log(
            "INFO",
            "APP",
            format!("Duckling started — log file: {}", logger.log_path.display()),
        );
        logger
    }

    pub fn log_file_path(&self) -> PathBuf {
        self.log_path.clone()
    }

    pub fn log(&self, level: &str, category: &str, message: impl Into<String>) {
        let now = Local::now();
        let msg = message.into();
        let entry = LogEntry {
            timestamp: now.format("%H:%M:%S").to_string(),
            level: level.to_string(),
            category: category.to_string(),
            message: msg.clone(),
        };

        {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() >= MAX_SESSION_LOGS {
                guard.pop_front();
            }
            guard.push_back(entry.clone());
        }

        let file_line = format!(
            "[{}] [{}] [{}] {}\n",
            now.format("%Y-%m-%d %H:%M:%S"),
            entry.level,
            entry.category,
            entry.message.replace(['\r', '\n'], " ")
        );
        self.append_to_file(&file_line);

        if let Ok(val) = serde_json::to_value(&entry) {
            (self.emitter)("log_added", val);
        }
    }

    pub fn entries(&self) -> Vec<LogEntry> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect()
    }

    pub fn clear_session(&self) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    fn append_to_file(&self, line: &str) {
        let _guard = self.file_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = self.log_path.parent() {
            if fs::create_dir_all(parent).is_err() {
                return;
            }
            set_restrictive_perms(parent, 0o700);
        }

        // Rotate if log file exceeds MAX_LOG_FILE_BYTES
        if let Ok(meta) = fs::metadata(&self.log_path) {
            if meta.len() >= MAX_LOG_FILE_BYTES {
                let backup = self.log_path.with_extension("log.1");
                let _ = fs::rename(&self.log_path, &backup);
                set_restrictive_perms(&backup, 0o600);
            }
        }

        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        opts.mode(0o600);
        if let Ok(mut file) = opts.open(&self.log_path) {
            let _ = file.write_all(line.as_bytes());
            set_restrictive_perms(&self.log_path, 0o600);
        }
    }
}
