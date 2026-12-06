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
    let mut f = if crate::filemode::in_home(path) {
        crate::filemode::open_append_private(path)?
    } else {
        OpenOptions::new().create(true).append(true).open(path)?
    };
    let mut buf = line.trim_end_matches('\n').to_string();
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
}
