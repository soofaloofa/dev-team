//! Consecutive-probe-failure counter for MCP servers (port of KiroCrew `mcp_quarantine`).
//!
//! A real `error`/`timeout` verdict increments a per-server counter, a real `ok` deletes the record
//! outright, and statuses that carry no verdict (a server that answered with a JSON-RPC error, one that
//! wants a token) leave it alone. A streak belongs to one *launch*: a failure under a different launch
//! hash starts again at one. A record becomes "excluded" once its count meets the threshold; the client
//! then stops spawning that server until its launch changes, the record is cleared, or a probe succeeds.
//! Only the launch hash is stored, never a command line or url. Threshold 0 turns the feature off.
use super::{atomic_write, FileLock};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const STORE_VERSION: u32 = 1;
const ERROR_MAX_CHARS: usize = 400;
const LAUNCH_MAX_CHARS: usize = 200;
const FAILS_MAX: u64 = 1_000_000;
const STORE_MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub fails: u64,
    /// Hash of the launch the failures were seen under.
    pub launch: String,
    /// Unix seconds when the count first met the threshold (0 = never crossed).
    pub crossed_at: u64,
    pub error: String,
    pub updated: u64,
}

/// Outcome of one probe / connection attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    /// Error or timeout: counts toward the streak.
    Failed(String),
    /// Refused (JSON-RPC error), needs auth, disabled, unknown: moves nothing.
    Neutral,
}

#[derive(Debug, Clone)]
pub struct QuarantineStore {
    path: PathBuf,
}

#[derive(Serialize, Deserialize, Default)]
struct File {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    servers: BTreeMap<String, Record>,
}

enum Loaded {
    Ok(File),
    /// Present but unparsable: safe to overwrite.
    Corrupt,
    /// Could not be read: do not touch.
    Unreadable,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

impl QuarantineStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
    pub fn default_location() -> Self {
        Self::at(crate::paths::home().join("mcp-quarantine.json"))
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Loaded {
        use std::io::Read;
        let f = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Loaded::Ok(File::default())
            }
            Err(_) => return Loaded::Unreadable,
        };
        let mut buf = Vec::new();
        if f.take(STORE_MAX_BYTES + 1).read_to_end(&mut buf).is_err() {
            return Loaded::Unreadable;
        }
        if buf.len() as u64 > STORE_MAX_BYTES {
            return Loaded::Corrupt;
        }
        match serde_json::from_slice::<File>(&buf) {
            Ok(mut f) => {
                for r in f.servers.values_mut() {
                    r.fails = r.fails.min(FAILS_MAX);
                    r.error = cut(&r.error, ERROR_MAX_CHARS);
                    r.launch = cut(&r.launch, LAUNCH_MAX_CHARS);
                }
                Loaded::Ok(f)
            }
            Err(_) => Loaded::Corrupt,
        }
    }

    fn save(&self, mut f: File) -> Result<()> {
        f.version = STORE_VERSION;
        atomic_write(&self.path, serde_json::to_string_pretty(&f)?.as_bytes())
    }

    /// Display read: a missing, corrupt or unreadable store shows nothing.
    pub fn snapshot(&self) -> BTreeMap<String, Record> {
        match self.read() {
            Loaded::Ok(f) => f.servers,
            _ => BTreeMap::new(),
        }
    }

    pub fn get(&self, name: &str) -> Option<Record> {
        self.snapshot().remove(name)
    }

    /// Fold one verdict into the store. No-op when `threshold` is 0 or the verdict is neutral.
    pub fn record(&self, name: &str, launch: &str, v: &Verdict, threshold: u32) -> Result<()> {
        if threshold == 0 || *v == Verdict::Neutral {
            return Ok(());
        }
        let _g = FileLock::acquire(&self.path)?;
        let mut f = match self.read() {
            Loaded::Ok(f) => f,
            Loaded::Corrupt => File::default(),
            Loaded::Unreadable => return Ok(()),
        };
        match v {
            Verdict::Ok => {
                if f.servers.remove(name).is_none() {
                    return Ok(());
                }
            }
            Verdict::Failed(err) => {
                let launch = cut(launch, LAUNCH_MAX_CHARS);
                let r = f.servers.entry(name.to_string()).or_default();
                if r.launch != launch {
                    *r = Record {
                        launch,
                        ..Record::default()
                    };
                }
                r.fails = (r.fails + 1).min(FAILS_MAX);
                r.error = cut(err, ERROR_MAX_CHARS);
                r.updated = now();
                if r.crossed_at == 0 && r.fails >= threshold as u64 {
                    r.crossed_at = now();
                }
            }
            Verdict::Neutral => return Ok(()),
        }
        self.save(f)
    }

    /// True while the server's failure streak crossed the threshold under this same launch.
    pub fn is_excluded(&self, name: &str, launch: &str, threshold: u32) -> bool {
        if threshold == 0 {
            return false;
        }
        self.get(name)
            .map(|r| r.crossed_at > 0 && r.fails >= threshold as u64 && r.launch == launch)
            .unwrap_or(false)
    }

    /// Remove a record (count and crossing marker). Returns whether one existed.
    pub fn clear(&self, name: &str) -> Result<bool> {
        let _g = FileLock::acquire(&self.path)?;
        let mut f = match self.read() {
            Loaded::Ok(f) => f,
            Loaded::Corrupt => return Ok(false),
            Loaded::Unreadable => bail!("quarantine store {} is unreadable", self.path.display()),
        };
        if f.servers.remove(name).is_none() {
            return Ok(false);
        }
        self.save(f)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, QuarantineStore) {
        let d = tempfile::tempdir().unwrap();
        let s = QuarantineStore::at(d.path().join("q.json"));
        (d, s)
    }
    fn fail() -> Verdict {
        Verdict::Failed("boom".into())
    }

    #[test]
    fn failures_accumulate_cross_once_and_ok_clears() {
        let (_d, s) = store();
        s.record("a", "L1", &fail(), 3).unwrap();
        s.record("a", "L1", &fail(), 3).unwrap();
        assert!(!s.is_excluded("a", "L1", 3));
        assert_eq!(s.get("a").unwrap().crossed_at, 0);
        s.record("a", "L1", &fail(), 3).unwrap();
        assert!(s.is_excluded("a", "L1", 3));
        let crossed = s.get("a").unwrap().crossed_at;
        s.record("a", "L1", &fail(), 3).unwrap();
        assert_eq!(s.get("a").unwrap().crossed_at, crossed);
        assert_eq!(s.get("a").unwrap().fails, 4);
        s.record("a", "L1", &Verdict::Ok, 3).unwrap();
        assert!(s.get("a").is_none());
        assert!(!s.is_excluded("a", "L1", 3));
    }

    #[test]
    fn neutral_moves_nothing_and_launch_change_restarts_streak() {
        let (_d, s) = store();
        s.record("a", "L1", &fail(), 2).unwrap();
        s.record("a", "L1", &Verdict::Neutral, 2).unwrap();
        assert_eq!(s.get("a").unwrap().fails, 1);
        s.record("a", "L2", &fail(), 2).unwrap();
        let r = s.get("a").unwrap();
        assert_eq!((r.fails, r.launch.as_str()), (1, "L2"));
        s.record("a", "L2", &fail(), 2).unwrap();
        assert!(s.is_excluded("a", "L2", 2));
        // The configured launch changed: no longer excluded.
        assert!(!s.is_excluded("a", "L3", 2));
    }

    #[test]
    fn threshold_zero_is_off_and_clear_resets() {
        let (_d, s) = store();
        s.record("a", "L", &fail(), 0).unwrap();
        assert!(s.get("a").is_none());
        s.record("a", "L", &fail(), 1).unwrap();
        assert!(s.is_excluded("a", "L", 1));
        assert!(!s.is_excluded("a", "L", 0));
        assert!(s.clear("a").unwrap());
        assert!(!s.clear("a").unwrap());
        assert!(!s.is_excluded("a", "L", 1));
    }

    #[test]
    fn corrupt_is_overwritten_and_hand_written_record_without_crossing_is_not_excluded() {
        let (_d, s) = store();
        std::fs::write(s.path(), "{not json").unwrap();
        assert!(s.snapshot().is_empty());
        s.record("a", "L", &fail(), 2).unwrap();
        assert_eq!(s.get("a").unwrap().fails, 1);
        std::fs::write(
            s.path(),
            r#"{"servers":{"b":{"fails":99,"launch":"L"}},"junk":1}"#,
        )
        .unwrap();
        assert!(!s.is_excluded("b", "L", 3));
    }

    #[test]
    fn error_text_is_bounded() {
        let (_d, s) = store();
        s.record("a", "L", &Verdict::Failed("x".repeat(5000)), 5)
            .unwrap();
        assert_eq!(s.get("a").unwrap().error.chars().count(), ERROR_MAX_CHARS);
    }
}
