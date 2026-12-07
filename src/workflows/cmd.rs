//! `dev-team workflow ...`
use super::ports::LocalPorts;
use super::runner::{Event, ProgressFn, RunOptions, RunSummary, Runner};
use super::store::{RunStatus, Store};
use super::{validate, Definition};
use crate::cron::AgentRunner;
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use clap::Subcommand;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Subcommand, Debug, Clone)]
pub enum WorkflowCmd {
    /// List builtin, user and project workflows.
    List,
    /// Print a workflow definition as JSON.
    Show { name: String },
    /// Check a definition (name or .json path) without running it.
    Validate { target: String },
    /// Run a workflow by name or .json path.
    Run {
        target: String,
        /// Argument as KEY=VALUE (VALUE is JSON when it parses, else a string). Repeatable.
        #[arg(long = "arg", short = 'a')]
        args: Vec<String>,
        /// Arguments as one JSON object.
        #[arg(long)]
        args_json: Option<String>,
        /// Token budget ceiling (estimated: characters / 4).
        #[arg(long)]
        budget: Option<u64>,
        /// Wall-clock ceiling in seconds (clamped to 60..21600).
        #[arg(long)]
        timeout: Option<u64>,
        /// Answer `approve` steps with yes (default: ask on the terminal, deny when unattended).
        #[arg(long)]
        yes: bool,
        /// Print the run summary as JSON.
        #[arg(long)]
        json: bool,
        /// Do not stream progress to stderr.
        #[arg(long, short)]
        quiet: bool,
    },
    /// Resume a run that failed, was cancelled or was interrupted; finished calls replay for free.
    Resume {
        run: String,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, short)]
        quiet: bool,
    },
    /// Restart from a call as a NEW run: calls before it replay for free, the rest run live. The
    /// original run is kept. `--file` supplies an edited definition (which voids the replay).
    Rerun {
        run: String,
        /// Call index, or a step id / agent label from the run's journal.
        #[arg(long)]
        from: String,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, short)]
        quiet: bool,
    },
    /// List recent runs.
    Runs {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show one run (state, result, error).
    Status { run: String },
    /// Print a run's event journal.
    Events {
        run: String,
        #[arg(long)]
        json: bool,
    },
    /// Install a definition file into the user library (`~/.dev-team/workflows/defs`).
    Save { file: PathBuf },
}

impl WorkflowCmd {
    /// Commands that execute agents need a configured backend.
    pub fn needs_agent(&self) -> bool {
        matches!(
            self,
            WorkflowCmd::Run { .. } | WorkflowCmd::Resume { .. } | WorkflowCmd::Rerun { .. }
        )
    }
}

/// Runner for commands that never call an agent.
struct NoAgents;
#[async_trait]
impl AgentRunner for NoAgents {
    async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
        bail!("this command does not run agents")
    }
}

pub async fn run_offline(cmd: WorkflowCmd, cwd: &Path) -> Result<()> {
    run_cmd(cmd, cwd, || Arc::new(NoAgents)).await
}

pub fn parse_kv(items: &[String]) -> Result<Map<String, Value>> {
    let mut m = Map::new();
    for it in items {
        let (k, v) = it
            .split_once('=')
            .with_context(|| format!("argument `{it}` is not KEY=VALUE"))?;
        let val = serde_json::from_str::<Value>(v).unwrap_or_else(|_| Value::String(v.to_string()));
        m.insert(k.trim().to_string(), val);
    }
    Ok(m)
}

/// One-line rendering of an event for progress output.
pub fn render_event(e: &Event) -> Option<String> {
    let d = &e.data;
    let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    Some(match e.kind.as_str() {
        "run_started" => format!("run {} started: {}", e.run_id, s("name")),
        "run_resumed" => format!(
            "run {} resumed ({} checkpointed calls)",
            e.run_id, d["checkpointed_calls"]
        ),
        "phase_started" => format!("== {}", s("title")),
        "agent_started" => format!("  {} {}", s("agent_id"), s("label")),
        "agent_finished" => {
            let tag = if d["replayed"] == true {
                "replayed"
            } else if d["ok"] == true {
                "ok"
            } else {
                "FAILED"
            };
            let err = s("error");
            if err.is_empty() {
                format!("  {} {tag}", s("agent_id"))
            } else {
                format!("  {} {tag}: {err}", s("agent_id"))
            }
        }
        "log" => format!("  . {}", s("message")),
        "approval_requested" => format!("  ? {}", s("prompt")),
        "run_finished" => "run finished".into(),
        "run_failed" => format!("run FAILED ({}): {}", s("where"), s("error")),
        "run_cancelled" => "run cancelled".into(),
        _ => return None,
    })
}

fn progress(quiet: bool) -> Option<ProgressFn> {
    if quiet {
        return None;
    }
    Some(Arc::new(|e: &Event| {
        if let Some(l) = render_event(e) {
            eprintln!("{l}");
        }
    }))
}

fn print_summary(r: &RunSummary, json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "run_id": r.run_id, "status": r.status.as_str(), "result": r.result,
                "error": r.error, "where": r.where_, "agents": r.agents, "replayed": r.replayed,
            }))?
        );
    } else {
        match r.status {
            RunStatus::Finished => println!("{}", serde_json::to_string_pretty(&r.result)?),
            _ => eprintln!("run {} {}", r.run_id, r.status.as_str()),
        }
    }
    match r.status {
        RunStatus::Finished => Ok(()),
        RunStatus::Cancelled => bail!(
            "run {} cancelled (resume with `dev-team workflow resume {}`)",
            r.run_id,
            r.run_id
        ),
        _ => bail!(
            "run {} failed ({}): {} (resume with `dev-team workflow resume {}`)",
            r.run_id,
            r.where_.clone().unwrap_or_default(),
            r.error.clone().unwrap_or_default(),
            r.run_id
        ),
    }
}

fn watch_ctrl_c(cancel: crate::ctl::CancelToken) {
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel.cancel();
        }
    });
}

pub async fn run_cmd(
    cmd: WorkflowCmd,
    cwd: &Path,
    make_runner: impl FnOnce() -> Arc<dyn AgentRunner>,
) -> Result<()> {
    let store = Store::default_location();
    match cmd {
        WorkflowCmd::List => {
            for (name, src, desc) in store.list(cwd) {
                println!("{name:<24} {src:<8} {desc}");
            }
        }
        WorkflowCmd::Show { name } => {
            let d = store.find(&name, cwd)?;
            println!("{}", serde_json::to_string_pretty(&d)?);
        }
        WorkflowCmd::Validate { target } => {
            let p = Path::new(&target);
            let text = if target.ends_with(".json") || p.components().count() > 1 {
                std::fs::read_to_string(if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    cwd.join(p)
                })
                .with_context(|| format!("read {target}"))?
            } else {
                serde_json::to_string(&store.find(&target, cwd)?)?
            };
            let def: Definition = serde_json::from_str(&text).context("parse")?;
            let errs = validate(&def);
            if errs.is_empty() {
                println!("ok: {} ({} top-level steps)", def.name, def.steps.len());
            } else {
                bail!("invalid workflow:\n- {}", errs.join("\n- "));
            }
        }
        WorkflowCmd::Save { file } => {
            let text = std::fs::read_to_string(&file)
                .with_context(|| format!("read {}", file.display()))?;
            let def = Definition::parse(&text).map_err(anyhow::Error::msg)?;
            println!("saved {}", store.save_definition(&def)?.display());
        }
        WorkflowCmd::Runs { limit } => {
            for r in store.list_runs().into_iter().take(limit) {
                println!(
                    "{:<24} {:<10} {:<22} {}",
                    r.run_id,
                    r.status.as_str(),
                    r.name,
                    r.started
                );
            }
        }
        WorkflowCmd::Status { run } => {
            let id = store.resolve_run(&run)?;
            let r = store.load_run(&id)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "run_id": r.run_id, "name": r.name, "status": r.status.as_str(), "started": r.started,
                    "finished": r.finished, "args": r.args, "result": r.result, "error": r.error,
                    "where": r.where_, "resumes": r.resumes,
                }))?
            );
        }
        WorkflowCmd::Events { run, json } => {
            let id = store.resolve_run(&run)?;
            for e in store.load_events(&id) {
                if json {
                    println!("{}", serde_json::to_string(&e)?);
                } else {
                    println!("{:>4} {} {:<18} {}", e.seq, e.ts, e.kind, e.data);
                }
            }
        }
        WorkflowCmd::Run {
            target,
            args,
            args_json,
            budget,
            timeout,
            yes,
            json,
            quiet,
        } => {
            let def = store.find(&target, cwd)?;
            let mut a = match args_json {
                Some(j) => serde_json::from_str::<Value>(&j)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .context("--args-json must be a JSON object")?,
                None => Map::new(),
            };
            a.extend(parse_kv(&args)?);
            let mut opts = RunOptions::new(cwd);
            opts.args = a;
            opts.budget_total = budget;
            opts.timeout = timeout.map(|t| Duration::from_secs(super::clamp_run_timeout(Some(t))));
            opts.progress = progress(quiet);
            watch_ctrl_c(opts.cancel.clone());
            let ports = Arc::new(LocalPorts::default_location(
                cwd.to_path_buf(),
                yes.then_some(true),
            ));
            let runner = Runner::new(make_runner(), ports, store);
            let r = runner.start(&def, opts).await?;
            print_summary(&r, json)?;
        }
        WorkflowCmd::Rerun {
            run,
            from,
            file,
            yes,
            json,
            quiet,
        } => {
            let id = store.resolve_run(&run)?;
            let def = match &file {
                Some(f) => Some(store.find(&f.to_string_lossy(), cwd)?),
                None => None,
            };
            let mut opts = RunOptions::new(cwd);
            opts.progress = progress(quiet);
            watch_ctrl_c(opts.cancel.clone());
            let ports = Arc::new(LocalPorts::default_location(
                cwd.to_path_buf(),
                yes.then_some(true),
            ));
            let runner = Runner::new(make_runner(), ports, store);
            let idx = runner.resolve_from(&id, &from)?;
            let r = runner.rerun(&id, idx, def.as_ref(), opts).await?;
            print_summary(&r, json)?;
        }
        WorkflowCmd::Resume {
            run,
            yes,
            json,
            quiet,
        } => {
            let id = store.resolve_run(&run)?;
            let mut opts = RunOptions::new(cwd);
            opts.progress = progress(quiet);
            watch_ctrl_c(opts.cancel.clone());
            let ports = Arc::new(LocalPorts::default_location(
                cwd.to_path_buf(),
                yes.then_some(true),
            ));
            let runner = Runner::new(make_runner(), ports, store);
            let r = runner.resume(&id, opts).await?;
            print_summary(&r, json)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kv_parses_json_or_string() {
        let m = parse_kv(&[
            "cr=CR-1".into(),
            "n=3".into(),
            "xs=[1,2]".into(),
            "t=true".into(),
        ])
        .unwrap();
        assert_eq!(m["cr"], "CR-1");
        assert_eq!(m["n"], 3);
        assert_eq!(m["xs"], json!([1, 2]));
        assert_eq!(m["t"], true);
        assert!(parse_kv(&["novalue".into()]).is_err());
    }

    #[test]
    fn events_render_one_line() {
        let ev = |k: &str, d: Value| Event {
            run_id: "r".into(),
            seq: 0,
            ts: "t".into(),
            kind: k.into(),
            data: d,
        };
        assert_eq!(
            render_event(&ev("phase_started", json!({"title":"Review"}))).unwrap(),
            "== Review"
        );
        assert!(render_event(&ev(
            "agent_finished",
            json!({"agent_id":"a1","ok":false,"error":"boom","replayed":false})
        ))
        .unwrap()
        .contains("FAILED: boom"));
        assert!(render_event(&ev("budget_update", json!({}))).is_none());
    }

    #[test]
    fn only_run_and_resume_need_an_agent() {
        assert!(WorkflowCmd::Run {
            target: "x".into(),
            args: vec![],
            args_json: None,
            budget: None,
            timeout: None,
            yes: false,
            json: false,
            quiet: true
        }
        .needs_agent());
        assert!(!WorkflowCmd::List.needs_agent());
        assert!(!WorkflowCmd::Save { file: "x".into() }.needs_agent());
    }
}
