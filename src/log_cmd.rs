//! `dev-team log ...` (crew-log inspection) and `dev-team agents status|log` (member event log).
use crate::crewlog_proj::{self, PANEL_FOLDS};
use crate::store::crewlog::{self, CrewLog, Entry, Kind};
use crate::store::eventlog::{EventLog, MemberEvent};
use anyhow::{anyhow, bail, Result};
use clap::Subcommand;
use serde_json::Value;
use std::path::Path;

#[derive(Subcommand, Debug)]
pub enum LogCmd {
    /// List units that have a crew log.
    Ls {
        /// session (default), crew or member.
        #[arg(default_value = "session")]
        kind: String,
    },
    /// Print a unit's entries.
    Show {
        /// Session id (or unique prefix).
        id: String,
        #[arg(long, default_value = "session")]
        kind: String,
        /// Start after this seq.
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 200)]
        limit: usize,
        /// One JSON entry per line.
        #[arg(long)]
        json: bool,
    },
    /// Fold a session log: status, usage, timeline, tools, approvals, subagents (or `all`).
    Fold {
        name: String,
        /// Session id (or unique prefix).
        id: String,
    },
    /// Close a crashed session's open turn (appends deterministic `unknown` closers).
    Repair {
        id: String,
        /// Also close subagents with no terminal entry (only when none can still be running).
        #[arg(long)]
        close_children: bool,
    },
}

/// Resolve an exact id, else a unique prefix among the kind's units.
pub fn resolve_id(root: &Path, kind: Kind, id: &str) -> Result<String> {
    if CrewLog::exists(root, kind, id) {
        return Ok(id.to_string());
    }
    let hits: Vec<String> = CrewLog::list_units(root, kind)
        .into_iter()
        .map(|h| h.id)
        .filter(|i| i.starts_with(id))
        .collect();
    match hits.len() {
        1 => Ok(hits.into_iter().next().unwrap_or_default()),
        0 => bail!("no {} crew log matches {id:?}", kind.header_type()),
        n => bail!(
            "{n} {} crew logs match {id:?}; be more specific",
            kind.header_type()
        ),
    }
}

fn kind_arg(s: &str) -> Result<Kind> {
    Kind::parse(s).ok_or_else(|| anyhow!("unknown kind {s:?} (session, crew, member)"))
}

fn ts(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| ms.to_string())
}

fn clip(s: String, n: usize) -> String {
    if s.chars().count() <= n {
        s
    } else {
        s.chars().take(n).collect::<String>() + "..."
    }
}

pub fn format_entry(e: &Entry) -> String {
    format!(
        "{:>5}  {}  {:<8} {:<20} {}",
        e.seq,
        ts(e.time),
        e.src,
        e.type_,
        clip(e.data.to_string(), 140)
    )
}

pub fn run(cmd: LogCmd, root: &Path) -> Result<String> {
    match cmd {
        LogCmd::Ls { kind } => {
            let kind = kind_arg(&kind)?;
            let mut out = String::new();
            for h in CrewLog::list_units(root, kind) {
                let n = CrewLog::open(root, kind, &h.id)
                    .and_then(|l| l.tail_seq())
                    .unwrap_or(0);
                out.push_str(&format!("{}\t{}\t{n} entries\n", h.id, ts(h.created_at)));
            }
            Ok(out.trim_end().to_string())
        }
        LogCmd::Show {
            id,
            kind,
            after,
            limit,
            json,
        } => {
            let kind = kind_arg(&kind)?;
            let id = resolve_id(root, kind, &id)?;
            let log = CrewLog::open(root, kind, &id).map_err(|e| anyhow!("{e}"))?;
            let page = log.page(after, limit).map_err(|e| anyhow!("{e}"))?;
            let mut lines: Vec<String> = page
                .entries
                .iter()
                .map(|e| {
                    if json {
                        e.to_value().to_string()
                    } else {
                        format_entry(e)
                    }
                })
                .collect();
            if let Some(n) = page.next {
                lines.push(format!("-- more: --after {n} (tail {})", page.tail));
            }
            Ok(lines.join("\n"))
        }
        LogCmd::Fold { name, id } => {
            let id = resolve_id(root, Kind::Session, &id)?;
            let log = CrewLog::open(root, Kind::Session, &id).map_err(|e| anyhow!("{e}"))?;
            let (entries, damaged) = log.read_all().map_err(|e| anyhow!("{e}"))?;
            let v: Value = if name == "all" {
                let mut p = crewlog_proj::Projector::new(&log.header);
                for e in &entries {
                    p.apply(e);
                }
                p.view_all()
            } else {
                crewlog_proj::fold(&name, &log.header, &entries).ok_or_else(|| {
                    anyhow!(
                        "unknown fold {name:?} (one of {}, or all)",
                        PANEL_FOLDS.join(", ")
                    )
                })?
            };
            let mut s = serde_json::to_string_pretty(&v)?;
            if damaged > 0 {
                s.push_str(&format!("\n({damaged} damaged line(s) skipped)"));
            }
            Ok(s)
        }
        LogCmd::Repair { id, close_children } => {
            let id = resolve_id(root, Kind::Session, &id)?;
            let mut log = CrewLog::open(root, Kind::Session, &id).map_err(|e| anyhow!("{e}"))?;
            let n = log
                .repair_interrupted_turn(close_children)
                .map_err(|e| anyhow!("{e}"))?;
            Ok(format!("{n} closer(s) appended to {id}"))
        }
    }
}

/// `agents status <name>`: the four member projections, as JSON.
pub fn agent_status(log: &EventLog, name: &str) -> Result<String> {
    let snap = log.snapshot(name).map_err(|e| anyhow!("{e}"))?;
    let mut s = serde_json::to_string_pretty(&snap.to_value())?;
    if log.logged_name(name).is_none() {
        s.push_str("\n(no event log yet for this agent)");
    }
    Ok(s)
}

pub fn format_member_event(e: &MemberEvent) -> String {
    format!(
        "{:>5}  {}  {:<18} {}",
        e.seq,
        ts(e.time),
        e.type_,
        clip(e.data.to_string(), 140)
    )
}

/// `agents log <name>`: newest first.
pub fn agent_log(
    log: &EventLog,
    name: &str,
    before: Option<u64>,
    limit: usize,
    json: bool,
) -> Result<String> {
    let evs = log
        .history(name, before, limit)
        .map_err(|e| anyhow!("{e}"))?;
    Ok(evs
        .iter()
        .map(|e| {
            if json {
                e.to_value().to_string()
            } else {
                format_member_event(e)
            }
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

pub fn default_root() -> std::path::PathBuf {
    crewlog::default_root()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::crewlog::NewEntry;
    use serde_json::{json, Map};

    fn seeded() -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_path_buf();
        let mut l = CrewLog::create(&root, Kind::Session, "sess-abc123", Map::new()).unwrap();
        l.append_many(vec![
            NewEntry::gateway("turn/started", json!({"turn": 1})),
            NewEntry::gateway("tool/called", json!({"turn":1,"call_id":"c","name":"bash"})),
        ])
        .unwrap();
        (d, root)
    }

    #[test]
    fn ls_show_fold_repair_via_prefix() {
        let (_d, root) = seeded();
        let ls = run(
            LogCmd::Ls {
                kind: "session".into(),
            },
            &root,
        )
        .unwrap();
        assert!(ls.starts_with("sess-abc123\t") && ls.contains("2 entries"));
        let show = run(
            LogCmd::Show {
                id: "sess-ab".into(),
                kind: "session".into(),
                after: 0,
                limit: 1,
                json: false,
            },
            &root,
        )
        .unwrap();
        assert!(show.contains("turn/started") && show.contains("--after 1"));
        let js = run(
            LogCmd::Show {
                id: "sess".into(),
                kind: "session".into(),
                after: 1,
                limit: 10,
                json: true,
            },
            &root,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&js).unwrap()["type"],
            "tool/called"
        );
        let f = run(
            LogCmd::Fold {
                name: "tools".into(),
                id: "sess".into(),
            },
            &root,
        )
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&f).unwrap()["totals"]["open"],
            1
        );
        let all = run(
            LogCmd::Fold {
                name: "all".into(),
                id: "sess".into(),
            },
            &root,
        )
        .unwrap();
        assert!(serde_json::from_str::<Value>(&all)
            .unwrap()
            .get("status")
            .is_some());
        assert!(run(
            LogCmd::Fold {
                name: "bogus".into(),
                id: "sess".into()
            },
            &root
        )
        .is_err());
        let r = run(
            LogCmd::Repair {
                id: "sess".into(),
                close_children: false,
            },
            &root,
        )
        .unwrap();
        assert!(r.starts_with("2 closer(s)"));
        let r = run(
            LogCmd::Repair {
                id: "sess".into(),
                close_children: false,
            },
            &root,
        )
        .unwrap();
        assert!(r.starts_with("0 closer(s)"));
        assert!(resolve_id(&root, Kind::Session, "nope").is_err());
    }

    #[test]
    fn ambiguous_prefix_is_refused() {
        let (_d, root) = seeded();
        CrewLog::create(&root, Kind::Session, "sess-abd999", Map::new()).unwrap();
        assert!(resolve_id(&root, Kind::Session, "sess-ab").is_err());
        assert_eq!(
            resolve_id(&root, Kind::Session, "sess-abc").unwrap(),
            "sess-abc123"
        );
    }

    #[test]
    fn agent_status_and_log_render() {
        let d = tempfile::tempdir().unwrap();
        let log = EventLog::new(d.path());
        assert!(agent_status(&log, "dev")
            .unwrap()
            .contains("no event log yet"));
        log.append(
            "dev",
            None,
            "activity/record",
            json!({"ts": 5, "via": "chat"}),
        )
        .unwrap();
        log.append("dev", None, "member/message", json!({"ts": 6}))
            .unwrap();
        let s = agent_status(&log, "dev").unwrap();
        assert!(!s.contains("no event log yet") && s.contains("\"asOfSeq\": 2"));
        let l = agent_log(&log, "dev", None, 10, false).unwrap();
        assert!(l.lines().next().unwrap().contains("member/message"));
        let j = agent_log(&log, "dev", Some(2), 10, true).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&j).unwrap()["seq"], 1);
    }
}
