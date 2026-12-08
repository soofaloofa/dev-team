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
    /// Folder path (`a/b/c`) the session is filed under; `session_create` inherits the creator's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Explicit model pin for this session. `None` or `"auto"` = unpinned (the `model.route`
    /// decision point may pick a model per message).
    #[serde(default)]
    pub model_pin: Option<String>,
    /// `incognito` or `temporary`: nothing from this session is consolidated or summarized.
    #[serde(default)]
    pub memory_mode: Option<String>,
    /// Per-session reasoning effort pin (`/effort`): low | medium | high | max | off.
    #[serde(default)]
    pub effort: Option<String>,
    /// Deferred tools this session loaded through `tool_search` (sorted); advertised from the
    /// next turn on so the tools array stays stable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loaded_tools: Vec<String>,
}

/// Normalise a folder path: `a/b/c` segments of `[A-Za-z0-9 _.-]`, no `..`, at most 8 deep and 200
/// chars. Empty = unfiled (`None`).
pub fn clean_folder(f: &str) -> Result<Option<String>> {
    let segs: Vec<&str> = f
        .split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if segs.is_empty() {
        return Ok(None);
    }
    let ok = segs.len() <= 8
        && segs.iter().all(|s| {
            *s != ".."
                && *s != "."
                && s.chars().count() <= 64
                && s.chars()
                    .all(|c| c.is_alphanumeric() || " _.-{}".contains(c))
        });
    if !ok {
        anyhow::bail!("invalid folder `{f}`: up to 8 segments of letters, digits, space, _ . -");
    }
    let j = segs.join("/");
    if j.chars().count() > 200 {
        anyhow::bail!("folder path is over 200 characters");
    }
    Ok(Some(j))
}

/// Normalise a tag: lowercase `[a-z0-9_.:-]`, 1-32 chars.
pub fn clean_tag(t: &str) -> Result<String> {
    let t = t.trim().to_lowercase();
    if t.is_empty()
        || t.chars().count() > 32
        || !t
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.:-".contains(c))
    {
        anyhow::bail!("invalid tag `{t}`: 1-32 chars of a-z 0-9 _ . : -");
    }
    Ok(t)
}

impl SessionMeta {
    /// True when filed under `folder` or one of its subfolders.
    pub fn in_folder(&self, folder: &str) -> bool {
        self.folder
            .as_deref()
            .map(|f| f == folder || f.starts_with(&format!("{folder}/")))
            .unwrap_or(false)
    }

    /// True when the session opted out of persistence-derived artifacts (summary, consolidation).
    pub fn memory_off(&self) -> bool {
        matches!(self.memory_mode.as_deref(), Some("incognito" | "temporary"))
    }
}

/// A transcript past this size is rotated on append.
pub const ROTATE_BYTES: u64 = 10 * 1024 * 1024;
/// Messages kept in the live transcript after rotation.
pub const KEEP_LAST_MESSAGES: usize = 200;

/// Extra redaction regexes from the governance policy (add-only). Invalid patterns are skipped.
fn policy_patterns() -> Vec<regex::Regex> {
    crate::governance::effective()
        .redact_patterns()
        .iter()
        .filter_map(|p| regex::Regex::new(p).ok())
        .collect()
}

fn scrub(t: &str, extra: &[regex::Regex]) -> String {
    let mut s = crate::redact::redact(t);
    for re in extra {
        s = re.replace_all(&s, "[REDACTED: policy]").into_owned();
    }
    s
}

fn scrub_value(v: &serde_json::Value, extra: &[regex::Regex]) -> serde_json::Value {
    let v = crate::redact::redact_value(v);
    if extra.is_empty() {
        return v;
    }
    match v {
        serde_json::Value::String(s) => serde_json::Value::String(scrub(&s, extra)),
        serde_json::Value::Array(a) => {
            serde_json::Value::Array(a.iter().map(|x| scrub_value(x, extra)).collect())
        }
        serde_json::Value::Object(o) => serde_json::Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), scrub_value(x, extra)))
                .collect(),
        ),
        o => o,
    }
}

/// Write-boundary redaction: irreversible, structure (roles, tool_use ids/names) untouched.
pub fn redact_message(m: &Message, extra: &[regex::Regex]) -> Message {
    use crate::types::Block;
    Message {
        role: m.role,
        content: m
            .content
            .iter()
            .map(|b| match b {
                Block::Text { text } => Block::Text {
                    text: scrub(text, extra),
                },
                Block::Harness { text } => Block::Harness { text: text.clone() },
                Block::ToolUse { id, name, input } => Block::ToolUse {
                    id: id.clone(),
                    name: name.clone(),
                    input: scrub_value(input, extra),
                },
                Block::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => Block::ToolResult {
                    tool_use_id: tool_use_id.clone(),
                    content: scrub(content, extra),
                    is_error: *is_error,
                },
            })
            .collect(),
    }
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    root: PathBuf,
    /// Hard floor: a session whose newest file is younger than this is never trashed or pruned.
    min_reclaim_age: std::time::Duration,
}

/// Default floor for the real store (`SessionStore::default_location`).
pub const MIN_RECLAIM_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

impl SessionStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            min_reclaim_age: std::time::Duration::ZERO,
        }
    }
    /// Store at `paths::sessions_dir()` with the one-day reclaim floor.
    pub fn default_location() -> Self {
        Self::new(crate::paths::sessions_dir()).with_min_reclaim_age(MIN_RECLAIM_AGE)
    }
    pub fn with_min_reclaim_age(mut self, d: std::time::Duration) -> Self {
        self.min_reclaim_age = d;
        self
    }
    pub fn min_reclaim_age(&self) -> std::time::Duration {
        self.min_reclaim_age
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
            cwd: cwd.to_path_buf(),
            title: String::new(),
            created: now,
            updated: now,
            parent: None,
            created_by: None,
            closed: false,
            note: None,
            folder: None,
            tags: vec![],
            model_pin: None,
            memory_mode: None,
            effort: None,
            loaded_tools: vec![],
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
        let extra = policy_patterns();
        let msgs: Vec<Message> = msgs.iter().map(|m| redact_message(m, &extra)).collect();
        let msgs = &msgs[..];
        for m in msgs {
            append_line(&self.transcript(id), &serde_json::to_string(m)?)?;
        }
        if fs::metadata(self.transcript(id))
            .map(|m| m.len())
            .unwrap_or(0)
            > ROTATE_BYTES
        {
            // Fail-closed: a failed archive write leaves the transcript untouched.
            if let Err(e) = self.rotate(id, KEEP_LAST_MESSAGES) {
                tracing::warn!("session {id}: transcript rotation skipped: {e:#}");
            }
        }
        if let Ok(()) = self.meta(id).map(|_| ()) {
            let first = msgs
                .iter()
                .find(|m| m.role == crate::types::Role::User)
                .map(|m| m.text())
                .filter(|t| !t.trim().is_empty());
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

    /// Replace the whole transcript (used by compaction). Lines the new content drops are first
    /// written to `archive/`; if that fails the transcript is left as it was.
    pub fn replace(&self, id: &str, msgs: &[Message]) -> Result<()> {
        Self::check_id(id)?;
        let _g = FileLock::acquire(&self.transcript(id))?;
        let extra = policy_patterns();
        let msgs: Vec<Message> = msgs.iter().map(|m| redact_message(m, &extra)).collect();
        let keep: std::collections::HashSet<String> = msgs
            .iter()
            .filter_map(|m| serde_json::to_string(m).ok())
            .collect();
        let old = fs::read_to_string(self.transcript(id)).unwrap_or_default();
        let dropped: Vec<&str> = old
            .lines()
            .filter(|l| !l.trim().is_empty() && !keep.contains(*l))
            .collect();
        if !dropped.is_empty() {
            self.archive_lines(id, &dropped)?;
        }
        super::write_jsonl(&self.transcript(id), &msgs)
    }

    fn archive_dir(&self) -> PathBuf {
        self.root.join("archive")
    }

    /// Delete archive segments whose mtime is older than `days` (negative = keep everything).
    /// Returns the number removed.
    pub fn cleanup_old_archives(&self, days: i64) -> Result<usize> {
        self.cleanup_old_archives_at(days, std::time::SystemTime::now())
    }

    pub fn cleanup_old_archives_at(&self, days: i64, now: std::time::SystemTime) -> Result<usize> {
        if days < 0 {
            return Ok(0);
        }
        let cutoff = now
            .checked_sub(std::time::Duration::from_secs(days as u64 * 86_400))
            .unwrap_or(std::time::UNIX_EPOCH);
        let mut n = 0;
        for e in fs::read_dir(self.archive_dir())
            .into_iter()
            .flatten()
            .flatten()
        {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                continue;
            }
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .map(|t| t < cutoff)
                .unwrap_or(false);
            if old && fs::remove_file(&p).is_ok() {
                n += 1;
            }
        }
        Ok(n)
    }

    /// Segments moved out of `<id>.jsonl` by rotation or compaction, oldest first.
    pub fn archives(&self, id: &str) -> Vec<PathBuf> {
        let prefix = format!("{id}__");
        let mut v: Vec<PathBuf> = fs::read_dir(self.archive_dir())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().starts_with(&prefix))
                    .unwrap_or(false)
            })
            .collect();
        v.sort_by_key(|p| p.file_stem().map(|s| s.to_os_string()));
        v
    }

    /// Write `lines` to `archive/<id>__<YYYYMMDD-HHMMSS>.jsonl` (exclusive create, fsync).
    fn archive_lines(&self, id: &str, lines: &[&str]) -> Result<PathBuf> {
        use std::io::Write;
        let dir = self.archive_dir();
        fs::create_dir_all(&dir)?;
        let stamp = Utc::now().format("%Y%m%d-%H%M%S");
        let mut path = dir.join(format!("{id}__{stamp}.jsonl"));
        let mut n = 1;
        while path.exists() {
            path = dir.join(format!("{id}__{stamp}-{n}.jsonl"));
            n += 1;
        }
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("create archive {}", path.display()))?;
        for l in lines {
            writeln!(f, "{l}")?;
        }
        f.sync_all()?;
        Ok(path)
    }

    /// Keep only the last `keep` messages in the transcript (starting at a plain user message so
    /// no tool result is orphaned); the rest go to the archive first.
    pub fn rotate(&self, id: &str, keep: usize) -> Result<usize> {
        Self::check_id(id)?;
        let _g = FileLock::acquire(&self.transcript(id))?;
        let text = fs::read_to_string(self.transcript(id))?;
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        if lines.len() <= keep {
            return Ok(0);
        }
        let mut cut = lines.len() - keep;
        let starts_clean = |l: &str| {
            serde_json::from_str::<Message>(l)
                .map(|m| {
                    m.role == crate::types::Role::User
                        && !m
                            .content
                            .iter()
                            .any(|b| matches!(b, crate::types::Block::ToolResult { .. }))
                })
                .unwrap_or(false)
        };
        while cut < lines.len() && !starts_clean(lines[cut]) {
            cut += 1;
        }
        if cut == 0 || cut >= lines.len() {
            return Ok(0);
        }
        self.archive_lines(id, &lines[..cut])?;
        let mut out = lines[cut..].join("\n");
        out.push('\n');
        atomic_write(&self.transcript(id), out.as_bytes())?;
        Ok(cut)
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
        super::crewlog::purge_session(id);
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
    fn folders_and_tags_are_validated_and_filter() {
        assert_eq!(
            clean_folder(" a / b//c ").unwrap().as_deref(),
            Some("a/b/c")
        );
        assert_eq!(clean_folder("  / ").unwrap(), None);
        for bad in [
            "../x",
            "a/../b",
            "a/./b",
            "a/b\u{0}",
            "x;rm",
            &"d/".repeat(9),
        ] {
            assert!(clean_folder(bad).is_err(), "{bad}");
        }
        assert_eq!(clean_tag(" Bug-Fix ").unwrap(), "bug-fix");
        assert!(clean_tag("has space").is_err() && clean_tag("").is_err());
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let a = s.create("dev-team", "mock", Path::new("/tmp")).unwrap();
        let b = s.create("dev-team", "mock", Path::new("/tmp")).unwrap();
        s.update_meta(&a.id, |m| {
            m.folder = Some("pipeline-x/workers".into());
            m.tags = vec!["urgent".into()];
        })
        .unwrap();
        let all = s.list().unwrap();
        let in_pipe: Vec<_> = all.iter().filter(|m| m.in_folder("pipeline-x")).collect();
        assert_eq!(in_pipe.len(), 1);
        assert_eq!(in_pipe[0].id, a.id);
        assert!(!s.meta(&b.id).unwrap().in_folder("pipeline-x"));
        assert!(
            !all.iter().any(|m| m.in_folder("pipeline")),
            "prefix is not a subfolder"
        );
        // Unfiled sessions serialize without the fields (old readers unaffected).
        let raw = std::fs::read_to_string(d.path().join(format!("{}.meta.json", b.id))).unwrap();
        assert!(!raw.contains("folder") && !raw.contains("tags"));
    }

    #[test]
    fn roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let m = s
            .create("dev-team", "bedrock", Path::new("/tmp/x"))
            .unwrap();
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
            .update_meta(&m.id, |x| x.title = "hello world".into())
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
    fn append_redacts_credentials_at_write_boundary() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let m = s.create("a", "b", Path::new("/")).unwrap();
        let key = "sk-abcdefghijklmnopqrstuvwxyz0123";
        let tool = Message {
            role: crate::types::Role::Assistant,
            content: vec![crate::types::Block::ToolUse {
                id: "tu_1".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "echo AKIAABCDEFGHIJKLMNOP"}),
            }],
        };
        let res = Message {
            role: crate::types::Role::User,
            content: vec![crate::types::Block::ToolResult {
                tool_use_id: "tu_1".into(),
                content: "Authorization: Bearer abcdefghijklmnop1234567890".into(),
                is_error: false,
            }],
        };
        s.append(
            &m.id,
            &[Message::user_text(format!("my key {key}")), tool, res],
        )
        .unwrap();
        let raw = std::fs::read_to_string(d.path().join(format!("{}.jsonl", m.id))).unwrap();
        assert!(!raw.contains(key) && !raw.contains("AKIAABCDEFGHIJKLMNOP"));
        assert!(!raw.contains("abcdefghijklmnop1234567890"));
        assert!(raw.contains("tu_1") && raw.contains("\"bash\""));
        assert!(!s.meta(&m.id).unwrap().title.contains(key));
        // idempotent: redacting already-redacted rows changes nothing
        let h = s.load(&m.id).unwrap();
        assert_eq!(redact_message(&h[0], &[]), h[0]);
    }
    #[test]
    fn old_archives_are_swept() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let m = s.create("a", "b", Path::new("/")).unwrap();
        let msgs: Vec<Message> = (0..40)
            .map(|i| Message::user_text(format!("q{i}")))
            .collect();
        s.append(&m.id, &msgs).unwrap();
        s.rotate(&m.id, 10).unwrap();
        assert_eq!(s.archives(&m.id).len(), 1);
        assert_eq!(s.cleanup_old_archives(30).unwrap(), 0); // fresh
        assert_eq!(s.cleanup_old_archives(-1).unwrap(), 0); // disabled
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(31 * 86_400);
        assert_eq!(s.cleanup_old_archives_at(-1, later).unwrap(), 0);
        assert_eq!(s.cleanup_old_archives_at(30, later).unwrap(), 1);
        assert!(s.archives(&m.id).is_empty());
    }

    #[test]
    fn rotate_and_replace_archive_dropped_lines() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path());
        let m = s.create("a", "b", Path::new("/")).unwrap();
        let mut msgs = vec![];
        for i in 0..30 {
            msgs.push(Message::user_text(format!("q{i}")));
            msgs.push(Message::assistant_text(format!("a{i}")));
        }
        s.append(&m.id, &msgs).unwrap();
        let n = s.rotate(&m.id, 10).unwrap();
        assert_eq!(n, 50);
        let h = s.load(&m.id).unwrap();
        assert_eq!(h.len(), 10);
        assert_eq!(h[0].text(), "q25");
        let arch = s.archives(&m.id);
        assert_eq!(arch.len(), 1);
        assert_eq!(fs::read_to_string(&arch[0]).unwrap().lines().count(), 50);
        // compaction rewrite archives what it drops
        s.replace(&m.id, &h[..2]).unwrap();
        assert_eq!(s.load(&m.id).unwrap().len(), 2);
        let arch = s.archives(&m.id);
        assert_eq!(arch.len(), 2);
        assert_eq!(fs::read_to_string(&arch[1]).unwrap().lines().count(), 8);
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
