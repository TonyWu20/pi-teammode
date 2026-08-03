use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::error::TeamError;
use crate::protocol::AgentName;

/// Append one line durably — the SINGLE durable-appender primitive. The mark
/// writes, inbox writes, and work-product writes collapse onto this. Errors
/// propagate (no `let _ =`); the caller surfaces them.
pub fn append_line_durable(path: &Path, line: &str) -> Result<(), TeamError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{}", line)?;
    file.sync_all()?;
    Ok(())
}

/// Inbox writer — single lock domain (fixes the cross-lock RMW race) + corrupt
/// backup (TS P0-8 parity: rename to .corrupted-{ts} + log, never clobber).
pub struct InboxWriter {
    path_base: PathBuf,
    lock: Mutex<()>,
}

impl InboxWriter {
    pub fn new(path_base: PathBuf) -> Self {
        InboxWriter {
            path_base,
            lock: Mutex::new(()),
        }
    }

    pub fn append(&self, agent: &AgentName, message: &str) -> Result<(), TeamError> {
        let _g = match self.lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let path = self.path_base.join(format!("{}.json", agent));
        let mut msgs: Vec<serde_json::Value> = match fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str(&content) {
                Ok(v) => v,
                Err(e) => {
                    // Corrupt → back up + log, never clobber (TS P0-8 parity).
                    let backup = path.with_extension(format!("corrupted-{}", crate::fsm::now_ms()));
                    let backup_result = fs::rename(&path, &backup);
                    let log_result = fs::write(
                        path.with_extension("log"),
                        format!("corrupt inbox {} backed up: {}\n", agent, e),
                    );
                    if let Err(e) = backup_result {
                        tracing::error!(target = "teammode", error = %e, "inbox backup rename failed");
                    }
                    if let Err(e) = log_result {
                        tracing::error!(target = "teammode", error = %e, "inbox corrupt log write failed");
                    }
                    Vec::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(), // first write
            Err(e) => return Err(e.into()),
        };
        msgs.push(serde_json::json!({
            "from": "conductor", "text": message,
            "timestamp": format!("{}", crate::fsm::now_ms()), "read": false,
        }));
        let content = serde_json::to_string_pretty(&msgs)?;
        crate::persistence::atomic_write(&path, &content).map_err(TeamError::from)
    }
}

/// Atomic write: tmp file + rename (the work-product write; mirrors TS
/// writeFileAtomic). Creates parent directories as needed.
pub fn atomic_write(target: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension(format!("tmp.{}", crate::fsm::now_ms()));
    fs::write(&tmp, content)?;
    fs::rename(&tmp, target)
}
