//! Approval grants beyond a single "yes": exact-command, command-pattern, read-only and
//! whole-session trust (kept in memory per session and keyed by the real argv, never by model
//! text), persisted "always allow" for MCP tools, and a time-boxed auto-approve ("yolo") window
//! that survives restarts and is capped by governance (`approval.auto_grant_max_secs`).
//!
//! Grants only ever turn an `Ask` into an `Allow`; a `Deny` is never consulted here.
use crate::tools::Grant;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
struct Trust {
    exact: HashSet<String>,
    patterns: HashSet<String>,
    readonly: bool,
    all: bool,
}

fn table() -> &'static Mutex<HashMap<String, Trust>> {
    static T: OnceLock<Mutex<HashMap<String, Trust>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

fn session() -> String {
    crate::store::sel::current_ctx()
        .map(|c| c.session)
        .unwrap_or_default()
}

/// Programs whose first argument is a real subcommand, so `prog sub` is a meaningful pattern.
const SUBCOMMAND_PROGS: &[&str] = &[
    "git",
    "cargo",
    "npm",
    "yarn",
    "pnpm",
    "go",
    "kubectl",
    "docker",
    "gh",
    "pip",
    "pip3",
    "brew",
    "terraform",
    "make",
    "rustup",
    "poetry",
    "uv",
];
/// Subcommands that run arbitrary code or containers: a pattern grant would cover far more than
/// the approved command, so these only ever get an exact grant.
const OPEN_ENDED_SUBS: &[&str] = &[
    "run", "exec", "x", "dlx", "eval", "start", "shell", "script",
];

/// Pattern key (`prog sub`) for one argv, or None when the command has no safe generalisation:
/// the program is not subcommand-style (`rm`, `find` ...), the first argument is an option
/// (`git -C dir`, `-c k=v`), or the subcommand executes arbitrary code (`docker run`).
fn pattern_key(a: &[String]) -> Option<String> {
    let prog = crate::argv::basename(&a[0]);
    if !SUBCOMMAND_PROGS.contains(&prog) {
        return None;
    }
    let sub = a.get(1)?;
    if sub.starts_with('-') || OPEN_ENDED_SUBS.contains(&sub.as_str()) {
        return None;
    }
    Some(format!("{prog} {sub}"))
}

/// (exact key, pattern key if one is safe) per command the line runs.
fn keys(cmd: &str) -> Vec<(String, Option<String>)> {
    crate::argv::commands(cmd)
        .into_iter()
        .filter(|a| !a.is_empty())
        .map(|a| (a.join("\u{1f}"), pattern_key(&a)))
        .collect()
}

fn command_of(input: &Value) -> Option<&str> {
    input.get("command").and_then(Value::as_str)
}

/// Record the reach of an approval for this session.
pub fn grant(tool: &str, input: &Value, g: Grant) {
    let mut t = table().lock().unwrap();
    let e = t.entry(session()).or_default();
    match g {
        Grant::Session => e.all = true,
        Grant::ReadOnly => e.readonly = true,
        Grant::Exact | Grant::Pattern if tool == "bash" => {
            if let Some(cmd) = command_of(input) {
                for (x, p) in keys(cmd) {
                    match p {
                        Some(p) if g == Grant::Pattern => {
                            e.patterns.insert(p);
                        }
                        _ => {
                            e.exact.insert(x);
                        }
                    }
                }
            }
        }
        Grant::Always => {
            drop(t);
            if let Err(err) = persist_mcp_always(tool) {
                tracing::warn!("could not save always-allow for {tool}: {err:#}");
            }
        }
        _ => {}
    }
}

/// Does an earlier grant in this session already cover this `Ask`? `read_only` says whether the
/// command is read-only by the gate's own judgement.
///
/// `persisted` says whether the persisted state (MCP always-allow) may count; see
/// [`persisted_applies`].
pub fn covers(tool: &str, input: &Value, read_only: bool, persisted: bool) -> bool {
    if persisted && is_mcp_always(tool) {
        return true;
    }
    let t = table().lock().unwrap();
    let Some(e) = t.get(&session()) else {
        return false;
    };
    if e.all {
        return true;
    }
    if tool != "bash" {
        return false;
    }
    if e.readonly && read_only {
        return true;
    }
    let Some(cmd) = command_of(input) else {
        return false;
    };
    let ks = keys(cmd);
    !ks.is_empty()
        && ks
            .iter()
            .all(|(x, p)| e.exact.contains(x) || p.as_ref().is_some_and(|p| e.patterns.contains(p)))
}

/// The persisted always-allow list and the auto-approve window are the owner's grants for their
/// own interactive session. Channel, webhook, cron and subagent surfaces keep their own approval
/// model and must never inherit them.
pub fn persisted_applies(surface: &str) -> bool {
    surface == "cli"
}

/// Forget every grant of `session` (used when a session is reset).
pub fn forget(session: &str) {
    table().lock().unwrap().remove(session);
}

// ------------------------------------------------------------------ persisted state

fn state_path() -> std::path::PathBuf {
    crate::paths::home().join("approvals.json")
}

fn read_state_at(p: &std::path::Path) -> Value {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

fn read_state() -> Value {
    read_state_at(&state_path())
}

/// Read-modify-write of the state file under an exclusive file lock (so concurrent sessions or
/// processes never drop each other's grants), written atomically and fsynced.
fn update_state_at(p: &std::path::Path, f: impl FnOnce(&mut Value) -> bool) -> anyhow::Result<()> {
    let _lock = crate::store::FileLock::acquire(p)?;
    let mut v = read_state_at(p);
    if f(&mut v) {
        crate::store::atomic_write(p, serde_json::to_string_pretty(&v)?.as_bytes())?;
    }
    Ok(())
}

fn update_state(f: impl FnOnce(&mut Value) -> bool) -> anyhow::Result<()> {
    update_state_at(&state_path(), f)
}

fn add_mcp_always(v: &mut Value, tool: &str) -> bool {
    let mut list = v["mcp_always_allow"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if list.iter().any(|x| x.as_str() == Some(tool)) {
        return false;
    }
    list.push(Value::String(tool.to_string()));
    v["mcp_always_allow"] = Value::Array(list);
    true
}

pub fn is_mcp_always(tool: &str) -> bool {
    tool.starts_with("mcp__")
        && read_state()["mcp_always_allow"]
            .as_array()
            .is_some_and(|a| a.iter().any(|x| x.as_str() == Some(tool)))
}

pub fn persist_mcp_always(tool: &str) -> anyhow::Result<()> {
    anyhow::ensure!(tool.starts_with("mcp__"), "only MCP tools can be persisted");
    update_state(|v| add_mcp_always(v, tool))
}

/// Seconds left in the auto-approve window, if one is active.
pub fn yolo_remaining() -> Option<u64> {
    let until = read_state()["yolo_until"].as_i64()?;
    let left = until - chrono::Utc::now().timestamp();
    (left > 0).then_some(left as u64)
}

/// Open an auto-approve window of `secs` (clamped by governance and 24h). Returns the seconds
/// actually granted.
pub fn yolo_set(secs: u64) -> anyhow::Result<u64> {
    let cap = crate::governance::effective().auto_grant_max_secs();
    let granted = secs.min(cap.unwrap_or(u64::MAX)).min(24 * 3600);
    anyhow::ensure!(
        granted > 0,
        "governance does not permit an auto-approve window"
    );
    update_state(|v| {
        v["yolo_until"] = Value::from(chrono::Utc::now().timestamp() + granted as i64);
        true
    })?;
    Ok(granted)
}

pub fn yolo_clear() -> anyhow::Result<()> {
    update_state(|v| {
        v.as_object_mut()
            .is_some_and(|o| o.remove("yolo_until").is_some())
    })
}

/// `90`, `30m`, `6h`, `2d` -> seconds.
pub fn parse_duration(s: &str) -> anyhow::Result<u64> {
    let s = s.trim();
    let (n, unit) = match s.char_indices().last() {
        Some((i, c)) if c.is_ascii_alphabetic() => (&s[..i], c),
        _ => (s, 's'),
    };
    let n: u64 = n
        .parse()
        .map_err(|_| anyhow::anyhow!("bad duration `{s}`"))?;
    Ok(match unit {
        's' => n,
        'm' => n * 60,
        'h' => n * 3600,
        'd' => n * 86400,
        _ => anyhow::bail!("bad duration unit in `{s}`"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn grants_are_keyed_by_argv_and_scoped_to_the_session() {
        let ctx = |s: &str| crate::store::sel::Ctx {
            session: s.into(),
            ..Default::default()
        };
        crate::store::sel::with_ctx(ctx("t1"), async {
            let st = json!({"command": "git status"});
            assert!(!covers("bash", &st, true, true));
            grant("bash", &st, Grant::Pattern);
            assert!(covers(
                "bash",
                &json!({"command": "git status -sb"}),
                true,
                true
            ));
            assert!(!covers(
                "bash",
                &json!({"command": "git push"}),
                false,
                true
            ));
            // a chain is covered only if every command in it is
            assert!(!covers(
                "bash",
                &json!({"command": "git status && rm -rf x"}),
                false,
                true
            ));
            grant("bash", &json!({"command": "ls -la"}), Grant::Exact);
            assert!(covers("bash", &json!({"command": "ls -la"}), true, true));
            assert!(!covers("bash", &json!({"command": "ls -l"}), true, true));
            grant("bash", &st, Grant::ReadOnly);
            assert!(covers("bash", &json!({"command": "cat x"}), true, true));
            assert!(!covers("bash", &json!({"command": "make"}), false, true));
        })
        .await;
        crate::store::sel::with_ctx(ctx("t3"), async {
            // non-subcommand programs only get an exact grant
            grant("bash", &json!({"command": "rm notes.txt"}), Grant::Pattern);
            assert!(covers(
                "bash",
                &json!({"command": "rm notes.txt"}),
                false,
                true
            ));
            assert!(!covers(
                "bash",
                &json!({"command": "rm -rf notes.txt"}),
                false,
                true
            ));
            grant(
                "bash",
                &json!({"command": "find . -name x"}),
                Grant::Pattern,
            );
            assert!(!covers(
                "bash",
                &json!({"command": "find . -delete"}),
                false,
                true
            ));
            // open-ended subcommands and option-first forms stay exact
            grant(
                "bash",
                &json!({"command": "docker run alpine ls"}),
                Grant::Pattern,
            );
            assert!(!covers(
                "bash",
                &json!({"command": "docker run -v /:/h alpine"}),
                false,
                true
            ));
            grant(
                "bash",
                &json!({"command": "git -C /tmp status"}),
                Grant::Pattern,
            );
            assert!(!covers(
                "bash",
                &json!({"command": "git -C /etc status"}),
                false,
                true
            ));
        })
        .await;
        crate::store::sel::with_ctx(ctx("t2"), async {
            assert!(!covers(
                "bash",
                &json!({"command": "git status"}),
                true,
                true
            ));
            grant("write_file", &json!({}), Grant::Session);
            assert!(covers("write_file", &json!({}), false, true));
        })
        .await;
    }

    #[test]
    fn persisted_grants_only_apply_to_the_owner_cli_surface() {
        assert!(persisted_applies("cli"));
        for s in [
            "slack", "telegram", "webhook", "cron", "subagent", "http", "task",
        ] {
            assert!(!persisted_applies(s), "{s}");
        }
    }

    #[test]
    fn concurrent_state_updates_do_not_lose_grants() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("approvals.json");
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for j in 0..5 {
                        let tool = format!("mcp__s__t{i}_{j}");
                        update_state_at(&p, |v| add_mcp_always(v, &tool)).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let v = read_state_at(&p);
        assert_eq!(v["mcp_always_allow"].as_array().unwrap().len(), 40);
        // No stray temp files are left behind.
        let stray = std::fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .count();
        assert_eq!(stray, 0);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90").unwrap(), 90);
        assert_eq!(parse_duration("6h").unwrap(), 21600);
        assert_eq!(parse_duration("2d").unwrap(), 172800);
        assert!(parse_duration("x").is_err());
        assert!(parse_duration("5w").is_err());
    }
}
