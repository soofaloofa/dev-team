//! History consolidation: idle sessions are mined for durable facts and lessons, which go to the
//! memory and lesson stores. Progress is a per-session marker (`<id>.consolidated.json`: how many
//! messages were already consolidated, plus a retry ledger) so each pass reads only new messages and
//! a failing session backs off instead of being retried forever.
use crate::engine::{render_transcript, Engine};
use crate::types::Message;
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

/// Sessions idle at least this long are candidates.
pub const DEFAULT_IDLE_SECS: i64 = 3 * 3600;

/// Idle threshold from `memory.history_idle_hours` (clamped 0.5..=24, default 3 h).
pub fn idle_secs() -> i64 {
    (crate::memcfg::MemorySettings::load()
        .history_idle_hours
        .clamp(0.5, 24.0)
        * 3600.0) as i64
}
/// A pass needs at least this many unconsolidated messages.
pub const MIN_NEW_MESSAGES: usize = 4;
/// Give up on a session after this many consecutive failures.
pub const MAX_FAILURES: u32 = 3;
/// Max chars of new transcript given to the extractor.
const MAX_SPAN_CHARS: usize = 120_000;
const MAX_FACTS: usize = 12;
const MAX_LESSONS: usize = 6;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Marker {
    /// Messages already consolidated (prefix length of the transcript).
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub at: Option<DateTime<Utc>>,
    /// Do not retry before this instant (quota/throttle backoff).
    #[serde(default)]
    pub retry_at: Option<DateTime<Utc>>,
    /// Consecutive throttle/usage-limit refusals; drives the doubling backoff. Never abandons.
    #[serde(default)]
    pub throttled: u32,
}

/// First throttle backoff; doubles per consecutive refusal.
pub const BACKOFF_BASE_SECS: i64 = 5 * 60;
/// Backoff ceiling.
pub const BACKOFF_MAX_SECS: i64 = 24 * 3600;
/// Retry delay after an empty reply (nothing was billed).
const EMPTY_RETRY_SECS: i64 = 5 * 60;

/// `base * 2^n`, capped at 24h.
pub fn backoff_secs(n: u32) -> i64 {
    BACKOFF_BASE_SECS
        .saturating_mul(1i64 << n.min(20))
        .min(BACKOFF_MAX_SECS)
}

/// True for a quota/rate refusal that must never count toward the abandon cap.
pub fn is_throttle(e: &anyhow::Error) -> bool {
    use crate::backend::bedrock::{BedrockError, FailKind};
    if e.chain().any(|c| {
        c.downcast_ref::<BedrockError>()
            .is_some_and(|b| matches!(b.kind, FailKind::Throttled | FailKind::Overloaded))
    }) {
        return true;
    }
    let m = format!("{e:#}").to_ascii_lowercase();
    m.contains("throttl")
        || m.contains("usage limit")
        || m.contains("usage_limit")
        || m.contains("rate exceeded")
        || m.contains("too many requests")
}

/// Where an abandonment notice goes: the real inbox, except under test.
fn abandon_notifier(_root: &std::path::Path) -> crate::notify::Notifier {
    #[cfg(test)]
    {
        crate::notify::Notifier::new(_root.join("notify-test.json"))
    }
    #[cfg(not(test))]
    {
        crate::notify::Notifier::from_env()
    }
}

fn marker_path(root: &std::path::Path, id: &str) -> PathBuf {
    root.join(format!("{id}.consolidated.json"))
}

pub fn read_marker(root: &std::path::Path, id: &str) -> Marker {
    std::fs::read_to_string(marker_path(root, id))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_marker(root: &std::path::Path, id: &str, m: &Marker) -> Result<()> {
    crate::store::atomic_write(&marker_path(root, id), &serde_json::to_vec_pretty(m)?)
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Extracted {
    pub facts: Vec<(String, String, Vec<String>)>, // (kind, text, tags)
    pub lessons: Vec<String>,
    /// Model-written one-paragraph summary of what happened (daily history line).
    pub history_entry: Option<String>,
}

pub const SYSTEM_PROMPT: &str =
    "You extract durable knowledge from a work session transcript. Output ONLY one \
JSON object, no prose, no code fences.";

pub fn build_prompt(span: &str) -> String {
    format!(
        "From the transcript below extract ONLY what will still be true and useful in future sessions of this \
project: durable facts, decisions with their reasons, and user preferences or corrections. Skip task chatter, \
one-off outputs and anything already obvious from the code. Never include secrets.\n\n\
Schema: {{\"facts\":[{{\"kind\":\"fact\"|\"decision\"|\"preference\",\"text\":str (one self-contained sentence),\
\"tags\":[str]}}],\"lessons\":[str (short imperative rules from user corrections, e.g. 'Use pnpm, not npm')],\"history_entry\":str (one short paragraph: what happened in this span)}}\n\
At most {MAX_FACTS} facts and {MAX_LESSONS} lessons; empty arrays are fine.\n\n<transcript>\n{span}\n</transcript>"
    )
}

pub fn parse_response(text: &str) -> Result<Extracted> {
    let (s, e) = (text.find('{'), text.rfind('}'));
    let (Some(s), Some(e)) = (s, e) else {
        anyhow::bail!("consolidation reply contained no JSON object");
    };
    let v: Value = serde_json::from_str(&text[s..=e.max(s)])
        .context("consolidation reply was not valid JSON")?;
    let mut out = Extracted::default();
    #[allow(clippy::field_reassign_with_default)]
    {
        out.history_entry = v
            .get("history_entry")
            .and_then(|x| x.as_str())
            .map(|t| t.trim().chars().take(800).collect::<String>())
            .filter(|t| !t.is_empty());
    }
    for f in v
        .get("facts")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
    {
        let t = f.get("text").and_then(|x| x.as_str()).unwrap_or("").trim();
        if t.is_empty() {
            continue;
        }
        let kind = match f.get("kind").and_then(|x| x.as_str()).unwrap_or("fact") {
            k @ ("fact" | "decision" | "preference") => k,
            _ => "fact",
        };
        let tags = f
            .get("tags")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str())
                    .map(|t| t.trim().to_lowercase())
                    .filter(|t| !t.is_empty())
                    .take(5)
                    .collect()
            })
            .unwrap_or_default();
        out.facts
            .push((kind.to_string(), t.chars().take(600).collect(), tags));
        if out.facts.len() >= MAX_FACTS {
            break;
        }
    }
    for l in v
        .get("lessons")
        .and_then(|x| x.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(t) = l.as_str().map(str::trim).filter(|t| !t.is_empty()) {
            out.lessons.push(t.chars().take(300).collect());
            if out.lessons.len() >= MAX_LESSONS {
                break;
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    pub session_id: String,
    pub facts_added: usize,
    pub lessons_added: usize,
    pub skipped: Option<String>,
}

/// Sessions due for a pass: idle for `idle`, with enough new messages, not given up on.
/// Subagent sessions are consolidated too (they carry real work); trashed ones do not appear in `list`.
pub fn candidates(eng: &Engine, idle: Duration, now: DateTime<Utc>) -> Result<Vec<String>> {
    let root = eng.sessions().root().to_path_buf();
    let mut out = vec![];
    for m in eng.sessions().list()? {
        if now - m.updated < idle {
            continue;
        }
        let mk = read_marker(&root, &m.id);
        if mk.failures >= MAX_FAILURES || mk.retry_at.is_some_and(|t| t > now) {
            continue;
        }
        let n = eng.sessions().load(&m.id)?.len();
        if n >= mk.offset + MIN_NEW_MESSAGES {
            out.push(m.id);
        }
    }
    Ok(out)
}

/// How long a consolidation lease is honoured without renewal.
pub const LEASE_SECS: i64 = 10 * 60;

#[derive(Debug, Serialize, Deserialize)]
struct Lease {
    pid: u32,
    expires: DateTime<Utc>,
}

fn lease_path(root: &std::path::Path, id: &str) -> PathBuf {
    root.join(format!("{id}.consolidating.json"))
}

/// Exclusive per-session lease (owner pid + expiry) so two gateways, a CLI run and the heartbeat
/// never consolidate the same session at once. Released on drop.
pub struct LeaseGuard {
    path: PathBuf,
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn acquire_lease(root: &std::path::Path, id: &str) -> Option<LeaseGuard> {
    let path = lease_path(root, id);
    let now = Utc::now();
    let mine = Lease {
        pid: std::process::id(),
        expires: now + Duration::seconds(LEASE_SECS),
    };
    let body = serde_json::to_vec(&mine).ok()?;
    for _ in 0..2 {
        // create_new is the atomic claim
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                use std::io::Write;
                f.write_all(&body).ok()?;
                return Some(LeaseGuard { path });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let held = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Lease>(&s).ok());
                if held.as_ref().is_some_and(|l| l.expires > now) {
                    return None;
                }
                // stale or unreadable: take it over once
                let _ = std::fs::remove_file(&path);
            }
            Err(_) => return None,
        }
    }
    None
}

/// Cheap fingerprint of a transcript: length plus a hash of every message.
fn fingerprint(msgs: &[Message]) -> (usize, String) {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for m in msgs {
        h.update(serde_json::to_vec(m).unwrap_or_default());
    }
    (msgs.len(), hex::encode(h.finalize()))
}

/// Display-only rows (notices and cards) are not conversation: keep them out of extraction.
fn is_display_only(m: &Message) -> bool {
    let t = m.text();
    let t = t.trim_start();
    t.starts_with("[notice]") || t.starts_with("[card]")
}

/// Where one session's extraction lands.
struct Dest {
    memory: crate::store::memory::MemoryStore,
    lessons: crate::store::lessons::LessonStore,
    /// Crew-member private store: no global side effects (auto skills, contradiction sweep).
    member: bool,
    history_dir: Option<PathBuf>,
}

/// Resolve the destination from the session's recorded memory binding. A member store must be
/// readable, otherwise `Err(reason)` and nothing is written anywhere.
fn resolve_dest(
    eng: &Engine,
    root: &std::path::Path,
    id: &str,
) -> std::result::Result<Dest, String> {
    let bound = crate::crews::session_binding(root, id).and_then(|b| b.memory_dir);
    let Some(dir) = bound else {
        return Ok(Dest {
            memory: eng.memory().clone(),
            lessons: eng.lessons().clone(),
            member: false,
            history_dir: eng.memory().path().parent().map(|p| p.to_path_buf()),
        });
    };
    if !dir.is_dir() {
        return Err(format!(
            "member memory store {} is not readable; nothing written",
            dir.display()
        ));
    }
    let memory = crate::store::memory::MemoryStore::new(&dir);
    if let Err(e) = memory.list() {
        return Err(format!(
            "member memory store {} is not readable ({e:#}); nothing written",
            dir.display()
        ));
    }
    Ok(Dest {
        memory,
        lessons: crate::store::lessons::LessonStore::new(dir.join("lessons.jsonl")),
        member: true,
        history_dir: Some(dir),
    })
}

/// Longest prefix of `new` whose rendered text fits `MAX_SPAN_CHARS`. Returns the prompted message
/// count and the span text; a single oversized message is head-sliced (and counts as consumed).
fn take_prefix(new: &[Message]) -> (usize, String) {
    let mut taken = 0usize;
    let mut used = 0usize;
    let mut shown: Vec<Message> = vec![];
    for m in new {
        if is_display_only(m) {
            taken += 1;
            continue;
        }
        let len = render_transcript(std::slice::from_ref(m)).chars().count();
        if used + len > MAX_SPAN_CHARS {
            if shown.is_empty() {
                // one oversized message on its own: keep its head
                let t: String = render_transcript(std::slice::from_ref(m))
                    .chars()
                    .take(MAX_SPAN_CHARS)
                    .collect();
                return (taken + 1, t);
            }
            break;
        }
        used += len;
        shown.push(m.clone());
        taken += 1;
    }
    (taken, render_transcript(&shown))
}

/// Consolidate the unconsolidated prefix of one session (at most one prompt's worth). Writes memory
/// (scoped to the session's cwd, or the bound member store) and lessons, then advances the marker
/// to the end of the prompted prefix; on failure records the retry ledger and returns Err.
pub async fn consolidate_session(eng: &Engine, id: &str, force: bool) -> Result<Outcome> {
    let root = eng.sessions().root().to_path_buf();
    let meta = eng.sessions().meta(id)?;
    let msgs = eng.sessions().load(id)?;
    let mut mk = read_marker(&root, id);
    let mut out = Outcome {
        session_id: id.into(),
        ..Default::default()
    };
    if meta.memory_off() {
        out.skipped = Some(format!(
            "memory mode {} keeps this session out of consolidation",
            meta.memory_mode.as_deref().unwrap_or("")
        ));
        return Ok(out);
    }
    let dest = match resolve_dest(eng, &root, id) {
        Ok(d) => d,
        Err(reason) => {
            out.skipped = Some(reason);
            return Ok(out);
        }
    };
    let Some(_lease) = acquire_lease(&root, id) else {
        out.skipped = Some("another consolidation holds the lease".into());
        return Ok(out);
    };
    let frozen = fingerprint(&msgs);
    if mk.offset > msgs.len() {
        mk.offset = 0; // transcript was compacted/replaced: restart from the top
    }
    let new: &[Message] = &msgs[mk.offset..];
    if new.len() < if force { 1 } else { MIN_NEW_MESSAGES } {
        out.skipped = Some("not enough new messages".into());
        return Ok(out);
    }
    if !force && mk.failures >= MAX_FAILURES {
        out.skipped = Some(format!("gave up after {MAX_FAILURES} failures"));
        return Ok(out);
    }
    if !force && mk.retry_at.is_some_and(|t| t > Utc::now()) {
        out.skipped = Some("backing off after a quota/throttle refusal".into());
        return Ok(out);
    }
    let (prompted, span) = take_prefix(new);
    let span = crate::redact::redact(&span);
    if span.trim().is_empty() {
        // only display rows in the prefix: nothing to read, just move past them
        mk.offset += prompted;
        mk.at = Some(Utc::now());
        write_marker(&root, id, &mk)?;
        out.skipped = Some("only display rows".into());
        return Ok(out);
    }
    let reply = eng
        .complete(
            &meta.backend,
            SYSTEM_PROMPT,
            &build_prompt(&span),
            None,
            &meta.cwd,
        )
        .await;
    let parsed = match reply {
        Ok(r) if r.trim().is_empty() => {
            // nothing billed for an empty reply: free, retry later without counting
            mk.retry_at = Some(Utc::now() + Duration::seconds(EMPTY_RETRY_SECS));
            mk.last_error = Some("empty reply".into());
            mk.at = Some(Utc::now());
            let _ = write_marker(&root, id, &mk);
            out.skipped = Some("empty reply".into());
            return Ok(out);
        }
        Ok(r) => parse_response(&r),
        Err(e) => Err(e),
    };
    let ex = match parsed {
        Ok(x) => x,
        Err(e) => {
            mk.last_error = Some(format!("{e:#}").chars().take(300).collect());
            mk.at = Some(Utc::now());
            if is_throttle(&e) {
                // quota/throttle refusal: environmental, never counts toward abandonment
                mk.retry_at = Some(Utc::now() + Duration::seconds(backoff_secs(mk.throttled)));
                mk.throttled = mk.throttled.saturating_add(1);
            } else {
                mk.failures += 1;
                if mk.failures >= MAX_FAILURES {
                    // give up on this prefix: mark it consolidated and tell the user
                    let reason = mk.last_error.clone().unwrap_or_default();
                    mk.offset += prompted;
                    mk.failures = 0;
                    mk.retry_at = None;
                    tracing::warn!(
                        "memory consolidation gave up on session {id}: dropped {prompted} messages: {reason}"
                    );
                    let _ = abandon_notifier(&root).emit(crate::notify::NewNote {
                        source: "consolidation".into(),
                        title: "Memory consolidation gave up on a session".into(),
                        body: format!(
                            "Session {id}: dropped {prompted} message(s) after {MAX_FAILURES} failed attempts. Reason: {reason}"
                        ),
                        priority: crate::notify::Priority::Default,
                        key: Some(format!("consolidation-abandoned:{id}")),
                        session: Some(id.to_string()),
                        ..Default::default()
                    });
                }
            }
            let _ = write_marker(&root, id, &mk);
            return Err(e);
        }
    };
    // The transcript moved while the model ran (a new turn or an edit): leave the pass pending
    // without writing anything or advancing the marker.
    if let Ok(now_msgs) = eng.sessions().load(id) {
        if fingerprint(&now_msgs) != frozen {
            out.skipped = Some("changed during extraction".into());
            return Ok(out);
        }
    }
    let scope = meta.cwd.to_string_lossy().to_string();
    let existing: std::collections::HashSet<String> = dest
        .memory
        .list()?
        .into_iter()
        .filter(|e| e.repo_scope.as_deref() == Some(scope.as_str()))
        .map(|e| e.text.to_lowercase())
        .collect();
    for (kind, text, mut tags) in ex.facts {
        if existing.contains(&text.to_lowercase()) {
            continue;
        }
        tags.push("consolidated".into());
        dest.memory.add(&kind, &text, tags, Some(scope.clone()))?;
        out.facts_added += 1;
    }
    let before = dest.lessons.list()?.len();
    for l in ex.lessons {
        dest.lessons.add(&l, Some(scope.clone()))?;
    }
    out.lessons_added = dest.lessons.list()?.len().saturating_sub(before);
    // The readable preferences.md / projects.md layers follow the entries after each pass.
    if out.facts_added > 0 {
        if let (Some(d), Ok(all)) = (&dest.history_dir, dest.memory.list()) {
            let _ = crate::memlayers::rebuild(d, &all);
        }
    }
    if out.facts_added + out.lessons_added > 0 || ex.history_entry.is_some() {
        let title = if meta.title.is_empty() {
            id
        } else {
            meta.title.as_str()
        };
        if let Some(d) = &dest.history_dir {
            let line = match &ex.history_entry {
                Some(h) => format!("{title}: {h}"),
                None => format!(
                    "{title}: {} fact(s), {} lesson(s) consolidated",
                    out.facts_added, out.lessons_added
                ),
            };
            let _ = crate::memlayers::record_history(d, Utc::now(), &line);
        }
    }
    // The marker follows the prompt: only the prefix the model read is consolidated.
    mk.offset += prompted;
    mk.failures = 0;
    mk.throttled = 0;
    mk.retry_at = None;
    mk.last_error = None;
    mk.at = Some(Utc::now());
    write_marker(&root, id, &mk)?;
    // Opt-in auto skills: mine repeated patterns after consolidation. A failure here is never
    // fatal to consolidation. Member sessions never touch global stores.
    let skills = crate::memcfg::SkillSettings::load();
    if skills.auto_create_from_sessions && !dest.member {
        let store = crate::autoskill::AutoSkills::default_location();
        if let Err(e) = crate::autoskill::detect(eng, &store, &skills, false).await {
            tracing::warn!("auto skill detection failed: {e:#}");
        }
    }
    Ok(out)
}

/// Count trigger: once a session is `memory.consolidation_threshold` messages past its marker it
/// is consolidated in the background during use, not only after it goes idle.
pub fn after_turn(eng: &Engine, id: &str) {
    let threshold = crate::memcfg::MemorySettings::load().consolidation_threshold;
    if threshold == 0 || !count_due(eng, id, threshold) {
        return;
    }
    let (eng, id) = (eng.clone(), id.to_string());
    if let Ok(h) = tokio::runtime::Handle::try_current() {
        h.spawn(async move {
            if let Err(e) = consolidate_session(&eng, &id, false).await {
                tracing::warn!("background consolidation of {id} failed: {e:#}");
            }
        });
    }
}

/// True when the session has `threshold` messages past its marker, no lease and no pending backoff.
pub fn count_due(eng: &Engine, id: &str, threshold: usize) -> bool {
    let root = eng.sessions().root();
    let mk = read_marker(root, id);
    if mk.failures >= MAX_FAILURES || mk.retry_at.is_some_and(|t| t > Utc::now()) {
        return false;
    }
    if lease_path(root, id).exists() {
        return false;
    }
    let n = eng.sessions().load(id).map(|m| m.len()).unwrap_or(0);
    n >= mk.offset.min(n) + threshold.max(MIN_NEW_MESSAGES)
}

/// Run one pass over every candidate. Per-session errors are returned alongside outcomes.
pub async fn run_pass(eng: &Engine, idle: Duration) -> Result<Vec<(String, Result<Outcome>)>> {
    let mut res = vec![];
    for id in candidates(eng, idle, Utc::now())? {
        let r = consolidate_session(eng, &id, false).await;
        res.push((id, r));
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::config::Config;
    use crate::engine::BackendFactory;
    use crate::store::{lessons::LessonStore, memory::MemoryStore, sessions::SessionStore};
    use crate::tools::builtin::AutoDeny;
    use crate::tools::ToolHost;
    use crate::types::{EventTx, TurnRequest, TurnResult};
    use async_trait::async_trait;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    struct Fixed {
        reply: Mutex<String>,
        prompts: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl Backend for Fixed {
        fn name(&self) -> &'static str {
            "mock"
        }
        async fn run_turn(
            &self,
            req: TurnRequest,
            _t: Arc<dyn ToolHost>,
            _e: EventTx,
        ) -> Result<TurnResult> {
            self.prompts
                .lock()
                .unwrap()
                .push(req.messages.last().map(|m| m.text()).unwrap_or_default());
            let text = self.reply.lock().unwrap().clone();
            Ok(TurnResult {
                text,
                ..Default::default()
            })
        }
    }

    fn eng(d: &Path, b: Arc<Fixed>) -> Engine {
        let factory: BackendFactory = Arc::new(move |_, _| Ok(b.clone() as Arc<dyn Backend>));
        Engine::with_parts(
            Config::default(),
            SessionStore::new(d.join("s")),
            MemoryStore::new(d.join("m")),
            LessonStore::new(d.join("l.jsonl")),
            factory,
            Arc::new(AutoDeny),
        )
        .with_dirs(vec![], vec![])
    }

    fn seed(e: &Engine, cwd: &Path, n: usize) -> String {
        let m = e.new_session(None, cwd).unwrap();
        let msgs: Vec<Message> = (0..n)
            .map(|i| {
                if i % 2 == 0 {
                    Message::user_text(format!("q{i}"))
                } else {
                    Message::assistant_text(format!("a{i}"))
                }
            })
            .collect();
        e.sessions().append(&m.id, &msgs).unwrap();
        m.id
    }

    #[test]
    fn parse() {
        let x = parse_response(
            "```json\n{\"facts\":[{\"kind\":\"weird\",\"text\":\" CI uses nextest \",\"tags\":[\"CI\",\"\"]},{\"text\":\"\"}],\"lessons\":[\"Use pnpm\",\"\"]}\n```",
        )
        .unwrap();
        assert_eq!(
            x.facts,
            vec![(
                "fact".into(),
                "CI uses nextest".into(),
                vec!["ci".to_string()]
            )]
        );
        assert_eq!(x.lessons, vec!["Use pnpm"]);
        assert!(parse_response("nope").is_err());
        assert!(parse_response("{bad json}").is_err());
    }

    #[tokio::test]
    async fn consolidates_once_dedupes_and_tracks_offset() {
        let d = tempfile::tempdir().unwrap();
        let b = Arc::new(Fixed {
            reply: Mutex::new(
                r#"{"facts":[{"kind":"decision","text":"We use sqlite","tags":["db"]}],"lessons":["Run clippy before commit"]}"#.into(),
            ),
            prompts: Mutex::new(vec![]),
        });
        let e = eng(d.path(), b.clone());
        let id = seed(&e, d.path(), 6);
        // too fresh to be a candidate
        assert!(candidates(&e, Duration::minutes(30), Utc::now())
            .unwrap()
            .is_empty());
        let later = Utc::now() + Duration::hours(2);
        assert_eq!(
            candidates(&e, Duration::minutes(30), later).unwrap(),
            vec![id.clone()]
        );

        let o = consolidate_session(&e, &id, false).await.unwrap();
        assert_eq!((o.facts_added, o.lessons_added), (1, 1));
        let mem = e.memory().list().unwrap();
        assert_eq!(mem.len(), 1);
        assert!(mem[0].tags.contains(&"consolidated".to_string()));
        assert_eq!(read_marker(e.sessions().root(), &id).offset, 6);
        // nothing new: no candidate, no second LLM call
        assert!(candidates(&e, Duration::minutes(30), later)
            .unwrap()
            .is_empty());
        let o2 = consolidate_session(&e, &id, false).await.unwrap();
        assert!(o2.skipped.is_some());
        assert_eq!(b.prompts.lock().unwrap().len(), 1);
        // new messages: only the suffix is sent, and duplicate facts are not re-added
        e.sessions()
            .append(
                &id,
                &[
                    Message::user_text("new-q"),
                    Message::assistant_text("new-a"),
                    Message::user_text("x"),
                    Message::assistant_text("y"),
                ],
            )
            .unwrap();
        let o3 = consolidate_session(&e, &id, false).await.unwrap();
        assert_eq!((o3.facts_added, o3.lessons_added), (0, 0));
        let p = b.prompts.lock().unwrap().last().cloned().unwrap();
        assert!(p.contains("new-q") && !p.contains("USER: q0"));
        assert_eq!(e.memory().list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn hard_failures_abandon_prefix_and_notify() {
        let d = tempfile::tempdir().unwrap();
        let b = Arc::new(Fixed {
            reply: Mutex::new("not json".into()),
            prompts: Mutex::new(vec![]),
        });
        let e = eng(d.path(), b);
        let id = seed(&e, d.path(), 6);
        let later = Utc::now() + Duration::hours(2);
        for i in 1..=MAX_FAILURES {
            assert!(consolidate_session(&e, &id, false).await.is_err());
            if i < MAX_FAILURES {
                assert_eq!(read_marker(e.sessions().root(), &id).failures, i);
                assert_eq!(read_marker(e.sessions().root(), &id).offset, 0);
            }
        }
        // at the cap the prompted prefix is marked consolidated and a notice is posted
        let mk = read_marker(e.sessions().root(), &id);
        assert_eq!((mk.offset, mk.failures), (6, 0));
        assert!(candidates(&e, Duration::minutes(30), later)
            .unwrap()
            .is_empty());
        let inbox = std::fs::read_to_string(e.sessions().root().join("notify-test.json")).unwrap();
        assert!(inbox.contains("gave up on a session") && inbox.contains("6 message"));
        assert!(e.memory().list().unwrap().is_empty());
    }

    struct Failing(String);
    #[async_trait]
    impl Backend for Failing {
        fn name(&self) -> &'static str {
            "mock"
        }
        async fn run_turn(
            &self,
            _r: TurnRequest,
            _t: Arc<dyn ToolHost>,
            _e: EventTx,
        ) -> Result<TurnResult> {
            Err(anyhow::anyhow!(self.0.clone()))
        }
    }

    #[tokio::test]
    async fn throttle_backs_off_without_counting() {
        let d = tempfile::tempdir().unwrap();
        let msg = "ThrottlingException: Too many requests".to_string();
        let factory: BackendFactory =
            Arc::new(move |_, _| Ok(Arc::new(Failing(msg.clone())) as Arc<dyn Backend>));
        let e = Engine::with_parts(
            Config::default(),
            SessionStore::new(d.path().join("s")),
            MemoryStore::new(d.path().join("m")),
            LessonStore::new(d.path().join("l.jsonl")),
            factory,
            Arc::new(AutoDeny),
        )
        .with_dirs(vec![], vec![]);
        let id = seed(&e, d.path(), 6);
        for _ in 0..(MAX_FAILURES + 2) {
            assert!(consolidate_session(&e, &id, true).await.is_err());
        }
        let mk = read_marker(e.sessions().root(), &id);
        assert_eq!((mk.failures, mk.offset), (0, 0));
        assert_eq!(mk.throttled, MAX_FAILURES + 2);
        let wait = (mk.retry_at.unwrap() - Utc::now()).num_seconds();
        assert!(wait > backoff_secs(3) - 60 && wait <= backoff_secs(4));
        // not a candidate while backing off, candidate again once the backoff passes
        let soon = Utc::now() + Duration::minutes(45);
        assert!(candidates(&e, Duration::minutes(30), soon)
            .unwrap()
            .is_empty());
        let after = Utc::now() + Duration::hours(30);
        assert_eq!(
            candidates(&e, Duration::minutes(30), after).unwrap(),
            vec![id]
        );
        assert_eq!(backoff_secs(30), BACKOFF_MAX_SECS);
    }

    #[tokio::test]
    async fn oversized_transcript_drains_over_passes() {
        let d = tempfile::tempdir().unwrap();
        let b = Arc::new(Fixed {
            reply: Mutex::new(r#"{"facts":[],"lessons":[]}"#.into()),
            prompts: Mutex::new(vec![]),
        });
        let e = eng(d.path(), b.clone());
        let m = e.new_session(None, d.path()).unwrap();
        let msgs: Vec<Message> = (0..40)
            .map(|i| {
                let body = format!("{i:02}{}", "x".repeat(50_000));
                if i % 2 == 0 {
                    Message::user_text(body)
                } else {
                    Message::assistant_text(body)
                }
            })
            .collect();
        e.sessions().append(&m.id, &msgs).unwrap();
        consolidate_session(&e, &m.id, false).await.unwrap();
        let off = read_marker(e.sessions().root(), &m.id).offset;
        assert!(off > 0 && off < 40, "offset {off}");
        let first = b.prompts.lock().unwrap()[0].clone();
        assert!(first.contains("00xxx") && !first.contains("39xxx"));
        for _ in 0..4 {
            let _ = consolidate_session(&e, &m.id, true).await;
        }
        assert_eq!(read_marker(e.sessions().root(), &m.id).offset, 40);
    }

    #[tokio::test]
    async fn member_session_writes_only_to_its_store() {
        let d = tempfile::tempdir().unwrap();
        let b = Arc::new(Fixed {
            reply: Mutex::new(
                r#"{"facts":[{"text":"Member fact"}],"lessons":["Member rule"],"history_entry":"Did member things"}"#.into(),
            ),
            prompts: Mutex::new(vec![]),
        });
        let e = eng(d.path(), b);
        let id = seed(&e, d.path(), 6);
        let mdir = d.path().join("member-mem");
        std::fs::create_dir_all(&mdir).unwrap();
        crate::crews::update_session_binding(e.sessions().root(), &id, |bd| {
            bd.memory_dir = Some(mdir.clone())
        })
        .unwrap();
        let o = consolidate_session(&e, &id, false).await.unwrap();
        assert_eq!((o.facts_added, o.lessons_added), (1, 1));
        assert!(e.memory().list().unwrap().is_empty());
        assert!(e.lessons().list().unwrap().is_empty());
        assert_eq!(MemoryStore::new(&mdir).list().unwrap().len(), 1);
        assert_eq!(
            LessonStore::new(mdir.join("lessons.jsonl"))
                .list()
                .unwrap()
                .len(),
            1
        );
        let hist = std::fs::read_dir(crate::memlayers::history_dir(&mdir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "md"))
            .unwrap();
        assert!(std::fs::read_to_string(hist)
            .unwrap()
            .contains("Did member things"));
    }

    #[tokio::test]
    async fn unreadable_member_store_aborts_without_global_writes() {
        let d = tempfile::tempdir().unwrap();
        let b = Arc::new(Fixed {
            reply: Mutex::new(r#"{"facts":[{"text":"x"}],"lessons":["y"]}"#.into()),
            prompts: Mutex::new(vec![]),
        });
        let e = eng(d.path(), b.clone());
        let id = seed(&e, d.path(), 6);
        crate::crews::update_session_binding(e.sessions().root(), &id, |bd| {
            bd.memory_dir = Some(d.path().join("missing"))
        })
        .unwrap();
        let o = consolidate_session(&e, &id, false).await.unwrap();
        assert!(o.skipped.unwrap().contains("not readable"));
        assert!(e.memory().list().unwrap().is_empty());
        assert!(b.prompts.lock().unwrap().is_empty());
        assert_eq!(read_marker(e.sessions().root(), &id).offset, 0);
    }

    #[test]
    fn count_trigger_respects_threshold_and_backoff() {
        let d = tempfile::tempdir().unwrap();
        let b = Arc::new(Fixed {
            reply: Mutex::new(String::new()),
            prompts: Mutex::new(vec![]),
        });
        let e = eng(d.path(), b);
        let id = seed(&e, d.path(), 30);
        assert!(count_due(&e, &id, 30));
        assert!(!count_due(&e, &id, 31));
        let mk = Marker {
            retry_at: Some(Utc::now() + Duration::hours(1)),
            ..Default::default()
        };
        write_marker(e.sessions().root(), &id, &mk).unwrap();
        assert!(!count_due(&e, &id, 30));
    }

    #[tokio::test]
    async fn run_pass_and_sidecar_removed_with_session() {
        let d = tempfile::tempdir().unwrap();
        let b = Arc::new(Fixed {
            reply: Mutex::new(r#"{"facts":[],"lessons":[]}"#.into()),
            prompts: Mutex::new(vec![]),
        });
        let e = eng(d.path(), b);
        let id = seed(&e, d.path(), 4);
        let o = consolidate_session(&e, &id, true).await.unwrap();
        assert_eq!(o.facts_added, 0);
        assert!(marker_path(e.sessions().root(), &id).exists());
        e.sessions().remove(&id).unwrap();
        assert!(!marker_path(e.sessions().root(), &id).exists());
    }
}
