//! Session storage inventory, trash, restore and prune (port of KiroCrew `session-storage.md`,
//! local-file subset).
//!
//! Reclaiming is two deliberate steps: `trash` stages a session's files (transcript, meta and every
//! `<id>.*` sidecar) into `<sessions>/.trash/<batch>/` with an append-only `manifest.jsonl`;
//! `empty` removes only what a manifest lists. `restore` never replaces an occupied origin, and
//! the manifest is untrusted input (names are validated, links refused).
use super::sessions::{SessionMeta, SessionStore};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const TRASH_DIR: &str = ".trash";
const MANIFEST: &str = "manifest.jsonl";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StagedFile {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ManifestEntry {
    pub id: String,
    pub title: String,
    pub files: Vec<StagedFile>,
    pub trashed: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Header {
    v: u32,
    batch: String,
    created: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct InventoryRow {
    pub meta: SessionMeta,
    pub bytes: u64,
    pub messages: usize,
    pub live: bool,
}

#[derive(Debug, Clone)]
pub struct BatchInfo {
    pub batch: String,
    pub created: DateTime<Utc>,
    pub entries: Vec<ManifestEntry>,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct TrashOutcome {
    pub batch: Option<String>,
    pub moved: Vec<String>,
    /// (session id, reason): live, missing, or a move failure (left in place).
    pub refused: Vec<(String, String)>,
}

#[derive(Debug, Default)]
pub struct RestoreOutcome {
    pub restored: Vec<String>,
    pub refused: Vec<(String, String)>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn valid_batch(b: &str) -> bool {
    valid_id(b)
}

fn is_link(p: &Path) -> bool {
    fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn count_lines(p: &Path) -> usize {
    fs::read_to_string(p)
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

impl SessionStore {
    fn trash_root(&self) -> PathBuf {
        self.root().join(TRASH_DIR)
    }

    /// True when the newest file of session `id` is younger than the reclaim floor.
    pub fn too_young_to_reclaim(&self, id: &str) -> bool {
        let floor = self.min_reclaim_age();
        if floor.is_zero() {
            return false;
        }
        let newest = self
            .session_files(id)
            .unwrap_or_default()
            .iter()
            .filter_map(|(n, _)| fs::metadata(self.root().join(n)).ok()?.modified().ok())
            .max();
        newest
            .and_then(|t| t.elapsed().ok())
            .map(|age| age < floor)
            .unwrap_or(false)
    }

    /// Every top-level file belonging to session `id` (`<id>.<anything>`), never a link.
    fn session_files(&self, id: &str) -> Result<Vec<(String, u64)>> {
        if !valid_id(id) {
            bail!("invalid session id: {id:?}");
        }
        let mut out = vec![];
        let rd = match fs::read_dir(self.root()) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.split('.').next() != Some(id) || !name.contains('.') {
                continue;
            }
            let Ok(md) = fs::symlink_metadata(e.path()) else {
                continue;
            };
            if md.file_type().is_symlink() || !md.is_file() {
                continue;
            }
            out.push((name, md.len()));
        }
        out.sort();
        Ok(out)
    }

    /// Cheap listing with sizes: one row per session (closed ones included), newest first.
    pub fn inventory(&self, is_live: &dyn Fn(&str) -> bool) -> Result<Vec<InventoryRow>> {
        let mut rows = vec![];
        for meta in self.list()? {
            let files = self.session_files(&meta.id).unwrap_or_default();
            let bytes = files.iter().map(|(_, n)| *n).sum();
            let messages = count_lines(&self.root().join(format!("{}.jsonl", meta.id)));
            let live = is_live(&meta.id);
            rows.push(InventoryRow {
                meta,
                bytes,
                messages,
                live,
            });
        }
        Ok(rows)
    }

    /// Stage sessions into a new trash batch. A live session is refused, never staged.
    pub fn trash(&self, ids: &[String], is_live: &dyn Fn(&str) -> bool) -> Result<TrashOutcome> {
        let _lock = super::FileLock::acquire(&self.trash_root().join("session-storage"))?;
        let mut out = TrashOutcome::default();
        let batch = format!(
            "{}-{}",
            Utc::now().format("%Y%m%dT%H%M%S"),
            &uuid::Uuid::new_v4().simple().to_string()[..6]
        );
        let bdir = self.trash_root().join(&batch);
        let mut created = false;
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            if !seen.insert(id.clone()) {
                continue;
            }
            if !valid_id(id) {
                out.refused.push((id.clone(), "invalid session id".into()));
                continue;
            }
            if is_live(id) {
                out.refused
                    .push((id.clone(), "session has a turn running".into()));
                continue;
            }
            if self.too_young_to_reclaim(id) {
                out.refused.push((
                    id.clone(),
                    format!(
                        "touched within the minimum reclaim age ({}h)",
                        self.min_reclaim_age().as_secs() / 3600
                    ),
                ));
                continue;
            }
            let files = self.session_files(id)?;
            if files.is_empty() {
                out.refused.push((id.clone(), "no such session".into()));
                continue;
            }
            if !created {
                fs::create_dir_all(&bdir)?;
                let h = Header {
                    v: 1,
                    batch: batch.clone(),
                    created: Utc::now(),
                };
                super::append_line(&bdir.join(MANIFEST), &serde_json::to_string(&h)?)?;
                created = true;
            }
            let title = self.meta(id).map(|m| m.title).unwrap_or_default();
            let entry = ManifestEntry {
                id: id.clone(),
                title,
                files: files
                    .iter()
                    .map(|(n, s)| StagedFile {
                        name: n.clone(),
                        size: *s,
                    })
                    .collect(),
                trashed: Utc::now(),
            };
            // Manifest first: a crash mid-move leaves a listing that restore/empty can finish.
            super::append_line(&bdir.join(MANIFEST), &serde_json::to_string(&entry)?)?;
            let mut moved: Vec<&str> = vec![];
            let mut failed = None;
            for (name, _) in &files {
                match fs::rename(self.root().join(name), bdir.join(name)) {
                    Ok(()) => moved.push(name),
                    Err(e) => {
                        failed = Some(format!("{name}: {e}"));
                        break;
                    }
                }
            }
            if let Some(why) = failed {
                for n in moved {
                    let _ = fs::rename(bdir.join(n), self.root().join(n));
                }
                self.rewrite_manifest_without(&bdir, id)?;
                out.refused
                    .push((id.clone(), format!("move failed: {why}")));
            } else {
                out.moved.push(id.clone());
            }
        }
        if created {
            if out.moved.is_empty() {
                let _ = fs::remove_dir_all(&bdir);
            } else {
                out.batch = Some(batch);
            }
        }
        Ok(out)
    }

    fn read_manifest(&self, bdir: &Path) -> Result<(Option<Header>, Vec<ManifestEntry>)> {
        let mp = bdir.join(MANIFEST);
        if is_link(&mp) {
            bail!("manifest is a link; refusing {}", bdir.display());
        }
        let text = fs::read_to_string(&mp)
            .with_context(|| format!("no manifest in {}", bdir.display()))?;
        let mut header = None;
        let mut entries = vec![];
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            if let Ok(e) = serde_json::from_str::<ManifestEntry>(line) {
                if valid_id(&e.id) {
                    entries.push(e);
                }
            } else if let Ok(h) = serde_json::from_str::<Header>(line) {
                header = Some(h);
            }
        }
        Ok((header, entries))
    }

    fn rewrite_manifest_without(&self, bdir: &Path, id: &str) -> Result<()> {
        let (header, entries) = self.read_manifest(bdir)?;
        let mut lines = vec![];
        if let Some(h) = header {
            lines.push(serde_json::to_string(&h)?);
        }
        for e in entries.iter().filter(|e| e.id != id) {
            lines.push(serde_json::to_string(e)?);
        }
        let body = lines.join("\n") + "\n";
        super::atomic_write(&bdir.join(MANIFEST), body.as_bytes())
    }

    /// Trash batches, newest first.
    pub fn list_trash(&self) -> Result<Vec<BatchInfo>> {
        let mut out = vec![];
        let rd = match fs::read_dir(self.trash_root()) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for e in rd.flatten() {
            let batch = e.file_name().to_string_lossy().to_string();
            if !valid_batch(&batch) || is_link(&e.path()) || !e.path().is_dir() {
                continue;
            }
            let Ok((header, entries)) = self.read_manifest(&e.path()) else {
                continue;
            };
            let bytes = entries
                .iter()
                .flat_map(|x| x.files.iter().map(|f| f.size))
                .sum();
            let created = header.map(|h| h.created).unwrap_or_else(Utc::now);
            out.push(BatchInfo {
                batch,
                created,
                entries,
                bytes,
            });
        }
        out.sort_by_key(|b| std::cmp::Reverse(b.created));
        Ok(out)
    }

    /// Restore by session id (prefix) or whole batch id. Occupied origins are never replaced.
    pub fn restore(&self, selector: &str) -> Result<RestoreOutcome> {
        let _lock = super::FileLock::acquire(&self.trash_root().join("session-storage"))?;
        let batches = self.list_trash()?;
        let mut targets: Vec<(&BatchInfo, ManifestEntry)> = vec![];
        if let Some(b) = batches.iter().find(|b| b.batch == selector) {
            targets.extend(b.entries.iter().map(|e| (b, e.clone())));
        } else {
            for b in &batches {
                for e in &b.entries {
                    if e.id.starts_with(selector) {
                        targets.push((b, e.clone()));
                    }
                }
            }
        }
        if targets.is_empty() {
            bail!("nothing in the trash matches {selector:?}");
        }
        let mut out = RestoreOutcome::default();
        for (b, e) in targets {
            let bdir = self.trash_root().join(&b.batch);
            // Occupied origin: any file of this session already live.
            if !self.session_files(&e.id)?.is_empty() {
                out.refused
                    .push((e.id.clone(), "a live session already has this id".into()));
                continue;
            }
            // Validate every name before touching anything.
            let bad = e.files.iter().find(|f| {
                f.name.split('.').next() != Some(e.id.as_str())
                    || f.name.contains('/')
                    || f.name.contains('\\')
                    || f.name.contains("..")
                    || !bdir.join(&f.name).is_file()
                    || is_link(&bdir.join(&f.name))
            });
            if let Some(f) = bad {
                out.refused.push((
                    e.id.clone(),
                    format!("unsafe or missing staged file {:?}", f.name),
                ));
                continue;
            }
            let mut done: Vec<&str> = vec![];
            let mut err = None;
            for f in &e.files {
                let dest = self.root().join(&f.name);
                if dest.exists() {
                    err = Some(format!("{} exists", f.name));
                    break;
                }
                match fs::rename(bdir.join(&f.name), &dest) {
                    Ok(()) => done.push(&f.name),
                    Err(x) => {
                        err = Some(format!("{}: {x}", f.name));
                        break;
                    }
                }
            }
            if let Some(why) = err {
                for n in done {
                    let _ = fs::rename(self.root().join(n), bdir.join(n));
                }
                out.refused.push((e.id.clone(), why));
                continue;
            }
            self.rewrite_manifest_without(&bdir, &e.id)?;
            let (_, left) = self.read_manifest(&bdir)?;
            if left.is_empty() {
                let _ = fs::remove_dir_all(&bdir);
            }
            out.restored.push(e.id.clone());
        }
        Ok(out)
    }

    /// Permanently remove staged files the manifest lists. `batch = None` empties every batch.
    /// Returns bytes freed. A batch with unlisted leftovers is kept (nothing unlisted is deleted).
    pub fn empty_trash(&self, batch: Option<&str>) -> Result<u64> {
        self.empty_matching(|b| batch.map(|x| x == b.batch).unwrap_or(true))
    }

    /// Empty batches older than `days`.
    pub fn empty_trash_older_than(&self, days: i64) -> Result<u64> {
        let cutoff = super::days_before(Utc::now(), days);
        self.empty_matching(|b| b.created < cutoff)
    }

    fn empty_matching(&self, pick: impl Fn(&BatchInfo) -> bool) -> Result<u64> {
        let _lock = super::FileLock::acquire(&self.trash_root().join("session-storage"))?;
        let mut freed = 0;
        for b in self.list_trash()?.into_iter().filter(|b| pick(b)) {
            let bdir = self.trash_root().join(&b.batch);
            for e in &b.entries {
                for f in &e.files {
                    if f.name.contains('/')
                        || f.name.contains('\\')
                        || f.name.contains("..")
                        || f.name.split('.').next() != Some(e.id.as_str())
                    {
                        continue;
                    }
                    let p = bdir.join(&f.name);
                    if let Ok(md) = fs::symlink_metadata(&p) {
                        if md.is_file() || md.file_type().is_symlink() {
                            freed += md.len();
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
            }
            for e in &b.entries {
                super::crewlog::purge_session(&e.id);
            }
            let _ = fs::remove_file(bdir.join(MANIFEST));
            // `remove_dir` only succeeds when empty: unlisted leftovers are kept.
            let _ = fs::remove_dir(&bdir);
        }
        Ok(freed)
    }

    /// Sessions not touched for `days`, excluding live ones and parents of live or younger
    /// sessions. Does not trash them; the caller decides (`trash`).
    pub fn prune_candidates(
        &self,
        days: i64,
        is_live: &dyn Fn(&str) -> bool,
    ) -> Result<Vec<SessionMeta>> {
        let cutoff = Utc::now() - ChronoDuration::days(days);
        let all = self.list()?;
        let protected: std::collections::HashSet<String> = all
            .iter()
            .filter(|m| m.updated >= cutoff || is_live(&m.id))
            .filter_map(|m| m.parent.clone())
            .collect();
        Ok(all
            .into_iter()
            .filter(|m| {
                m.updated < cutoff
                    && !is_live(&m.id)
                    && !protected.contains(&m.id)
                    && !self.too_young_to_reclaim(&m.id)
            })
            .collect())
    }

    /// Set the archived flag (`session_close` / `session_revive`).
    pub fn set_closed(&self, id: &str, closed: bool) -> Result<SessionMeta> {
        self.update_meta(id, |m| m.closed = closed)
    }
}

/// Short human-readable size.
pub fn human_bytes(n: u64) -> String {
    const K: f64 = 1024.0;
    let f = n as f64;
    if f < K {
        format!("{n} B")
    } else if f < K * K {
        format!("{:.1} KiB", f / K)
    } else {
        format!("{:.1} MiB", f / (K * K))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Message;

    fn mk(s: &SessionStore, text: &str) -> String {
        let m = s.create("a", "claude", Path::new("/tmp")).unwrap();
        s.append(&m.id, &[Message::user_text(text)]).unwrap();
        fs::write(s.root().join(format!("{}.ledger.jsonl", m.id)), "{}\n").unwrap();
        m.id
    }
    fn nolive(_: &str) -> bool {
        false
    }

    #[test]
    fn trash_restore_roundtrip_with_sidecars() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let a = mk(&s, "alpha");
        let b = mk(&s, "beta");
        let out = s.trash(std::slice::from_ref(&a), &nolive).unwrap();
        assert_eq!(out.moved, vec![a.clone()]);
        assert!(s.list().unwrap().iter().all(|m| m.id != a));
        assert!(!d.path().join(format!("{a}.ledger.jsonl")).exists());
        let t = s.list_trash().unwrap();
        assert_eq!(t.len(), 1);
        assert!(t[0].entries[0].files.len() >= 3);
        assert!(t[0].bytes > 0);
        // Restore by prefix.
        let r = s.restore(&a[..5]).unwrap();
        assert_eq!(r.restored, vec![a.clone()]);
        assert!(s.meta(&a).is_ok());
        assert_eq!(s.load(&a).unwrap().len(), 1);
        assert!(d.path().join(format!("{a}.ledger.jsonl")).exists());
        assert!(s.list_trash().unwrap().is_empty());
        assert!(s.meta(&b).is_ok());
    }

    #[test]
    fn recent_sessions_are_never_reclaimed() {
        let d = tempfile::tempdir().unwrap();
        let s =
            SessionStore::new(d.path()).with_min_reclaim_age(std::time::Duration::from_secs(3600));
        let a = mk(&s, "fresh");
        let out = s.trash(std::slice::from_ref(&a), &nolive).unwrap();
        assert!(out.moved.is_empty());
        assert!(
            out.refused[0].1.contains("minimum reclaim age"),
            "{:?}",
            out.refused
        );
        assert!(s.prune_candidates(0, &nolive).unwrap().is_empty());
        assert!(s.meta(&a).is_ok());
    }

    #[test]
    fn live_refused_and_restore_never_replaces() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let a = mk(&s, "alpha");
        let live = a.clone();
        let out = s.trash(std::slice::from_ref(&a), &|id| id == live).unwrap();
        assert!(out.moved.is_empty() && out.refused.len() == 1);
        assert!(out.batch.is_none());
        assert!(s.list_trash().unwrap().is_empty());

        s.trash(std::slice::from_ref(&a), &nolive).unwrap();
        // Occupy the origin.
        fs::write(d.path().join(format!("{a}.meta.json")), "{}").unwrap();
        let r = s.restore(&a).unwrap();
        assert!(r.restored.is_empty());
        assert_eq!(r.refused.len(), 1);
        assert_eq!(s.list_trash().unwrap().len(), 1);
    }

    #[test]
    fn empty_removes_only_listed_files() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let a = mk(&s, "alpha");
        let out = s.trash(std::slice::from_ref(&a), &nolive).unwrap();
        let bdir = d.path().join(TRASH_DIR).join(out.batch.unwrap());
        fs::write(bdir.join("stranger.txt"), "x").unwrap();
        let freed = s.empty_trash(None).unwrap();
        assert!(freed > 0);
        assert!(bdir.join("stranger.txt").exists(), "unlisted file kept");
        assert!(!bdir.join(format!("{a}.jsonl")).exists());
    }

    #[test]
    fn hostile_manifest_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let a = mk(&s, "alpha");
        let out = s.trash(std::slice::from_ref(&a), &nolive).unwrap();
        let bdir = d.path().join(TRASH_DIR).join(out.batch.unwrap());
        // Rewrite the manifest to point at a path-escaping name.
        let e = ManifestEntry {
            id: a.clone(),
            title: String::new(),
            files: vec![StagedFile {
                name: format!("{a}.x/../../evil"),
                size: 1,
            }],
            trashed: Utc::now(),
        };
        fs::write(
            bdir.join(MANIFEST),
            serde_json::to_string(&e).unwrap() + "\n",
        )
        .unwrap();
        let r = s.restore(&a).unwrap();
        assert!(r.restored.is_empty());
        assert_eq!(r.refused.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn linked_manifest_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let a = mk(&s, "alpha");
        let out = s.trash(&[a], &nolive).unwrap();
        let bdir = d.path().join(TRASH_DIR).join(out.batch.unwrap());
        let real = d.path().join("elsewhere");
        fs::rename(bdir.join(MANIFEST), &real).unwrap();
        std::os::unix::fs::symlink(&real, bdir.join(MANIFEST)).unwrap();
        assert!(s.list_trash().unwrap().is_empty());
        assert_eq!(s.empty_trash(None).unwrap(), 0);
    }

    #[test]
    fn inventory_prune_and_close() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let old = mk(&s, "old");
        let young = mk(&s, "young");
        s.update_meta(&old, |m| m.updated = Utc::now() - ChronoDuration::days(40))
            .unwrap();
        // update_meta bumps `updated`; force the old stamp directly.
        let mut m = s.meta(&old).unwrap();
        m.updated = Utc::now() - ChronoDuration::days(40);
        s.save_meta(&m).unwrap();
        let inv = s.inventory(&|id| id == young).unwrap();
        assert_eq!(inv.len(), 2);
        assert!(inv.iter().find(|r| r.meta.id == young).unwrap().live);
        assert!(inv.iter().all(|r| r.bytes > 0 && r.messages == 1));
        let c = s.prune_candidates(30, &nolive).unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].id, old);
        // A parent of a young child is protected.
        let mut y = s.meta(&young).unwrap();
        y.parent = Some(old.clone());
        s.save_meta(&y).unwrap();
        assert!(s.prune_candidates(30, &nolive).unwrap().is_empty());
        assert!(s.set_closed(&old, true).unwrap().closed);
        assert!(!s.set_closed(&old, false).unwrap().closed);
        assert_eq!(human_bytes(2048), "2.0 KiB");
    }
}
