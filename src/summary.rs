//! Session summary: an intent-level description of a session so re-entering it is cheap (why the
//! person asked, what happened, what to do next). Stored as a sidecar `<id>.summary.json` beside the
//! transcript, never in it. Off by default (`session_summary = true` / `DEV_TEAM_SESSION_SUMMARY=1`)
//! because generation spends tokens on a turn the person did not ask to pay for.
//!
//! The organising unit is an *intent*: a goal pursued over one or more turn ranges. `status` (about
//! the work) and `verified` (about the result) are separate axes; `derive_state` collapses them.
use crate::engine::Engine;
use crate::types::{Block, Message, Role};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Params {
    pub min_user_turns: usize,
    pub regenerate_after_turns: usize,
    pub max_intents: usize,
    pub max_constraints: usize,
    pub assistant_excerpt_chars: usize,
}
impl Default for Params {
    fn default() -> Self {
        Self {
            min_user_turns: 2,
            regenerate_after_turns: 1,
            max_intents: 50,
            max_constraints: 50,
            assistant_excerpt_chars: 400,
        }
    }
}
impl Params {
    /// Out-of-range values clamp rather than fail.
    pub fn clamped(mut self) -> Self {
        self.min_user_turns = self.min_user_turns.max(1);
        self.regenerate_after_turns = self.regenerate_after_turns.max(1);
        self.max_intents = self.max_intents.clamp(1, 500);
        self.max_constraints = self.max_constraints.min(500);
        self.assistant_excerpt_chars = self.assistant_excerpt_chars.clamp(40, 4000);
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NextStep {
    pub what: String,
    #[serde(default)]
    pub why: String,
    #[serde(default)]
    pub expect: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Intent {
    pub title: String,
    /// `[first_user_turn, last_user_turn]` pairs, 1-based; may overlap.
    pub ranges: Vec<[usize; 2]>,
    /// active | completed | abandoned
    pub status: String,
    /// about the result, independent of status
    pub verified: Option<bool>,
    /// in-progress | done | needs-you | dropped (derived)
    pub state: String,
    pub last_touched_turn: usize,
    pub origin_turn: Option<usize>,
    #[serde(default)]
    pub initial_intent: String,
    #[serde(default)]
    pub progress: String,
    #[serde(default)]
    pub next_steps: Vec<NextStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Summary {
    pub generated_at: DateTime<Utc>,
    /// User turns in the transcript when this was generated.
    pub user_turns: usize,
    pub intents: Vec<Intent>,
    pub constraints: Vec<String>,
}

/// abandoned -> dropped; completed+verified=false -> needs-you; completed -> done; active -> in-progress.
pub fn derive_state(status: &str, verified: Option<bool>) -> &'static str {
    match (status, verified) {
        ("abandoned", _) => "dropped",
        ("completed", Some(false)) => "needs-you",
        ("completed", _) => "done",
        _ => "in-progress",
    }
}

// ---------------------------------------------------------------------------------------------
// extraction

fn is_plain_user(m: &Message) -> bool {
    m.role == Role::User
        && !m.content.is_empty()
        && m.content.iter().all(|b| matches!(b, Block::Text { .. }))
}

pub fn count_user_turns(msgs: &[Message]) -> usize {
    msgs.iter().filter(|m| is_plain_user(m)).count()
}

/// Head+tail excerpt of `s`, at most about `n` chars, marking the cut.
fn excerpt(s: &str, n: usize) -> String {
    let s = s.trim();
    let len = s.chars().count();
    if len <= n {
        return s.to_string();
    }
    let half = n / 2;
    let head: String = s.chars().take(half).collect();
    let tail: String = s.chars().skip(len - half).collect();
    format!("{head} [...] {tail}")
}

/// Transcript as the summarizer reads it: numbered user turns (full text, clipped hard), assistant
/// replies as head/tail excerpts, tools reduced to names. Tool results are dropped (bulk, and the
/// likeliest place for secrets); user text is redacted.
pub fn extract(msgs: &[Message], p: &Params) -> String {
    let mut out = String::new();
    let mut turn = 0usize;
    let mut tools: Vec<String> = vec![];
    let flush_tools = |out: &mut String, tools: &mut Vec<String>| {
        if !tools.is_empty() {
            out.push_str(&format!("  (tools: {})\n", tools.join(", ")));
            tools.clear();
        }
    };
    for m in msgs {
        if is_plain_user(m) {
            flush_tools(&mut out, &mut tools);
            turn += 1;
            out.push_str(&format!(
                "[turn {turn}] USER: {}\n",
                crate::redact::redact(&excerpt(&m.text(), 2000))
            ));
            continue;
        }
        if m.role != Role::Assistant {
            continue; // tool results
        }
        for b in &m.content {
            match b {
                Block::Text { text } if !text.trim().is_empty() => out.push_str(&format!(
                    "  ASSISTANT: {}\n",
                    crate::redact::redact(&excerpt(text, p.assistant_excerpt_chars))
                )),
                Block::ToolUse { name, .. } if !tools.contains(name) => {
                    tools.push(name.clone());
                }
                _ => {}
            }
        }
    }
    flush_tools(&mut out, &mut tools);
    out
}

pub const SYSTEM_PROMPT: &str =
    "You write intent-level session summaries so a person returning to work can \
re-enter it quickly. Output ONLY one JSON object, no prose, no code fences.";

pub fn build_prompt(extracted: &str, p: &Params) -> String {
    format!(
        "Summarize this session by INTENT: a goal the person pursued, which can span many turns (not a per-turn \
log, not a diff). If they pivoted, produce several intents.\n\n\
Schema: {{\"intents\":[{{\"title\":str (the goal in the person's terms),\"ranges\":[[first_user_turn,last_user_turn],...] \
(1-based, may overlap),\"status\":\"active\"|\"completed\"|\"abandoned\",\"verified\":true|false|null (about the \
RESULT, independent of status),\"origin_turn\":int|null,\"initial_intent\":str (why it started),\"progress\":str \
(a runbook of what is true NOW, not a history),\"next_steps\":[{{\"what\":str,\"why\":str,\"expect\":str}}]}}],\
\"constraints\":[str]}}\n\n\
Rules: completed with verified=false means the work was discussed to an end but the goal was never confirmed \
(diagnosed but not fixed, merged but not run) - say so rather than claiming success. Never mark verified=true \
unless the transcript shows the result being checked. `constraints` are recurring operational facts about running \
this project (a required flag, a step that must follow a change, a name the user corrected), at most {}. \
Do not invent facts; omit what the transcript does not show.\n\n<session>\n{extracted}</session>",
        p.max_constraints
    )
}

/// Pull the JSON object out of a model reply (tolerates fences and surrounding prose).
fn json_object(text: &str) -> Option<Value> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str(&text[start..=end]).ok()
}

fn str_of(v: &Value, k: &str, max: usize) -> String {
    v.get(k)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(max)
        .collect()
}

/// Parse a model reply into a summary, clamping everything. `user_turns` bounds the turn numbers.
pub fn parse_response(text: &str, user_turns: usize, p: &Params) -> Result<Summary> {
    let v = json_object(text).context("summary reply contained no JSON object")?;
    let mut intents = vec![];
    for iv in v
        .get("intents")
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let title = str_of(&iv, "title", 200);
        if title.is_empty() {
            continue;
        }
        let mut ranges: Vec<[usize; 2]> = vec![];
        for r in iv
            .get("ranges")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let a = r.as_array().map(|a| a.as_slice()).unwrap_or(&[]);
            if let (Some(lo), Some(hi)) = (
                a.first().and_then(|x| x.as_u64()),
                a.get(1).and_then(|x| x.as_u64()),
            ) {
                let (lo, hi) = (lo.max(1) as usize, (hi as usize).min(user_turns.max(1)));
                if lo <= hi {
                    ranges.push([lo, hi]);
                }
            }
        }
        if ranges.is_empty() {
            continue; // an intent with no turns cannot be located
        }
        let status = match str_of(&iv, "status", 20).as_str() {
            s @ ("active" | "completed" | "abandoned") => s.to_string(),
            _ => "active".to_string(),
        };
        let verified = iv.get("verified").and_then(|x| x.as_bool());
        let last = ranges.iter().map(|r| r[1]).max().unwrap_or(0);
        let next_steps = iv
            .get("next_steps")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|n| {
                        let what = str_of(n, "what", 300);
                        (!what.is_empty()).then(|| NextStep {
                            what,
                            why: str_of(n, "why", 300),
                            expect: str_of(n, "expect", 300),
                        })
                    })
                    .take(10)
                    .collect()
            })
            .unwrap_or_default();
        intents.push(Intent {
            state: derive_state(&status, verified).to_string(),
            title,
            ranges,
            status,
            verified,
            last_touched_turn: last,
            origin_turn: iv
                .get("origin_turn")
                .and_then(|x| x.as_u64())
                .map(|n| n as usize)
                .filter(|n| *n >= 1 && *n <= user_turns),
            initial_intent: str_of(&iv, "initial_intent", 500),
            progress: str_of(&iv, "progress", 1500),
            next_steps,
        });
    }
    // the oldest-touched tail is dropped, then shown most-recently-touched first
    intents.sort_by_key(|i| std::cmp::Reverse(i.last_touched_turn));
    intents.truncate(p.max_intents);
    let constraints: Vec<String> = v
        .get("constraints")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|c| c.as_str())
                .map(|c| c.trim().chars().take(300).collect::<String>())
                .filter(|c| !c.is_empty())
                .take(p.max_constraints)
                .collect()
        })
        .unwrap_or_default();
    Ok(Summary {
        generated_at: Utc::now(),
        user_turns,
        intents,
        constraints,
    })
}

// ---------------------------------------------------------------------------------------------
// sidecar

#[derive(Debug, Clone)]
pub struct SummaryStore {
    root: PathBuf,
}
impl SummaryStore {
    pub fn new(sessions_root: impl Into<PathBuf>) -> Self {
        Self {
            root: sessions_root.into(),
        }
    }
    fn path(&self, id: &str) -> Result<PathBuf> {
        anyhow::ensure!(
            !id.is_empty()
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "invalid session id: {id:?}"
        );
        Ok(self.root.join(format!("{id}.summary.json")))
    }
    pub fn read(&self, id: &str) -> Option<Summary> {
        let s = std::fs::read_to_string(self.path(id).ok()?).ok()?;
        serde_json::from_str(&s).ok()
    }
    pub fn write(&self, id: &str, s: &Summary) -> Result<()> {
        crate::store::atomic_write(&self.path(id)?, &serde_json::to_vec_pretty(s)?)
    }
}

/// Whether a (re)generation is due: enough user turns, and enough new ones since the last one.
pub fn due(user_turns: usize, existing: Option<&Summary>, p: &Params) -> bool {
    if user_turns < p.min_user_turns {
        return false;
    }
    match existing {
        None => true,
        Some(s) => user_turns >= s.user_turns + p.regenerate_after_turns,
    }
}

/// Generate and store the summary for a session. `force` ignores the `due` gate (explicit
/// request); the master `session_summary` switch is checked by `maybe_generate`.
pub async fn generate(
    eng: &Engine,
    session_id: &str,
    p: &Params,
    force: bool,
) -> Result<Option<Summary>> {
    let p = p.clone().clamped();
    let msgs = eng.sessions().load(session_id)?;
    let turns = count_user_turns(&msgs);
    let store = SummaryStore::new(eng.sessions().root());
    let existing = store.read(session_id);
    if !force && !due(turns, existing.as_ref(), &p) {
        return Ok(existing);
    }
    if turns == 0 {
        return Ok(None);
    }
    let meta = eng.sessions().meta(session_id)?;
    let prompt = build_prompt(&extract(&msgs, &p), &p);
    let reply = eng
        .complete(&meta.backend, SYSTEM_PROMPT, &prompt, None, &meta.cwd)
        .await?;
    let s = parse_response(&reply, turns, &p)?;
    store.write(session_id, &s)?;
    Ok(Some(s))
}

/// Turn-end hook: no-op unless the feature is enabled in config.
pub async fn maybe_generate(eng: &Engine, session_id: &str) -> Result<Option<Summary>> {
    if !eng.config().session_summary {
        return Ok(None);
    }
    generate(eng, session_id, &Params::default(), false).await
}

pub fn render(s: &Summary) -> String {
    let mut out = String::new();
    for i in &s.intents {
        out.push_str(&format!(
            "[{}] {} (turns {})\n",
            i.state,
            i.title,
            i.ranges
                .iter()
                .map(|r| if r[0] == r[1] {
                    r[0].to_string()
                } else {
                    format!("{}-{}", r[0], r[1])
                })
                .collect::<Vec<_>>()
                .join(", ")
        ));
        if !i.initial_intent.is_empty() {
            out.push_str(&format!("  why: {}\n", i.initial_intent));
        }
        if !i.progress.is_empty() {
            out.push_str(&format!("  now: {}\n", i.progress));
        }
        for n in &i.next_steps {
            out.push_str(&format!("  next: {}", n.what));
            if !n.why.is_empty() {
                out.push_str(&format!(" - {}", n.why));
            }
            out.push('\n');
        }
    }
    if !s.constraints.is_empty() {
        out.push_str("constraints:\n");
        for c in &s.constraints {
            out.push_str(&format!("  - {c}\n"));
        }
    }
    out
}

pub fn sidecar_path(root: &Path, id: &str) -> PathBuf {
    root.join(format!("{id}.summary.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_table() {
        assert_eq!(derive_state("abandoned", Some(true)), "dropped");
        assert_eq!(derive_state("completed", Some(false)), "needs-you");
        assert_eq!(derive_state("completed", Some(true)), "done");
        assert_eq!(derive_state("completed", None), "done");
        assert_eq!(derive_state("active", Some(false)), "in-progress");
    }

    #[test]
    fn extract_numbers_turns_drops_tool_results_and_redacts() {
        let msgs = vec![
            Message::user_text("fix the build"),
            Message {
                role: Role::Assistant,
                content: vec![
                    Block::Text {
                        text: "looking".into(),
                    },
                    Block::ToolUse {
                        id: "1".into(),
                        name: "bash".into(),
                        input: serde_json::json!({}),
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![Block::ToolResult {
                    tool_use_id: "1".into(),
                    content: "SECRET-BULK-OUTPUT".into(),
                    is_error: false,
                }],
            },
            Message::assistant_text(format!("{} END", "a".repeat(2000))),
            Message::user_text("thanks, now deploy"),
        ];
        let e = extract(&msgs, &Params::default());
        assert!(e.contains("[turn 1] USER: fix the build"));
        assert!(e.contains("[turn 2] USER: thanks, now deploy"));
        assert!(e.contains("(tools: bash)"));
        assert!(!e.contains("SECRET-BULK-OUTPUT"));
        assert!(e.contains("[...]") && e.contains("END"));
        assert_eq!(count_user_turns(&msgs), 2);
    }

    #[test]
    fn parse_clamps_and_derives() {
        let reply = r#"Here you go:
```json
{"intents":[
 {"title":"old","ranges":[[1,2]],"status":"completed","verified":true,"next_steps":[{"what":"x"}]},
 {"title":"fix build","ranges":[[2,9],[1,1]],"status":"completed","verified":false,"origin_turn":99,"progress":"p"},
 {"title":"bad status","ranges":[[3,3]],"status":"weird"},
 {"title":"no ranges","ranges":[]},
 {"title":"","ranges":[[1,1]]}
],"constraints":["use --release", "", "b"]}
```"#;
        let p = Params {
            max_constraints: 2,
            ..Default::default()
        };
        let s = parse_response(reply, 3, &p).unwrap();
        assert_eq!(s.intents.len(), 3);
        // sorted by last touched desc; turn numbers clamped to the 3 user turns
        assert_eq!(s.intents[0].last_touched_turn, 3);
        let fb = s.intents.iter().find(|i| i.title == "fix build").unwrap();
        assert_eq!(fb.ranges, vec![[2, 3], [1, 1]]);
        assert_eq!(fb.state, "needs-you");
        assert_eq!(fb.origin_turn, None);
        let bs = s.intents.iter().find(|i| i.title == "bad status").unwrap();
        assert_eq!(
            (bs.status.as_str(), bs.state.as_str()),
            ("active", "in-progress")
        );
        assert_eq!(s.constraints, vec!["use --release", "b"]);
        assert!(parse_response("no json here", 3, &p).is_err());
        let capped = parse_response(
            reply,
            3,
            &Params {
                max_intents: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(capped.intents.len(), 1);
    }

    #[test]
    fn due_gate() {
        let p = Params {
            regenerate_after_turns: 2,
            ..Default::default()
        };
        assert!(!due(1, None, &p));
        assert!(due(2, None, &p));
        let s = Summary {
            generated_at: Utc::now(),
            user_turns: 2,
            intents: vec![],
            constraints: vec![],
        };
        assert!(!due(3, Some(&s), &p));
        assert!(due(4, Some(&s), &p));
        let c = Params {
            min_user_turns: 0,
            regenerate_after_turns: 0,
            max_intents: 0,
            max_constraints: 9999,
            assistant_excerpt_chars: 1,
        }
        .clamped();
        assert_eq!(
            (
                c.min_user_turns,
                c.max_intents,
                c.max_constraints,
                c.assistant_excerpt_chars
            ),
            (1, 1, 500, 40)
        );
    }

    #[test]
    fn sidecar_roundtrip_and_render() {
        let d = tempfile::tempdir().unwrap();
        let st = SummaryStore::new(d.path());
        assert!(st.read("a").is_none());
        let s = parse_response(
            r#"{"intents":[{"title":"t","ranges":[[1,2]],"status":"active","next_steps":[{"what":"go","why":"because"}]}],"constraints":["c"]}"#,
            2,
            &Params::default(),
        )
        .unwrap();
        st.write("a", &s).unwrap();
        assert_eq!(st.read("a").unwrap(), s);
        assert!(st.write("../x", &s).is_err());
        let r = render(&s);
        assert!(
            r.contains("[in-progress] t (turns 1-2)")
                && r.contains("next: go - because")
                && r.contains("- c")
        );
    }
}
