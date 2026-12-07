//! Command-bar equivalents for headless use: a ranked command palette for the chat REPL
//! (`/help <query>`, `/commands`, "did you mean" on a mistyped command) and the plain-text and
//! JSON summaries of schedules and lessons that the REPL (`/cron`, `/lessons`) and the gateway
//! dashboard (`GET /api/summary`) share.

use crate::cron::Job;
use crate::store::lessons::Lesson;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

/// One entry of the palette: name, aliases, usage hint, one-line description.
pub struct Command {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub usage: &'static str,
    pub about: &'static str,
}

const fn c(
    name: &'static str,
    aliases: &'static [&'static str],
    usage: &'static str,
    about: &'static str,
) -> Command {
    Command {
        name,
        aliases,
        usage,
        about,
    }
}

pub const COMMANDS: &[Command] = &[
    c(
        "help",
        &["?", "commands"],
        "[query]",
        "list commands, or search them by name",
    ),
    c("new", &["clear"], "[agent]", "start a new session"),
    c("agent", &[], "[name]", "list agents or switch to one"),
    c("sessions", &[], "", "recent sessions"),
    c("search", &[], "<query>", "search past sessions"),
    c("find", &[], "<name>", "find files by name"),
    c("memory", &[], "[query]", "search memory"),
    c("learn", &[], "<text>", "save a lesson"),
    c(
        "lessons",
        &[],
        "[query]",
        "lesson summary by category, newest lessons",
    ),
    c(
        "cron",
        &["schedule", "schedules"],
        "[id]",
        "scheduled jobs: state, next run, recent failures",
    ),
    c("model", &[], "[id|auto]", "show or pin the model"),
    c("effort", &[], "[level]", "show or set reasoning effort"),
    c("approval", &[], "", "show the approval mode"),
    c("usage", &[], "", "token usage for this session"),
    c("compact", &[], "", "compact the conversation"),
    c("tools", &[], "", "list available tools"),
    c("stop", &["cancel"], "", "stop the running turn"),
    c("side", &["btw"], "<question>", "ask a side question"),
    c(
        "workflow",
        &["workflows"],
        "[name args]",
        "list or start a workflow",
    ),
    c("ledger", &[], "", "work ledger for this session"),
    c("summary", &[], "[generate]", "session summary"),
    c("optimize", &[], "<draft>", "rewrite a draft prompt"),
    c("quit", &["exit", "q"], "", "leave the chat"),
];

/// Subsequence match score of `q` in `s` (case-insensitive); higher is better, None = no match.
/// Rewards a prefix, consecutive runs and word-boundary hits.
pub fn fuzzy_score(q: &str, s: &str) -> Option<i64> {
    let q: Vec<char> = q
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if q.is_empty() {
        return Some(0);
    }
    let s: Vec<char> = s.to_lowercase().chars().collect();
    let (mut qi, mut score, mut last) = (0usize, 0i64, None::<usize>);
    for (i, ch) in s.iter().enumerate() {
        if qi < q.len() && *ch == q[qi] {
            score += 10;
            if i == 0 {
                score += 30;
            } else if !s[i - 1].is_alphanumeric() {
                score += 8;
            }
            if last == Some(i.wrapping_sub(1)) {
                score += 6;
            }
            last = Some(i);
            qi += 1;
        }
    }
    (qi == q.len()).then(|| score - (s.len() as i64 - q.len() as i64))
}

/// Commands matching `query` best first; every command (registry order) for a blank query.
/// Names and aliases weigh more than the description.
pub fn search(query: &str) -> Vec<&'static Command> {
    let q = query.trim().trim_start_matches('/');
    if q.is_empty() {
        return COMMANDS.iter().collect();
    }
    let mut hits: Vec<(i64, usize, &Command)> = COMMANDS
        .iter()
        .enumerate()
        .filter_map(|(i, cmd)| {
            let by_name = std::iter::once(cmd.name)
                .chain(cmd.aliases.iter().copied())
                .filter_map(|n| fuzzy_score(q, n))
                .max()
                .map(|s| s + 100);
            let best = by_name.or_else(|| fuzzy_score(q, cmd.about))?;
            Some((best, i, cmd))
        })
        .collect();
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    hits.into_iter().map(|h| h.2).collect()
}

/// Rendering for `/help [query]`.
pub fn help_text(query: &str) -> String {
    let hits = search(query);
    if hits.is_empty() {
        return format!("no command matches `{}` (try /help)", query.trim());
    }
    hits.iter()
        .map(|c| {
            let head = format!("/{} {}", c.name, c.usage);
            format!("{:<24} {}", head.trim_end(), c.about)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The closest command for a mistyped one (`/sesions` -> `sessions`).
pub fn suggest(unknown: &str) -> Option<&'static str> {
    let u = unknown.to_lowercase();
    COMMANDS
        .iter()
        .flat_map(|c| {
            std::iter::once(c.name)
                .chain(c.aliases.iter().copied())
                .map(move |n| (n, c.name))
        })
        .map(|(n, canon)| (edit_distance(&u, n), canon))
        .filter(|(d, _)| *d <= 2.max(u.len() / 4))
        .min_by_key(|(d, _)| *d)
        .map(|(_, n)| n)
        .or_else(|| search(&u).first().map(|c| c.name))
        .filter(|n| fuzzy_score(&u, n).is_some() || edit_distance(&u, n) <= 3)
}

/// Message for an unknown slash command, with a suggestion when there is one.
pub fn unknown_message(cmd: &str) -> String {
    match suggest(cmd) {
        Some(s) => format!("unknown command /{cmd} (did you mean /{s}?)"),
        None => format!("unknown command /{cmd} (see /help)"),
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        prev = cur;
    }
    prev[b.len()]
}

// ---------------------------------------------------------------------------------------------
// schedule and lesson summaries

/// Display state of a job: `auto-paused` | `off` | `running` | `failing` | `on`.
pub fn job_state(j: &Job) -> &'static str {
    if j.auto_paused {
        "auto-paused"
    } else if !j.enabled {
        "off"
    } else if j.last_status.as_deref() == Some("running") {
        "running"
    } else if j.consecutive_failures > 0 {
        "failing"
    } else {
        "on"
    }
}

/// Counts and the next due job, as JSON (the gateway `/api/summary` cron half).
pub fn cron_summary_json(jobs: &[Job], now: DateTime<Utc>) -> Value {
    let count = |s: &str| jobs.iter().filter(|j| job_state(j) == s).count();
    let next = jobs
        .iter()
        .filter(|j| j.enabled && !j.auto_paused)
        .filter_map(|j| {
            j.next_run()
                .filter(|t| *t >= now - chrono::Duration::minutes(1))
                .map(|t| (t, j))
        })
        .min_by_key(|(t, _)| *t);
    json!({
        "total": jobs.len(),
        "on": count("on"),
        "running": count("running"),
        "failing": count("failing"),
        "off": count("off"),
        "auto_paused": count("auto-paused"),
        "next": next.map(|(t, j)| json!({"id": j.id, "label": j.label(), "at": t.to_rfc3339()})),
        "failing_jobs": jobs.iter().filter(|j| job_state(j) == "failing" || j.auto_paused)
            .map(|j| json!({"id": j.id, "label": j.label(), "state": job_state(j),
                "consecutive_failures": j.consecutive_failures,
                "last_status": j.last_status})).collect::<Vec<_>>(),
    })
}

/// Lesson totals by category, as JSON (the `/api/summary` learn half).
pub fn lessons_summary_json(lessons: &[Lesson]) -> Value {
    let cats: serde_json::Map<String, Value> = crate::lesson_sweep::category_counts(lessons)
        .iter()
        .map(|(k, n)| (k.to_string(), json!(n)))
        .collect();
    json!({
        "total": lessons.len(),
        "global": lessons.iter().filter(|l| l.repo_scope.is_none()).count(),
        "on_topic": lessons.iter().filter(|l| l.is_on_topic()).count(),
        "categories": cats,
        "latest": lessons.iter().max_by_key(|l| l.created).map(|l| l.created.to_rfc3339()),
    })
}

fn clip(s: &str, n: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= n {
        one
    } else {
        format!(
            "{}…",
            one.chars().take(n.saturating_sub(1)).collect::<String>()
        )
    }
}

/// Text for `/cron [id]`: a summary line, then one row per job (or the one matching `filter`).
pub fn cron_text(jobs: &[Job], filter: &str, now: DateTime<Utc>) -> String {
    let filter = filter.trim();
    let s = cron_summary_json(jobs, now);
    let mut out = format!(
        "{} job(s): {} on, {} running, {} failing, {} off, {} auto-paused",
        s["total"], s["on"], s["running"], s["failing"], s["off"], s["auto_paused"]
    );
    if let Some(n) = s["next"].as_object() {
        out.push_str(&format!(
            "\nnext: {} at {}",
            n["label"].as_str().unwrap_or(""),
            n["at"].as_str().unwrap_or("")
        ));
    }
    let rows = jobs.iter().filter(|j| {
        filter.is_empty()
            || j.id.starts_with(filter)
            || fuzzy_score(filter, &j.label()).is_some()
            || fuzzy_score(filter, &j.prompt).is_some()
    });
    for j in rows {
        out.push_str(&format!(
            "\n{}  {:<11} {}  next={}  last={}  {}",
            j.label(),
            job_state(j),
            j.schedule,
            j.next_in_zone(),
            j.last_status.as_deref().unwrap_or("-"),
            clip(j.command.as_deref().unwrap_or(&j.prompt), 40),
        ));
    }
    out
}

/// Text for `/lessons [query]`: category counts, then the newest matching lessons.
pub fn lessons_text(lessons: &[Lesson], query: &str, limit: usize) -> String {
    let counts = crate::lesson_sweep::category_counts(lessons);
    let mut out = format!(
        "{} lesson(s): {}",
        lessons.len(),
        counts
            .iter()
            .map(|(k, n)| format!("{n} {k}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let q = query.trim();
    let mut hits: Vec<&Lesson> = lessons
        .iter()
        .filter(|l| q.is_empty() || l.text.to_lowercase().contains(&q.to_lowercase()))
        .collect();
    hits.sort_by_key(|l| std::cmp::Reverse(l.created));
    for l in hits.into_iter().take(limit) {
        out.push_str(&format!(
            "\n{}  [{}] {}  {}",
            l.id,
            crate::lesson_sweep::category_of(l),
            l.repo_scope.as_deref().unwrap_or("global"),
            clip(&l.text, 100)
        ));
    }
    out
}

/// Handles `/cron`, `/schedule`, `/lessons` for the REPL against the default stores.
pub fn chat_view(cmd: &str, arg: &str) -> Option<String> {
    match cmd {
        "cron" | "schedule" | "schedules" => {
            let jobs = crate::cron::CronStore::default_location()
                .list()
                .unwrap_or_default();
            Some(cron_text(&jobs, arg, Utc::now()))
        }
        "lessons" => {
            let l = crate::store::lessons::LessonStore::default_location()
                .list()
                .unwrap_or_default();
            Some(lessons_text(&l, arg, 10))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_ranks_prefix_first() {
        assert!(fuzzy_score("se", "sessions") > fuzzy_score("se", "workflows ledger"));
        assert!(fuzzy_score("zz", "sessions").is_none());
        assert_eq!(fuzzy_score("", "x"), Some(0));
    }

    #[test]
    fn search_by_name_alias_and_description() {
        assert_eq!(search("sess")[0].name, "sessions");
        assert_eq!(search("/schedule")[0].name, "cron");
        assert!(search("pin").iter().any(|c| c.name == "model"));
        assert_eq!(search("").len(), COMMANDS.len());
        assert!(help_text("qzx").starts_with("no command"));
        assert!(help_text("cron").contains("/cron"));
    }

    #[test]
    fn suggests_typos() {
        assert_eq!(suggest("sesions"), Some("sessions"));
        assert_eq!(suggest("lern"), Some("learn"));
        assert_eq!(suggest("qqqqqqqq"), None);
        assert!(unknown_message("sesions").contains("did you mean /sessions"));
        assert!(unknown_message("qqqqqqqq").contains("/help"));
    }

    fn job(id: &str, f: impl FnOnce(&mut Job)) -> Job {
        let mut j: Job = serde_json::from_value(json!({
            "id": id, "schedule": "every 1h", "prompt": "do the thing", "cwd": "/tmp", "created": Utc::now()
        }))
        .unwrap();
        f(&mut j);
        j
    }

    #[test]
    fn cron_states_and_summary() {
        let jobs = vec![
            job("a", |_| {}),
            job("b", |j| j.enabled = false),
            job("c", |j| j.consecutive_failures = 2),
            job("d", |j| j.auto_paused = true),
        ];
        assert_eq!(
            jobs.iter().map(job_state).collect::<Vec<_>>(),
            ["on", "off", "failing", "auto-paused"]
        );
        let s = cron_summary_json(&jobs, Utc::now());
        assert_eq!(
            (s["total"].as_u64(), s["on"].as_u64(), s["failing"].as_u64()),
            (Some(4), Some(1), Some(1))
        );
        assert_eq!(s["failing_jobs"].as_array().unwrap().len(), 2);
        let t = cron_text(&jobs, "", Utc::now());
        assert!(t.starts_with("4 job(s)") && t.contains("auto-paused"));
        let one = cron_text(&jobs, "c", Utc::now());
        assert!(
            one.lines().last().unwrap().starts_with("c  failing"),
            "{one}"
        );
    }

    #[test]
    fn lessons_summary_and_text() {
        let mk = |id: &str, text: &str, secs: i64| Lesson {
            id: id.into(),
            text: text.into(),
            repo_scope: None,
            created: Utc::now() - chrono::Duration::seconds(secs),
            category: Some("tool".into()),
            source: None,
            apply: None,
        };
        let ls = vec![mk("1", "use rg not grep", 10), mk("2", "prefer tabs", 5)];
        let s = lessons_summary_json(&ls);
        assert_eq!(s["total"], 2);
        assert_eq!(s["categories"]["tool"], 2);
        let t = lessons_text(&ls, "", 10);
        assert!(t.starts_with("2 lesson(s)"));
        assert!(t.find("prefer tabs").unwrap() < t.find("use rg").unwrap());
        assert_eq!(lessons_text(&ls, "rg", 10).lines().count(), 2);
    }
}
