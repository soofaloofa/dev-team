//! `dev-team audit verify|tail`: inspect the tamper-evident security event log.
use crate::store::sel::Sel;
use anyhow::Result;
use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum AuditCmd {
    /// Verify the SEL hash chain across the live log and rotated segments (exit 1 if tampered).
    Verify {
        /// Structured result: integrity ok|compromised|unverifiable, tampered, dropped_events.
        #[arg(long)]
        json: bool,
    },
    /// Show or export security events (newest `-n`), with filters.
    #[command(alias = "events")]
    Tail {
        #[arg(
            long = "lines",
            short = 'n',
            visible_short_alias = 'l',
            default_value_t = 20
        )]
        lines: usize,
        /// Raw JSON lines instead of the summary view (same as `--format jsonl`).
        #[arg(long)]
        json: bool,
        /// Only events at or after this time: 30m, 2h, 7d, 2026-01-31 or RFC 3339.
        #[arg(long)]
        since: Option<String>,
        /// Only events at or before this time.
        #[arg(long)]
        until: Option<String>,
        #[arg(long)]
        operation: Option<String>,
        #[arg(long)]
        outcome: Option<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        caller: Option<String>,
        /// text, jsonl or csv.
        #[arg(long, default_value = "text")]
        format: String,
        /// Write to a new owner-only file (refuses to overwrite) plus `FILE.manifest.json`.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
}

impl AuditCmd {
    /// `tail` with only a line count.
    pub fn tail(lines: usize, json: bool) -> Self {
        AuditCmd::Tail {
            lines,
            json,
            since: None,
            until: None,
            operation: None,
            outcome: None,
            source: None,
            caller: None,
            format: "text".into(),
            out: None,
        }
    }
}

const CSV_COLS: &[&str] = &[
    "timestamp",
    "event_type",
    "caller_identity",
    "agent",
    "source",
    "operation",
    "tool_kind",
    "outcome",
    "resources",
    "error",
    "downstream_service",
    "request_id",
    "event_id",
    "entry_hash",
];

/// One CSV cell, quoted, with spreadsheet formula injection neutralised.
fn csv_cell(v: &str) -> String {
    // The guard looks at the raw first character: a leading CR/LF must not hide a formula.
    let risky = v.starts_with(['=', '+', '-', '@', '\t', '\r']);
    let mut v = v.replace(['\r', '\n'], " ");
    if risky {
        v.insert(0, '\'');
    }
    format!("\"{}\"", v.replace('"', "\"\""))
}

fn csv_row(e: &crate::store::sel::SecurityEvent) -> String {
    [
        &e.timestamp,
        &e.event_type,
        &e.caller_identity,
        &e.agent,
        &e.source,
        &e.operation,
        &e.tool_kind,
        &e.outcome,
        &e.resources,
        &e.error,
        &e.downstream_service,
        &e.request_id,
        &e.event_id,
        &e.entry_hash,
    ]
    .iter()
    .map(|c| csv_cell(c))
    .collect::<Vec<_>>()
    .join(",")
}

pub fn render_event(e: &crate::store::sel::SecurityEvent) -> String {
    let mut s = format!(
        "{} {:<16} {:<10} {}",
        e.timestamp, e.event_type, e.outcome, e.operation
    );
    if !e.resources.is_empty() {
        s.push_str(&format!("  {}", e.resources));
    }
    if !e.error.is_empty() {
        s.push_str(&format!("  ({})", e.error));
    }
    s
}

pub fn run(sel: &Sel, cmd: AuditCmd) -> Result<String> {
    match cmd {
        AuditCmd::Verify { json } => {
            let v = sel.verify()?;
            let dropped =
                crate::store::sel::DROPPED_EVENTS.load(std::sync::atomic::Ordering::Relaxed);
            if json {
                let j = serde_json::json!({
                    "integrity": v.integrity(),
                    "entries": v.entries,
                    "segments": v.segments,
                    "tampered": v.tampered(),
                    "problems": v.problems,
                    "dropped_events": dropped,
                });
                let t = serde_json::to_string_pretty(&j)?;
                if v.intact() {
                    return Ok(t);
                }
                anyhow::bail!("{t}");
            }
            if v.intact() {
                Ok(format!(
                    "Audit log intact: {} entries across {} closed segment(s) + live log.{}",
                    v.entries,
                    v.segments,
                    if dropped > 0 {
                        format!(" ({dropped} event(s) dropped by this process)")
                    } else {
                        String::new()
                    }
                ))
            } else {
                let mut out = format!(
                    "Audit log {} ({} problem(s)):\n",
                    if v.integrity() == "unverifiable" {
                        "UNVERIFIABLE"
                    } else {
                        "TAMPERED or unverifiable"
                    },
                    v.problems.len()
                );
                for p in &v.problems {
                    out.push_str(&format!("  - {p}\n"));
                }
                anyhow::bail!("{}", out.trim_end())
            }
        }
        AuditCmd::Tail {
            lines,
            json,
            since,
            until,
            operation,
            outcome,
            source,
            caller,
            format,
            out,
        } => {
            let format = if json { "jsonl".to_string() } else { format };
            if !matches!(format.as_str(), "text" | "jsonl" | "csv") {
                anyhow::bail!("unknown --format `{format}` (text, jsonl, csv)");
            }
            let filter = crate::store::sel::Filter {
                since: since
                    .as_deref()
                    .map(crate::store::sel::parse_when)
                    .transpose()?,
                until: until
                    .as_deref()
                    .map(crate::store::sel::parse_when)
                    .transpose()?,
                operation,
                outcome,
                source,
                caller,
            };
            let sc = sel.scan(&filter, lines)?;
            if sc.capped {
                eprintln!(
                    "note: scan stopped after {} rows; narrow with --since to see older events",
                    sc.scanned
                );
            }
            let body = match format.as_str() {
                "jsonl" => sc
                    .events
                    .iter()
                    .map(|e| serde_json::to_string(e).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("\n"),
                "csv" => {
                    let mut rows = vec![CSV_COLS.join(",")];
                    rows.extend(sc.events.iter().map(csv_row));
                    rows.join("\n")
                }
                _ => sc
                    .events
                    .iter()
                    .map(render_event)
                    .collect::<Vec<_>>()
                    .join("\n"),
            };
            let Some(path) = out else {
                return Ok(body);
            };
            write_export(&path, &body, &format, &filter, &sc)?;
            Ok(format!(
                "wrote {} event(s) to {} (+ manifest)",
                sc.events.len(),
                path.display()
            ))
        }
    }
}

fn write_export(
    path: &std::path::Path,
    body: &str,
    format: &str,
    f: &crate::store::sel::Filter,
    sc: &crate::store::sel::Scan,
) -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut file = o.open(path).map_err(|e| {
        anyhow::anyhow!(
            "cannot create {} (refusing to overwrite): {e}",
            path.display()
        )
    })?;
    let mut text = body.to_string();
    text.push('\n');
    file.write_all(text.as_bytes())?;
    file.sync_all().ok();
    let manifest = serde_json::json!({
        "file": path.file_name().map(|s| s.to_string_lossy().to_string()),
        "format": format,
        "filters": {
            "since": f.since.map(|t| t.to_rfc3339()),
            "until": f.until.map(|t| t.to_rfc3339()),
            "operation": f.operation, "outcome": f.outcome,
            "source": f.source, "caller": f.caller,
        },
        "window": {
            "first_timestamp": sc.events.first().map(|e| e.timestamp.clone()),
            "last_timestamp": sc.events.last().map(|e| e.timestamp.clone()),
        },
        "row_count": sc.events.len(),
        "last_entry_hash": sc.events.last().map(|e| e.entry_hash.clone()),
        "scan_capped": sc.capped,
        "sha256": hex::encode(Sha256::digest(text.as_bytes())),
    });
    let mp = std::path::PathBuf::from(format!("{}.manifest.json", path.display()));
    let mut m = std::fs::OpenOptions::new();
    m.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        m.mode(0o600);
    }
    m.open(&mp)
        .map_err(|e| anyhow::anyhow!("cannot create {}: {e}", mp.display()))?
        .write_all(serde_json::to_string_pretty(&manifest)?.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::sel::SecurityEvent;

    #[test]
    fn verify_and_tail_commands() {
        let t = tempfile::tempdir().unwrap();
        let s = Sel::at(t.path());
        assert!(run(&s, AuditCmd::Verify { json: false })
            .unwrap()
            .contains("intact"));
        s.append(SecurityEvent::new("tool_invocation", "bash", "allow"))
            .unwrap();
        let tail = run(&s, AuditCmd::tail(5, false)).unwrap();
        assert!(tail.contains("bash"));
        let j = run(&s, AuditCmd::tail(5, true)).unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(&j).is_ok());
        let raw = std::fs::read_to_string(s.live_path()).unwrap();
        std::fs::write(s.live_path(), raw.replace("bash", "zsh")).unwrap();
        let e = run(&s, AuditCmd::Verify { json: false })
            .unwrap_err()
            .to_string();
        assert!(e.contains("TAMPERED"));
    }

    #[test]
    fn filters_export_and_manifest() {
        let t = tempfile::tempdir().unwrap();
        let s = Sel::at(t.path());
        for (op, out) in [("bash", "allow"), ("read_file", "deny"), ("bash", "deny")] {
            let mut e = SecurityEvent::new("tool_invocation", op, out).with_source("local");
            e.resources = "=cmd|calc".into();
            s.append(e).unwrap();
        }
        let mut cmd = AuditCmd::tail(10, false);
        if let AuditCmd::Tail {
            operation, outcome, ..
        } = &mut cmd
        {
            *operation = Some("bash".into());
            *outcome = Some("denied".into());
        }
        let r = run(&s, cmd).unwrap();
        assert_eq!(r.lines().count(), 1, "{r}");
        let f = t.path().join("out.csv");
        let mut cmd = AuditCmd::tail(10, false);
        if let AuditCmd::Tail {
            format, out, since, ..
        } = &mut cmd
        {
            *format = "csv".into();
            *out = Some(f.clone());
            *since = Some("1h".into());
        }
        run(&s, cmd.clone()).unwrap();
        let csv = std::fs::read_to_string(&f).unwrap();
        assert!(csv.contains("\"'=cmd|calc\""), "{csv}");
        let m: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(format!("{}.manifest.json", f.display())).unwrap(),
        )
        .unwrap();
        assert_eq!(m["row_count"], 3);
        assert_eq!(m["sha256"].as_str().unwrap().len(), 64);
        assert!(run(&s, cmd).is_err(), "must not overwrite");
        let j = run(&s, AuditCmd::Verify { json: true }).unwrap();
        assert!(j.contains("\"integrity\": \"ok\""));
    }

    #[test]
    fn live_log_age_prune_keeps_chain_valid() {
        let t = tempfile::tempdir().unwrap();
        let s = Sel::at(t.path());
        let mut old = SecurityEvent::new("tool_invocation", "bash", "allow");
        old.timestamp = (chrono::Utc::now() - chrono::Duration::days(400)).to_rfc3339();
        s.append(old).unwrap();
        s.append(SecurityEvent::new("tool_invocation", "ls", "allow"))
            .unwrap();
        std::fs::write(t.path().join(".sel_prune_1.tmp"), "x").unwrap();
        assert_eq!(s.prune_live(365).unwrap(), 1);
        let v = s.verify().unwrap();
        assert!(v.intact(), "{:?}", v.problems);
        let evs = s.recent(10).unwrap();
        assert_eq!(evs[0].event_type, "sel_prune");
        assert_eq!(evs.len(), 2);
    }

    #[test]
    fn csv_cells_with_formula_prefixes_get_an_apostrophe() {
        for lead in ["=", "+", "-", "@", "\t", "\r"] {
            let c = csv_cell(&format!("{lead}SUM(A1)"));
            assert!(c.starts_with("\"'"), "{lead:?} -> {c}");
        }
        assert_eq!(csv_cell("plain"), "\"plain\"");
        assert_eq!(csv_cell("a\"b"), "\"a\"\"b\"");
    }
}
