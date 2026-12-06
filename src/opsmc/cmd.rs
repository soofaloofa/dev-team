//! `dev-team ops ...`: the operator surface of ops mission control. Configuration commands
//! (`settings`, `provider`, `rule`) change what an unattended responder may do, so they refuse to run
//! from a non-interactive stdin unless `DEV_TEAM_OPS_ADMIN=1` is set: an agent's bash tool has no
//! terminal, and the investigation skill points it at the read/decide `ops_mission_control_api` tool.
use super::cycle::{self, ActionOutcome, CycleOpts};
use super::ledger::{self, Entry};
use super::store::{self, Update};
use super::*;
use clap::{Args, Subcommand};
use std::io::{IsTerminal, Read};

#[derive(Subcommand, Debug, Clone)]
pub enum OpsCmd {
    /// Board summary: incidents by status, ledger stats, mode, windows.
    State,
    /// Feed signals (native envelope, array, or an Alertmanager webhook body) from a file or stdin.
    Ingest {
        /// File to read ("-" or omitted reads stdin).
        file: Option<String>,
        /// Source name for signals that do not carry one.
        #[arg(long, default_value = "")]
        source: String,
    },
    /// One heartbeat cycle: poll, claim what is firing, match the ledger, print briefs.
    Cycle {
        #[arg(long)]
        max_claims: Option<usize>,
        /// Investigate each claimed incident with an agent run (`dev-team run`).
        #[arg(long)]
        run: bool,
        #[arg(long)]
        json: bool,
    },
    /// List incidents (open by default), or one with --id.
    Incidents {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Move an incident through the status grammar.
    Transition {
        id: String,
        status: String,
        #[arg(long)]
        diagnosis: Option<String>,
        #[arg(long)]
        resolution: Option<String>,
        #[arg(long)]
        blocked_reason: Option<String>,
    },
    /// Execute a provider write for an incident (needs `act` mode and a rule that grants it).
    Action {
        id: String,
        action: String,
        #[arg(long, default_value = "")]
        note: String,
        #[arg(long)]
        duration_secs: Option<i64>,
    },
    /// Drafted actions awaiting a person: add, approve (digest-bound, executes), reject.
    Proposal {
        #[command(subcommand)]
        cmd: ProposalCmd,
    },
    /// The knowledge ledger.
    Ledger {
        #[command(subcommand)]
        cmd: LedgerCmd,
    },
    /// The shift handover digest.
    Handover,
    /// Who is on shift now, and the sweep windows.
    Rotation,
    /// Show or change settings (interactive only).
    Settings {
        #[command(subcommand)]
        cmd: SettingsCmd,
    },
    /// Signal providers (interactive only).
    Provider {
        #[command(subcommand)]
        cmd: ProviderCmd,
    },
    /// Act-rules: which actions an automated responder may take (interactive only).
    Rule {
        #[command(subcommand)]
        cmd: RuleCmd,
    },
    /// Print an incident's investigation log, or write one.
    Log {
        id: String,
        #[arg(long)]
        diagnosis: Option<String>,
        #[arg(long)]
        actions: Option<String>,
        #[arg(long)]
        next_steps: Option<String>,
    },
    /// Retire the oldest closed incidents from the index.
    Prune {
        #[arg(long, default_value_t = store::MAX_CLOSED_INCIDENTS)]
        keep: usize,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ProposalCmd {
    Add {
        id: String,
        action: String,
        #[arg(long)]
        sink: String,
        #[arg(long, default_value = "")]
        note: String,
        #[arg(long)]
        duration_secs: Option<i64>,
    },
    Approve {
        id: String,
        #[arg(long)]
        digest: String,
    },
    Reject {
        id: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum LedgerCmd {
    List,
    Add {
        #[arg(long)]
        pattern: String,
        #[arg(long)]
        fix: String,
        #[arg(long = "fingerprint")]
        fingerprints: Vec<String>,
        #[arg(long, default_value = "medium")]
        confidence: String,
        #[arg(long, default_value = "observed")]
        trust: String,
    },
    Rm {
        id: String,
    },
    Contradictions,
    Hygiene,
    Stats,
}

#[derive(Subcommand, Debug, Clone)]
pub enum SettingsCmd {
    Show,
    /// observe | propose | act
    Mode {
        mode: String,
    },
    /// max-claims | stale-after | needs-human-after | agent
    Set {
        key: String,
        value: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ProviderCmd {
    List,
    /// Commands are JSON arrays (argv, never a shell string), e.g. --poll '["./poll.sh"]'.
    Add(ProviderAdd),
    Rm {
        name: String,
    },
}

#[derive(Args, Debug, Clone)]
pub struct ProviderAdd {
    pub name: String,
    #[arg(long)]
    pub poll: Option<String>,
    #[arg(long)]
    pub action: Option<String>,
    #[arg(long)]
    pub evidence: Option<String>,
    /// Actions the sink supports (repeatable): ack, resolve, comment, silence.
    #[arg(long = "supports")]
    pub supports: Vec<String>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum RuleCmd {
    List,
    Add {
        id: String,
        #[arg(long, default_value = "")]
        source: String,
        #[arg(long, default_value = "")]
        title: String,
        #[arg(long, default_value = "")]
        severity: String,
        /// observe | propose | act
        #[arg(long, default_value = "act")]
        mode: String,
        #[arg(long = "action")]
        actions: Vec<String>,
    },
    Rm {
        id: String,
    },
}

fn require_human(what: &str) -> Result<()> {
    if std::io::stdin().is_terminal()
        || std::env::var("DEV_TEAM_OPS_ADMIN").ok().as_deref() == Some("1")
    {
        return Ok(());
    }
    Err(anyhow!("`ops {what}` changes what an unattended responder may do; run it from a terminal (or set DEV_TEAM_OPS_ADMIN=1 for automation)"))
}

fn parse_argv(label: &str, s: &str) -> Result<Vec<String>> {
    let v: Vec<String> = serde_json::from_str(s)
        .map_err(|_| anyhow!("--{label} must be a JSON array of strings (an argv), got {s:?}"))?;
    if v.is_empty() {
        return Err(anyhow!("--{label} must not be empty"));
    }
    Ok(v)
}

pub fn run_cmd(cmd: OpsCmd) -> Result<()> {
    println!("{}", run(cmd, &Ctx::default_location())?);
    Ok(())
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

pub fn state_json(ctx: &Ctx) -> Value {
    let st = Settings::load(ctx);
    let (stale, nh, derived) = st.sweep_windows();
    let open: Vec<Value> = store::open_incidents(ctx)
        .iter()
        .map(|i| json!({"id": i.incident_id, "status": i.status, "severity": i.signal.severity, "title": i.signal.title, "mode": i.operating_mode}))
        .collect();
    json!({
        "operating_mode": st.operating_mode,
        "counts": store::counts_by_status(ctx),
        "open": open,
        "ledger": ledger::stats(ctx),
        "sweep": {"stale_after_secs": stale, "needs_human_stale_after_secs": nh, "needs_human_derived": derived},
        "providers": st.providers.iter().map(|p| &p.name).collect::<Vec<_>>(),
        "max_claims_per_cycle": st.max_claims_per_cycle,
    })
}

pub fn run(cmd: OpsCmd, ctx: &Ctx) -> Result<String> {
    Ok(match cmd {
        OpsCmd::State => pretty(&state_json(ctx)),
        OpsCmd::Ingest { file, source } => {
            let mut text = String::new();
            match file.as_deref() {
                None | Some("-") => {
                    std::io::stdin().take(1 << 20).read_to_string(&mut text)?;
                }
                Some(f) => text = std::fs::read_to_string(f)?,
            }
            let n = cycle::ingest(ctx, &text, &source)?;
            format!("ingested {n} signal(s)")
        }
        OpsCmd::Cycle {
            max_claims,
            run,
            json,
        } => {
            let r = cycle::run_cycle(
                ctx,
                CycleOpts {
                    max_claims,
                    now: Utc::now(),
                },
            )?;
            let mut out = vec![];
            if json {
                out.push(pretty(&r.to_json()));
            } else if !r.skipped_reason.is_empty() {
                out.push(format!("skipped: {}", r.skipped_reason));
            } else {
                out.push(format!(
                    "polled {} firing, {} suppressed, claimed {}, released {}, unclaimed remaining {}",
                    r.polled, r.suppressed, r.claimed.len(), r.released.len(), r.unclaimed_remaining
                ));
                for e in &r.errors {
                    out.push(format!("source error: {e}"));
                }
                for v in &r.verifications {
                    out.push(format!("verification: {v}"));
                }
                for c in &r.claimed {
                    out.push(String::new());
                    out.push(cycle::investigation_brief(c));
                }
            }
            if run {
                let st = Settings::load(ctx);
                for c in &r.claimed {
                    out.push(investigate(ctx, &st, c)?);
                }
            }
            out.join("\n")
        }
        OpsCmd::Incidents { id, all } => {
            let ix = store::read_index(ctx);
            if let Some(id) = id {
                let i = ix
                    .get(&id)
                    .ok_or_else(|| anyhow!("unknown incident {id}"))?;
                let mut v = serde_json::to_value(i)?;
                v["log"] = store::read_log(ctx, &id).into();
                pretty(&v)
            } else {
                let rows: Vec<&store::Incident> =
                    ix.values().filter(|i| all || i.is_open()).collect();
                let mut lines = vec![];
                for i in rows {
                    lines.push(format!(
                        "{:<8} {:<13} {:<8} {:<8} {}",
                        i.incident_id,
                        i.status,
                        i.signal.severity,
                        i.operating_mode,
                        i.signal.title
                    ));
                }
                if lines.is_empty() {
                    "no incidents".into()
                } else {
                    lines.join("\n")
                }
            }
        }
        OpsCmd::Transition {
            id,
            status,
            diagnosis,
            resolution,
            blocked_reason,
        } => {
            let i = store::transition(
                ctx,
                &id,
                Some(&status),
                Update {
                    diagnosis,
                    resolution,
                    blocked_reason,
                    ..Default::default()
                },
            )?;
            format!("{} -> {}", i.incident_id, i.status)
        }
        OpsCmd::Action {
            id,
            action,
            note,
            duration_secs,
        } => {
            let d = duration_secs.map(Value::from);
            match cycle::authorize_action(ctx, &id, &action, &note, d.as_ref())? {
                ActionOutcome::Executed(v) => pretty(&v),
                ActionOutcome::Refused(why) => return Err(anyhow!("refused: {why}")),
            }
        }
        OpsCmd::Proposal { cmd } => match cmd {
            ProposalCmd::Add {
                id,
                action,
                sink,
                note,
                duration_secs,
            } => {
                let i = store::propose_action(
                    ctx,
                    &id,
                    &action,
                    &sink,
                    &note,
                    duration_secs,
                    store::DEFAULT_PROPOSAL_TTL_SECS,
                )?;
                pretty(&i.proposed_action.unwrap_or(Value::Null))
            }
            ProposalCmd::Reject { id } => pretty(&store::decide_proposal(ctx, &id, false, "")?),
            ProposalCmd::Approve { id, digest } => {
                let r = store::decide_proposal(ctx, &id, true, &digest)?;
                if r["ok"] != true {
                    return Err(anyhow!(
                        "not approved: {}",
                        r["reason"].as_str().unwrap_or("unknown")
                    ));
                }
                // A person's digest-bound approval IS the authority: execute those exact terms.
                let p = &r["proposal"];
                let st = Settings::load(ctx);
                let ix = store::read_index(ctx);
                let inc = ix
                    .get(&id)
                    .ok_or_else(|| anyhow!("unknown incident {id}"))?;
                let dur = p.get("duration_secs").cloned().filter(|v| !v.is_null());
                let action = p["action"].as_str().unwrap_or("");
                match cycle::execute_action(
                    ctx,
                    &st,
                    inc,
                    action,
                    p["note"].as_str().unwrap_or(""),
                    dur.as_ref(),
                )? {
                    ActionOutcome::Executed(v) => pretty(&json!({"approved": true, "executed": v})),
                    ActionOutcome::Refused(why) => {
                        pretty(&json!({"approved": true, "executed": false, "why": why}))
                    }
                }
            }
        },
        OpsCmd::Ledger { cmd } => match cmd {
            LedgerCmd::List => {
                let es = ledger::read_entries(ctx);
                if es.is_empty() {
                    "ledger is empty".into()
                } else {
                    es.iter()
                        .map(|e| {
                            format!(
                                "{} [{}/{}] used {}x missed {}x  {} -> {}",
                                e.entry_id,
                                e.confidence,
                                e.trust,
                                e.use_count,
                                e.miss_count,
                                e.pattern,
                                e.fix
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }
            LedgerCmd::Add {
                pattern,
                fix,
                fingerprints,
                confidence,
                trust,
            } => {
                if pattern.trim().is_empty() || fix.trim().is_empty() {
                    return Err(anyhow!("pattern and fix are required"));
                }
                let e = ledger::upsert(
                    ctx,
                    Entry::create(&pattern, &fix, fingerprints, &confidence, &trust),
                )?;
                format!("recorded {}", e.entry_id)
            }
            LedgerCmd::Rm { id } => {
                if ledger::remove(ctx, &id)? {
                    format!("removed {id}")
                } else {
                    return Err(anyhow!("no ledger entry {id}"));
                }
            }
            LedgerCmd::Contradictions => pretty(&Value::Array(ledger::find_contradictions(
                &ledger::read_entries(ctx),
            ))),
            LedgerCmd::Hygiene => {
                let r = ledger::hygiene(ctx, Utc::now())?;
                let pruned = store::prune_closed(ctx, store::MAX_CLOSED_INCIDENTS)?;
                pretty(&json!({"ledger": r, "incidents_pruned": pruned}))
            }
            LedgerCmd::Stats => pretty(&ledger::stats(ctx)),
        },
        OpsCmd::Handover => cycle::handover(ctx)["text"]
            .as_str()
            .unwrap_or("")
            .to_string(),
        OpsCmd::Rotation => {
            let st = Settings::load(ctx);
            let (a, b, d) = st.sweep_windows();
            let shift = match on_shift(&ctx.rotation(), Utc::now()) {
                OnShift::NoSchedule => json!({"state": "no_schedule", "allows_work": true}),
                OnShift::Yes(w) => json!({"state": "on_shift", "who": w, "allows_work": true}),
                OnShift::No => json!({"state": "off_shift", "allows_work": false}),
                OnShift::Fault(e) => json!({"state": "fault", "error": e, "allows_work": false}),
            };
            pretty(
                &json!({"shift": shift, "sweep": {"stale_after_secs": a, "needs_human_stale_after_secs": b, "needs_human_derived": d}}),
            )
        }
        OpsCmd::Settings { cmd } => match cmd {
            SettingsCmd::Show => pretty(&serde_json::to_value(Settings::load(ctx))?),
            SettingsCmd::Mode { mode } => {
                require_human("settings mode")?;
                if ![MODE_OBSERVE, MODE_PROPOSE, MODE_ACT].contains(&mode.as_str()) {
                    return Err(anyhow!("mode must be observe, propose or act"));
                }
                let mut st = Settings::load(ctx);
                st.operating_mode = mode.clone();
                st.save(ctx)?;
                format!("operating mode: {mode}")
            }
            SettingsCmd::Set { key, value } => {
                require_human("settings set")?;
                let mut st = Settings::load(ctx);
                let n = || {
                    value
                        .parse::<i64>()
                        .ok()
                        .filter(|n| *n >= 0)
                        .ok_or_else(|| anyhow!("{key} needs a non-negative integer"))
                };
                match key.as_str() {
                    "max-claims" => st.max_claims_per_cycle = n()? as usize,
                    "stale-after" => st.stale_after_secs = n()?.max(1),
                    "needs-human-after" => st.needs_human_stale_after_secs = n()?,
                    "agent" => st.agent = value.clone(),
                    _ => return Err(anyhow!("unknown setting {key:?}")),
                }
                st.save(ctx)?;
                format!("{key} = {value}")
            }
        },
        OpsCmd::Provider { cmd } => match cmd {
            ProviderCmd::List => {
                let st = Settings::load(ctx);
                if st.providers.is_empty() {
                    "no providers (signals can still be fed with `ops ingest`)".into()
                } else {
                    st.providers
                        .iter()
                        .map(|p| {
                            format!(
                                "{}  poll={:?} action={:?} supports={:?}",
                                p.name, p.poll_argv, p.action_argv, p.actions
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }
            ProviderCmd::Add(a) => {
                require_human("provider add")?;
                for s in &a.supports {
                    if !VALID_ACTIONS.contains(&s.as_str()) {
                        return Err(anyhow!("unknown action {s:?}"));
                    }
                }
                let mut st = Settings::load(ctx);
                st.providers.retain(|p| p.name != a.name);
                st.providers.push(Provider {
                    name: a.name.clone(),
                    poll_argv: a
                        .poll
                        .as_deref()
                        .map(|s| parse_argv("poll", s))
                        .transpose()?
                        .unwrap_or_default(),
                    action_argv: a
                        .action
                        .as_deref()
                        .map(|s| parse_argv("action", s))
                        .transpose()?
                        .unwrap_or_default(),
                    evidence_argv: a
                        .evidence
                        .as_deref()
                        .map(|s| parse_argv("evidence", s))
                        .transpose()?
                        .unwrap_or_default(),
                    actions: a.supports.clone(),
                });
                st.save(ctx)?;
                format!("provider {} saved", a.name)
            }
            ProviderCmd::Rm { name } => {
                require_human("provider rm")?;
                let mut st = Settings::load(ctx);
                let before = st.providers.len();
                st.providers.retain(|p| p.name != name);
                if st.providers.len() == before {
                    return Err(anyhow!("no provider {name}"));
                }
                st.save(ctx)?;
                format!("provider {name} removed")
            }
        },
        OpsCmd::Rule { cmd } => match cmd {
            RuleCmd::List => {
                let st = Settings::load(ctx);
                if st.rules.is_empty() {
                    "no rules: nothing is granted, so every incident is read-only".into()
                } else {
                    st.rules
                        .iter()
                        .map(|r| {
                            format!(
                                "{}  source={:?} title={:?} severity={:?} mode={} actions={:?}",
                                r.id, r.source, r.title, r.severity, r.mode, r.actions
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }
            RuleCmd::Add {
                id,
                source,
                title,
                severity,
                mode,
                actions,
            } => {
                require_human("rule add")?;
                if ![MODE_OBSERVE, MODE_PROPOSE, MODE_ACT].contains(&mode.as_str()) {
                    return Err(anyhow!("mode must be observe, propose or act"));
                }
                if actions.is_empty()
                    || actions.iter().any(|a| !VALID_ACTIONS.contains(&a.as_str()))
                {
                    return Err(anyhow!(
                        "give at least one --action from: {}",
                        VALID_ACTIONS.join(", ")
                    ));
                }
                let mut st = Settings::load(ctx);
                st.rules.retain(|r| r.id != id);
                st.rules.push(ActRule {
                    id: id.clone(),
                    source,
                    title,
                    severity,
                    mode,
                    actions,
                });
                st.save(ctx)?;
                format!("rule {id} saved")
            }
            RuleCmd::Rm { id } => {
                require_human("rule rm")?;
                let mut st = Settings::load(ctx);
                let before = st.rules.len();
                st.rules.retain(|r| r.id != id);
                if st.rules.len() == before {
                    return Err(anyhow!("no rule {id}"));
                }
                st.save(ctx)?;
                format!("rule {id} removed")
            }
        },
        OpsCmd::Log {
            id,
            diagnosis,
            actions,
            next_steps,
        } => {
            if diagnosis.is_some() || actions.is_some() || next_steps.is_some() {
                let ix = store::read_index(ctx);
                let inc = ix
                    .get(&id)
                    .ok_or_else(|| anyhow!("unknown incident {id}"))?;
                let p = store::write_log(
                    ctx,
                    inc,
                    &diagnosis.unwrap_or_default(),
                    &actions.unwrap_or_default(),
                    &next_steps.unwrap_or_default(),
                )?;
                format!("wrote {}", p.display())
            } else {
                let t = store::read_log(ctx, &id);
                if t.is_empty() {
                    format!("no log for {id}")
                } else {
                    t
                }
            }
        }
        OpsCmd::Prune { keep } => format!(
            "pruned {} closed incident(s)",
            store::prune_closed(ctx, keep)?
        ),
    })
}

/// Hand one claimed incident to an agent run. The brief carries everything; the agent's only write
/// surface is the `ops_mission_control_api` tool, which enforces the mode and rule gate.
fn investigate(ctx: &Ctx, st: &Settings, c: &cycle::Claimed) -> Result<String> {
    let prompt = format!(
        "Use the ops-mission-control skill. Investigate this incident and record the outcome with the ops_mission_control_api tool (transition the incident, and POST /ledger for any reusable fix).\n\n{}",
        cycle::investigation_brief(c)
    );
    let exe = std::env::current_exe()?;
    let out = std::process::Command::new(exe)
        .args(["run", "--agent", &st.agent, "--quiet", "-"])
        .env("DEV_TEAM_HOME", crate::paths::home())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            if let Some(mut si) = child.stdin.take() {
                let _ = si.write_all(prompt.as_bytes());
            }
            child.wait_with_output()
        });
    Ok(match out {
        Ok(o) if o.status.success() => {
            format!("{}: investigation finished", c.incident.incident_id)
        }
        Ok(o) => {
            // The incident stays dispatched and the stale sweep releases it; say so.
            let _ = store::update_fields(
                ctx,
                &c.incident.incident_id,
                Update {
                    blocked_reason: Some("investigation run failed".into()),
                    ..Default::default()
                },
            );
            format!(
                "{}: investigation run failed: {}",
                c.incident.incident_id,
                String::from_utf8_lossy(&o.stderr)
                    .chars()
                    .take(300)
                    .collect::<String>()
            )
        }
        Err(e) => format!(
            "{}: could not start investigation: {e}",
            c.incident.incident_id
        ),
    })
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    /// Tests that touch DEV_TEAM_OPS_ADMIN share one process environment.
    static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn ctx() -> (tempfile::TempDir, Ctx) {
        let d = tempfile::tempdir().unwrap();
        let c = Ctx::new(d.path());
        (d, c)
    }

    #[test]
    fn end_to_end_ingest_cycle_ledger_resolve_recurrence() {
        let (d, c) = ctx();
        let f = d.path().join("sig.json");
        std::fs::write(
            &f,
            r#"{"source":"cw","id":"dlq","title":"Orders DLQ depth 5","state":"ALARM"}"#,
        )
        .unwrap();
        run(
            OpsCmd::Ingest {
                file: Some(f.display().to_string()),
                source: String::new(),
            },
            &c,
        )
        .unwrap();
        let out = run(
            OpsCmd::Cycle {
                max_claims: None,
                run: false,
                json: false,
            },
            &c,
        )
        .unwrap();
        assert!(out.contains("claimed 1"), "{out}");
        assert!(out.contains("new to the ledger"));
        let fp = store::read_index(&c)["INV-1"].signal.fingerprint.clone();
        run(
            OpsCmd::Transition {
                id: "INV-1".into(),
                status: "investigating".into(),
                diagnosis: Some("consumer down".into()),
                resolution: None,
                blocked_reason: None,
            },
            &c,
        )
        .unwrap();
        run(
            OpsCmd::Transition {
                id: "INV-1".into(),
                status: "resolved".into(),
                diagnosis: None,
                resolution: Some("restarted consumer".into()),
                blocked_reason: None,
            },
            &c,
        )
        .unwrap();
        run(
            OpsCmd::Ledger {
                cmd: LedgerCmd::Add {
                    pattern: "DLQ grows".into(),
                    fix: "restart consumer".into(),
                    fingerprints: vec![fp],
                    confidence: "high".into(),
                    trust: "verified".into(),
                },
            },
            &c,
        )
        .unwrap();
        let inc = run(
            OpsCmd::Incidents {
                id: Some("INV-1".into()),
                all: false,
            },
            &c,
        )
        .unwrap();
        assert!(
            inc.contains("restarted consumer") && inc.contains("INV-1"),
            "{inc}"
        );
        let listing = run(
            OpsCmd::Incidents {
                id: None,
                all: false,
            },
            &c,
        )
        .unwrap();
        assert_eq!(listing, "no incidents", "resolved incidents are not open");
        run(
            OpsCmd::Ingest {
                file: Some(f.display().to_string()),
                source: String::new(),
            },
            &c,
        )
        .unwrap();
        let out = run(
            OpsCmd::Cycle {
                max_claims: None,
                run: false,
                json: true,
            },
            &c,
        )
        .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["claimed"][0]["incident_id"], "INV-2");
        assert_eq!(v["claimed"][0]["matches"], 1);
    }

    #[test]
    fn illegal_transition_is_an_error_at_the_cli() {
        let (_d, c) = ctx();
        cycle::ingest(&c, r#"{"source":"s","id":"1","title":"t"}"#, "").unwrap();
        run(
            OpsCmd::Cycle {
                max_claims: None,
                run: false,
                json: false,
            },
            &c,
        )
        .unwrap();
        let e = run(
            OpsCmd::Transition {
                id: "INV-1".into(),
                status: "escalated".into(),
                diagnosis: None,
                resolution: None,
                blocked_reason: None,
            },
            &c,
        )
        .unwrap_err();
        assert!(e.to_string().contains("illegal transition"));
    }

    #[test]
    fn config_commands_refuse_without_a_terminal_or_admin_flag() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let (_d, c) = ctx();
        // Tests run without a TTY on stdin.
        std::env::remove_var("DEV_TEAM_OPS_ADMIN");
        if !std::io::stdin().is_terminal() {
            let e = run(
                OpsCmd::Settings {
                    cmd: SettingsCmd::Mode { mode: "act".into() },
                },
                &c,
            )
            .unwrap_err();
            assert!(e.to_string().contains("terminal"), "{e}");
            assert_eq!(Settings::load(&c).operating_mode, MODE_OBSERVE);
        }
    }

    #[test]
    fn settings_provider_rule_round_trip_with_admin_flag() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let (_d, c) = ctx();
        std::env::set_var("DEV_TEAM_OPS_ADMIN", "1");
        run(
            OpsCmd::Settings {
                cmd: SettingsCmd::Mode {
                    mode: "propose".into(),
                },
            },
            &c,
        )
        .unwrap();
        assert!(run(
            OpsCmd::Settings {
                cmd: SettingsCmd::Mode {
                    mode: "yolo".into()
                }
            },
            &c
        )
        .is_err());
        run(
            OpsCmd::Settings {
                cmd: SettingsCmd::Set {
                    key: "stale-after".into(),
                    value: "600".into(),
                },
            },
            &c,
        )
        .unwrap();
        run(
            OpsCmd::Provider {
                cmd: ProviderCmd::Add(ProviderAdd {
                    name: "pd".into(),
                    poll: Some(r#"["echo","[]"]"#.into()),
                    action: None,
                    evidence: None,
                    supports: vec!["ack".into()],
                }),
            },
            &c,
        )
        .unwrap();
        assert!(
            run(
                OpsCmd::Provider {
                    cmd: ProviderCmd::Add(ProviderAdd {
                        name: "x".into(),
                        poll: Some("echo hi".into()),
                        action: None,
                        evidence: None,
                        supports: vec![]
                    })
                },
                &c
            )
            .is_err(),
            "a shell string is not an argv"
        );
        assert!(run(
            OpsCmd::Rule {
                cmd: RuleCmd::Add {
                    id: "r".into(),
                    source: "pd".into(),
                    title: String::new(),
                    severity: String::new(),
                    mode: "act".into(),
                    actions: vec!["reboot".into()]
                }
            },
            &c
        )
        .is_err());
        run(
            OpsCmd::Rule {
                cmd: RuleCmd::Add {
                    id: "r".into(),
                    source: "pd".into(),
                    title: String::new(),
                    severity: String::new(),
                    mode: "act".into(),
                    actions: vec!["ack".into()],
                },
            },
            &c,
        )
        .unwrap();
        let st = Settings::load(&c);
        assert_eq!(st.operating_mode, MODE_PROPOSE);
        assert_eq!(st.stale_after_secs, 600);
        assert_eq!(st.providers.len(), 1);
        assert_eq!(st.rules.len(), 1);
        let r = run(OpsCmd::Rotation, &c).unwrap();
        assert!(r.contains("\"needs_human_stale_after_secs\": 3600"), "{r}");
        assert!(run(
            OpsCmd::Rule {
                cmd: RuleCmd::Rm { id: "r".into() }
            },
            &c
        )
        .is_ok());
        assert!(run(
            OpsCmd::Provider {
                cmd: ProviderCmd::Rm {
                    name: "nope".into()
                }
            },
            &c
        )
        .is_err());
        std::env::remove_var("DEV_TEAM_OPS_ADMIN");
    }

    #[cfg(unix)]
    #[test]
    fn approved_proposal_executes_exactly_the_approved_terms() {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let (d, c) = ctx();
        std::env::set_var("DEV_TEAM_OPS_ADMIN", "1");
        let marker = d.path().join("ran");
        let sh = d.path().join("act.sh");
        std::fs::write(
            &sh,
            format!(
                "#!/bin/sh\necho \"$DEV_TEAM_OPS_ACTION:$DEV_TEAM_OPS_NOTE\" > {}\n",
                marker.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        run(
            OpsCmd::Provider {
                cmd: ProviderCmd::Add(ProviderAdd {
                    name: "pd".into(),
                    poll: None,
                    action: Some(serde_json::to_string(&[sh.display().to_string()]).unwrap()),
                    evidence: None,
                    supports: vec!["ack".into()],
                }),
            },
            &c,
        )
        .unwrap();
        cycle::ingest(&c, r#"{"source":"pd","id":"1","title":"t"}"#, "").unwrap();
        run(
            OpsCmd::Cycle {
                max_claims: None,
                run: false,
                json: false,
            },
            &c,
        )
        .unwrap();
        // observe mode: the direct action is refused...
        assert!(run(
            OpsCmd::Action {
                id: "INV-1".into(),
                action: "ack".into(),
                note: "x".into(),
                duration_secs: None
            },
            &c
        )
        .is_err());
        // ...but a person's digest-bound approval of a draft executes those terms.
        let p = run(
            OpsCmd::Proposal {
                cmd: ProposalCmd::Add {
                    id: "INV-1".into(),
                    action: "ack".into(),
                    sink: "pd".into(),
                    note: "taking it".into(),
                    duration_secs: None,
                },
            },
            &c,
        )
        .unwrap();
        let digest = serde_json::from_str::<Value>(&p).unwrap()["digest"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(run(
            OpsCmd::Proposal {
                cmd: ProposalCmd::Approve {
                    id: "INV-1".into(),
                    digest: "wrong".into()
                }
            },
            &c
        )
        .is_err());
        assert!(!marker.exists());
        let out = run(
            OpsCmd::Proposal {
                cmd: ProposalCmd::Approve {
                    id: "INV-1".into(),
                    digest,
                },
            },
            &c,
        )
        .unwrap();
        assert!(out.contains("\"approved\": true"), "{out}");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "ack:taking it"
        );
        std::env::remove_var("DEV_TEAM_OPS_ADMIN");
    }

    #[test]
    fn handover_state_and_hygiene_commands_run() {
        let (_d, c) = ctx();
        assert!(run(OpsCmd::Handover, &c)
            .unwrap()
            .contains("Shift handover"));
        assert!(run(OpsCmd::State, &c).unwrap().contains("operating_mode"));
        assert!(run(
            OpsCmd::Ledger {
                cmd: LedgerCmd::Add {
                    pattern: " ".into(),
                    fix: "x".into(),
                    fingerprints: vec![],
                    confidence: "high".into(),
                    trust: "verified".into()
                }
            },
            &c
        )
        .is_err());
        assert!(run(
            OpsCmd::Ledger {
                cmd: LedgerCmd::Hygiene
            },
            &c
        )
        .unwrap()
        .contains("incidents_pruned"));
        assert!(run(
            OpsCmd::Ledger {
                cmd: LedgerCmd::Rm { id: "nope".into() }
            },
            &c
        )
        .is_err());
    }
}
