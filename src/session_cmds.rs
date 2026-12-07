//! CLI glue for the M3 session features: work ledger, summary, consolidation, search, /side.
//! Kept out of cli.rs so that file only carries dispatch lines.
use crate::engine::Engine;
use crate::session_search::{self, Query};
use crate::store::ledger::LedgerStore;
use crate::store::sessions::SessionMeta;
use crate::types::Role;
use crate::{consolidate, side, summary};
use anyhow::{bail, Result};
use chrono::{DateTime, Duration, NaiveDate, Utc};

/// `7d`, `12h`, `30m`, or `YYYY-MM-DD` -> an instant.
pub fn parse_since(s: &str) -> Result<DateTime<Utc>> {
    let s = s.trim();
    let bad = || anyhow::anyhow!("bad --since {s:?} (use 7d, 12h, 30m or YYYY-MM-DD)");
    // `Duration::days(n)` and `now - d` panic when out of range; user input must not.
    let ago = |d: Option<Duration>| -> Result<DateTime<Utc>> {
        d.and_then(|d| Utc::now().checked_sub_signed(d))
            .ok_or_else(bad)
    };
    if let Some(n) = s.strip_suffix('d').and_then(|n| n.parse::<i64>().ok()) {
        return ago(Duration::try_days(n));
    }
    if let Some(n) = s.strip_suffix('h').and_then(|n| n.parse::<i64>().ok()) {
        return ago(Duration::try_hours(n));
    }
    if let Some(n) = s.strip_suffix('m').and_then(|n| n.parse::<i64>().ok()) {
        return ago(Duration::try_minutes(n));
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(d.and_hms_opt(0, 0, 0).unwrap().and_utc());
    }
    bail!("bad --since {s:?} (use 7d, 12h, 30m or YYYY-MM-DD)")
}

pub fn parse_role(s: &str) -> Result<Role> {
    match s.to_lowercase().as_str() {
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        o => bail!("bad --role {o:?} (user or assistant)"),
    }
}

pub struct SearchArgs {
    pub query: Vec<String>,
    pub agent: Option<String>,
    pub cwd: Option<String>,
    pub since: Option<String>,
    pub role: Option<String>,
    pub limit: usize,
}

pub fn search_cmd(eng: &Engine, a: SearchArgs) -> Result<()> {
    let q = Query {
        terms: session_search::parse_terms(&a.query.join(" ")),
        agent: a.agent,
        cwd: a.cwd,
        since: a.since.as_deref().map(parse_since).transpose()?,
        role: a.role.as_deref().map(parse_role).transpose()?,
        limit: a.limit,
    };
    if q.terms.is_empty() {
        bail!("empty search query");
    }
    for h in session_search::search(eng.sessions(), &q)? {
        println!(
            "{}\t{}\t{}\t{}x\t{}",
            h.meta.id,
            h.meta.updated.format("%Y-%m-%d"),
            h.meta.agent,
            h.matches,
            h.snippet
        );
    }
    Ok(())
}

pub fn ledger_cmd(eng: &Engine, id: &str) -> Result<()> {
    let id = eng.sessions().resolve(id)?;
    let st = LedgerStore::new(eng.sessions().root()).read(&id);
    if !st.has_content() {
        println!("no work ledger for session {id}");
    } else {
        println!("{}", st.read_json(crate::ledger_tools::READ_BUDGET_CHARS));
    }
    Ok(())
}

pub async fn summary_cmd(eng: &Engine, id: &str, generate: bool) -> Result<()> {
    summary_cmd_json(eng, id, generate, false).await
}

/// `sessions summary`, optionally `--json`. A forced `--generate` never races a generation that
/// is already in flight and is refused while the session's turn is running.
pub async fn summary_cmd_json(eng: &Engine, id: &str, generate: bool, json: bool) -> Result<()> {
    let id = eng.sessions().resolve(id)?;
    if generate {
        if crate::lifecycle::global().status(&id).running {
            anyhow::bail!(
                "session {id} has a turn running: generate after it ends (skip reason: running)"
            );
        }
        if eng.sessions().meta(&id)?.memory_off() {
            anyhow::bail!(
                "session {id} is incognito/temporary: no summary (skip reason: memory_mode)"
            );
        }
    }
    let s = if generate {
        let Some(_g) = summary::try_claim(eng.sessions().root(), &id) else {
            anyhow::bail!(
                "a summary generation for {id} is already in flight (skip reason: in_flight)"
            );
        };
        summary::generate(eng, &id, &summary::Params::load(), true).await?
    } else {
        summary::SummaryStore::new(eng.sessions().root()).read(&id)
    };
    let turns = summary::count_user_turns(&eng.sessions().load(&id)?);
    if json {
        let v = match &s {
            Some(s) => {
                let mut v = serde_json::to_value(s)?;
                v["stale"] = serde_json::json!(summary::is_stale(s, turns));
                v["current_user_turns"] = serde_json::json!(turns);
                v
            }
            None => serde_json::json!({"summary": null, "current_user_turns": turns}),
        };
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    match s {
        Some(s) => {
            if summary::is_stale(&s, turns) {
                println!("STALE: generated at {} user turn(s), session now has {turns}", s.user_turns);
            }
            print!("{}", summary::render(&s))
        }
        None => println!(
            "no summary for session {id} (use --generate; automatic generation needs `session_summary = true`)"
        ),
    }
    Ok(())
}

pub async fn consolidate_cmd(eng: &Engine, id: Option<&str>, idle_mins: Option<i64>) -> Result<()> {
    if let Some(id) = id {
        let id = eng.sessions().resolve(id)?;
        let o = consolidate::consolidate_session(eng, &id, true).await?;
        print_outcome(&o);
        return Ok(());
    }
    let idle = Duration::try_minutes(idle_mins.unwrap_or(consolidate::DEFAULT_IDLE_SECS / 60))
        .ok_or_else(|| anyhow::anyhow!("--idle-mins is out of range"))?;
    let results = consolidate::run_pass(eng, idle).await?;
    if results.is_empty() {
        println!("no idle sessions to consolidate");
    }
    for (id, r) in results {
        match r {
            Ok(o) => print_outcome(&o),
            Err(e) => eprintln!("{id}: consolidation failed: {e:#}"),
        }
    }
    Ok(())
}

fn print_outcome(o: &consolidate::Outcome) {
    match &o.skipped {
        Some(why) => println!("{}: skipped ({why})", o.session_id),
        None => println!(
            "{}: +{} facts, +{} lessons",
            o.session_id, o.facts_added, o.lessons_added
        ),
    }
}

/// In-chat slash commands owned by this module. Returns `Ok(true)` if `cmd` was handled.
pub async fn chat_slash(eng: &Engine, meta: &SessionMeta, cmd: &str, arg: &str) -> Result<bool> {
    match cmd {
        "side" | "btw" if arg.trim() == "close" => {
            println!(
                "side conversation closed ({} turn(s) dropped)",
                side::close(&meta.id)
            );
            Ok(true)
        }
        "side" | "btw" if arg.trim().is_empty() => {
            let h = side::side_history(&meta.id);
            if h.is_empty() {
                println!("no side conversation (usage: /side <question>, /side close)");
            }
            for (q, a) in h {
                println!("Q: {q}\nA: {a}\n");
            }
            Ok(true)
        }
        "side" | "btw" => {
            match side::ask(eng, &meta.id, arg).await {
                Ok(a) => println!("{a}"),
                Err(e) => eprintln!("error: {e:#}"),
            }
            Ok(true)
        }
        "workflow" | "workflows" => {
            let store = crate::workflows::store::Store::default_location();
            if arg.trim().is_empty() {
                println!("{}", crate::workflow_chat::list_text(&store, &meta.cwd));
            } else {
                match crate::workflow_chat::prepare(&store, &meta.cwd, arg) {
                    Ok((def, args)) => {
                        println!("starting workflow {} in the background", def.name);
                        crate::workflow_chat::start_background(eng, &meta.cwd, def, args);
                    }
                    Err(e) => eprintln!("error: {e:#}"),
                }
            }
            Ok(true)
        }
        "optimize" => {
            match crate::optimizer::chat_optimize(eng, meta, arg).await {
                Ok(a) => println!("{a}"),
                Err(e) => eprintln!("error: {e:#}"),
            }
            Ok(true)
        }
        "model" => {
            let cur = eng.sessions().meta(&meta.id)?.model_pin;
            if arg.is_empty() {
                println!(
                    "model: {} (session pin; default {})",
                    cur.as_deref().unwrap_or("none"),
                    eng.config().model.as_deref().unwrap_or("backend default")
                );
            } else if arg.eq_ignore_ascii_case("auto") || arg == "off" {
                eng.sessions()
                    .update_meta(&meta.id, |m| m.model_pin = None)?;
                println!("model pin cleared");
            } else {
                let r = crate::models::Registry::load().resolve(arg, "us-east-1");
                eng.sessions()
                    .update_meta(&meta.id, |m| m.model_pin = Some(arg.to_string()))?;
                println!("model pinned to {arg} ({})", r.id);
            }
            Ok(true)
        }
        "effort" => {
            if arg.is_empty() {
                let m = eng.sessions().meta(&meta.id)?;
                println!(
                    "effort: {} (session pin; config {})",
                    m.effort.as_deref().unwrap_or("none"),
                    eng.config().effort.as_deref().unwrap_or("unset")
                );
            } else {
                match crate::models::Effort::parse(arg) {
                    Ok(e) => {
                        let v = e.map(|e| e.as_str().to_string()).or(Some("off".into()));
                        eng.sessions()
                            .update_meta(&meta.id, |m| m.effort = v.clone())?;
                        println!("effort set to {}", v.unwrap_or_default());
                    }
                    Err(e) => eprintln!("error: {e}"),
                }
            }
            Ok(true)
        }
        "approval" => {
            println!(
                "approval mode: {} (set `approval_mode` in config, or DEV_TEAM_APPROVAL_MODE)",
                eng.config().approval_mode
            );
            Ok(true)
        }
        "usage" => {
            let store = crate::usage::UsageStore::beside_sessions(eng.sessions().root());
            match crate::usage::usage_report(
                &store,
                Some(&meta.id),
                crate::usage::GroupBy::Agent,
                None,
                false,
            ) {
                Ok(t) => println!("{t}"),
                Err(e) => eprintln!("error: {e:#}"),
            }
            let chars: usize = eng
                .sessions()
                .load(&meta.id)
                .unwrap_or_default()
                .iter()
                .map(|m| m.text().len())
                .sum();
            println!(
                "context: ~{} chars of {} before compaction",
                chars,
                eng.config().compaction_threshold
            );
            Ok(true)
        }
        "compact" => {
            match eng.compact_session(&meta.id).await {
                Ok(Some((a, b))) => println!("compacted: {a} messages -> {b}"),
                Ok(None) => println!("nothing to compact"),
                Err(e) => eprintln!("error: {e:#}"),
            }
            Ok(true)
        }
        "tools" => {
            let mode = eng.config().approval_mode.parse().unwrap_or_default();
            let mut names: Vec<String> = eng
                .crew_tools(&meta.id, &meta.cwd, mode)
                .iter()
                .map(|t| t.spec().name)
                .collect();
            names.sort();
            println!(
                "built-in: bash read_file write_file edit_file grep glob list_dir\nextra: {}",
                names.join(" ")
            );
            Ok(true)
        }
        "stop" | "cancel" => {
            println!("no turn is running");
            Ok(true)
        }
        "ledger" => {
            ledger_cmd(eng, &meta.id)?;
            Ok(true)
        }
        "summary" => {
            let generate = arg.trim() == "generate" || arg.trim() == "--generate";
            if let Err(e) = summary_cmd(eng, &meta.id, generate).await {
                eprintln!("error: {e:#}");
            }
            Ok(true)
        }
        "search" => {
            if let Err(e) = search_cmd(
                eng,
                SearchArgs {
                    query: vec![arg.to_string()],
                    agent: None,
                    cwd: None,
                    since: None,
                    role: None,
                    limit: 10,
                },
            ) {
                eprintln!("error: {e:#}");
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn since_and_role() {
        let n = Utc::now();
        assert!((n - parse_since("2d").unwrap()).num_hours() >= 47);
        assert!((n - parse_since("3h").unwrap()).num_minutes() >= 179);
        assert_eq!(
            parse_since("2024-03-05").unwrap().format("%F").to_string(),
            "2024-03-05"
        );
        assert!(parse_since("soon").is_err());
        // Out-of-range values are an error, not a panic.
        for bad in [
            "99999999999999d",
            "99999999999999999h",
            "9999999999999999999m",
        ] {
            assert!(parse_since(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_role("USER").unwrap(), Role::User);
        assert!(parse_role("tool").is_err());
    }
}
