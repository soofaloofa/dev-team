//! Session transcripts: `<id>.jsonl` (one Message per line) + `<id>.meta.json`.
use super::{append_line, atomic_write, FileLock};
use crate::types::Message;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionMeta {
    pub id: String,
    pub agent: String,
    pub backend: String,
    #[serde(default)]
    pub backend_session_id: Option<String>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub title: String,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    /// Parent session id for subagent runs.
    #[serde(default)]
    pub parent: Option<String>,
    /// Session that created this one through `session_create` / `session_fork` (the creator fence).
    #[serde(default)]
    pub created_by: Option<String>,
    /// Archived by `session_close`; hidden from the live roster, revivable.
    #[serde(default)]
    pub closed: bool,
    /// Note left by `session_set_note` (shown to the session on its next turn).
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    root: PathBuf,
}

impl SessionStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    /// Store at `paths::sessions_dir()`.
    pub fn default_location() -> Self {
        Self::new(crate::paths::sessions_dir())
    }
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn check_id(id: &str) -> Result<()> {
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("invalid session id: {id:?}");
        }
        Ok(())
    }
    fn transcript(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.jsonl"))
    }
    fn meta_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.meta.json"))
    }

    pub fn create(&self, agent: &str, backend: &str, cwd: &Path) -> Result<SessionMeta> {
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let now = Utc::now();
        let m = SessionMeta {
            id,
            agent: agent.into(),
            backend: backend.into(),
            backend_session_id: None,
            cwd: cwd.to_path_buf(),
            title: String::new(),
            created: now,
            updated: now,
            parent: None,
            created_by: None,
            closed: false,
            note: None,
        };
        self.save_meta(&m)?;
        Ok(m)
    }

    pub fn save_meta(&self, m: &SessionMeta) -> Result<()> {
        Self::check_id(&m.id)?;
        atomic_write(&self.meta_path(&m.id), &serde_json::to_vec_pretty(m)?)
    }

    pub fn meta(&self, id: &str) -> Result<SessionMeta> {
        Self::check_id(id)?;
        let s = fs::read_to_string(self.meta_path(id))
            .with_context(|| format!("session {id} not found"))?;
        Ok(serde_json::from_str(&s)?)
    }

    /// Read-modify-write meta under lock; bumps `updated`.
    pub fn update_meta(&self, id: &str, f: impl FnOnce(&mut SessionMeta)) -> Result<SessionMeta> {
        Self::check_id(id)?;
        let _g = FileLock::acquire(&self.meta_path(id))?;
        let mut m = self.meta(id)?;
        f(&mut m);
        m.updated = Utc::now();
        self.save_meta(&m)?;
        Ok(m)
    }

    pub fn append(&self, id: &str, msgs: &[Message]) -> Result<()> {
        Self::check_id(id)?;
        for m in msgs {
            append_line(&self.transcript(id), &serde_json::to_string(m)?)?;
        }
        if let Ok(()) = self.meta(id).map(|_| ()) {
            let first = msgs
                .iter()
                .find(|m| m.role == crate::types::Role::User)
                .map(|m| m.text());
            self.update_meta(id, |meta| {
                if meta.title.is_empty() {
                    if let Some(t) = first {
                        meta.title = t
                            .trim()
                            .chars()
                            .take(60)
                            .collect::<String>()
                            .replace('\n', " ");
                    }
                }
            })?;
        }
        Ok(())
    }

    pub fn load(&self, id: &str) -> Result<Vec<Message>> {
        Self::check_id(id)?;
        super::read_jsonl(&self.transcript(id))
    }

    /// Replace the whole transcript (used by compaction).
    pub fn replace(&self, id: &str, msgs: &[Message]) -> Result<()> {
        Self::check_id(id)?;
        let _g = FileLock::acquire(&self.transcript(id))?;
        super::write_jsonl(&self.transcript(id), msgs)
    }

    /// All sessions, most recently updated first.
    pub fn list(&self) -> Result<Vec<SessionMeta>> {
        let mut out = vec![];
        let rd = match fs::read_dir(&self.root) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(id) = name.strip_suffix(".meta.json") {
                if let Ok(m) = self.meta(id) {
                    out.push(m);
                }
            }
        }
        out.sort_by_key(|a| std::cmp::Reverse(a.updated));
        Ok(out)
    }

    pub fn latest_for_cwd(&self, cwd: &Path) -> Result<Option<SessionMeta>> {
        Ok(self
            .list()?
            .into_iter()
            .find(|m| m.cwd == cwd && m.parent.is_none()))
    }

    /// Resolve a unique id prefix.
    pub fn resolve(&self, prefix: &str) -> Result<String> {
        let c: Vec<_> = self
            .list()?
            .into_iter()
            .filter(|m| m.id.starts_with(prefix))
            .collect();
        match c.len() {
            1 => Ok(c[0].id.clone()),
            0 => bail!("no session matches {prefix:?}"),
            _ => bail!("ambiguous session prefix {prefix:?}"),
        }
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        Self::check_id(id)?;
        // transcript, meta, and sidecars (work ledger, summary, consolidation marker)
        let mut paths = vec![self.transcript(id), self.meta_path(id)];
        for ext in ["ledger.jsonl", "summary.json", "consolidated.json"] {
            paths.push(self.root.join(format!("{id}.{ext}")));
        }
        for p in paths {
            match fs::remove_file(p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Case-insensitive substring search over transcripts. Returns (session, snippet).
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<(SessionMeta, String)>> {
        let q = query.to_lowercase();
        let mut out = vec![];
        for m in self.list()? {
            for msg in self.load(&m.id)? {
                let t = msg.text();
                if let Some(pos) = t.to_lowercase().find(&q) {
                    let start = t
                        .char_indices()
                        .map(|(i, _)| i)
                        .rfind(|&i| i <= pos.saturating_sub(40))
                        .unwrap_or(0);
                    let snip: String = t[start..].chars().take(120 + q.len()).collect();
                    out.push((m.clone(), snip.replace('\n', " ")));
                    break;
                }
            }
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let m = s.create("dev-team", "claude", Path::new("/tmp/x")).unwrap();
        s.append(
            &m.id,
            &[
                Message::user_text("hello world"),
                Message::assistant_text("hi there"),
            ],
        )
        .unwrap();
        let h = s.load(&m.id).unwrap();
        assert_eq!(h.len(), 2);
        let m2 = s
            .update_meta(&m.id, |x| x.backend_session_id = Some("abc".into()))
            .unwrap();
        assert_eq!(m2.title, "hello world");
        assert_eq!(s.list().unwrap().len(), 1);
        assert_eq!(
            s.latest_for_cwd(Path::new("/tmp/x")).unwrap().unwrap().id,
            m.id
        );
        assert_eq!(s.resolve(&m.id[..4]).unwrap(), m.id);
        assert_eq!(s.search("THERE", 5).unwrap().len(), 1);
        s.replace(&m.id, &h[..1]).unwrap();
        assert_eq!(s.load(&m.id).unwrap().len(), 1);
        s.remove(&m.id).unwrap();
        assert!(s.list().unwrap().is_empty());
        assert!(s.meta("../x").is_err());
    }
    #[test]
    fn concurrent_appends() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let m = s.create("a", "b", Path::new("/")).unwrap();
        let hs: Vec<_> = (0..8)
            .map(|i| {
                let s = s.clone();
                let id = m.id.clone();
                std::thread::spawn(move || {
                    for j in 0..10 {
                        s.append(&id, &[Message::user_text(format!("{i}-{j}"))])
                            .unwrap();
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(s.load(&m.id).unwrap().len(), 80);
    }
}
