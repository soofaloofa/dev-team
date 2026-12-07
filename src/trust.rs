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

/// (exact key, pattern key) per command the line runs.
fn keys(cmd: &str) -> Vec<(String, String)> {
    crate::argv::commands(cmd)
        .into_iter()
        .filter(|a| !a.is_empty())
        .map(|a| {
            let exact = a.join("\u{1f}");
            let prog = crate::argv::basename(&a[0]).to_string();
            let sub = a[1..]
                .iter()
                .find(|w| !w.starts_with('-'))
                .cloned()
                .unwrap_or_default();
            (exact, format!("{prog} {sub}"))
        })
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
                    if g == Grant::Exact {
                        e.exact.insert(x);
                    } else {
                        e.patterns.insert(p);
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
pub fn covers(tool: &str, input: &Value, read_only: bool) -> bool {
    if is_mcp_always(tool) {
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
            .all(|(x, p)| e.exact.contains(x) || e.patterns.contains(p))
}

/// Forget every grant of `session` (used when a session is reset).
pub fn forget(session: &str) {
    table().lock().unwrap().remove(session);
}

// ------------------------------------------------------------------ persisted state

fn state_path() -> std::path::PathBuf {
    crate::paths::home().join("approvals.json")
}

fn read_state() -> Value {
    std::fs::read_to_string(state_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

fn write_state(v: &Value) -> anyhow::Result<()> {
    let p = state_path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(v)?)?;
    std::fs::rename(tmp, p)?;
    Ok(())
}

pub fn is_mcp_always(tool: &str) -> bool {
    tool.starts_with("mcp__")
        && read_state()["mcp_always_allow"]
            .as_array()
            .is_some_and(|a| a.iter().any(|x| x.as_str() == Some(tool)))
}

pub fn persist_mcp_always(tool: &str) -> anyhow::Result<()> {
    anyhow::ensure!(tool.starts_with("mcp__"), "only MCP tools can be persisted");
    let mut v = read_state();
    let list = v["mcp_always_allow"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if list.iter().any(|x| x.as_str() == Some(tool)) {
        return Ok(());
    }
    let mut list = list;
    list.push(Value::String(tool.to_string()));
    v["mcp_always_allow"] = Value::Array(list);
    write_state(&v)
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
    let mut v = read_state();
    v["yolo_until"] = Value::from(chrono::Utc::now().timestamp() + granted as i64);
    write_state(&v)?;
    Ok(granted)
}

pub fn yolo_clear() -> anyhow::Result<()> {
    let mut v = read_state();
    if let Some(o) = v.as_object_mut() {
        o.remove("yolo_until");
    }
    write_state(&v)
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
            assert!(!covers("bash", &st, true));
            grant("bash", &st, Grant::Pattern);
            assert!(covers("bash", &json!({"command": "git status -sb"}), true));
            assert!(!covers("bash", &json!({"command": "git push"}), false));
            // a chain is covered only if every command in it is
            assert!(!covers(
                "bash",
                &json!({"command": "git status && rm -rf x"}),
                false
            ));
            grant("bash", &json!({"command": "ls -la"}), Grant::Exact);
            assert!(covers("bash", &json!({"command": "ls -la"}), true));
            assert!(!covers("bash", &json!({"command": "ls -l"}), true));
            grant("bash", &st, Grant::ReadOnly);
            assert!(covers("bash", &json!({"command": "cat x"}), true));
            assert!(!covers("bash", &json!({"command": "make"}), false));
        })
        .await;
        crate::store::sel::with_ctx(ctx("t2"), async {
            assert!(!covers("bash", &json!({"command": "git status"}), true));
            grant("write_file", &json!({}), Grant::Session);
            assert!(covers("write_file", &json!({}), false));
        })
        .await;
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
