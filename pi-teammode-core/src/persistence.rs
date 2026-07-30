use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::error::{ErrorLogEntry, TeamError};
use crate::protocol::ConsensusEvent;

struct EventBuffer {
    events: Vec<ConsensusEvent>,
    last_flushed: usize,
}

/// Thread-safe append-only JSONL event store.
/// In-memory buffer under lock for fast writes. Disk flush outside lock.
pub struct EventStore {
    path: PathBuf,
    inner: Mutex<EventBuffer>,
}

impl EventStore {
    /// Open or create an event store at the given path.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, TeamError> {
        let path = path.into();
        let events = Self::load_from_disk(&path)?;
        let len = events.len();
        Ok(EventStore {
            path,
            inner: Mutex::new(EventBuffer {
                events,
                last_flushed: len,
            }),
        })
    }

    fn load_from_disk(path: &Path) -> Result<Vec<ConsensusEvent>, TeamError> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let file = fs::File::open(path)?;
        let reader = BufReader::new(file);
        let mut events = Vec::new();
        for line in reader.lines() {
            let line = line?;
            let line = line.trim().to_string();
            if line.is_empty() {
                continue;
            }
            // Line-level error tolerance — skip corrupt lines
            // without failing the entire load (matches TS behavior)
            match serde_json::from_str::<ConsensusEvent>(&line) {
                Ok(event) => events.push(event),
                Err(e) => {
                    eprintln!(
                        "teammode: corrupt consensus event line, skipping: {} ({})",
                        &line[..line.len().min(200)],
                        e
                    );
                }
            }
        }
        Ok(events)
    }

    /// All events (clones out of Mutex — fast for <1000 events).
    pub fn all_events(&self) -> Vec<ConsensusEvent> {
        self.inner.lock().unwrap_or_else(|poisoned| {
            eprintln!("teammode: recovered from poisoned EventStore mutex");
            poisoned.into_inner()
        }).events.clone()
    }

    /// Push an event — in-memory only (fast, under Mutex lock).
    pub fn push(&self, event: ConsensusEvent) {
        self.inner.lock().unwrap_or_else(|poisoned| {
            eprintln!("teammode: recovered from poisoned EventStore mutex");
            poisoned.into_inner()
        }).events.push(event);
    }

    /// Flush pending events to disk (outside Mutex lock — Gap 5).
    pub fn flush(&self) -> Result<(), TeamError> {
        // Read pending events under lock (A8 fix: do NOT advance last_flushed yet).
        // Advancing before I/O means events are lost if the write fails.
        let pending: Vec<ConsensusEvent> = {
            let buf = self.inner.lock().unwrap_or_else(|poisoned| {
                eprintln!("teammode: recovered from poisoned EventStore mutex");
                poisoned.into_inner()
            });
            buf.events[buf.last_flushed..].to_vec()
        };

        if pending.is_empty() {
            return Ok(());
        }

        // Append to file (matching TS append-only pattern for cross-process safety)
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        for event in &pending {
            let line = serde_json::to_string(event)?;
            writeln!(file, "{}", line)?;
        }
        file.sync_all()?;

        // A8 fix: advance last_flushed ONLY after successful I/O, under re-acquired lock.
        // This prevents data loss: if I/O above fails, pending events remain for retry.
        {
            let mut buf = self.inner.lock().unwrap_or_else(|poisoned| {
                eprintln!("teammode: recovered from poisoned EventStore mutex");
                poisoned.into_inner()
            });
            buf.last_flushed += pending.len();
        }
        Ok(())
    }

    /// Push AND flush in one operation. Mutex lock duration: Vec::push only.
    pub fn push_and_flush(&self, event: ConsensusEvent) -> Result<(), TeamError> {
        self.push(event);
        self.flush()
    }
}

/// Append an error log entry to errors.jsonl. Best-effort — never returns an error.
pub fn log_error(whiteboard_dir: &Path, entry: &ErrorLogEntry) {
    let path = whiteboard_dir.join("errors.jsonl");
    let line = match serde_json::to_string(entry) {
        Ok(s) => s,
        Err(_) => return,
    };
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "{}", line);
        let _ = file.sync_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_empty_returns_empty() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = EventStore::open(dir.path().join("test.jsonl")).unwrap();
        assert!(store.all_events().is_empty());
    }

    #[test]
    fn open_nonexistent_returns_empty() {
        let dir = tempfile::TempDir::new().unwrap();
        let store =
            EventStore::open(dir.path().join("nonexistent.jsonl")).unwrap();
        assert!(store.all_events().is_empty());
    }

    #[test]
    fn push_and_flush_persists() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("test.jsonl");
        let store = EventStore::open(&path).unwrap();
        store.push(ConsensusEvent::RoundStart { round: 1, ts: 1000 });
        store.flush().unwrap();
        let store2 = EventStore::open(&path).unwrap();
        assert_eq!(store2.all_events().len(), 1);
    }

    #[test]
    fn corrupt_line_skipped() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("test.jsonl");
        fs::write(&path, "not valid json\n").unwrap();
        let store = EventStore::open(&path).unwrap();
        assert!(store.all_events().is_empty());
    }

    #[test]
    fn empty_lines_skipped() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("test.jsonl");
        fs::write(&path, "\n\n").unwrap();
        let store = EventStore::open(&path).unwrap();
        assert!(store.all_events().is_empty());
    }

    #[test]
    fn cross_process_append_tolerates_legacy_format() {
        // Simulate TS writing a final_call event (legacy format)
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("test.jsonl");
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(f, r#"{{"type":"final_call","round":1,"ts":1000}}"#)
            .unwrap();
        drop(f);
        // Rust reads — should tolerate unknown event type
        let store = EventStore::open(&path).unwrap();
        assert_eq!(store.all_events().len(), 1);
    }
}

