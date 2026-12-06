//! Command-line interface: argument parsing, command dispatch, rendering, doctor and setup.
use crate::agents;
use crate::config::Config;
use crate::cron::{AgentRunner, CronStore, NewJob};
use crate::engine::Engine;
use crate::store::sessions::SessionMeta;
use crate::taskrunner::{TaskRunner, TaskSpec, TaskState, TaskStatus};
use crate::tools::builtin::{AutoDeny, CliApprover};
use crate::tools::Approver;
use crate::types::{Block, Event, EventTx, Message, Role, Usage};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use clap::{Args, Parser, Subcommand};
use serde_json::json;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Command grouping shown at the bottom of `--help`.
const HELP_GROUPS: &str = "\
Command groups:
  Work:     chat, run, task
  State:    sessions, memory, lessons, agents
  Ops:      gateway, remote, cron, heartbeat, taskq, status, logs, stop
  Setup:    setup, doctor
  Internal: mcp, hook";

#[derive(Parser, Debug)]
#[command(
    name = "dev-team",
    version,
    about = "Local-first persistent agent workspace (Bedrock or headless Claude)",
    after_help = HELP_GROUPS
)]
pub struct Cli {
    /// Backend: `claude` (headless Claude Code) or `bedrock` (Bedrock Converse API).
    #[arg(long, global = true)]
    pub backend: Option<String>,
    /// Model id/alias passed to the backend.
    #[arg(long, global = true)]
    pub model: Option<String>,
    /// Approval mode: ask | auto | readonly.
    #[arg(long, global = true)]
    pub approval: Option<String>,
    /// Working directory (default: current directory).
    #[arg(long, global = true)]
    pub cwd: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Interactive chat REPL (default).
    Chat(ChatArgs),
    /// Headless one-shot run.
    Run(RunArgs),
    /// Manage sessions.
    Sessions {
        #[command(subcommand)]
        cmd: SessionsCmd,
    },
    /// Manage long-term memory.
    Memory {
        #[command(subcommand)]
        cmd: MemoryCmd,
    },
    /// Manage lessons learned.
    Lessons {
        #[command(subcommand)]
        cmd: LessonsCmd,
    },
    /// List or show agents.
    Agents {
        #[command(subcommand)]
        cmd: AgentsCmd,
    },
    /// Scheduled jobs.
    Cron {
        #[command(subcommand)]
        cmd: CronCmd,
    },
    /// Spec-driven multi-step tasks.
    Task {
        #[command(subcommand)]
        cmd: TaskCmd,
    },
    /// Browser control over CDP: status, start/stop, URL gate check, snapshot, screenshot.
    Browser {
        #[command(subcommand)]
        cmd: crate::browser::BrowserCmd,
    },
    /// Periodic unattended tasks from HEARTBEAT.md.
    Heartbeat {
        #[command(subcommand)]
        cmd: crate::heartbeat::HeartbeatCmd,
    },
    /// Durable task queue (leases, boot reconcile).
    Taskq {
        #[command(subcommand)]
        cmd: crate::taskq::TaskqCmd,
    },
    /// Chat frontends and inbound webhooks: serve Slack, Telegram and the agent webhook; manage tokens.
    Messaging {
        #[command(subcommand)]
        cmd: crate::messaging::MessagingCmd,
    },
    /// Remote dev-team hosts over ssh/SSM: run, exec, tunnel, push/pull sessions.
    Remote {
        #[command(subcommand)]
        cmd: crate::remote::RemoteCmd,
    },
    /// Run the cron scheduler loop.
    Gateway {
        /// Seconds between scheduler ticks.
        #[arg(long, default_value_t = 30)]
        tick: u64,
        /// Also serve the HTTP/SSE API and web dashboard on this address (e.g. 127.0.0.1:7878).
        #[arg(long, env = "DEV_TEAM_GATEWAY_LISTEN")]
        listen: Option<String>,
    },
    /// Serve crew tools over MCP (stdio; bare `mcp` = `mcp serve`), or manage MCP client servers.
    Mcp {
        #[command(subcommand)]
        cmd: Option<crate::mcp_client::McpCmd>,
    },
    /// Internal hooks (used by the claude backend).
    Hook {
        #[command(subcommand)]
        cmd: HookCmd,
    },
    /// Inspect governance (policy ceiling, profiles, sandbox) and dry-run gate decisions.
    Governance {
        #[command(subcommand)]
        cmd: crate::governance::GovCmd,
    },
    /// Check the environment (claude binary, AWS credentials, Bedrock).
    Doctor {
        /// Skip the network reachability probe.
        #[arg(long)]
        offline: bool,
    },
    /// Create ~/.dev-team and write config.toml.
    Setup(SetupArgs),
    /// List known Bedrock models (aliases, windows, effort/cache support, pricing) or resolve one.
    Models {
        /// Alias or id to resolve (e.g. `sonnet`, `us.anthropic...`).
        name: Option<String>,
        #[arg(long)]
        json: bool,
        /// Region used for inference-profile prefixes (default: configured region).
        #[arg(long)]
        region: Option<String>,
    },
    /// Inspect or edit layered configuration (get, set, unset, list, path).
    Config {
        #[command(subcommand)]
        cmd: crate::config_cmd::ConfigCmd,
    },
    /// List installed Agent Plugins or import a plugin package.
    Plugins {
        #[command(subcommand)]
        cmd: crate::extension_cmd::PluginsCmd,
    },
    /// Knowledge library: index documents, folders, pages and artifacts; search them.
    Knowledge {
        #[command(subcommand)]
        cmd: crate::knowledge::cmd::KnowledgeCmd,
    },
    /// Versioned artifacts the agent generated.
    Artifact {
        #[command(subcommand)]
        cmd: crate::artifact_tools::ArtifactCmd,
    },
    /// Rewrite a draft prompt for clarity (never sends it).
    Optimize {
        /// Draft prompt (reads stdin when empty).
        prompt: Vec<String>,
        /// File with recent conversation text for scope.
        #[arg(long)]
        context_file: Option<std::path::PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Decision-seam consent, status and log.
    Decisions {
        #[command(subcommand)]
        cmd: crate::decisions::DecisionsCmd,
    },
    /// OAuth sign-in for HTTP MCP servers; tokens live in the OS keychain.
    Connections {
        #[command(subcommand)]
        cmd: crate::connections::ConnectionsCmd,
    },
    /// Import settings, skills, agents and MCP servers from Claude Code (~/.claude) and kiro-cli (~/.kiro).
    Import {
        #[command(subcommand)]
        cmd: crate::extension_cmd::ImportCmd,
    },
    /// Inspect the tamper-evident security event log (verify chain, tail events).
    Audit {
        #[command(subcommand)]
        cmd: crate::audit_cmd::AuditCmd,
    },
    /// Inspect crew logs: list, show, fold (status/usage/timeline/tools/approvals/subagents), repair.
    Log {
        #[command(subcommand)]
        cmd: crate::log_cmd::LogCmd,
    },
    /// Auto-improvement: calibrate a ruler, keep or revert measured changes, draft PRs.
    Improve {
        #[command(subcommand)]
        cmd: crate::improve::ImproveCmd,
    },
    /// Issue radar: connected repos, investigation records, summaries, new-issue watcher.
    Radar {
        #[command(subcommand)]
        cmd: crate::radar::RadarCmd,
    },
    /// Ops mission control: signals, incident board, knowledge ledger, handover.
    Ops {
        #[command(subcommand)]
        cmd: crate::opsmc::cmd::OpsCmd,
    },
    /// Crews: roster, select_crew routing, crew members (standing threads), conductor.
    Crew {
        #[command(subcommand)]
        cmd: crate::crews::CrewCmd,
    },
    /// Persistent agent channels: an orchestrator and specialists coordinating through @mentions.
    Channel {
        #[command(subcommand)]
        cmd: crate::channel::ChannelCmd,
    },
    /// Auto-skill candidates, approval and lifecycle.
    Skills {
        #[command(subcommand)]
        cmd: crate::memcli::SkillsCmd,
    },
    /// Manage lifecycle hooks (hooks.json).
    Hooks {
        #[command(subcommand)]
        cmd: crate::memcli::HooksCmd,
    },
    /// Local metrics: status, report, prune.
    Metrics {
        #[command(subcommand)]
        cmd: crate::memcli::MetricsCmd,
    },
    /// Show backend, gateway, session, cron and task state.
    Status,
    /// Show recent logs: the tool audit log, or a session transcript with --session.
    Logs {
        /// Session id prefix (default: audit log).
        #[arg(long, short)]
        session: Option<String>,
        /// Number of trailing lines/messages.
        #[arg(long, short, default_value_t = 20)]
        lines: usize,
    },
    /// Stop the running gateway.
    Stop,
    /// Render or install a launchd/systemd unit that keeps the gateway running.
    Service {
        #[command(subcommand)]
        cmd: crate::service::ServiceCmd,
    },
    /// Babysit external subjects (PRs): wake a session only on a real change.
    Monitor {
        #[command(subcommand)]
        cmd: crate::monitor::MonitorCmd,
    },
    /// Declarative workflows: list, validate, run, resume and inspect JSON workflow graphs.
    Workflow {
        #[command(subcommand)]
        cmd: crate::workflows::cmd::WorkflowCmd,
    },
    /// Pipeline conductor support: spec check, claim preflight, fleet probe, credit rollup, patrol.
    Fleet {
        #[command(subcommand)]
        cmd: crate::fleet::FleetCmd,
    },
    /// Git worktree helpers: list, new, prune, rebase, remove.
    Worktree {
        #[command(subcommand)]
        cmd: crate::worktree::WorktreeCmd,
    },
    /// Local notification inbox: list, send, acknowledge.
    Notify {
        #[command(subcommand)]
        cmd: crate::notify::NotifyCmd,
    },
    /// Show token and cost usage recorded per session.
    Usage {
        /// Limit to one session (id prefix).
        #[arg(long, short)]
        session: Option<String>,
        /// Group by: session | day | model | agent.
        #[arg(long, default_value = "session")]
        by: String,
        /// Only include the last N days.
        #[arg(long)]
        days: Option<u32>,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args, Debug, Default)]
pub struct ChatArgs {
    #[arg(long, short)]
    pub agent: Option<String>,
    /// Resume a session by id prefix.
    #[arg(long)]
    pub resume: Option<String>,
    /// Continue the latest session for this directory.
    #[arg(long = "continue", short = 'c')]
    pub continue_latest: bool,
}

#[derive(Args, Debug)]
pub struct RunArgs {
    /// Prompt text ("-" or omitted reads stdin).
    pub prompt: Vec<String>,
    #[arg(long, short)]
    pub agent: Option<String>,
    /// Continue an existing session (id prefix).
    #[arg(long, short)]
    pub session: Option<String>,
    /// Emit a single JSON object instead of streaming text.
    #[arg(long)]
    pub json: bool,
    /// Hide tool-call lines.
    #[arg(long, short)]
    pub quiet: bool,
}

#[derive(Subcommand, Debug)]
pub enum SessionsCmd {
    List,
    Show {
        id: String,
    },
    Rm {
        id: String,
    },
    /// Ranked search: terms are ANDed, "quoted phrases" match as a unit.
    Search {
        query: Vec<String>,
        #[arg(long)]
        agent: Option<String>,
        /// Only sessions whose cwd contains this text.
        #[arg(long)]
        cwd: Option<String>,
        /// Only sessions updated since (7d, 12h, 30m, YYYY-MM-DD).
        #[arg(long)]
        since: Option<String>,
        /// Match only user or assistant messages.
        #[arg(long)]
        role: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Sizes, message counts and liveness of every session.
    Inventory,
    /// Move sessions to the recoverable trash (live ones are refused).
    Trash {
        ids: Vec<String>,
    },
    /// List trash batches.
    TrashList,
    /// Restore a session id (prefix) or a whole batch; never replaces an existing session.
    Restore {
        selector: String,
    },
    /// Permanently delete trashed files (one batch, batches older than N days, or all).
    EmptyTrash {
        batch: Option<String>,
        #[arg(long)]
        older_than_days: Option<i64>,
    },
    /// Trash sessions idle for N days (dry run unless --yes).
    Prune {
        #[arg(long, default_value_t = 30)]
        days: i64,
        #[arg(long)]
        yes: bool,
    },
    /// Archive a session (cancels its running turn).
    Close {
        id: String,
    },
    /// Bring an archived session back.
    Revive {
        id: String,
    },
    /// Show a session's durable work ledger.
    Ledger {
        id: String,
    },
    /// Show (or --generate) a session's intent summary.
    Summary {
        id: String,
        #[arg(long)]
        generate: bool,
    },
    /// Extract durable facts/lessons from idle sessions into memory (one session, or all idle ones).
    Consolidate {
        id: Option<String>,
        /// Idle threshold in minutes for the all-sessions pass.
        #[arg(long)]
        idle_mins: Option<i64>,
    },
}

#[derive(Subcommand, Debug)]
pub enum MemoryCmd {
    Add {
        text: Vec<String>,
        #[arg(long, default_value = "fact")]
        kind: String,
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Apply to every repo instead of only this directory.
        #[arg(long)]
        global: bool,
    },
    List,
    Search {
        query: Vec<String>,
    },
    Rm {
        id: String,
    },
    /// Drop old entries and merge duplicates.
    Consolidate {
        #[arg(long, default_value_t = 180)]
        max_age_days: i64,
        #[arg(long, default_value_t = 500)]
        max_entries: usize,
    },
    /// Rebuild the semantic index (embeds every memory entry and lesson).
    Reindex,
    /// Semantic (vector) search with scores.
    Semantic {
        query: Vec<String>,
    },
    /// Show the always-on essential context block.
    Essential,
    /// Pin a fact into essential context.
    Pin {
        text: Vec<String>,
        #[arg(long)]
        global: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum LessonsCmd {
    Add {
        text: Vec<String>,
        #[arg(long)]
        global: bool,
    },
    /// Recurring tool failures from the audit log, as candidate lessons (nothing is saved
    /// unless --save is given).
    Failures {
        #[arg(long, default_value_t = 7)]
        days: i64,
        #[arg(long)]
        json: bool,
        /// Save finding N as a lesson.
        #[arg(long)]
        save: Option<usize>,
        /// Lesson text to save instead of the draft.
        #[arg(long)]
        text: Option<String>,
    },
    /// Delete older lessons that a newer one contradicts (same scope and category).
    /// Person-written (`user_explicit`) and unattributed lessons are never deleted.
    Sweep {
        /// Ask the model for each verdict instead of the offline heuristic.
        #[arg(long)]
        llm: bool,
    },
    List,
    Rm {
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum AgentsCmd {
    List,
    Show {
        name: String,
    },
    /// Member event-log projections (roster, activity, wake, driving) for an agent.
    Status {
        name: String,
    },
    /// Member event log for an agent, newest first.
    Log {
        name: String,
        /// Only events older than this seq.
        #[arg(long)]
        before: Option<u64>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum CronCmd {
    /// Add a job. Schedule: "every 30m", "at 2030-01-01 09:00" or a cron expression.
    Add {
        schedule: String,
        /// Prompt for the agent (or description when --command is used).
        prompt: Vec<String>,
        #[arg(long, short)]
        agent: Option<String>,
        /// Shell command to run instead of an agent prompt.
        #[arg(long)]
        command: Option<String>,
        /// Zone for cron expressions: local (default), utc or an offset like +05:30.
        #[arg(long)]
        timezone: Option<String>,
        /// Date (YYYY-MM-DD) on which the job must not fire; repeatable.
        #[arg(long = "skip-date")]
        skip_dates: Vec<String>,
        /// Auto-pause after N consecutive failures (default 5, 0 = never pause).
        #[arg(long = "auto-pause-after")]
        auto_pause_after: Option<u32>,
        /// Per-run time limit in seconds (default 1800).
        #[arg(long = "timeout")]
        timeout_secs: Option<u64>,
    },
    /// Change a job's schedule, zone, skip dates, limits or prompt.
    Update {
        id: String,
        #[arg(long)]
        schedule: Option<String>,
        #[arg(long)]
        timezone: Option<String>,
        /// Replaces the skip-date list (repeatable); `--clear-skip-dates` empties it.
        #[arg(long = "skip-date")]
        skip_dates: Vec<String>,
        #[arg(long = "clear-skip-dates")]
        clear_skip_dates: bool,
        #[arg(long = "auto-pause-after")]
        auto_pause_after: Option<u32>,
        #[arg(long = "timeout")]
        timeout_secs: Option<u64>,
        #[arg(long)]
        prompt: Option<String>,
    },
    /// Show recent run history (all jobs, or one).
    History {
        id: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    List,
    Rm {
        id: String,
    },
    Enable {
        id: String,
    },
    Disable {
        id: String,
    },
    /// Run all due jobs once and exit.
    RunDue,
    /// Run one job now.
    Run {
        id: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum TaskCmd {
    /// Run a task from a spec file (.md/.json) or --goal.
    Run {
        file: Option<PathBuf>,
        #[arg(long)]
        goal: Option<String>,
        #[arg(long, short)]
        agent: Option<String>,
        /// Validation shell command applied to every step.
        #[arg(long)]
        validate: Option<String>,
    },
    Resume {
        id: String,
    },
    Status {
        id: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum HookCmd {
    /// Claude Code PreToolUse hook (reads hook JSON on stdin).
    Pretooluse,
}

#[derive(Args, Debug)]
pub struct SetupArgs {
    #[arg(long)]
    pub region: Option<String>,
    #[arg(long)]
    pub profile: Option<String>,
    #[arg(long = "claude-bin")]
    pub claude_bin: Option<String>,
    /// Do not prompt; use flags and defaults.
    #[arg(long, short)]
    pub yes: bool,
}

// ---------------------------------------------------------------------------------------------

pub async fn run(cli: Cli) -> Result<()> {
    let cwd = match &cli.cwd {
        Some(p) => std::fs::canonicalize(p).with_context(|| format!("cwd {}", p.display()))?,
        None => std::env::current_dir()?,
    };
    let overrides = crate::config_layers::CliOverrides {
        backend: cli.backend.clone(),
        model: cli.model.clone(),
        approval: cli.approval.clone(),
    };
    // `config` subcommands must work even when the config files are broken.
    if let Some(Cmd::Config { cmd }) = cli.command {
        return crate::config_cmd::run(cmd, &cwd, &overrides);
    }
    if let Some(Cmd::Plugins { cmd }) = cli.command {
        return crate::extension_cmd::run_plugins(cmd);
    }
    if let Some(Cmd::Import { cmd }) = cli.command {
        return crate::extension_cmd::run_import(cmd);
    }
    if let Some(Cmd::Improve { cmd }) = cli.command {
        return crate::improve::run_cmd(cmd);
    }
    if let Some(Cmd::Radar { cmd }) = cli.command {
        return crate::radar::run_cmd(cmd);
    }
    if let Some(Cmd::Ops { cmd }) = cli.command {
        return crate::opsmc::cmd::run_cmd(cmd);
    }
    if let Some(Cmd::Hooks { cmd }) = cli.command {
        return crate::memcli::hooks_cmd(&cwd, cmd);
    }
    if let Some(Cmd::Metrics { cmd }) = cli.command {
        return crate::memcli::metrics_cmd(cmd);
    }
    if let Some(Cmd::Worktree { cmd }) = &cli.command {
        return crate::worktree::run_cmd(cmd.clone(), &cwd);
    }
    if let Some(Cmd::Workflow { cmd }) = &cli.command {
        if !cmd.needs_agent() {
            return crate::workflows::cmd::run_offline(cmd.clone(), &cwd).await;
        }
    }
    if let Some(Cmd::Fleet { cmd }) = &cli.command {
        if !cmd.needs_agent() {
            let code = crate::fleet::run_offline(cmd.clone(), &cwd).await?;
            if code != 0 {
                std::process::exit(code);
            }
            return Ok(());
        }
    }
    if let Some(Cmd::Notify { cmd }) = cli.command {
        println!("{}", crate::notify::run_cmd(cmd).await?);
        return Ok(());
    }
    // Monitor commands that never run an agent turn work without a configured backend.
    if let Some(Cmd::Monitor { cmd }) = &cli.command {
        use crate::monitor::MonitorCmd as M;
        if matches!(
            cmd,
            M::List { .. } | M::Status { .. } | M::Stop { .. } | M::Update { .. }
        ) {
            let deps = crate::monitor::Deps::real(Arc::new(crate::monitor::NoRunner));
            let out = crate::monitor::run_cmd(
                cmd.clone(),
                deps,
                crate::monitor::MonitorStore::default_location(),
                &cwd,
            )
            .await?;
            println!("{out}");
            return Ok(());
        }
    }
    if let Some(Cmd::Audit { cmd }) = cli.command {
        let out = crate::audit_cmd::run(&crate::store::sel::Sel::default_location(), cmd)?;
        if !out.is_empty() {
            println!("{out}");
        }
        return Ok(());
    }
    if let Some(Cmd::Log { cmd }) = cli.command {
        let out = crate::log_cmd::run(cmd, &crate::log_cmd::default_root())?;
        if !out.is_empty() {
            println!("{out}");
        }
        return Ok(());
    }
    let resolved = crate::config_layers::load(&cwd, &overrides)?;
    for w in &resolved.warnings {
        eprintln!("warning: {w}");
    }
    let cfg = resolved.config;
    let command = cli.command.unwrap_or(Cmd::Chat(ChatArgs::default()));
    match command {
        Cmd::Hook {
            cmd: HookCmd::Pretooluse,
        } => {
            std::process::exit(crate::tools::gate::hook_main());
        }
        Cmd::Doctor { offline } => return doctor(&cfg, offline).await,
        Cmd::Governance { cmd } => return crate::governance::run_cmd(cmd),
        Cmd::Models { name, json, region } => {
            let region = region
                .or_else(|| cfg.region.clone())
                .unwrap_or_else(|| "us-east-1".into());
            let out = crate::models::render(
                &crate::models::Registry::load(),
                &region,
                cfg.model.as_deref(),
                name.as_deref(),
                json,
            )
            .map_err(anyhow::Error::msg)?;
            print!("{out}");
            if !out.ends_with('\n') {
                println!();
            }
            return Ok(());
        }
        Cmd::Setup(a) => return setup(a, Config::load_from(&crate::paths::config_file())?),
        Cmd::Status => {
            print!("{}", crate::ops::status_report(&cfg)?);
            return Ok(());
        }
        Cmd::Logs { session, lines } => {
            println!("{}", crate::ops::logs_report(session.as_deref(), lines)?);
            return Ok(());
        }
        Cmd::Service { cmd } => {
            println!("{}", crate::service::run(cmd)?);
            return Ok(());
        }
        Cmd::Stop => {
            println!("{}", crate::ops::stop_gateway().await?);
            return Ok(());
        }
        Cmd::Usage {
            session,
            by,
            days,
            json,
        } => {
            let by = match by.as_str() {
                "session" => crate::usage::GroupBy::Session,
                "day" => crate::usage::GroupBy::Day,
                "model" => crate::usage::GroupBy::Model,
                "agent" => crate::usage::GroupBy::Agent,
                o => bail!("unknown --by `{o}` (session|day|model|agent)"),
            };
            let sid = match session {
                Some(p) => {
                    Some(crate::store::sessions::SessionStore::default_location().resolve(&p)?)
                }
                None => None,
            };
            let store = crate::usage::UsageStore::default_location();
            println!(
                "{}",
                crate::usage::usage_report(&store, sid.as_deref(), by, days, json)?.trim_end()
            );
            return Ok(());
        }
        _ => {}
    }
    cfg.validate()?;
    match command {
        Cmd::Chat(a) => chat(cfg, &cwd, a).await,
        Cmd::Run(a) => run_cmd(cfg, &cwd, a).await,
        Cmd::Sessions { cmd } => sessions_cmd(&engine(cfg, false), cmd).await,
        Cmd::Skills { cmd } => crate::memcli::skills_cmd(cfg, &cwd, cmd).await,
        Cmd::Memory { cmd } => memory_cmd(&engine(cfg, false), &cwd, cmd),
        Cmd::Lessons {
            cmd: LessonsCmd::Sweep { llm },
        } => {
            let eng = engine(cfg.clone(), false);
            let judge: Box<dyn crate::lesson_sweep::Judge> = if llm {
                Box::new(crate::lesson_sweep::LlmJudge {
                    runner: runner_for(cfg, &cwd),
                    agent: "dev-team".into(),
                })
            } else {
                Box::new(crate::lesson_sweep::HeuristicJudge)
            };
            let rep = crate::lesson_sweep::sweep_all(eng.lessons(), judge.as_ref()).await?;
            for (old, new_id) in &rep.removed {
                println!("removed {} (superseded by {new_id}): {}", old.id, old.text);
            }
            println!(
                "swept: {} removed, {} protected",
                rep.removed.len(),
                rep.protected.len()
            );
            Ok(())
        }
        Cmd::Lessons { cmd } => lessons_cmd(&engine(cfg, false), &cwd, cmd),
        Cmd::Browser { cmd } => crate::browser::run_cmd(cmd).await,
        Cmd::Heartbeat { cmd } => {
            let c = cwd.clone();
            crate::heartbeat::run_cmd(cmd, &cwd, move || runner_for(cfg, &c)).await
        }
        Cmd::Taskq { cmd } => {
            let c = cwd.clone();
            crate::taskq::run_cmd(cmd, move || runner_for(cfg, &c)).await
        }
        Cmd::Agents { cmd } => agents_cmd(&engine(cfg, false), &cwd, cmd),
        Cmd::Cron { cmd } => cron_cmd(cfg, &cwd, cmd).await,
        Cmd::Task { cmd } => task_cmd(cfg, &cwd, cmd).await,
        Cmd::Messaging { cmd } => crate::messaging::run_cmd(cmd, cfg, &cwd).await,
        Cmd::Remote { cmd } => crate::remote::run_cmd(cmd, &cwd),
        Cmd::Gateway { tick, listen } => gateway(cfg, &cwd, tick, listen).await,
        Cmd::Workflow { cmd } => {
            let c = cwd.clone();
            crate::workflows::cmd::run_cmd(cmd, &cwd, move || runner_for(cfg, &c)).await
        }
        Cmd::Fleet { cmd } => {
            let c = cwd.clone();
            let code = crate::fleet::run_cmd(cmd, &cwd, move || runner_for(cfg, &c)).await?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Cmd::Monitor { cmd } => {
            let deps = crate::monitor::Deps::real(runner_for(cfg, &cwd));
            let store = crate::monitor::MonitorStore::default_location();
            println!("{}", crate::monitor::run_cmd(cmd, deps, store, &cwd).await?);
            Ok(())
        }
        Cmd::Mcp {
            cmd: None | Some(crate::mcp_client::McpCmd::Serve),
        } => {
            let runner = runner_for(cfg, &cwd);
            crate::mcp::serve_stdio(Arc::new(crate::mcp::CrewTools::new(runner, cwd))).await
        }
        Cmd::Crew { cmd } => crate::crews::run_cmd(cmd, engine(cfg, false), &cwd).await,
        Cmd::Channel { cmd } => crate::channel::run_cmd(cmd, engine(cfg, false), &cwd).await,
        Cmd::Knowledge { cmd } => crate::knowledge::cmd::run(cmd).await,
        Cmd::Artifact { cmd } => crate::artifact_tools::run_cmd(cmd).await,
        Cmd::Decisions { cmd } => crate::decisions::run_cmd(cmd),
        Cmd::Optimize {
            prompt,
            context_file,
            json,
        } => {
            let mut draft = prompt.join(" ");
            if draft.trim().is_empty() {
                draft = read_stdin()?;
            }
            let ctx = match context_file {
                Some(f) => std::fs::read_to_string(f)?,
                None => String::new(),
            };
            let backend = cfg.backend.clone();
            crate::optimizer::run_cmd(&engine(cfg, false), &backend, &cwd, &draft, &ctx, json).await
        }
        Cmd::Connections { cmd } => crate::connections::run_cmd(cmd, &cfg).await,
        Cmd::Mcp { cmd: Some(c) } => crate::mcp_client::run_cmd(c, &cfg, &cwd).await,
        Cmd::Hook { .. }
        | Cmd::Hooks { .. }
        | Cmd::Metrics { .. }
        | Cmd::Governance { .. }
        | Cmd::Doctor { .. }
        | Cmd::Setup(_)
        | Cmd::Models { .. }
        | Cmd::Config { .. }
        | Cmd::Plugins { .. }
        | Cmd::Import { .. }
        | Cmd::Audit { .. }
        | Cmd::Log { .. }
        | Cmd::Improve { .. }
        | Cmd::Radar { .. }
        | Cmd::Ops { .. }
        | Cmd::Status
        | Cmd::Logs { .. }
        | Cmd::Usage { .. }
        | Cmd::Notify { .. }
        | Cmd::Worktree { .. }
        | Cmd::Service { .. }
        | Cmd::Stop => unreachable!(),
    }
}

fn engine(cfg: Config, interactive: bool) -> Engine {
    let approver: Arc<dyn Approver> = if interactive {
        Arc::new(CliApprover::new())
    } else {
        Arc::new(AutoDeny)
    };
    Engine::new(cfg, approver)
}

fn runner_for(cfg: Config, cwd: &Path) -> Arc<dyn AgentRunner> {
    Arc::new(EngineRunner {
        engine: engine(cfg, false),
        cwd: cwd.to_path_buf(),
    })
}

/// Adapts [`Engine`] to the [`AgentRunner`] used by cron, tasks and MCP.
pub struct EngineRunner {
    pub engine: Engine,
    pub cwd: PathBuf,
}

#[async_trait]
impl AgentRunner for EngineRunner {
    async fn run(&self, agent: &str, prompt: &str, session: Option<String>) -> Result<String> {
        self.run_in(agent, prompt, session, &self.cwd).await
    }

    async fn run_in(
        &self,
        agent: &str,
        prompt: &str,
        session: Option<String>,
        cwd: &Path,
    ) -> Result<String> {
        let id = match session {
            Some(id) => {
                if self.engine.sessions().meta(&id).is_err() {
                    let a = self.engine.load_agent(cwd, agent)?;
                    let backend = a
                        .backend
                        .clone()
                        .unwrap_or_else(|| self.engine.config().backend.clone());
                    let mut m = self.engine.sessions().create(&a.name, &backend, cwd)?;
                    // Re-key the freshly created session to the requested stable id.
                    let old = m.id.clone();
                    m.id = id.clone();
                    self.engine.sessions().save_meta(&m)?;
                    self.engine.sessions().remove(&old)?;
                }
                id
            }
            None => self.engine.new_session(Some(agent), cwd)?.id,
        };
        set_title(&self.engine, &id, prompt);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let res = self.engine.run_turn(&id, prompt, tx).await;
        drain.abort();
        Ok(res?.text)
    }
}

/// Expand `@path` mentions (files inlined, folders referenced); notes go to stderr.
fn expand_prompt(prompt: &str, cwd: &Path) -> String {
    let e = crate::filesearch::expand_mentions(prompt, cwd);
    for n in &e.notes {
        eprintln!("note: {n}");
    }
    e.text
}

fn set_title(engine: &Engine, id: &str, prompt: &str) {
    let t: String = prompt
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(60)
        .collect();
    let _ = engine.sessions().update_meta(id, |m| {
        if m.title.is_empty() {
            m.title = t;
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Rendering

pub struct Renderer {
    pub tx: EventTx,
    handle: tokio::task::JoinHandle<RenderSummary>,
}

#[derive(Default, Debug)]
pub struct RenderSummary {
    pub printed_text: bool,
    pub ended_with_newline: bool,
    pub usage: Usage,
    /// Per-turn stats from the engine (footer source).
    pub stats: Option<crate::usage::TurnStats>,
}

impl RenderSummary {
    /// Print the muted per-turn footer to stderr.
    pub fn print_footer(&self) {
        if let Some(s) = &self.stats {
            eprintln!("\x1b[2m{}\x1b[0m", s.footer());
        }
    }
}

impl Renderer {
    /// `stream`: print text to stdout as it arrives. `tools`: print tool lines to stderr.
    pub fn spawn(stream: bool, tools: bool) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let handle = tokio::spawn(async move {
            let mut sum = RenderSummary::default();
            let mut names = std::collections::HashMap::new();
            while let Some(ev) = rx.recv().await {
                match ev {
                    Event::Text(t) => {
                        if stream {
                            print!("{t}");
                            let _ = std::io::stdout().flush();
                            sum.printed_text = true;
                            sum.ended_with_newline = t.ends_with('\n');
                        }
                    }
                    Event::ToolStart { id, name, input } => {
                        if tools {
                            if sum.printed_text && !sum.ended_with_newline {
                                println!();
                                sum.ended_with_newline = true;
                            }
                            eprintln!("[tool] {name} {}", summarize_input(&input));
                        }
                        names.insert(id, name);
                    }
                    Event::ToolEnd {
                        id,
                        output,
                        is_error,
                    } => {
                        if tools {
                            let n = names.get(&id).cloned().unwrap_or_default();
                            let first = output.lines().next().unwrap_or("");
                            eprintln!(
                                "[{}] {n}: {}",
                                if is_error { "error" } else { "done" },
                                clip(first, 100)
                            );
                        }
                    }
                    Event::Usage(u) => sum.usage = u,
                    Event::Notice(n) => eprintln!("[notice] {n}"),
                    Event::Stats(st) => sum.stats = Some(st),
                    Event::Retract => {
                        if sum.printed_text && !sum.ended_with_newline {
                            println!();
                            sum.ended_with_newline = true;
                        }
                    }
                    Event::Thinking(_) | Event::Context { .. } => {}
                }
            }
            sum
        });
        Self { tx, handle }
    }

    pub async fn finish(self) -> RenderSummary {
        drop(self.tx);
        self.handle.await.unwrap_or_default()
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(n).collect::<String>())
    }
}

fn summarize_input(v: &serde_json::Value) -> String {
    for k in ["command", "path", "file_path", "pattern", "prompt", "text"] {
        if let Some(s) = v.get(k).and_then(|x| x.as_str()) {
            return clip(&s.replace('\n', " "), 100);
        }
    }
    clip(&v.to_string(), 100)
}

// ---------------------------------------------------------------------------------------------
// run / chat

fn read_stdin() -> Result<String> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s)?;
    Ok(s)
}

async fn run_cmd(cfg: Config, cwd: &Path, a: RunArgs) -> Result<()> {
    let mut prompt = a.prompt.join(" ");
    if prompt.trim().is_empty() || prompt.trim() == "-" {
        prompt = read_stdin()?;
    }
    if prompt.trim().is_empty() {
        bail!("empty prompt");
    }
    let eng = engine(cfg, false);
    let id = match &a.session {
        Some(p) => eng.sessions().resolve(p)?,
        None => eng.new_session(a.agent.as_deref(), cwd)?.id,
    };
    set_title(&eng, &id, &prompt);
    let sent = expand_prompt(&prompt, cwd);
    let r = Renderer::spawn(!a.json, !a.json && !a.quiet);
    let res = eng.run_turn(&id, &sent, r.tx.clone()).await;
    let sum = r.finish().await;
    let res = res?;
    if a.json {
        let out = json!({
            "session_id": id,
            "text": res.text,
            "usage": {
                "input_tokens": res.usage.input_tokens,
                "output_tokens": res.usage.output_tokens,
                "cache_read_tokens": res.usage.cache_read_tokens,
                "cache_write_tokens": res.usage.cache_write_tokens,
            },
            "stats": sum.stats,
        });
        println!("{out}");
    } else {
        if !sum.printed_text {
            println!("{}", res.text);
        } else if !sum.ended_with_newline {
            println!();
        }
        sum.print_footer();
        eprintln!("[session {id}]");
    }
    Ok(())
}

async fn read_line_async() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        let mut s = String::new();
        match std::io::stdin().read_line(&mut s) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(s.trim_end_matches(['\n', '\r']).to_string()),
        }
    })
    .await
    .ok()
    .flatten()
}

async fn chat(cfg: Config, cwd: &Path, a: ChatArgs) -> Result<()> {
    let eng = engine(cfg, true);
    let mut meta: SessionMeta = if let Some(p) = &a.resume {
        eng.sessions().meta(&eng.sessions().resolve(p)?)?
    } else if a.continue_latest {
        match eng.sessions().latest_for_cwd(cwd)? {
            Some(m) => m,
            None => eng.new_session(a.agent.as_deref(), cwd)?,
        }
    } else {
        eng.new_session(a.agent.as_deref(), cwd)?
    };
    eprintln!(
        "dev-team chat: agent={} backend={} session={} (/help for commands)",
        meta.agent, meta.backend, meta.id
    );
    loop {
        eprint!("> ");
        let _ = std::io::stderr().flush();
        let Some(line) = read_line_async().await else {
            break;
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('/') {
            let (cmd, arg) = rest
                .split_once(char::is_whitespace)
                .map(|(c, a)| (c, a.trim()))
                .unwrap_or((rest, ""));
            match cmd {
                "quit" | "exit" | "q" => break,
                "help" => eprintln!(
                    "/new [agent]  /sessions  /agent [name]  /memory [query]  /learn <text>  /find <name>  /side <q>  /ledger  /summary [generate]  /search <q>  /quit"
                ),
                "new" => {
                    meta = eng.new_session(
                        if arg.is_empty() {
                            Some(&meta.agent)
                        } else {
                            Some(arg)
                        },
                        cwd,
                    )?;
                    eprintln!("new session {} (agent {})", meta.id, meta.agent);
                }
                "agent" => {
                    if arg.is_empty() {
                        for ag in eng.list_agents(cwd) {
                            eprintln!("{}  {}", ag.name, ag.description);
                        }
                        eprintln!("current: {}", meta.agent);
                    } else {
                        match eng.new_session(Some(arg), cwd) {
                            Ok(m) => {
                                meta = m;
                                eprintln!("switched to agent {} (session {})", meta.agent, meta.id);
                            }
                            Err(e) => eprintln!("error: {e:#}"),
                        }
                    }
                }
                "sessions" => {
                    for m in eng.sessions().list()?.into_iter().take(15) {
                        eprintln!("{}  {}  {}", m.id, m.agent, m.title);
                    }
                }
                "memory" => {
                    for e in eng.memory().search(arg, Some(cwd), 10)? {
                        eprintln!("{}  [{}] {}", e.id, e.kind, e.text);
                    }
                }
                "learn" => {
                    if arg.is_empty() {
                        eprintln!("usage: /learn <text>");
                    } else {
                        let l = eng.learn(arg, cwd, false)?;
                        eprintln!("lesson {} saved", l.id);
                    }
                }
                "find" => {
                    for h in crate::filesearch::search(
                        cwd,
                        arg,
                        crate::filesearch::Kinds::All,
                        crate::filesearch::DEFAULT_LIMIT,
                    ) {
                        eprintln!("{}{}", h.path, if h.is_dir { "/" } else { "" });
                    }
                }
                other => {
                    if !crate::session_cmds::chat_slash(&eng, &meta, other, arg).await? {
                        eprintln!("unknown command /{other}");
                    }
                }
            }
            continue;
        }
        set_title(&eng, &meta.id, &line);
        let sent = expand_prompt(&line, cwd);
        let r = Renderer::spawn(true, true);
        let res = eng.run_turn(&meta.id, &sent, r.tx.clone()).await;
        let sum = r.finish().await;
        match res {
            Ok(res) => {
                if !sum.printed_text {
                    println!("{}", res.text);
                } else if !sum.ended_with_newline {
                    println!();
                }
                sum.print_footer();
                crate::chime::ring(eng.config().chime, Default::default());
                if let Err(e) = crate::summary::maybe_generate(&eng, &meta.id).await {
                    eprintln!("note: session summary failed: {e:#}");
                }
            }
            Err(e) => {
                eprintln!("error: {e:#}");
                crate::chime::ring(
                    eng.config().chime,
                    crate::chime::TurnEnd {
                        errored: true,
                        ..Default::default()
                    },
                );
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// simple stores

fn render_message(m: &Message) -> String {
    let who = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let mut out = format!("[{who}]\n");
    for b in &m.content {
        match b {
            Block::Text { text } => {
                out.push_str(text);
                out.push('\n');
            }
            Block::ToolUse { name, input, .. } => {
                out.push_str(&format!("(tool {name}: {})\n", summarize_input(input)))
            }
            Block::ToolResult {
                content, is_error, ..
            } => out.push_str(&format!(
                "(result{}: {})\n",
                if *is_error { " error" } else { "" },
                clip(content, 200)
            )),
        }
    }
    out
}

async fn sessions_cmd(eng: &Engine, cmd: SessionsCmd) -> Result<()> {
    match cmd {
        SessionsCmd::List => {
            for m in eng.sessions().list()? {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    m.id,
                    m.agent,
                    m.backend,
                    m.updated.format("%Y-%m-%d %H:%M"),
                    m.title
                );
            }
        }
        SessionsCmd::Show { id } => {
            let id = eng.sessions().resolve(&id)?;
            let m = eng.sessions().meta(&id)?;
            println!(
                "session {} agent={} backend={} cwd={}",
                m.id,
                m.agent,
                m.backend,
                m.cwd.display()
            );
            for msg in eng.sessions().load(&id)? {
                println!("{}", render_message(&msg));
            }
        }
        SessionsCmd::Rm { id } => {
            let id = eng.sessions().resolve(&id)?;
            eng.sessions().remove(&id)?;
            println!("removed {id}");
        }
        SessionsCmd::Search {
            query,
            agent,
            cwd,
            since,
            role,
            limit,
        } => crate::session_cmds::search_cmd(
            eng,
            crate::session_cmds::SearchArgs {
                query,
                agent,
                cwd,
                since,
                role,
                limit,
            },
        )?,
        SessionsCmd::Inventory => crate::storage_cmd::inventory(eng)?,
        SessionsCmd::Trash { ids } => crate::storage_cmd::trash(eng, &ids)?,
        SessionsCmd::TrashList => crate::storage_cmd::trash_list(eng)?,
        SessionsCmd::Restore { selector } => crate::storage_cmd::restore(eng, &selector)?,
        SessionsCmd::EmptyTrash {
            batch,
            older_than_days,
        } => crate::storage_cmd::empty_trash(eng, batch.as_deref(), older_than_days)?,
        SessionsCmd::Prune { days, yes } => crate::storage_cmd::prune(eng, days, yes)?,
        SessionsCmd::Close { id } => crate::storage_cmd::set_closed(eng, &id, true)?,
        SessionsCmd::Revive { id } => crate::storage_cmd::set_closed(eng, &id, false)?,
        SessionsCmd::Ledger { id } => crate::session_cmds::ledger_cmd(eng, &id)?,
        SessionsCmd::Summary { id, generate } => {
            crate::session_cmds::summary_cmd(eng, &id, generate).await?
        }
        SessionsCmd::Consolidate { id, idle_mins } => {
            crate::session_cmds::consolidate_cmd(eng, id.as_deref(), idle_mins).await?
        }
    }
    Ok(())
}

fn memory_cmd(eng: &Engine, cwd: &Path, cmd: MemoryCmd) -> Result<()> {
    match cmd {
        MemoryCmd::Add {
            text,
            kind,
            tags,
            global,
        } => {
            let text = text.join(" ");
            if text.trim().is_empty() {
                bail!("empty text");
            }
            let e = eng.remember(&kind, &text, tags, cwd, global)?;
            println!("{}", e.id);
        }
        MemoryCmd::List => {
            for e in eng.memory().list()? {
                println!(
                    "{}\t{}\t{}\t{}",
                    e.id,
                    e.kind,
                    e.repo_scope.as_deref().unwrap_or("global"),
                    e.text
                );
            }
        }
        MemoryCmd::Search { query } => {
            for e in eng.memory().search(&query.join(" "), Some(cwd), 20)? {
                println!("{}\t{}\t{}", e.id, e.kind, e.text);
            }
        }
        MemoryCmd::Rm { id } => {
            if !eng.memory().remove(&id)? {
                bail!("no memory entry {id}");
            }
            println!("removed {id}");
        }
        MemoryCmd::Reindex => crate::memcli::memory_reindex(eng)?,
        MemoryCmd::Semantic { query } => {
            crate::memcli::memory_semantic(eng, cwd, &query.join(" "))?
        }
        MemoryCmd::Essential => crate::memcli::memory_essential(eng, cwd)?,
        MemoryCmd::Pin { text, global } => {
            crate::memcli::memory_pin(eng, cwd, &text.join(" "), global)?
        }
        MemoryCmd::Consolidate {
            max_age_days,
            max_entries,
        } => {
            let n = eng.memory().consolidate(max_age_days, max_entries)?;
            println!("removed {n} entries");
        }
    }
    Ok(())
}

fn lessons_cmd(eng: &Engine, cwd: &Path, cmd: LessonsCmd) -> Result<()> {
    match cmd {
        LessonsCmd::Add { text, global } => {
            let text = text.join(" ");
            if text.trim().is_empty() {
                bail!("empty text");
            }
            println!("{}", eng.learn(&text, cwd, global)?.id);
        }
        LessonsCmd::Failures {
            days,
            json,
            save,
            text,
        } => crate::memcli::lessons_failures(eng, days, json, save, text)?,
        LessonsCmd::List => {
            for l in eng.lessons().list()? {
                println!(
                    "{}\t{}\t{}",
                    l.id,
                    l.repo_scope.as_deref().unwrap_or("global"),
                    l.text
                );
            }
        }
        LessonsCmd::Sweep { .. } => unreachable!("handled in run()"),
        LessonsCmd::Rm { id } => {
            if !eng.lessons().remove(&id)? {
                bail!("no lesson {id}");
            }
            println!("removed {id}");
        }
    }
    Ok(())
}

fn agents_cmd(eng: &Engine, cwd: &Path, cmd: AgentsCmd) -> Result<()> {
    match cmd {
        AgentsCmd::List => {
            for a in eng.list_agents(cwd) {
                println!("{}\t{}", a.name, a.description);
            }
        }
        AgentsCmd::Show { name } => {
            let a = eng.load_agent(cwd, &name)?;
            println!("{}", serde_json::to_string_pretty(&a)?);
        }
        AgentsCmd::Status { name } => {
            let log = crate::store::eventlog::EventLog::default_location();
            println!("{}", crate::log_cmd::agent_status(&log, &name)?);
        }
        AgentsCmd::Log {
            name,
            before,
            limit,
            json,
        } => {
            let log = crate::store::eventlog::EventLog::default_location();
            let out = crate::log_cmd::agent_log(&log, &name, before, limit, json)?;
            if !out.is_empty() {
                println!("{out}");
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// cron / task / gateway

async fn cron_cmd(cfg: Config, cwd: &Path, cmd: CronCmd) -> Result<()> {
    let store = CronStore::default_location();
    match cmd {
        CronCmd::Add {
            schedule,
            prompt,
            agent,
            command,
            timezone,
            skip_dates,
            auto_pause_after,
            timeout_secs,
        } => {
            let job = store.add(NewJob {
                schedule,
                agent,
                prompt: prompt.join(" "),
                command,
                cwd: Some(cwd.to_path_buf()),
                timezone,
                skip_dates,
                auto_pause_after_failures: auto_pause_after,
                timeout_secs,
            })?;
            if job.parsed_schedule().is_ok_and(|s| s.never_fires()) {
                eprintln!("warning: schedule never fires");
            }
            println!("{}", job.id);
        }
        CronCmd::Update {
            id,
            schedule,
            timezone,
            skip_dates,
            clear_skip_dates,
            auto_pause_after,
            timeout_secs,
            prompt,
        } => {
            let j = store.update_job(
                &id,
                crate::cron::JobPatch {
                    schedule,
                    timezone,
                    skip_dates: (clear_skip_dates || !skip_dates.is_empty()).then_some(skip_dates),
                    auto_pause_after_failures: auto_pause_after,
                    timeout_secs,
                    prompt,
                },
            )?;
            println!("updated {}", j.id);
        }
        CronCmd::History { id, limit } => {
            for r in store.history(id.as_deref(), limit)? {
                println!(
                    "{}\t{}\t{}\t{}",
                    r.job_id,
                    r.started.to_rfc3339(),
                    if r.ok {
                        "ok"
                    } else if r.timed_out {
                        "timeout"
                    } else {
                        "failed"
                    },
                    clip(&r.output, 120)
                );
            }
        }
        CronCmd::List => {
            for j in store.list()? {
                println!(
                    "{}\t{}\t{}\t{}\tnext={}\tlast={}",
                    j.id,
                    if j.auto_paused {
                        "auto-paused"
                    } else if j.enabled {
                        "on"
                    } else {
                        "off"
                    },
                    j.schedule,
                    j.command.clone().unwrap_or_else(|| clip(&j.prompt, 40)),
                    j.next_run()
                        .map(|t| t.to_rfc3339())
                        .unwrap_or_else(|| "-".into()),
                    j.last_status.clone().unwrap_or_else(|| "-".into()),
                );
            }
        }
        CronCmd::Rm { id } => {
            let id = store.get(&id)?.map(|j| j.id).unwrap_or(id);
            if !store.remove(&id)? {
                bail!("no such job {id}");
            }
            println!("removed {id}");
        }
        CronCmd::Enable { id } => {
            if !store.set_enabled(&id, true)? {
                bail!("no such job {id}");
            }
        }
        CronCmd::Disable { id } => {
            if !store.set_enabled(&id, false)? {
                bail!("no such job {id}");
            }
        }
        CronCmd::RunDue => {
            let runner = runner_for(cfg, cwd);
            let recs = store.run_due(chrono::Utc::now(), &runner).await?;
            for r in &recs {
                println!(
                    "{}\t{}\t{}",
                    r.job_id,
                    if r.ok { "ok" } else { "failed" },
                    clip(&r.output, 200)
                );
            }
            if recs.is_empty() {
                println!("no jobs due");
            }
        }
        CronCmd::Run { id } => {
            let runner = runner_for(cfg, cwd);
            let r = store.run_now(&id, &runner).await?;
            println!("{}", r.output);
            if !r.ok {
                bail!("job {} failed", r.job_id);
            }
        }
    }
    Ok(())
}

fn print_task(st: &TaskState) {
    println!("{}", st.summary());
    for s in &st.steps {
        println!("  {} [{:?}] {}", s.n, s.status, s.title);
    }
}

async fn task_cmd(cfg: Config, cwd: &Path, cmd: TaskCmd) -> Result<()> {
    let runner = runner_for(cfg, cwd);
    let tr = TaskRunner::default_location(runner).with_progress(|m| eprintln!("[task] {m}"));
    match cmd {
        TaskCmd::Run {
            file,
            goal,
            agent,
            validate,
        } => {
            let st = match (file, goal) {
                (Some(f), _) => {
                    let text = std::fs::read_to_string(&f)
                        .with_context(|| format!("read {}", f.display()))?;
                    let mut spec =
                        TaskSpec::parse(&text, f.extension().is_some_and(|e| e == "json"), cwd)?;
                    if let Some(a) = agent {
                        spec.agent = a;
                    }
                    if validate.is_some() {
                        spec.validate = validate;
                    }
                    tr.run(spec).await?
                }
                (None, Some(g)) => {
                    let mut spec = TaskSpec::new(g, cwd);
                    if let Some(a) = agent {
                        spec.agent = a;
                    }
                    spec.validate = validate;
                    tr.run(spec).await?
                }
                (None, None) => bail!("provide a spec file or --goal"),
            };
            print_task(&st);
            if st.status != TaskStatus::Done {
                bail!("task did not complete");
            }
        }
        TaskCmd::Resume { id } => {
            let st = tr.resume(&id).await?;
            print_task(&st);
            if st.status != TaskStatus::Done {
                bail!("task did not complete");
            }
        }
        TaskCmd::Status { id } => match id {
            Some(id) => print_task(&tr.status(&id)?),
            None => {
                for st in tr.list()? {
                    println!("{}", st.summary());
                }
            }
        },
    }
    Ok(())
}

async fn gateway(cfg: Config, cwd: &Path, tick: u64, listen: Option<String>) -> Result<()> {
    // Make Live: a staged checkout's binary replaces this process before anything starts.
    crate::devfleet::maybe_reexec();
    let _pid = crate::ops::PidGuard::acquire()?;
    let http_cfg = cfg.clone();
    let runner = runner_for(cfg, cwd);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending().await } } => {}
        }
        let _ = stop_tx.send(true);
    });
    eprintln!("dev-team gateway: scheduler running (tick {tick}s), ctrl-c to stop");
    if let Some(addr) = listen.as_deref().filter(|a| !a.is_empty()) {
        let (bound, gw) = crate::httpgw::start(http_cfg, cwd, addr, stop_rx.clone()).await?;
        let link = gw.auth.mint_link(
            crate::httpgw::auth::LINK_TTL_SECS,
            chrono::Utc::now().timestamp(),
        );
        eprintln!("dev-team gateway: http://{bound}/ (sign-in link, valid 5 min: http://{bound}/?token={link})");
        eprintln!(
            "dev-team gateway: API token in {}",
            crate::paths::home().join("gateway.token").display()
        );
        if !crate::httpgw::is_loopback_addr(addr) {
            eprintln!("warning: listening on a non-loopback address over plain HTTP; put TLS in front of it");
        }
    }
    // Unattended side services share the scheduler's stop signal.
    let hb_cfg = crate::heartbeat::HeartbeatSettings::from_env(cwd);
    let heartbeat = crate::heartbeat::Heartbeat::new(
        runner.clone(),
        Arc::new(crate::heartbeat::OutboxSink::default_location()),
        hb_cfg,
    )
    // Offline contradiction sweep roughly hourly at the default interval, off the beat boundary.
    .with_maintenance("lesson-sweep", 60, 7, || async {
        let store = crate::store::lessons::LessonStore::default_location();
        crate::lesson_sweep::sweep_all(&store, &crate::lesson_sweep::HeuristicJudge)
            .await
            .map(|_| ())
    });
    tokio::spawn(Arc::new(heartbeat).run(stop_rx.clone()));
    match crate::taskq::TaskQ::open_default() {
        Ok(q) => {
            tokio::spawn(crate::taskq::run_worker(
                Arc::new(q),
                runner.clone(),
                Duration::from_secs(5),
                stop_rx.clone(),
            ));
        }
        Err(e) => eprintln!("warning: task queue unavailable: {e:#}"),
    }
    // Armed PR/subject monitors: cheap probes each tick, a model turn only on a real change.
    tokio::spawn(crate::monitor::run_loop(
        crate::monitor::Deps::real(runner.clone()),
        crate::monitor::MonitorStore::default_location(),
        Duration::from_secs(tick.clamp(1, 30)),
        None,
        stop_rx.clone(),
        |r| tracing::info!("{}", r.line()),
    ));
    crate::cron::run_scheduler(
        CronStore::default_location(),
        runner,
        Duration::from_secs(tick.max(1)),
        stop_rx,
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// doctor

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

pub struct Check {
    pub level: Level,
    pub name: String,
    pub detail: String,
}

fn chk(level: Level, name: &str, detail: impl Into<String>) -> Check {
    Check {
        level,
        name: name.into(),
        detail: detail.into(),
    }
}

async fn probe_version(bin: &str) -> Result<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(bin)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| anyhow!("timed out"))??;
    if !out.status.success() {
        bail!("exit {}", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Collect all doctor checks. `env` abstracts the environment for tests.
pub async fn doctor_checks(
    cfg: &Config,
    offline: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<Check> {
    let mut v = vec![];
    let home = crate::paths::home();
    match std::fs::create_dir_all(&home).and_then(|_| std::fs::write(home.join(".doctor"), b"ok")) {
        Ok(()) => {
            let _ = std::fs::remove_file(home.join(".doctor"));
            v.push(chk(
                Level::Ok,
                "home",
                format!("{} writable", home.display()),
            ));
        }
        Err(e) => v.push(chk(
            Level::Fail,
            "home",
            format!("{} not writable: {e}", home.display()),
        )),
    }
    match cfg.validate() {
        Ok(()) => v.push(chk(
            Level::Ok,
            "config",
            format!("backend={} approval={}", cfg.backend, cfg.approval_mode),
        )),
        Err(e) => v.push(chk(Level::Fail, "config", e.to_string())),
    }
    // claude
    let claude_level = if cfg.backend == "claude" {
        Level::Fail
    } else {
        Level::Warn
    };
    match probe_version(&cfg.claude_bin).await {
        Ok(ver) => v.push(chk(
            Level::Ok,
            "claude",
            format!("{} ({ver})", cfg.claude_bin),
        )),
        Err(e) => v.push(chk(
            claude_level,
            "claude",
            format!(
                "`{} --version` failed: {e:#}; install Claude Code or set DEV_TEAM_CLAUDE_BIN",
                cfg.claude_bin
            ),
        )),
    }
    // aws
    let bedrock_level = if cfg.backend == "bedrock" {
        Level::Fail
    } else {
        Level::Warn
    };
    let region = cfg
        .region
        .clone()
        .or_else(|| env("AWS_REGION"))
        .or_else(|| env("AWS_DEFAULT_REGION"));
    match &region {
        Some(r) => v.push(chk(Level::Ok, "aws region", r.clone())),
        None => v.push(chk(
            Level::Warn,
            "aws region",
            "unset; defaulting to us-east-1 (set AWS_REGION or `region` in config.toml)",
        )),
    }
    let has = |k: &str| env(k).filter(|s| !s.is_empty()).is_some();
    if has("AWS_BEARER_TOKEN_BEDROCK") {
        v.push(chk(
            Level::Ok,
            "aws credentials",
            "AWS_BEARER_TOKEN_BEDROCK bearer token",
        ));
    } else if has("AWS_ACCESS_KEY_ID") && has("AWS_SECRET_ACCESS_KEY") {
        v.push(chk(
            Level::Ok,
            "aws credentials",
            "AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY from environment",
        ));
    } else if cfg.profile.is_some() || has("AWS_PROFILE") {
        let p = cfg
            .profile
            .clone()
            .or_else(|| env("AWS_PROFILE"))
            .unwrap_or_default();
        match tokio::process::Command::new("aws")
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
            .await
        {
            Ok(o) if o.status.success() => v.push(chk(
                Level::Ok,
                "aws credentials",
                format!("profile `{p}` (resolved via `aws configure export-credentials`)"),
            )),
            _ => v.push(chk(
                bedrock_level,
                "aws credentials",
                format!("profile `{p}` set but `aws` CLI not found"),
            )),
        }
    } else {
        v.push(chk(
            bedrock_level,
            "aws credentials",
            "none found: set AWS_BEARER_TOKEN_BEDROCK, AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY, or AWS_PROFILE (`aws sso login`)",
        ));
    }
    let r = region.unwrap_or_else(|| "us-east-1".into());
    let host = format!("bedrock-runtime.{r}.amazonaws.com");
    if offline {
        v.push(chk(
            Level::Warn,
            "bedrock",
            format!("reachability to {host}:443 skipped (--offline)"),
        ));
    } else {
        v.extend(crate::ops::identity_checks(cfg, &r, env).await);
        let conn = tokio::time::timeout(
            Duration::from_secs(4),
            tokio::net::TcpStream::connect((host.as_str(), 443)),
        )
        .await;
        match conn {
            Ok(Ok(_)) => v.push(chk(
                Level::Ok,
                "bedrock",
                format!(
                    "{host}:443 reachable (model access must be enabled in the Bedrock console)"
                ),
            )),
            _ => v.push(chk(
                bedrock_level,
                "bedrock",
                format!("cannot reach {host}:443; check network/VPN/region"),
            )),
        }
    }
    v
}

async fn doctor(cfg: &Config, offline: bool) -> Result<()> {
    let checks = doctor_checks(cfg, offline, &|k| std::env::var(k).ok()).await;
    let mut failed = false;
    for c in &checks {
        let tag = match c.level {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Fail => {
                failed = true;
                "fail"
            }
        };
        println!("[{tag:<4}] {}: {}", c.name, c.detail);
    }
    if failed {
        bail!("doctor found problems for backend `{}`", cfg.backend);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// setup

fn prompt_default(label: &str, default: &str) -> String {
    eprint!("{label} [{default}]: ");
    let _ = std::io::stderr().flush();
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    let s = s.trim();
    if s.is_empty() {
        default.to_string()
    } else {
        s.to_string()
    }
}

fn setup(a: SetupArgs, mut cfg: Config) -> Result<()> {
    let interactive = !a.yes && std::io::stdin().is_terminal();
    if let Some(r) = a.region {
        cfg.region = Some(r);
    }
    if let Some(p) = a.profile {
        cfg.profile = Some(p);
    }
    if let Some(b) = a.claude_bin {
        cfg.claude_bin = b;
    }
    if interactive {
        cfg.backend = prompt_default("backend (claude|bedrock)", &cfg.backend);
        cfg.approval_mode = prompt_default("approval mode (ask|auto|readonly)", &cfg.approval_mode);
        if cfg.backend == "bedrock" {
            let r = prompt_default("AWS region", cfg.region.as_deref().unwrap_or("us-east-1"));
            cfg.region = Some(r);
            let m = prompt_default("model id", cfg.model.as_deref().unwrap_or(""));
            cfg.model = if m.is_empty() { None } else { Some(m) };
        }
    }
    cfg.validate()?;
    let home = crate::paths::home();
    for d in [
        crate::paths::sessions_dir(),
        crate::paths::memory_dir(),
        crate::paths::agents_dir(),
        crate::paths::skills_dir(),
        crate::paths::tasks_dir(),
    ] {
        std::fs::create_dir_all(&d).with_context(|| format!("create {}", d.display()))?;
    }
    cfg.save()?;
    crate::builtin_skills::sync();
    let example = crate::paths::agents_dir().join("reviewer.json");
    if !example.exists() {
        let ag = agents::AgentConfig {
            name: "reviewer".into(),
            description: "Read-only code reviewer".into(),
            prompt: "You review code for correctness, security and clarity. Do not modify files."
                .into(),
            approval_mode: Some("readonly".into()),
            ..Default::default()
        };
        crate::store::atomic_write(&example, serde_json::to_string_pretty(&ag)?.as_bytes())?;
    }
    println!("dev-team home: {}", home.display());
    println!("wrote {}", crate::paths::config_file().display());
    println!(
        "installed {} builtin skills in {}",
        crate::builtin_skills::BUILTIN.len(),
        crate::builtin_skills::dir().display()
    );
    println!("next: `dev-team doctor`, then `dev-team chat` or `dev-team run \"hello\"`");
    Ok(())
}
