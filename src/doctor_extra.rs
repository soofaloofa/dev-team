//! Extra `doctor` rows (gateway version skew, cron health, dead agent-spec paths, MCP quarantine,
//! ledgers, service unit, embeddings, vault file modes, messaging credentials) and
//! `doctor --bundle` (a redacted diagnostics zip).
use crate::config::Config;
use anyhow::Result;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lv {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct Row {
    pub level: Lv,
    pub name: String,
    pub detail: String,
    /// One-line remedy shown in the closing summary.
    pub fix: Option<String>,
}

fn row(level: Lv, name: &str, detail: impl Into<String>, fix: Option<&str>) -> Row {
    Row {
        level,
        name: name.into(),
        detail: detail.into(),
        fix: fix.map(String::from),
    }
}

const LIST_CAP: usize = 5;

fn capped(mut v: Vec<String>) -> String {
    let more = v.len().saturating_sub(LIST_CAP);
    v.truncate(LIST_CAP);
    let mut s = v.join("; ");
    if more > 0 {
        s.push_str(&format!("; +{more} more"));
    }
    s
}

/// Running gateway vs this binary.
pub fn gateway_row(home: &Path, running: bool, record: Option<&serde_json::Value>) -> Row {
    let disk = env!("CARGO_PKG_VERSION");
    if !running {
        return row(Lv::Ok, "gateway", "not running", None);
    }
    let v = record.and_then(|r| r["version"].as_str());
    match v {
        Some(v) if v != disk => row(
            Lv::Warn,
            "gateway",
            format!("running {v}, on disk {disk} (version_skew)"),
            Some("dev-team restart"),
        ),
        Some(v) => row(Lv::Ok, "gateway", format!("running {v} (aligned)"), None),
        None => row(
            Lv::Ok,
            "gateway",
            format!(
                "running (version not recorded; on disk {disk}) in {}",
                home.display()
            ),
            None,
        ),
    }
}

/// Auto-paused jobs and jobs whose last run errored.
pub fn cron_rows(jobs: &[crate::cron::Job]) -> Vec<Row> {
    let mut out = vec![];
    let paused: Vec<&crate::cron::Job> = jobs.iter().filter(|j| j.auto_paused).collect();
    if !paused.is_empty() {
        out.push(row(
            Lv::Warn,
            "cron",
            format!(
                "{} auto-paused job(s): {}",
                paused.len(),
                capped(
                    paused
                        .iter()
                        .map(|j| format!(
                            "{} ({})",
                            j.id,
                            j.last_error.as_deref().unwrap_or("repeated failures")
                        ))
                        .collect()
                )
            ),
            Some(&format!("dev-team cron enable {}", paused[0].id)),
        ));
    }
    let errored: Vec<&crate::cron::Job> = jobs
        .iter()
        .filter(|j| {
            !j.auto_paused
                && j.enabled
                && j.last_status
                    .as_deref()
                    .is_some_and(|s| s.starts_with("error") || s == "failed")
        })
        .collect();
    if !errored.is_empty() {
        out.push(row(
            Lv::Warn,
            "cron",
            format!(
                "{} job(s) whose last run errored: {}",
                errored.len(),
                capped(errored.iter().map(|j| j.id.clone()).collect())
            ),
            Some("dev-team cron list"),
        ));
    }
    if out.is_empty() {
        out.push(row(
            Lv::Ok,
            "cron",
            format!("{} job(s), none paused or failing", jobs.len()),
            None,
        ));
    }
    out
}

fn looks_like_path(s: &str) -> bool {
    s.starts_with('/') && !s.starts_with("//") && !s.contains("://") && !s.contains(' ')
}

/// Absolute paths in an agent spec's `mcpServers` (command, args, env values) that do not exist.
pub fn dead_spec_paths(spec: &serde_json::Value) -> Vec<String> {
    let mut dead = vec![];
    let Some(servers) = spec.as_object() else {
        return dead;
    };
    for (name, s) in servers {
        let mut check = |what: &str, p: &str| {
            if looks_like_path(p) && !Path::new(p).exists() {
                dead.push(format!("{name}: {what} {p}"));
            }
        };
        if let Some(c) = s.get("command").and_then(|v| v.as_str()) {
            check("command", c);
        }
        for a in s
            .get("args")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(a) = a.as_str() {
                check("arg", a);
            }
        }
        for (k, v) in s
            .get("env")
            .and_then(|v| v.as_object())
            .into_iter()
            .flatten()
        {
            if let Some(v) = v.as_str() {
                check(&format!("env {k}"), v);
            }
        }
    }
    dead
}

pub fn agent_rows(dirs: &[PathBuf]) -> Vec<Row> {
    let mut dead = vec![];
    let mut unreadable_allowed = vec![];
    for d in dirs {
        for f in crate::agent_spec::spec_files(d) {
            let Ok(text) = std::fs::read_to_string(&f) else {
                continue;
            };
            let Ok(a) = crate::agent_spec::parse_spec_text(&f, &text) else {
                continue;
            };
            let label = f
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if let Some(m) = &a.mcp_servers {
                dead.extend(
                    dead_spec_paths(m)
                        .into_iter()
                        .map(|d| format!("{label}: {d}")),
                );
            }
            // allowedCommands files named by the spec must be readable
            if let Some(files) = a
                .tools_settings
                .as_ref()
                .and_then(|t| t.get("allowedCommandsFile"))
                .and_then(|v| v.as_str())
            {
                if std::fs::read_to_string(files).is_err() {
                    unreadable_allowed.push(format!("{label}: {files}"));
                }
            }
        }
    }
    let mut out = vec![];
    if dead.is_empty() {
        out.push(row(
            Lv::Ok,
            "agent paths",
            "no dead absolute paths in agent specs",
            None,
        ));
    } else {
        out.push(row(
            Lv::Warn,
            "agent paths",
            format!("{} dead path(s): {}", dead.len(), capped(dead)),
            Some("dev-team agents validate"),
        ));
    }
    if !unreadable_allowed.is_empty() {
        out.push(row(
            Lv::Warn,
            "agent allowedCommands",
            format!("unreadable: {}", capped(unreadable_allowed)),
            Some("dev-team agents validate"),
        ));
    }
    out
}

pub fn quarantine_row(
    snap: &std::collections::BTreeMap<String, crate::store::mcp_quarantine::Record>,
) -> Row {
    let q: Vec<String> = snap
        .iter()
        .filter(|(_, r)| r.crossed_at > 0)
        .map(|(n, r)| format!("{n} ({} failures: {})", r.fails, r.error))
        .collect();
    if q.is_empty() {
        row(Lv::Ok, "mcp", "no quarantined MCP servers", None)
    } else {
        row(
            Lv::Warn,
            "mcp",
            format!("quarantined: {}", capped(q)),
            Some("dev-team mcp quarantine-clear <name>"),
        )
    }
}

/// `0o600`-or-tighter check for files holding secrets.
#[cfg(unix)]
pub fn mode_rows(files: &[PathBuf]) -> Row {
    use std::os::unix::fs::PermissionsExt;
    let loose: Vec<String> = files
        .iter()
        .filter_map(|f| {
            let m = std::fs::metadata(f).ok()?.permissions().mode() & 0o777;
            (m & 0o077 != 0).then(|| format!("{} is {:o}", f.display(), m))
        })
        .collect();
    if loose.is_empty() {
        row(
            Lv::Ok,
            "secrets",
            "vault and token files are owner-only",
            None,
        )
    } else {
        row(
            Lv::Warn,
            "secrets",
            capped(loose),
            Some("chmod 600 the listed files"),
        )
    }
}

#[cfg(not(unix))]
pub fn mode_rows(_files: &[PathBuf]) -> Row {
    row(
        Lv::Ok,
        "secrets",
        "file modes not checked on this platform",
        None,
    )
}

pub fn embedding_row(cfg: &Config, env: &dyn Fn(&str) -> Option<String>) -> Row {
    let p = cfg.memory.embedding_provider.as_str();
    if !matches!(p, "titan" | "cohere" | "bedrock") {
        return row(
            Lv::Ok,
            "embeddings",
            format!("provider `{p}` needs no network"),
            None,
        );
    }
    let has = |k: &str| env(k).is_some_and(|v| !v.is_empty());
    let creds = has("AWS_BEARER_TOKEN_BEDROCK")
        || (has("AWS_ACCESS_KEY_ID") && has("AWS_SECRET_ACCESS_KEY"))
        || cfg.profile.is_some()
        || has("AWS_PROFILE");
    if creds {
        row(
            Lv::Ok,
            "embeddings",
            format!(
                "provider `{p}` (Bedrock model access must be enabled for the embedding model)"
            ),
            None,
        )
    } else {
        row(
            Lv::Warn,
            "embeddings",
            format!("memory.embedding_provider = {p} but no AWS credentials were found"),
            Some("dev-team config set memory.embedding_provider local"),
        )
    }
}

pub fn messaging_row(env: &dyn Fn(&str) -> Option<String>) -> Row {
    let has = |k: &str| env(k).is_some_and(|v| !v.is_empty());
    let mut on = vec![];
    if has("SLACK_BOT_TOKEN") {
        on.push("Slack");
    }
    if has("TELEGRAM_BOT_TOKEN") {
        on.push("Telegram");
    }
    if on.is_empty() {
        row(
            Lv::Ok,
            "messaging",
            "no Slack/Telegram credentials in the environment (not in use)",
            None,
        )
    } else {
        row(
            Lv::Ok,
            "messaging",
            format!("credentials present for {}", on.join(", ")),
            None,
        )
    }
}

pub fn service_row(installed: bool, running: bool) -> Row {
    match (installed, running) {
        (true, false) => row(
            Lv::Warn,
            "service",
            "unit installed but the gateway is not running",
            Some("dev-team service start"),
        ),
        (true, true) => row(
            Lv::Ok,
            "service",
            "unit installed and gateway running",
            None,
        ),
        (false, _) => row(
            Lv::Ok,
            "service",
            "no service unit installed (run `dev-team service install` to keep the gateway up)",
            None,
        ),
    }
}

pub fn ledger_row(finished: usize) -> Row {
    if finished == 0 {
        row(Lv::Ok, "ledgers", "no finished ledgers waiting", None)
    } else {
        row(
            Lv::Ok,
            "ledgers",
            format!("{finished} finished ledger(s); `dev-team ledger-sweep` lists them"),
            None,
        )
    }
}

/// All extra rows for this machine.
pub fn collect(cfg: &Config, cwd: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<Row> {
    let home = crate::paths::home();
    let mut v = vec![];
    let running = crate::ops::gateway_running().is_some();
    v.push(gateway_row(
        &home,
        running,
        crate::gwctl::read_gateway_record(&home).as_ref(),
    ));
    if let Ok(jobs) = crate::cron::CronStore::default_location().list() {
        v.extend(cron_rows(&jobs));
    }
    v.extend(agent_rows(&crate::agents::agent_dirs(cwd)));
    v.push(quarantine_row(
        &crate::store::mcp_quarantine::QuarantineStore::default_location().snapshot(),
    ));
    let store = crate::store::sessions::SessionStore::default_location();
    let rep = crate::cli_extra::ledger_sweep(
        store.root(),
        &|id| crate::cli_extra::session_state(&store, id),
        &crate::cli_extra::LedgerSweepArgs {
            purge: false,
            older_than_days: 0,
            purge_unreadable: false,
        },
        std::time::SystemTime::now(),
    );
    v.push(ledger_row(
        rep.rows
            .iter()
            .filter(|r| r.status == crate::cli_extra::LedgerStatus::Finished)
            .count(),
    ));
    v.push(service_row(crate::service::installed(), running));
    v.push(embedding_row(cfg, env));
    v.push(mode_rows(
        &[
            crate::connections::SecretStore::secrets_file(),
            home.join("connections.json"),
            home.join("gateway-token"),
        ]
        .into_iter()
        .filter(|p| p.exists())
        .collect::<Vec<_>>(),
    ));
    v.push(messaging_row(env));
    v
}

/// `Fix these issues:` summary lines for every non-ok row.
pub fn fix_lines(rows: &[(Lv, String, String, Option<String>)]) -> Vec<String> {
    rows.iter()
        .filter(|(l, ..)| *l != Lv::Ok)
        .map(|(l, name, detail, fix)| {
            let tag = if *l == Lv::Fail { "fail" } else { "warn" };
            match fix {
                Some(f) => format!("  [{tag}] {name}: {detail}\n         Fix: {f}"),
                None => format!("  [{tag}] {name}: {detail}"),
            }
        })
        .collect()
}

/// Write a redacted diagnostics zip: config, doctor output, last 500 gateway log lines, versions.
pub fn write_bundle(out: &Path, doctor_text: &str) -> Result<PathBuf> {
    use std::io::Write;
    let home = crate::paths::home();
    let file = std::fs::File::create(out)?;
    let mut z = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default();
    let mut add = |name: &str, body: &str| -> Result<()> {
        z.start_file(name, opts)?;
        z.write_all(crate::redact::redact(body).as_bytes())?;
        Ok(())
    };
    add("doctor.txt", doctor_text)?;
    add(
        "config.toml",
        &std::fs::read_to_string(crate::paths::config_file()).unwrap_or_default(),
    )?;
    if let Ok(l) = std::fs::read_to_string(crate::config_layers::local_file()) {
        add("config.local.toml", &l)?;
    }
    let log = std::fs::read_to_string(crate::gwctl::gateway_log_path(&home)).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    add(
        "gateway.log",
        &lines[lines.len().saturating_sub(500)..].join("\n"),
    )?;
    add(
        "versions.txt",
        &format!(
            "dev-team {}\nos {} {}\nhome {}\n",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            home.display()
        ),
    )?;
    z.finish()?;
    Ok(out.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dead_paths_found_in_command_args_and_env() {
        let d = tempfile::tempdir().unwrap();
        let ok = d.path().join("real");
        std::fs::write(&ok, "").unwrap();
        let spec = json!({
            "a": {"command": "/nonexistent/bin/x", "args": [ok.display().to_string(), "/gone/file", "https://x/y", "--flag"], "env": {"K": "/no/such"}},
            "b": {"command": "npx"}
        });
        let dead = dead_spec_paths(&spec);
        assert_eq!(dead.len(), 3, "{dead:?}");
        assert!(dead.iter().any(|d| d.contains("env K")));
    }

    #[test]
    fn cron_rows_report_paused_and_errored_capped() {
        let mk = |id: &str, paused: bool, status: Option<&str>| -> crate::cron::Job {
            serde_json::from_value(json!({
                "id": id, "schedule": "every 1h", "cwd": "/tmp",
                "created": "2026-01-01T00:00:00Z", "enabled": !paused,
                "auto_paused": paused, "last_status": status, "last_error": if paused {json!("boom")} else {json!(null)}
            }))
            .unwrap()
        };
        let rows = cron_rows(&[
            mk("a", true, None),
            mk("b", false, Some("error: x")),
            mk("c", false, Some("ok")),
        ]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].fix.as_deref(), Some("dev-team cron enable a"));
        assert!(rows[1].detail.contains('b'));
        assert_eq!(cron_rows(&[mk("c", false, Some("ok"))])[0].level, Lv::Ok);
        let many: Vec<crate::cron::Job> =
            (0..8).map(|i| mk(&format!("j{i}"), true, None)).collect();
        assert!(cron_rows(&many)[0].detail.contains("+3 more"));
    }

    #[test]
    fn gateway_skew_and_quarantine_and_modes() {
        let h = Path::new("/h");
        assert_eq!(gateway_row(h, false, None).level, Lv::Ok);
        let r = gateway_row(h, true, Some(&json!({"version": "0.0.1-old"})));
        assert_eq!(r.level, Lv::Warn);
        assert!(r.detail.contains("version_skew"));
        let aligned = gateway_row(
            h,
            true,
            Some(&json!({"version": env!("CARGO_PKG_VERSION")})),
        );
        assert!(aligned.detail.contains("aligned"));
        let mut snap = std::collections::BTreeMap::new();
        snap.insert(
            "srv".to_string(),
            crate::store::mcp_quarantine::Record {
                fails: 3,
                crossed_at: 5,
                error: "e".into(),
                ..Default::default()
            },
        );
        assert_eq!(quarantine_row(&snap).level, Lv::Warn);
        assert_eq!(quarantine_row(&Default::default()).level, Lv::Ok);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let d = tempfile::tempdir().unwrap();
            let f = d.path().join("s.json");
            std::fs::write(&f, "{}").unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(mode_rows(std::slice::from_ref(&f)).level, Lv::Warn);
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(mode_rows(&[f]).level, Lv::Ok);
        }
    }

    #[test]
    fn embedding_and_fix_lines() {
        let mut cfg = Config::default();
        assert_eq!(embedding_row(&cfg, &|_| None).level, Lv::Ok);
        cfg.memory.embedding_provider = "titan".into();
        assert_eq!(embedding_row(&cfg, &|_| None).level, Lv::Warn);
        assert_eq!(
            embedding_row(&cfg, &|k| (k == "AWS_PROFILE").then(|| "p".into())).level,
            Lv::Ok
        );
        let lines = fix_lines(&[
            (Lv::Ok, "a".into(), "fine".into(), None),
            (
                Lv::Warn,
                "cron".into(),
                "paused".into(),
                Some("dev-team cron enable x".into()),
            ),
        ]);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("Fix: dev-team cron enable x"));
    }

    #[test]
    fn bundle_is_a_zip_with_redacted_files() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("b.zip");
        write_bundle(&out, "[ok] home: fine AKIAABCDEFGHIJKLMNOP").unwrap();
        let mut z = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        let names: Vec<String> = (0..z.len())
            .map(|i| z.by_index(i).unwrap().name().to_string())
            .collect();
        assert!(
            names.contains(&"doctor.txt".to_string())
                && names.contains(&"versions.txt".to_string())
        );
        let mut s = String::new();
        std::io::Read::read_to_string(&mut z.by_name("doctor.txt").unwrap(), &mut s).unwrap();
        assert!(!s.contains("AKIAABCDEFGHIJKLMNOP"), "{s}");
    }
}
