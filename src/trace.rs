//! Per-turn span files and `dev-team trace show|list`.
//!
//! The engine taps each turn's event stream ([`tap`]); when the turn ends one JSON record
//! (turn timing, model, tokens, and one span per tool call) is appended to
//! `<home>/trace/<session>.jsonl`. `trace show <key>` renders the record as a waterfall.
//! Local files only: nothing leaves the machine.
use crate::types::{Event, EventTx};
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Records kept per session file (oldest are dropped).
pub const MAX_TURNS_PER_FILE: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Span {
    pub name: String,
    /// `tool` | `model`
    pub kind: String,
    pub start_ms: u64,
    pub dur_ms: u64,
    #[serde(default)]
    pub error: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TurnTrace {
    pub session: String,
    pub turn: u64,
    pub started_at: String,
    pub depth: u32,
    pub duration_ms: u64,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub ttft_ms: Option<u64>,
    pub spans: Vec<Span>,
}

pub fn trace_dir() -> PathBuf {
    crate::paths::home().join("trace")
}

fn file_for(dir: &Path, session: &str) -> Result<PathBuf> {
    if session.is_empty() || session.contains(['/', '\\', '\0']) || session.contains("..") {
        bail!("invalid session id `{session}`");
    }
    Ok(dir.join(format!("{session}.jsonl")))
}

/// Accumulates one turn's spans from its event stream.
pub struct Builder {
    session: String,
    depth: u32,
    t0: Instant,
    started_at: String,
    open: HashMap<String, (String, u64)>,
    spans: Vec<Span>,
    stats: Option<crate::usage::TurnStats>,
}

impl Builder {
    pub fn new(session: &str, depth: u32) -> Self {
        Self {
            session: session.to_string(),
            depth,
            t0: Instant::now(),
            started_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            open: HashMap::new(),
            spans: vec![],
            stats: None,
        }
    }

    fn ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    pub fn event(&mut self, e: &Event) {
        match e {
            Event::ToolStart { id, name, .. } => {
                self.open.insert(id.clone(), (name.clone(), self.ms()));
            }
            Event::ToolEnd { id, is_error, .. } => {
                if let Some((name, start)) = self.open.remove(id) {
                    let end = self.ms();
                    self.spans.push(Span {
                        name,
                        kind: "tool".into(),
                        start_ms: start,
                        dur_ms: end.saturating_sub(start),
                        error: *is_error,
                    });
                }
            }
            Event::Stats(s) => self.stats = Some(s.clone()),
            _ => {}
        }
    }

    pub fn finish(mut self, turn: u64) -> TurnTrace {
        let total = self.ms();
        // Tool calls cut short by cancellation are closed at the end of the turn.
        let open: Vec<_> = self.open.drain().collect();
        for (_, (name, start)) in open {
            self.spans.push(Span {
                name,
                kind: "tool".into(),
                start_ms: start,
                dur_ms: total.saturating_sub(start),
                error: true,
            });
        }
        self.spans.sort_by_key(|s| s.start_ms);
        let st = self.stats.unwrap_or_default();
        if let Some(tt) = st.ttft_ms {
            self.spans.insert(
                0,
                Span {
                    name: "first token".into(),
                    kind: "model".into(),
                    start_ms: 0,
                    dur_ms: tt,
                    error: false,
                },
            );
        }
        TurnTrace {
            session: self.session,
            turn,
            started_at: self.started_at,
            depth: self.depth,
            duration_ms: if st.duration_ms > 0 {
                st.duration_ms
            } else {
                total
            },
            model: st.model,
            input_tokens: st.input_tokens,
            output_tokens: st.output_tokens,
            ttft_ms: st.ttft_ms,
            spans: self.spans,
        }
    }
}

/// Append a record, numbering it after the file's last turn and capping the file.
pub fn append(dir: &Path, mut t: TurnTrace) -> Result<u64> {
    std::fs::create_dir_all(dir)?;
    let f = file_for(dir, &t.session)?;
    let _lock = crate::store::FileLock::acquire(&f.with_extension("lock"))?;
    let mut all = read(&f);
    t.turn = all.last().map(|x| x.turn + 1).unwrap_or(1);
    all.push(t.clone());
    if all.len() > MAX_TURNS_PER_FILE {
        let cut = all.len() - MAX_TURNS_PER_FILE;
        all.drain(..cut);
    }
    let mut body = String::new();
    for r in &all {
        body.push_str(&serde_json::to_string(r)?);
        body.push('\n');
    }
    crate::store::atomic_write(&f, body.as_bytes())?;
    Ok(t.turn)
}

fn read(f: &Path) -> Vec<TurnTrace> {
    std::fs::read_to_string(f)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Forward events unchanged while recording the turn; the returned handle completes after the
/// turn's channel closes and the record is written. `None` when tracing is off
/// (`DEV_TEAM_TRACE=0`).
pub fn tap(
    session: &str,
    depth: u32,
    downstream: EventTx,
) -> (EventTx, Option<tokio::task::JoinHandle<()>>) {
    tap_in(trace_dir(), session, depth, downstream)
}

pub fn tap_in(
    dir: PathBuf,
    session: &str,
    depth: u32,
    downstream: EventTx,
) -> (EventTx, Option<tokio::task::JoinHandle<()>>) {
    if matches!(
        std::env::var("DEV_TEAM_TRACE").as_deref(),
        Ok("0" | "off" | "false")
    ) || tokio::runtime::Handle::try_current().is_err()
    {
        return (downstream, None);
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let mut b = Builder::new(session, depth);
    let h = tokio::spawn(async move {
        while let Some(e) = rx.recv().await {
            b.event(&e);
            let _ = downstream.send(e);
        }
        let _ = append(&dir, b.finish(0));
    });
    (tx, Some(h))
}

// ---- rendering -------------------------------------------------------------------------

const BAR: usize = 40;

pub fn render(t: &TurnTrace) -> String {
    let total = t.duration_ms.max(1);
    let mut out = format!(
        "{}#{}  {}  {}ms  model {}  tokens in {} / out {}{}\n",
        t.session,
        t.turn,
        t.started_at,
        t.duration_ms,
        t.model.as_deref().unwrap_or("-"),
        t.input_tokens,
        t.output_tokens,
        if t.depth > 0 {
            format!("  (depth {})", t.depth)
        } else {
            String::new()
        }
    );
    if t.spans.is_empty() {
        out.push_str("  (no tool calls)\n");
    }
    for s in &t.spans {
        let off = ((s.start_ms as f64 / total as f64) * BAR as f64).round() as usize;
        let off = off.min(BAR - 1);
        let w =
            (((s.dur_ms as f64 / total as f64) * BAR as f64).round() as usize).clamp(1, BAR - off);
        out.push_str(&format!(
            "  {:<24} |{}{}{}| {}ms{}\n",
            s.name.chars().take(24).collect::<String>(),
            " ".repeat(off),
            "#".repeat(w),
            " ".repeat(BAR - off - w),
            s.dur_ms,
            if s.error { "  [error]" } else { "" }
        ));
    }
    out
}

/// Resolve `key` (`<session>`, `<session>#<n>`, or a session id prefix) to one turn record.
pub fn lookup(dir: &Path, key: &str) -> Result<TurnTrace> {
    let (sess, turn) = match key.rsplit_once('#') {
        Some((s, n)) => (
            s,
            Some(
                n.parse::<u64>()
                    .map_err(|_| anyhow!("bad turn number in `{key}`"))?,
            ),
        ),
        None => (key, None),
    };
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map_err(|_| anyhow!("no trace files yet ({})", dir.display()))?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".jsonl"))
                .map(String::from)
        })
        .filter(|n| n.starts_with(sess))
        .collect();
    names.sort();
    let name = match names.as_slice() {
        [] => bail!("no trace for `{sess}`"),
        [one] => one.clone(),
        many => match many.iter().find(|n| n.as_str() == sess) {
            Some(n) => n.clone(),
            None => bail!(
                "`{sess}` matches {} sessions; give more of the id",
                many.len()
            ),
        },
    };
    let recs = read(&file_for(dir, &name)?);
    match turn {
        Some(n) => recs
            .into_iter()
            .find(|r| r.turn == n)
            .ok_or_else(|| anyhow!("session {name} has no traced turn {n}")),
        None => recs
            .into_iter()
            .last()
            .ok_or_else(|| anyhow!("trace file for {name} is empty")),
    }
}

pub fn list(dir: &Path) -> Vec<(String, usize, String)> {
    let mut v = vec![];
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let Some(name) = e
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".jsonl").map(String::from))
            else {
                continue;
            };
            let recs = read(&e.path());
            if let Some(last) = recs.last() {
                v.push((name, recs.len(), last.started_at.clone()));
            }
        }
    }
    v.sort_by(|a, b| b.2.cmp(&a.2));
    v
}

#[derive(clap::Subcommand, Debug, Clone)]
pub enum TraceCmd {
    /// Waterfall of one turn: `<session>` (latest turn), `<session>#<n>`, or an id prefix.
    Show {
        key: String,
        #[arg(long)]
        json: bool,
    },
    /// Sessions that have trace files, newest first.
    List,
}

pub fn run_cmd(cmd: TraceCmd, dir: &Path) -> Result<String> {
    match cmd {
        TraceCmd::Show { key, json } => {
            let t = lookup(dir, &key)?;
            Ok(if json {
                serde_json::to_string_pretty(&t)?
            } else {
                render(&t).trim_end().to_string()
            })
        }
        TraceCmd::List => {
            let l = list(dir);
            if l.is_empty() {
                return Ok("no traced turns yet".into());
            }
            Ok(l.iter()
                .map(|(n, c, at)| format!("{n}\t{c} turn(s)\tlast {at}"))
                .collect::<Vec<_>>()
                .join("\n"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(sess: &str, dur: u64) -> TurnTrace {
        TurnTrace {
            session: sess.into(),
            turn: 0,
            started_at: "2026-01-01T00:00:00.000Z".into(),
            depth: 0,
            duration_ms: dur,
            model: Some("m".into()),
            input_tokens: 10,
            output_tokens: 5,
            ttft_ms: None,
            spans: vec![Span {
                name: "bash".into(),
                kind: "tool".into(),
                start_ms: 100,
                dur_ms: 400,
                error: false,
            }],
        }
    }

    #[test]
    fn append_numbers_turns_and_lookup_resolves_prefixes() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(append(d.path(), rec("abc123", 1000)).unwrap(), 1);
        assert_eq!(append(d.path(), rec("abc123", 2000)).unwrap(), 2);
        append(d.path(), rec("zzz", 5)).unwrap();
        assert_eq!(lookup(d.path(), "abc").unwrap().turn, 2);
        assert_eq!(lookup(d.path(), "abc123#1").unwrap().duration_ms, 1000);
        assert!(lookup(d.path(), "abc123#9").is_err());
        assert!(lookup(d.path(), "nope").is_err());
        assert!(append(d.path(), rec("../x", 1)).is_err());
        assert_eq!(list(d.path()).len(), 2);
    }

    #[test]
    fn builder_pairs_tool_events_and_closes_dangling() {
        let mut b = Builder::new("s", 1);
        b.event(&Event::ToolStart {
            id: "1".into(),
            name: "read_file".into(),
            input: serde_json::json!({}),
        });
        b.event(&Event::ToolEnd {
            id: "1".into(),
            output: "x".into(),
            is_error: false,
        });
        b.event(&Event::ToolStart {
            id: "2".into(),
            name: "bash".into(),
            input: serde_json::json!({}),
        });
        let t = b.finish(0);
        assert_eq!(t.spans.len(), 2);
        assert!(t.spans.iter().any(|s| s.name == "bash" && s.error));
        assert_eq!(t.depth, 1);
    }

    #[test]
    fn render_draws_a_bar_per_span() {
        let r = render(&rec("s", 1000));
        assert!(
            r.contains("bash") && r.contains('#') && r.contains("400ms"),
            "{r}"
        );
    }

    #[tokio::test]
    async fn tap_forwards_events_and_writes_a_record() {
        let d = tempfile::tempdir().unwrap();
        let (down, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (tx, h) = tap_in(d.path().to_path_buf(), "tapsess", 0, down);
        tx.send(Event::Text("hi".into())).unwrap();
        tx.send(Event::ToolStart {
            id: "1".into(),
            name: "ls".into(),
            input: serde_json::json!({}),
        })
        .unwrap();
        tx.send(Event::ToolEnd {
            id: "1".into(),
            output: "".into(),
            is_error: false,
        })
        .unwrap();
        drop(tx);
        h.unwrap().await.unwrap();
        assert!(matches!(rx.recv().await, Some(Event::Text(_))));
        let t = lookup(d.path(), "tapsess").unwrap();
        assert_eq!(t.spans.len(), 1);
    }
}
