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
pub const DEFAULT_IDLE_SECS: i64 = 30 * 60;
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
\"tags\":[str]}}],\"lessons\":[str (short imperative rules from user corrections, e.g. 'Use pnpm, not npm')]}}\n\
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
        if mk.failures >= MAX_FAILURES {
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

/// Consolidate the unconsolidated suffix of one session. Writes memory (scoped to the session's
/// cwd) and lessons, then advances the marker; on failure records the retry ledger and returns Err.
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
    let shown: Vec<Message> = new
        .iter()
        .filter(|m| !is_display_only(m))
        .cloned()
        .collect();
    let mut span = render_transcript(&shown);
    let n = span.chars().count();
    if n > MAX_SPAN_CHARS {
        span = span.chars().skip(n - MAX_SPAN_CHARS).collect();
    }
    let span = crate::redact::redact(&span);
    let reply = eng
        .complete(
            &meta.backend,
            SYSTEM_PROMPT,
            &build_prompt(&span),
            None,
            &meta.cwd,
        )
        .await;
    let parsed = reply.and_then(|r| parse_response(&r));
    let ex = match parsed {
        Ok(x) => x,
        Err(e) => {
            mk.failures += 1;
            mk.last_error = Some(format!("{e:#}").chars().take(300).collect());
            mk.at = Some(Utc::now());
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
    let existing: std::collections::HashSet<String> = eng
        .memory()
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
        eng.memory().add(&kind, &text, tags, Some(scope.clone()))?;
        out.facts_added += 1;
    }
    let before = eng.lessons().list()?.len();
    for l in ex.lessons {
        eng.learn(&l, &meta.cwd, false)?;
    }
    out.lessons_added = eng.lessons().list()?.len().saturating_sub(before);
    if out.facts_added + out.lessons_added > 0 {
        let title = if meta.title.is_empty() {
            id
        } else {
            meta.title.as_str()
        };
        let dir = eng.memory().path().parent().map(|p| p.to_path_buf());
        if let Some(d) = dir {
            let _ = crate::memlayers::record_history(
                &d,
                Utc::now(),
                &format!(
                    "{title}: {} fact(s), {} lesson(s) consolidated",
                    out.facts_added, out.lessons_added
                ),
            );
        }
    }
    mk.offset = msgs.len();
    mk.failures = 0;
    mk.last_error = None;
    mk.at = Some(Utc::now());
    write_marker(&root, id, &mk)?;
    // Opt-in auto skills: mine repeated patterns after consolidation. A failure here is never
    // fatal to consolidation.
    let skills = crate::memcfg::SkillSettings::load();
    if skills.auto_create_from_sessions {
        let store = crate::autoskill::AutoSkills::default_location();
        if let Err(e) = crate::autoskill::detect(eng, &store, &skills, false).await {
            tracing::warn!("auto skill detection failed: {e:#}");
        }
    }
    Ok(out)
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
    async fn failures_back_off() {
        let d = tempfile::tempdir().unwrap();
        let b = Arc::new(Fixed {
            reply: Mutex::new("not json".into()),
            prompts: Mutex::new(vec![]),
        });
        let e = eng(d.path(), b);
        let id = seed(&e, d.path(), 6);
        let later = Utc::now() + Duration::hours(2);
        for _ in 0..MAX_FAILURES {
            assert!(consolidate_session(&e, &id, false).await.is_err());
        }
        let mk = read_marker(e.sessions().root(), &id);
        assert_eq!(mk.failures, MAX_FAILURES);
        assert_eq!(mk.offset, 0);
        assert!(candidates(&e, Duration::minutes(30), later)
            .unwrap()
            .is_empty());
        assert!(consolidate_session(&e, &id, false)
            .await
            .unwrap()
            .skipped
            .is_some());
        assert!(e.memory().list().unwrap().is_empty());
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
