//! Pipeline conductor support: `dev-team fleet ...`.
//!
//! The conductor is an agent (see [`conductor`]) that supervises one issue/PR pipeline as a fleet
//! of worker sessions. The judgement is the agent's; everything a script can compute is computed
//! here and tested: the spec check ([`spec`]), the per-cycle fleet probe ([`probe`]), the claim
//! preflight and batch coverage filter ([`claim`]) and the per-item credit rollup ([`credit`]).
//! Worker control (stand-up, steer, read, stop) is the existing session-control tool family.
pub mod claim;
pub mod conductor;
pub mod credit;
pub mod probe;
pub mod spec;

use crate::cron::AgentRunner;
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Subcommand, Debug, Clone)]
pub enum FleetCmd {
    /// Check a pipeline spec's closed-value fields (exit 2 refuses the run).
    Check { spec: PathBuf },
    /// Create probe-config.json and decisions.md beside the spec (never overwrites).
    Init { spec: PathBuf },
    /// One claim verdict for one candidate item. Exit: 0 CLAIM, 10 SKIP, 11 CLOSE, 13 REVIEW, 3 UNKNOWN.
    Claim {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        item: u64,
        /// Take repo, default branch and skip signals from this spec.
        #[arg(long)]
        spec: Option<PathBuf>,
        #[arg(long)]
        default_branch: Option<String>,
        /// A clone of the base, for the landing and symbol checks (read as-is, never fetched).
        #[arg(long)]
        repo_dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Drop items an open PR already claims to close, in one forge call.
    Coverage {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        spec: Option<PathBuf>,
        /// Comma-separated issue numbers.
        #[arg(long)]
        items: String,
    },
    /// One probe cycle: classify worker tails, idle age, banned processes, delivery counters.
    Probe {
        #[arg(long)]
        config: PathBuf,
        /// Record that the last fired signal for KEY (of the given TAG) was acted on.
        #[arg(long = "mark-handled", num_args = 2, value_names = ["KEY", "TAG"])]
        mark_handled: Option<Vec<String>>,
    },
    /// Probe every INTERVAL seconds; exit 10 with the report as soon as something fires.
    Patrol {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value_t = 90)]
        interval: u64,
        #[arg(long, default_value_t = 960)]
        max_cycles: u32,
    },
    /// Per-item credit rollup and budget verdict (within | exhausted | truncated | unmetered).
    Credit {
        /// Session ids of the item (current plus retries), comma-separated.
        #[arg(long)]
        slots: String,
        #[arg(long)]
        budget: Option<f64>,
        /// Credits per US dollar of recorded cost (default 100: a credit is one cent).
        #[arg(long, default_value_t = credit::DEFAULT_CREDITS_PER_USD)]
        credits_per_usd: f64,
    },
    /// Append one decision line to decisions.md.
    Decide {
        spec: PathBuf,
        subject: String,
        decision: String,
        #[arg(default_value = "")]
        reason: String,
    },
    /// Rewrite conductor-status.json (`conductor-status/v1`) from a JSON body.
    StatusWrite {
        spec: PathBuf,
        #[arg(long)]
        json: String,
    },
    /// Print conductor-status.json.
    Status { spec: PathBuf },
    /// Print the built-in conductor agent spec, or install it into ~/.dev-team/agents.
    Agent {
        #[arg(long)]
        install: bool,
    },
    /// Check the spec, init the state files and run the conductor's first turn on it.
    Start { spec: PathBuf },
}

impl FleetCmd {
    pub fn needs_agent(&self) -> bool {
        matches!(self, FleetCmd::Start { .. })
    }
}

struct NoAgents;
#[async_trait::async_trait]
impl AgentRunner for NoAgents {
    async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
        bail!("this command does not run agents")
    }
}

pub async fn run_offline(cmd: FleetCmd, cwd: &Path) -> Result<i32> {
    run_cmd(cmd, cwd, || Arc::new(NoAgents)).await
}

fn load_spec(path: &Path) -> Result<(spec::PipelineSpec, PathBuf)> {
    let (v, dir) = spec::read_spec(path)?;
    Ok((spec::PipelineSpec::from_value(&v)?, dir))
}

/// First-cycle patrol: probe every `interval` until something needs judgement.
pub async fn patrol(
    config: &Path,
    sessions_dir: &Path,
    interval: Duration,
    max_cycles: u32,
) -> Result<(bool, probe::Report)> {
    let mut last = None;
    for n in 0..max_cycles.max(1) {
        let r = probe::run_cycle_in(config, sessions_dir)?;
        let act = !r.fired.is_empty()
            || r.banned
                .as_ref()
                .is_some_and(|b| b.iter().any(|x| x.cwd == "fleet"));
        if act {
            return Ok((true, r));
        }
        last = Some(r);
        if n + 1 < max_cycles && !interval.is_zero() {
            tokio::time::sleep(interval).await;
        }
    }
    Ok((false, last.expect("at least one cycle")))
}

/// Returns the process exit code.
pub async fn run_cmd(
    cmd: FleetCmd,
    cwd: &Path,
    make_runner: impl FnOnce() -> Arc<dyn AgentRunner>,
) -> Result<i32> {
    match cmd {
        FleetCmd::Check { spec: p } => {
            let (v, _) = spec::read_spec(&p).map_err(|e| {
                eprintln!("{e:#}");
                e
            })?;
            let errs = spec::check(&v);
            if errs.is_empty() {
                println!("ok");
                Ok(0)
            } else {
                for e in errs {
                    eprintln!("refused: {e}");
                }
                Ok(2)
            }
        }
        FleetCmd::Init { spec: p } => {
            let (s, dir) = load_spec(&p)?;
            for f in conductor::init_state(&dir, s.governance.idle_alert_secs)? {
                println!("created {}", f.display());
            }
            Ok(0)
        }
        FleetCmd::Claim {
            repo,
            item,
            spec: sp,
            default_branch,
            repo_dir,
            json,
        } => {
            let (repo, branch, signals) = match &sp {
                Some(p) => {
                    let (s, _) = load_spec(p)?;
                    (
                        repo.unwrap_or(s.repo),
                        default_branch.unwrap_or(s.default_branch),
                        s.skip_signals,
                    )
                }
                None => (
                    repo.context("--repo (or --spec) is required")?,
                    default_branch.unwrap_or_else(|| "main".into()),
                    vec!["claimed".into(), "in-progress".into()],
                ),
            };
            let checks = claim::preflight(
                &claim::GhForge,
                &repo,
                item,
                &branch,
                repo_dir.as_deref(),
                &signals,
                chrono::Utc::now(),
            );
            let v = claim::verdict(&checks);
            if json {
                println!(
                    "{}",
                    json!({"item": item, "verdict": v.code.name(), "reason": v.reason, "risk": if v.high_risk {"high"} else {"low"}})
                );
            } else {
                println!(
                    "{} #{item}: {}",
                    v.code.name(),
                    v.line().split_once(' ').map(|x| x.1).unwrap_or("")
                );
            }
            Ok(v.code.exit_code())
        }
        FleetCmd::Coverage {
            repo,
            spec: sp,
            items,
        } => {
            let repo = match (repo, sp) {
                (Some(r), _) => r,
                (None, Some(p)) => load_spec(&p)?.0.repo,
                (None, None) => bail!("--repo (or --spec) is required"),
            };
            let nums: Vec<u64> = items
                .split(',')
                .map(|s| s.trim().trim_start_matches('#').parse::<u64>())
                .collect::<std::result::Result<_, _>>()
                .context("--items must be comma-separated issue numbers")?;
            use claim::Forge;
            match claim::GhForge.open_prs(&repo) {
                // An unreadable forge prints no `uncovered` list at all, so an unanswered batch
                // cannot render as a finding about the items.
                Err(e) => {
                    eprintln!("UNKNOWN: {e:#}");
                    Ok(3)
                }
                Ok(prs) => {
                    println!("{}", claim::render_coverage(&claim::coverage(&prs, &nums)));
                    Ok(0)
                }
            }
        }
        FleetCmd::Probe {
            config,
            mark_handled,
        } => {
            if let Some(m) = mark_handled {
                let sp = probe::state_path(&config);
                // A mark writes the map it read back, so it reads strictly and refuses to write
                // past a state file it cannot understand.
                let mut st = match probe::State::load_strict(&sp) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("refused: {e:#}");
                        return Ok(4);
                    }
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs_f64();
                st.mark_handled(&m[0], &m[1], now)?;
                st.save(&sp)?;
                println!("handled {} {}", m[0], m[1]);
                return Ok(0);
            }
            match probe::run_cycle(&config) {
                Ok(r) => {
                    println!("{}", r.render());
                    Ok(0)
                }
                Err(e) if e.to_string().starts_with("malformed config") => {
                    eprintln!("{e:#}");
                    Ok(2)
                }
                Err(e) => Err(e),
            }
        }
        FleetCmd::Patrol {
            config,
            interval,
            max_cycles,
        } => {
            let (fired, r) = patrol(
                &config,
                &crate::paths::sessions_dir(),
                Duration::from_secs(interval),
                max_cycles,
            )
            .await?;
            println!("{}", r.render());
            Ok(if fired { 10 } else { 0 })
        }
        FleetCmd::Credit {
            slots,
            budget,
            credits_per_usd,
        } => {
            let slots: Vec<String> = slots
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            match credit::rollup(
                &slots,
                crate::usage::UsageStore::default_location().root(),
                budget,
                credits_per_usd,
            ) {
                Ok(r) => {
                    println!("{}", r.to_json());
                    Ok(0)
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    Ok(2)
                }
            }
        }
        FleetCmd::Decide {
            spec: p,
            subject,
            decision,
            reason,
        } => {
            let (_, dir) = spec::read_spec(&p)?;
            println!("{}", conductor::decide(&dir, &subject, &decision, &reason)?);
            Ok(0)
        }
        FleetCmd::StatusWrite { spec: p, json } => {
            let (_, dir) = spec::read_spec(&p)?;
            let body: Value = serde_json::from_str(&json).context("--json must be valid JSON")?;
            conductor::write_status(&dir, &body)?;
            println!("wrote {}", conductor::status_path(&dir).display());
            Ok(0)
        }
        FleetCmd::Status { spec: p } => {
            let (_, dir) = spec::read_spec(&p)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&conductor::read_status(&dir)?)?
            );
            Ok(0)
        }
        FleetCmd::Agent { install } => {
            if install {
                println!(
                    "installed {}",
                    conductor::install_agent(&crate::paths::agents_dir())?.display()
                );
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&conductor::conductor_agent())?
                );
            }
            Ok(0)
        }
        FleetCmd::Start { spec: p } => {
            let (s, dir) = load_spec(&p)?;
            conductor::init_state(&dir, s.governance.idle_alert_secs)?;
            let session = format!(
                "pc-{}",
                s.id.chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                    .collect::<String>()
            );
            let mut seed = conductor::seed_message(&p.canonicalize().unwrap_or(p.clone()));
            if s.digest_language != "auto" && !s.digest_language.trim().is_empty() {
                seed.push_str(&format!(
                    " Write every human-facing digest and escalation in {}.",
                    s.digest_language
                ));
            }
            let out = make_runner()
                .run_in(
                    conductor::CONDUCTOR_AGENT,
                    &seed,
                    Some(session.clone()),
                    cwd,
                )
                .await?;
            // File the conductor under the pipeline's folder (`interface.folder_name`).
            if let Ok(Some(folder)) = crate::store::sessions::clean_folder(&s.folder_name) {
                let _ = crate::store::sessions::SessionStore::default_location()
                    .update_meta(&session, |m| m.folder = Some(folder));
            }
            println!("{out}");
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn patrol_wakes_on_the_first_fire_and_otherwise_reports_ok() {
        let d = tempfile::tempdir().unwrap();
        let sessions = d.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let cfg = d.path().join("probe-config.json");
        std::fs::write(&cfg, r#"{"sessions":["w1"],"idle_secs":100000}"#).unwrap();
        let row = |t: &str| {
            serde_json::to_string(&crate::types::Message::assistant_text(t)).unwrap() + "\n"
        };
        std::fs::write(sessions.join("w1.jsonl"), row("WORKING: a")).unwrap();
        // Cycle 1 sees nothing; cycle 2 sees the same index (NOPROGRESS) and wakes the conductor.
        let (fired, r) = patrol(&cfg, &sessions, Duration::ZERO, 5).await.unwrap();
        assert!(fired);
        assert_eq!(r.fired[0].tag, "NOPROGRESS");
        // A single cycle with nothing to say is a quiet OK.
        let cfg2 = d.path().join("quiet.json");
        std::fs::write(&cfg2, r#"{"sessions":[]}"#).unwrap();
        let (fired, r) = patrol(&cfg2, &sessions, Duration::ZERO, 3).await.unwrap();
        assert!(!fired && r.render().starts_with("OK watched=0"));
    }

    #[tokio::test]
    async fn check_init_decide_status_roundtrip_through_the_cli_layer() {
        let d = tempfile::tempdir().unwrap();
        let spec = d.path().join("spec.json");
        std::fs::write(
            &spec,
            r#"{"id":"p1","repo":"acme/app","governance":{"idle_alert_secs":120}}"#,
        )
        .unwrap();
        let cwd = d.path();
        assert_eq!(
            run_offline(FleetCmd::Check { spec: spec.clone() }, cwd)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            run_offline(FleetCmd::Init { spec: spec.clone() }, cwd)
                .await
                .unwrap(),
            0
        );
        let cfg = probe::ProbeConfig::load(&d.path().join("probe-config.json")).unwrap();
        assert_eq!(cfg.idle_secs, 120);
        let c = FleetCmd::Decide {
            spec: spec.clone(),
            subject: "s".into(),
            decision: "d".into(),
            reason: "r".into(),
        };
        assert_eq!(run_offline(c, cwd).await.unwrap(), 0);
        let c = FleetCmd::StatusWrite {
            spec: spec.clone(),
            json: r#"{"tally":{"merged":1}}"#.into(),
        };
        assert_eq!(run_offline(c, cwd).await.unwrap(), 0);
        assert_eq!(
            conductor::read_status(d.path()).unwrap()["tally"]["merged"],
            1
        );
        // A typo in a closed field refuses the run with exit 2.
        let bad = d.path().join("bad.json");
        std::fs::write(&bad, r#"{"verifier":{"repro_gate":"pod-required"}}"#).unwrap();
        assert_eq!(
            run_offline(FleetCmd::Check { spec: bad }, cwd)
                .await
                .unwrap(),
            2
        );
        // mark-handled refuses to write past a corrupt state file and leaves it alone.
        let cfgp = d.path().join("probe-config.json");
        std::fs::write(probe::state_path(&cfgp), "{corrupt").unwrap();
        let c = FleetCmd::Probe {
            config: cfgp.clone(),
            mark_handled: Some(vec!["w1".into(), "PR".into()]),
        };
        assert_eq!(run_offline(c, cwd).await.unwrap(), 4);
        assert_eq!(
            std::fs::read_to_string(probe::state_path(&cfgp)).unwrap(),
            "{corrupt"
        );
        // A malformed regex is reported as malformed config (exit 2), not a crash.
        std::fs::write(&cfgp, r#"{"err_res":["("]}"#).unwrap();
        assert_eq!(
            run_offline(
                FleetCmd::Probe {
                    config: cfgp,
                    mark_handled: None
                },
                cwd
            )
            .await
            .unwrap(),
            2
        );
    }

    #[test]
    fn only_start_needs_an_agent() {
        assert!(FleetCmd::Start { spec: "x".into() }.needs_agent());
        assert!(!FleetCmd::Agent { install: false }.needs_agent());
    }
}
