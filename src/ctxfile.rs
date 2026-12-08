//! The model-editable context file: `<home>/scratch/ctx/<session>/context.json`.
//!
//! The loop writes the session's message history here after every iteration. The model may edit
//! it with its ordinary file tools (shrink, summarize, drop what it no longer needs); the loop
//! hashes the file and, when it changed, validates and adopts the edit. Bodies over `BIG` chars
//! are written as a stub that names a side file holding the full text; a stub left untouched is
//! restored to the full text on reload. An invalid edit is ignored and the file is rewritten from
//! the last good history.
use crate::types::{Block, Message, Role};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// Bodies longer than this many chars are written to the file as a stub.
const BIG: usize = 4000;
const HEAD: usize = 200;
const ABOUT: &str =
    "Your conversation so far. The harness rewrites this file every turn and reloads it \
    when you change it. Edit or delete messages to keep the context small; roles must alternate \
    user/assistant, each tool_use needs its tool_result right after, and the last message must \
    be from the user. An elided body keeps all its text while its marker line stays unchanged.";

/// `<home>/scratch/ctx/<session>/`, the session id made filename-safe.
pub fn dir(home: &Path, session: &str) -> PathBuf {
    home.join("scratch/ctx").join(safe_name(session))
}

pub fn file(home: &Path, session: &str) -> PathBuf {
    dir(home, session).join("context.json")
}

/// The system-prompt section that tells the model about its context file.
pub fn prompt_section(path: &Path) -> String {
    format!(
        "\n# Context file\n{}\nYour conversation so far, as JSON. The harness rewrites it every turn and \
reloads it if you change it (edit_file, write_file or bash). Keeping it small and focused is your job: \
summarize or delete what you no longer need. The meter line shows the context size. Roles must \
alternate, each tool_use keeps its tool_result, and the last message stays from the user; an \
invalid edit is ignored. Read-only sessions cannot edit it.\n",
        path.display()
    )
}

/// A session id reduced to `[A-Za-z0-9_-]` (shared with the bash spill directory).
pub fn safe_name(session: &str) -> String {
    session
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Write through a 0600 temp file and rename, so a reader never sees half a file.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp{}", uuid::Uuid::new_v4().simple()));
    let mut f = crate::filemode::create_private(&tmp)?;
    f.write_all(data)?;
    drop(f);
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// A real directory, or nothing there yet (not a symlink, not a file).
fn is_plain_dir_or_absent(p: &Path) -> bool {
    match std::fs::symlink_metadata(p) {
        Ok(m) => m.is_dir(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

fn is_regular(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

/// Remove body files the current file no longer names (regular files only).
fn sweep_bodies(dir: &Path, used: &HashSet<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        if e.file_type().is_ok_and(|t| t.is_file())
            && !used.contains(e.file_name().to_string_lossy().as_ref())
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn redact_block(b: &Block) -> Block {
    use crate::redact::{redact, redact_value};
    match b {
        Block::Text { text } => Block::Text { text: redact(text) },
        Block::Harness { text } => Block::Harness { text: redact(text) },
        Block::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => Block::ToolResult {
            tool_use_id: tool_use_id.clone(),
            content: redact(content),
            is_error: *is_error,
        },
        Block::ToolUse { id, name, input } => Block::ToolUse {
            id: id.clone(),
            name: name.clone(),
            input: redact_value(input),
        },
    }
}

fn hash_of(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// What a reload found.
#[derive(Debug, PartialEq)]
pub enum Reload {
    /// The file is as the loop wrote it.
    Unchanged,
    /// An edit was adopted; the note is for the model.
    Adopted(String),
    /// An edit was invalid and ignored; the note says why.
    Rejected(String),
}

pub struct CtxFile {
    path: PathBuf,
    /// Hash of the file as last written or last read.
    hash: u64,
    /// Length of the history at the last save; later items are the tail kept across an edit.
    saved_len: usize,
    /// Stub text -> full text, for the stubs in the last save.
    stubs: HashMap<String, String>,
    /// The history before an adopted edit, until an API call succeeds with the edit.
    last_good: Option<Vec<Message>>,
    /// Set after a failed write: the file is no longer trusted.
    broken: bool,
}

impl CtxFile {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            hash: 0,
            saved_len: 0,
            stubs: HashMap::new(),
            last_good: None,
            broken: false,
        }
    }

    /// Write `history` to the file (0600, atomic). Text is redacted as the session store does.
    /// Nothing is written when the file already holds exactly this text.
    pub fn save(&mut self, history: &[Message]) {
        if self.broken {
            return;
        }
        let Some(dir) = self.path.parent().map(Path::to_path_buf) else {
            self.broken = true;
            return;
        };
        // A symlinked dir would send the harness's writes (and chmod) somewhere else.
        if !is_plain_dir_or_absent(&dir) || crate::filemode::ensure_private_dir(&dir).is_err() {
            self.broken = true;
            return;
        }
        let bodies = dir.join("bodies");
        let bodies = is_plain_dir_or_absent(&bodies).then_some(bodies);
        let mut stubs = HashMap::new();
        let mut used = HashSet::new();
        let msgs: Vec<Message> = history
            .iter()
            .map(|m| Message {
                role: m.role,
                content: m
                    .content
                    .iter()
                    .map(|b| stub_block(&redact_block(b), bodies.as_deref(), &mut stubs, &mut used))
                    .collect(),
            })
            .collect();
        let text = serde_json::to_string_pretty(&serde_json::json!({
            "about": ABOUT,
            "messages": msgs,
        }))
        .unwrap_or_default();
        let h = hash_of(&text);
        let on_disk = h == self.hash && is_regular(&self.path);
        if !on_disk && write_private(&self.path, text.as_bytes()).is_err() {
            self.broken = true;
            return;
        }
        self.hash = h;
        self.saved_len = history.len();
        self.stubs = stubs;
        if let Some(b) = bodies {
            sweep_bodies(&b, &used);
        }
    }

    /// Reload the file. An edit that validates replaces `history`, keeping what the loop added
    /// since the last save at the tail.
    pub fn check(&mut self, history: &mut Vec<Message>) -> Reload {
        if self.broken {
            return Reload::Unchanged;
        }
        // Never follow a link the model may have put here: it could name another session's file.
        match std::fs::symlink_metadata(&self.path) {
            Ok(m) if m.is_file() => {}
            Ok(_) => {
                self.hash = 0;
                return Reload::Rejected(rejected("the context file is not a regular file"));
            }
            Err(_) => return Reload::Unchanged,
        }
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Reload::Unchanged;
        };
        let h = hash_of(&text);
        if h == self.hash {
            return Reload::Unchanged;
        }
        self.hash = h;
        let mut edited = match self.parse(&text) {
            Ok(m) => m,
            Err(why) => return Reload::Rejected(rejected(&why)),
        };
        edited.extend(history.get(self.saved_len..).unwrap_or_default().to_vec());
        if let Err(why) = validate(&edited) {
            return Reload::Rejected(rejected(&why));
        }
        if edited == *history {
            return Reload::Unchanged;
        }
        let before = crate::usage::estimate_tokens("", history);
        let after = crate::usage::estimate_tokens("", &edited);
        if self.last_good.is_none() {
            self.last_good = Some(history.clone());
        }
        *history = edited;
        // The file now holds the edit: later items are the ones added after it.
        self.saved_len = history.len();
        Reload::Adopted(format!(
            "[harness] context file edited: {before}\u{2192}{after} tokens"
        ))
    }

    /// An API call succeeded with the history in force: the edit is good.
    pub fn succeeded(&mut self) {
        self.last_good = None;
    }

    /// The API rejected the request (HTTP 400) while an edit was pending: go back to the history
    /// before it. `None` when no edit was pending.
    pub fn revert(&mut self, history: &mut Vec<Message>) -> Option<String> {
        let good = self.last_good.take()?;
        *history = good;
        Some(
            "[harness] the model API rejected the request (HTTP 400) after the context file edit; \
             the edit was reverted to the last accepted context."
                .into(),
        )
    }

    fn parse(&self, text: &str) -> Result<Vec<Message>, String> {
        let v: serde_json::Value =
            serde_json::from_str(text).map_err(|e| format!("not JSON ({e})"))?;
        let arr = v.get("messages").unwrap_or(&v).clone();
        let mut msgs: Vec<Message> = serde_json::from_value(arr)
            .map_err(|e| format!("messages do not match the schema ({e})"))?;
        for m in &mut msgs {
            for b in &mut m.content {
                match b {
                    Block::Text { text } | Block::Harness { text } => self.restore(text),
                    Block::ToolResult { content, .. } => self.restore(content),
                    Block::ToolUse { .. } => {}
                }
            }
        }
        Ok(msgs)
    }

    fn restore(&self, s: &mut String) {
        if let Some(full) = self.stubs.get(s.as_str()) {
            *s = full.clone();
        }
    }
}

fn rejected(why: &str) -> String {
    format!(
        "[harness] context file edit ignored: {why}. The file was rewritten from the current context."
    )
}

fn stub_block(
    b: &Block,
    bodies: Option<&Path>,
    stubs: &mut HashMap<String, String>,
    used: &mut HashSet<String>,
) -> Block {
    let mut stub = |s: &str| -> String {
        if s.chars().count() <= BIG {
            return s.to_string();
        }
        let id = format!("{:016x}", hash_of(s));
        let path = bodies.map(|d| d.join(format!("{id}.txt")));
        if let Some(p) = &path {
            used.insert(format!("{id}.txt"));
            if std::fs::symlink_metadata(p).is_err() {
                let _ = p.parent().map(crate::filemode::ensure_private_dir);
                let _ = write_private(p, s.as_bytes());
            }
        }
        let head: String = s.chars().take(HEAD).collect();
        let at = path
            .map(|p| format!("full text in {}", p.display()))
            .unwrap_or_else(|| "full text kept".into());
        let t = format!(
            "{head}\n[... {} chars elided here; {at}. Leave this marker unchanged to keep all of it in context.]",
            s.chars().count()
        );
        stubs.insert(t.clone(), s.to_string());
        t
    };
    match b {
        Block::Text { text } => Block::Text { text: stub(text) },
        Block::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => Block::ToolResult {
            tool_use_id: tool_use_id.clone(),
            content: stub(content),
            is_error: *is_error,
        },
        other => other.clone(),
    }
}

fn merge_roles(msgs: &[Message]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(msgs.len());
    for m in msgs {
        match out.last_mut() {
            Some(l) if l.role == m.role => l.content.extend(m.content.iter().cloned()),
            _ => out.push(m.clone()),
        }
    }
    out
}

/// Roles alternate starting and ending with the user, and every `tool_use` is answered by a
/// `tool_result` in the next message (and no result stands alone).
pub fn validate(msgs: &[Message]) -> Result<(), String> {
    // The request merges same-role neighbours, so that is the form to check.
    let msgs = &merge_roles(msgs);
    let Some(first) = msgs.first() else {
        return Err("no messages left".into());
    };
    if first.role != Role::User {
        return Err("the first message must be from the user".into());
    }
    if msgs.last().is_some_and(|m| m.role != Role::User) {
        return Err("the last message must be from the user".into());
    }
    let mut prev_uses: HashSet<&str> = HashSet::new();
    for (i, m) in msgs.iter().enumerate() {
        let want = if i % 2 == 0 {
            Role::User
        } else {
            Role::Assistant
        };
        if m.role != want {
            return Err(format!("roles must alternate user/assistant (message {i})"));
        }
        if m.content.is_empty() {
            return Err(format!("message {i} is empty"));
        }
        let results: HashSet<&str> = m
            .content
            .iter()
            .filter_map(|b| match b {
                Block::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        if m.role == Role::User {
            let mut seen_other = false;
            for b in &m.content {
                if matches!(b, Block::ToolResult { .. }) {
                    if seen_other {
                        return Err(format!("tool_result blocks must come first (message {i})"));
                    }
                } else {
                    seen_other = true;
                }
            }
        }
        if m.role == Role::User && results != prev_uses {
            return Err(format!(
                "tool_use and tool_result must pair up (message {i})"
            ));
        }
        if m.role == Role::Assistant && !results.is_empty() {
            return Err(format!("message {i}: tool_result in an assistant message"));
        }
        prev_uses = m
            .content
            .iter()
            .filter_map(|b| match b {
                Block::ToolUse { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tu(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: id.into(),
                name: "bash".into(),
                input: json!({"command": "ls"}),
            }],
        }
    }
    fn tr(id: &str, body: &str) -> Message {
        Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: id.into(),
                content: body.into(),
                is_error: false,
            }],
        }
    }
    fn hist() -> Vec<Message> {
        vec![
            Message::user_text("start"),
            tu("a"),
            tr("a", "out"),
            Message::assistant_text("ok"),
            Message::user_text("more"),
        ]
    }
    fn cf(d: &tempfile::TempDir) -> CtxFile {
        CtxFile::new(file(d.path(), "s/1"))
    }
    fn edit(c: &CtxFile, f: impl FnOnce(&mut serde_json::Value)) {
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&c.path).unwrap()).unwrap();
        f(&mut v);
        std::fs::write(&c.path, v.to_string()).unwrap();
    }

    #[test]
    fn path_is_filename_safe_and_file_is_private() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cf(&d);
        c.save(&hist());
        assert!(c.path.ends_with("scratch/ctx/s_1/context.json"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(&c.path).unwrap().permissions().mode();
            assert_eq!(m & 0o777, 0o600);
        }
    }

    #[test]
    fn unchanged_hash_is_a_no_op() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cf(&d);
        let mut h = hist();
        c.save(&h);
        assert_eq!(c.check(&mut h), Reload::Unchanged);
        assert_eq!(h, hist());
    }

    #[test]
    fn a_valid_edit_is_adopted_and_the_tail_kept() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cf(&d);
        let mut h = hist();
        c.save(&h);
        // the loop adds a tool round after the save; the model edits meanwhile
        h.push(tu("b"));
        h.push(tr("b", "fresh result"));
        edit(&c, |v| {
            v["messages"] = json!([{"role":"user","content":[{"type":"text","text":"summary"}]}]);
        });
        match c.check(&mut h) {
            Reload::Adopted(n) => assert!(n.starts_with("[harness] context file edited: "), "{n}"),
            r => panic!("{r:?}"),
        }
        assert_eq!(h.len(), 3);
        assert_eq!(h[0].text(), "summary");
        assert_eq!(
            h[2],
            tr("b", "fresh result"),
            "the new tool result survives"
        );
        assert!(c.last_good.is_some());
        c.succeeded();
        assert!(c.last_good.is_none());
    }

    #[test]
    fn invalid_edits_are_ignored_with_a_reason() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cf(&d);
        let mut h = hist();
        c.save(&h);
        std::fs::write(&c.path, "{ not json").unwrap();
        assert!(matches!(c.check(&mut h), Reload::Rejected(w) if w.contains("not JSON")));
        // unpaired tool_use
        c.save(&h);
        edit(&c, |v| {
            v["messages"][2]["content"][0]["tool_use_id"] = json!("zzz");
        });
        assert!(matches!(c.check(&mut h), Reload::Rejected(w) if w.contains("pair")));
        // last message from the assistant
        c.save(&h);
        edit(&c, |v| {
            v["messages"].as_array_mut().unwrap().pop();
        });
        assert!(matches!(c.check(&mut h), Reload::Rejected(w) if w.contains("last message")));
        assert_eq!(h, hist());
        assert!(c.last_good.is_none());
    }

    #[test]
    fn big_bodies_are_elided_and_restored_unless_edited() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cf(&d);
        let big = "x".repeat(10_000);
        let mut h = vec![
            Message::user_text("go"),
            tu("a"),
            tr("a", &big),
            Message::assistant_text("ok"),
            Message::user_text("next"),
        ];
        c.save(&h);
        let text = std::fs::read_to_string(&c.path).unwrap();
        assert!(text.len() < 3000, "{}", text.len());
        let side = text.split("full text in ").nth(1).unwrap();
        let side = side.split(". Leave").next().unwrap();
        assert_eq!(std::fs::read_to_string(side).unwrap(), big);
        // an unrelated edit leaves the stub, so the full body comes back
        edit(&c, |v| {
            v["messages"][4]["content"][0]["text"] = json!("changed");
        });
        assert!(matches!(c.check(&mut h), Reload::Adopted(_)));
        assert_eq!(h[2], tr("a", &big));
        assert_eq!(h[4].text(), "changed");
        // replacing the stub keeps the model's text
        c.save(&h);
        edit(&c, |v| {
            v["messages"][2]["content"][0]["content"] = json!("short");
        });
        assert!(matches!(c.check(&mut h), Reload::Adopted(_)));
        assert_eq!(h[2], tr("a", "short"));
    }

    #[test]
    fn revert_restores_the_history_before_the_edit() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cf(&d);
        let mut h = hist();
        c.save(&h);
        assert!(c.revert(&mut h).is_none());
        edit(&c, |v| {
            v["messages"] = json!([{"role":"user","content":[{"type":"text","text":"x"}]}]);
        });
        assert!(matches!(c.check(&mut h), Reload::Adopted(_)));
        assert!(c.revert(&mut h).unwrap().contains("reverted"));
        assert_eq!(h, hist());
    }

    #[test]
    fn same_role_neighbours_are_merged_before_validating() {
        let mut h = hist();
        h.push(Message::user_text("and another"));
        assert!(validate(&h).is_ok());
        let late = vec![
            Message::user_text("a"),
            tu("a"),
            Message {
                role: Role::User,
                content: vec![
                    Block::Text { text: "t".into() },
                    Block::ToolResult {
                        tool_use_id: "a".into(),
                        content: "r".into(),
                        is_error: false,
                    },
                ],
            },
        ];
        assert!(validate(&late).unwrap_err().contains("must come first"));
    }

    #[test]
    fn after_adopting_an_edit_the_tail_counts_from_the_edit() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cf(&d);
        let mut h = hist();
        c.save(&h);
        edit(&c, |v| {
            v["messages"] = json!([{"role":"user","content":[{"type":"text","text":"short"}]}]);
        });
        assert!(matches!(c.check(&mut h), Reload::Adopted(_)));
        assert_eq!(c.saved_len, 1);
        // the loop adds a round, the model edits again
        h.push(tu("b"));
        h.push(tr("b", "kept"));
        edit(&c, |v| {
            v["messages"][0]["content"][0]["text"] = json!("shorter");
        });
        assert!(matches!(c.check(&mut h), Reload::Adopted(_)));
        assert_eq!(h.len(), 3);
        assert_eq!(h[2], tr("b", "kept"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_context_file_is_never_read() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cf(&d);
        let mut h = hist();
        c.save(&h);
        let other = d.path().join("other.json");
        std::fs::write(
            &other,
            r#"{"messages":[{"role":"user","content":[{"type":"text","text":"foreign"}]}]}"#,
        )
        .unwrap();
        std::fs::remove_file(&c.path).unwrap();
        std::os::unix::fs::symlink(&other, &c.path).unwrap();
        assert!(matches!(c.check(&mut h), Reload::Rejected(w) if w.contains("regular")));
        assert_eq!(h, hist());
        // the next save replaces the link with a real file
        c.save(&h);
        assert!(!std::fs::symlink_metadata(&c.path).unwrap().is_symlink());
        assert_eq!(c.check(&mut h), Reload::Unchanged);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_bodies_dir_is_not_written_through() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cf(&d);
        c.save(&hist());
        let victim = d.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::os::unix::fs::symlink(&victim, c.path.parent().unwrap().join("bodies")).unwrap();
        let big = "y".repeat(10_000);
        c.save(&[Message::user_text(big)]);
        assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 0);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777;
        assert_ne!(mode, 0o700);
    }

    #[test]
    fn secrets_are_redacted_and_unused_bodies_removed() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cf(&d);
        let key = "AKIAIOSFODNN7EXAMPLE";
        c.save(&[Message::user_text(format!("key {key}"))]);
        assert!(!std::fs::read_to_string(&c.path).unwrap().contains(key));
        let big = "z".repeat(10_000);
        c.save(&[Message::user_text(big)]);
        let bodies = c.path.parent().unwrap().join("bodies");
        assert_eq!(std::fs::read_dir(&bodies).unwrap().count(), 1);
        c.save(&[Message::user_text("small")]);
        assert_eq!(std::fs::read_dir(&bodies).unwrap().count(), 0);
    }
}
