//! Rotating memory backup run by the gateway heartbeat (`memory.backup_enabled`,
//! `memory.backup_keep`). A backup is a directory `<home>/backups/memory-<UTC stamp>/` holding a
//! copy of the memory dir (entries, pinned and essential facts), `lessons.jsonl` and
//! `essential.md`. Only the newest `keep` backups survive.
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::fs;
use std::path::{Path, PathBuf};

pub const PREFIX: &str = "memory-";

pub fn backups_dir(home: &Path) -> PathBuf {
    home.join("backups")
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let (from, to) = (e.path(), dst.join(e.file_name()));
        let ft = e.file_type()?;
        if ft.is_dir() {
            copy_tree(&from, &to)?;
        } else if ft.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Existing backup directories, oldest first (the stamp sorts lexicographically).
pub fn list(home: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(backups_dir(home))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(PREFIX))
        })
        .collect();
    v.sort();
    v
}

/// Write one backup stamped `now`, then rotate down to `keep`. Returns the new directory, or
/// `None` when there was nothing to back up.
pub fn backup(home: &Path, keep: usize, now: DateTime<Utc>) -> Result<Option<PathBuf>> {
    let mem = home.join("memory");
    let les = home.join("lessons.jsonl");
    let ess = home.join("essential.md");
    if !mem.is_dir() && !les.is_file() && !ess.is_file() {
        return Ok(None);
    }
    let dir = backups_dir(home).join(format!("{PREFIX}{}", now.format("%Y%m%dT%H%M%SZ")));
    // Build under a temp name so a crash never leaves a half-written backup that rotation trusts.
    let tmp = backups_dir(home).join(format!(".tmp-{}", now.format("%Y%m%dT%H%M%SZ")));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    let res = (|| -> Result<()> {
        if mem.is_dir() {
            copy_tree(&mem, &tmp.join("memory"))?;
        }
        if les.is_file() {
            fs::copy(&les, tmp.join("lessons.jsonl"))?;
        }
        if ess.is_file() {
            fs::copy(&ess, tmp.join("essential.md"))?;
        }
        Ok(())
    })();
    if let Err(e) = res {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e).context("memory backup");
    }
    let _ = fs::remove_dir_all(&dir);
    fs::rename(&tmp, &dir)?;
    rotate(home, keep);
    Ok(Some(dir))
}

/// Delete all but the newest `keep` backups (at least one is always kept).
pub fn rotate(home: &Path, keep: usize) -> usize {
    let all = list(home);
    let excess = all.len().saturating_sub(keep.max(1));
    all.iter()
        .take(excess)
        .filter(|p| fs::remove_dir_all(p).is_ok())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn backs_up_and_rotates() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path();
        assert!(backup(h, 2, Utc::now()).unwrap().is_none());
        fs::create_dir_all(h.join("memory")).unwrap();
        fs::write(h.join("memory/memory.jsonl"), "{}\n").unwrap();
        fs::write(h.join("lessons.jsonl"), "{}\n").unwrap();
        fs::write(h.join("essential.md"), "x").unwrap();
        for i in 0..4 {
            let t = Utc.with_ymd_and_hms(2026, 1, 1 + i, 0, 0, 0).unwrap();
            let p = backup(h, 2, t).unwrap().unwrap();
            assert!(p.join("memory/memory.jsonl").is_file());
            assert!(p.join("lessons.jsonl").is_file());
            assert!(p.join("essential.md").is_file());
        }
        let names: Vec<String> = list(h)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["memory-20260103T000000Z", "memory-20260104T000000Z"]
        );
        assert!(!backups_dir(h).read_dir().unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tmp")));
    }
}
