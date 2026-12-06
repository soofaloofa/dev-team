//! Persistent stores (sessions, memory, lessons) plus shared file helpers.
use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub mod crewlog;
pub mod eventlog;
pub mod ledger;
pub mod lessons;
pub mod mcp_quarantine;
pub mod memory;
pub mod sel;
pub mod sessions;
pub mod trash;

/// Exclusive advisory lock held on a sibling `.lock` file for the guard's lifetime.
pub struct FileLock {
    _file: File,
}

impl Drop for FileLock {
    /// Unlock explicitly instead of relying on close: flock belongs to the open file description,
    /// so a sibling thread's `fork()` can briefly hold a duplicate descriptor (until its `exec`)
    /// that would otherwise keep the lock held after this guard is gone.
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

impl FileLock {
    pub fn acquire(target: &Path) -> Result<Self> {
        if let Some(p) = target.parent() {
            fs::create_dir_all(p)?;
        }
        let mut name = target
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        name.push(".lock");
        let lock_path = target.with_file_name(name);
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("open lock {}", lock_path.display()))?;
        f.lock()?;
        Ok(Self { _file: f })
    }
}

impl FileLock {
    /// Like `acquire`, but returns `None` instead of waiting when another holder has the lock.
    pub fn try_acquire(target: &Path) -> Result<Option<Self>> {
        if let Some(p) = target.parent() {
            fs::create_dir_all(p)?;
        }
        let mut name = target
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        name.push(".lock");
        let lock_path = target.with_file_name(name);
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("open lock {}", lock_path.display()))?;
        match f.try_lock() {
            Ok(()) => Ok(Some(Self { _file: f })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

/// Write via temp file + rename so readers never see partial content.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp{}", uuid::Uuid::new_v4().simple()));
    let tmp: PathBuf = path.with_file_name(name);
    {
        let mut f = crate::filemode::create_for(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

/// Append one line (newline added) under an exclusive lock.
pub fn append_line(path: &Path, line: &str) -> Result<()> {
    let _g = FileLock::acquire(path)?;
    // A crash or ENOSPC mid-write can leave a partial last line with no newline. Appending
    // straight after it would glue the new record onto the fragment and lose both, so close the
    // fragment off first (readers skip it as a corrupt line).
    let torn = {
        use std::io::{Read, Seek, SeekFrom};
        match File::open(path) {
            Ok(mut r) => {
                let mut last = [0u8; 1];
                r.seek(SeekFrom::End(-1)).is_ok()
                    && r.read_exact(&mut last).is_ok()
                    && last[0] != b'\n'
            }
            Err(_) => false,
        }
    };
    let mut f = if crate::filemode::in_home(path) {
        crate::filemode::open_append_private(path)?
    } else {
        OpenOptions::new().create(true).append(true).open(path)?
    };
    let mut buf = String::new();
    if torn {
        buf.push('\n');
    }
    buf.push_str(line.trim_end_matches('\n'));
    buf.push('\n');
    f.write_all(buf.as_bytes())?;
    Ok(())
}

/// Read JSONL, skipping blank/corrupt lines. Missing file -> empty.
pub fn read_jsonl<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    let s = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.into()),
    };
    Ok(s.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect())
}

pub fn write_jsonl<T: serde::Serialize>(path: &Path, items: &[T]) -> Result<()> {
    let mut out = String::new();
    for i in items {
        out.push_str(&serde_json::to_string(i)?);
        out.push('\n');
    }
    atomic_write(path, out.as_bytes())
}

/// `n` days before `now`, saturating at the earliest representable instant instead of panicking
/// when `n` is absurd (user-supplied `--days 99999999999`).
pub fn days_before(now: chrono::DateTime<chrono::Utc>, n: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::Duration::try_days(n)
        .and_then(|d| now.checked_sub_signed(d))
        .unwrap_or(if n > 0 {
            chrono::DateTime::<chrono::Utc>::MIN_UTC
        } else {
            chrono::DateTime::<chrono::Utc>::MAX_UTC
        })
}

/// Lowercased alphanumeric tokens of length >= 2.
pub(crate) fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 2)
        .map(String::from)
        .collect()
}

/// Does `scope` (a repo path prefix) apply to `cwd`? `None` scope = global.
pub(crate) fn scope_applies(scope: &Option<String>, cwd: Option<&Path>) -> bool {
    match (scope, cwd) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(s), Some(c)) => c.starts_with(s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn atomic_and_append() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a/b.txt");
        atomic_write(&p, b"hi").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "hi");
        let j = d.path().join("x.jsonl");
        append_line(&j, "{\"a\":1}").unwrap();
        append_line(&j, "garbage").unwrap();
        append_line(&j, "{\"a\":2}").unwrap();
        let v: Vec<serde_json::Value> = read_jsonl(&j).unwrap();
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn days_before_saturates() {
        let now = chrono::Utc::now();
        assert_eq!(days_before(now, 1), now - chrono::Duration::days(1));
        assert_eq!(
            days_before(now, 99_999_999_999_999_999),
            chrono::DateTime::<chrono::Utc>::MIN_UTC
        );
    }

    #[test]
    fn append_after_torn_tail_keeps_the_new_record() {
        let d = tempfile::tempdir().unwrap();
        let j = d.path().join("t.jsonl");
        append_line(&j, "{\"a\":1}").unwrap();
        // Simulate a crash mid-write: a partial record with no trailing newline.
        let mut f = OpenOptions::new().append(true).open(&j).unwrap();
        f.write_all(b"{\"a\":").unwrap();
        drop(f);
        append_line(&j, "{\"a\":3}").unwrap();
        let v: Vec<serde_json::Value> = read_jsonl(&j).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[1]["a"], 3);
    }

    #[test]
    fn try_acquire_does_not_wait() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x");
        let a = FileLock::try_acquire(&p).unwrap().unwrap();
        assert!(FileLock::try_acquire(&p).unwrap().is_none());
        drop(a);
        assert!(FileLock::try_acquire(&p).unwrap().is_some());
    }
}
