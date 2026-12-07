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
  Work:     chat, run, task, workflow, worktree, optimize, spawn, channel, crew, fleet
  State:    sessions, memory, lessons, agents, knowledge, artifact, steering, skills, usage
  Ops:      gateway, gateway-pid, restart, resume, stop, status, logs, token, logout,
            service, snapshot, restore, update, remote, cron, heartbeat, taskq, monitor,
            notify, messaging, ops, radar, log, metrics
  Security: governance, audit, secrets, decisions, connections, hooks
  Config:   config, models, plugins, import, files
  Aliases:  policy (= governance), learn (= lessons), consolidate (= sessions consolidate)
  Setup:    setup, doctor, browser
  Inspect:  trace, runtime, ledger-sweep, tmp, sandbox, resource-subs, manifest, open, agent
  Internal: mcp, hook";

/// Default tracing filter from `-v`/`-vv` in the raw args (parsed before clap runs).
pub fn verbosity_filter() -> &'static str {
    let mut n = 0;
    for a in std::env::args().skip(1) {
        if a == "--" {
            break;
        }
        if a == "--verbose" {
            n += 1;
        } else if a.len() > 1
            && a.starts_with('-')
            && !a.starts_with("--")
            && a[1..].chars().all(|c| c == 'v')
        {
            n += a.len() - 1;
        }
    }
    match n {
        0 => "warn",
        1 => "info",
        _ => "debug",
    }
}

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
    /// More log output on stderr: `-v` = info, `-vv` = debug (`DEV_TEAM_LOG` wins).
    #[arg(short = 'v', long = "verbose", global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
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
    #[command(alias = "learn")]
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
    /// Print a dashboard sign-in link (short-lived; needs no running gateway).
    Token {
        /// Seconds the link stays valid.
        #[arg(long, default_value_t = crate::httpgw::auth::LINK_TTL_SECS)]
        ttl: i64,
        /// The resulting session will not renew itself.
        #[arg(long)]
        no_refresh: bool,
        /// Print only the URL.
        #[arg(long)]
        url_only: bool,
    },
    /// End dashboard sessions: all of them, or one credential family with `--link <url>`.
    Logout {
        #[arg(long)]
        link: Option<String>,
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
    #[command(alias = "policy")]
    Governance {
        #[command(subcommand)]
        cmd: crate::governance::GovCmd,
    },
    /// Inspect or reap supervised child process groups (orphans of a crashed run).
    Runtime {
        #[command(subcommand)]
        cmd: crate::runtime::RuntimeCmd,
    },
    /// Check the environment (claude binary, AWS credentials, Bedrock).
    Doctor {
        /// Skip the network reachability probe.
        #[arg(long)]
        offline: bool,
        /// Also write a redacted diagnostics zip (default name `dev-team-doctor-<stamp>.zip`).
        #[arg(long, num_args = 0..=1, value_name = "FILE")]
        bundle: Option<Option<PathBuf>>,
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
        /// Print the system prompt the rewrite model gets (framing, rules, 4000-char cap) and exit.
        #[arg(long)]
        show_prompt: bool,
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
    /// File search without a model: fuzzy name search, path completion, content grep.
    Files {
        #[command(subcommand)]
        cmd: crate::files_cmd::FilesCmd,
    },
    /// Inspect the tamper-evident security event log (verify chain, tail events).
    #[command(alias = "security")]
    Audit {
        #[command(subcommand)]
        cmd: crate::audit_cmd::AuditCmd,
    },
    /// Secrets vault: set/list/rm secrets, import a .env, authorize an https origin for a secret.
    Secrets {
        #[command(subcommand)]
        cmd: crate::secrets::SecretsCmd,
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
    /// Steering documents: list, show, create, set inclusion/pattern, rm.
    Steering {
        #[command(subcommand)]
        cmd: crate::steering_cmd::SteeringCmd,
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
    #[command(flatten)]
    Extra(crate::cli_extra::ExtraCmd),
    /// Show backend, gateway, session, cron and task state (exit 1 when no gateway answers).
    Status,
    /// Show recent logs: the tool audit log, a session transcript (--session) or the gateway log (--gateway).
    Logs {
        /// Session id prefix (default: audit log).
        #[arg(long, short)]
        session: Option<String>,
        /// Number of trailing lines/messages (`-n 0 -f` shows only new lines).
        #[arg(
            long,
            short = 'n',
            visible_short_alias = 'l',
            default_value_t = 100,
            allow_negative_numbers = true
        )]
        lines: i64,
        /// Show the gateway process log instead.
        #[arg(long)]
        gateway: bool,
        /// Keep printing new gateway log lines (implies --gateway).
        #[arg(long, short = 'f')]
        follow: bool,
        /// Minimum level for gateway log lines: debug | info | warn | error.
        #[arg(long)]
        level: Option<String>,
    },
    /// Stop the running gateway.
    Stop,
    /// Print the pid holding this home's gateway lock, as JSON.
    GatewayPid,
    /// Stop the gateway, then start it again (service-aware).
    Restart {
        /// Gateway port when none is recorded.
        #[arg(long)]
        port: Option<u16>,
    },
    /// Continue the chats the last stop cut (or the named sessions) on the running gateway.
    Resume {
        names: Vec<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Background subagent runs on the gateway: list, status, steer, release, cancel.
    Spawn {
        #[command(subcommand)]
        cmd: crate::gwctl::SpawnCmd,
    },
    /// Back up the dev-team home (sessions, memory, config) to a tar.gz.
    Snapshot {
        /// Output file (default: <home>/snapshots/snapshot-<stamp>.tar.gz).
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// Also capture gateway tokens and the signing key.
        #[arg(long)]
        include_secrets: bool,
    },
    /// Restore a snapshot over the home (default: newest); a safety snapshot is taken first.
    Restore {
        file: Option<PathBuf>,
        /// List available snapshots.
        #[arg(long)]
        list: bool,
        /// Restore even while a gateway is running.
        #[arg(long)]
        force: bool,
    },
    /// Show the installed version and how to update (--yes pulls and reinstalls from the source checkout).
    Update {
        #[arg(long)]
        yes: bool,
    },
    /// Extract durable facts from idle sessions into memory (same as `sessions consolidate`).
    Consolidate {
        id: Option<String>,
        #[arg(long)]
        idle_mins: Option<i64>,
    },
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
        /// Group by: session | day | model | agent | channel.
        #[arg(long, default_value = "session")]
        by: String,
        /// Only include the last N days (1..=365).
        #[arg(long)]
        days: Option<u32>,
        /// Only include records on/after this date (YYYY-MM-DD); not combinable with --days.
        #[arg(long)]
        since: Option<String>,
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
    /// Send one message and exit (`-` reads piped stdin, up to 1 MiB).
    #[arg(long, short = 'm')]
    pub message: Option<String>,
    /// Like `--message`, with the text read from a file.
    #[arg(long, conflicts_with = "message")]
    pub message_file: Option<PathBuf>,
    /// List recent terminal chats (id, time, directory, agent, first prompt) and exit.
    #[arg(long)]
    pub list: bool,
    /// With --continue/--resume: when the session cannot be reopened, say why and start a new one.
    #[arg(long)]
    pub or_new: bool,
    /// With a message: stop after this many seconds (exit 4; default 6h).
    #[arg(long)]
    pub timeout: Option<u64>,
    /// With a message: cost cap in USD (exit 5 when exceeded).
    #[arg(long)]
    pub budget: Option<f64>,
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
    /// Stop after this many seconds (exit 4; default 21600 = 6h).
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Cost cap in USD; a run that spends more exits 5.
    #[arg(long)]
    pub budget: Option<f64>,
}

/// `run` exit codes: 0 ok, 1 error, 2 usage, 3 needs a person (approval ask), 4 timeout,
/// 5 over budget, 130 interrupted.
pub const EXIT_NEEDS_PERSON: i32 = 3;
pub const EXIT_TIMEOUT: i32 = 4;
pub const EXIT_BUDGET: i32 = 5;
pub const DEFAULT_RUN_TIMEOUT_SECS: u64 = 6 * 3600;

#[derive(Subcommand, Debug)]
pub enum SessionsCmd {
    /// List sessions, optionally only those in a folder (with subfolders) or carrying a tag.
    List {
        #[arg(long)]
        folder: Option<String>,
        #[arg(long)]
        tag: Option<String>,
    },
    /// File a session under a folder (a/b/c); an empty folder unfiles it.
    Folder {
        id: String,
        folder: String,
    },
    /// Add (`add`) or remove (`rm`) a tag on a session.
    Tag {
        id: String,
        /// add | rm
        action: String,
        tag: String,
    },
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
        /// Machine-readable output (intents, constraints, sig, gen, stale, ...).
        #[arg(long)]
        json: bool,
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
        /// The fact holds from this time (RFC 3339, YYYY-MM-DD or 7d).
        #[arg(long)]
        valid_from: Option<String>,
        /// The fact stops holding at this time.
        #[arg(long)]
        valid_until: Option<String>,
        /// Semantic key (pref.*, project.*, user.*): replaces the live value for that key.
        #[arg(long)]
        key: Option<String>,
        /// Writer confidence 0..1 (a lower-confidence write never replaces a higher one).
        #[arg(long)]
        confidence: Option<f64>,
    },
    List {
        /// Named store (default: the main store).
        #[arg(long)]
        store: Option<String>,
    },
    Search {
        query: Vec<String>,
        /// Which layer to search: `vector`, `history` or `all` (default).
        #[arg(long)]
        layer: Option<String>,
        /// Named store (default: the main store).
        #[arg(long)]
        store: Option<String>,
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
    #[command(flatten)]
    Ext(crate::memlayers::MemoryExtCmd),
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
    /// List lessons (newest last); page with --limit/--offset.
    List {
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    Rm {
        id: String,
    },
    /// Rewrite a lesson's text and/or how it applies.
    Update {
        id: String,
        #[arg(long)]
        text: Option<String>,
        /// `always` (injected whenever in scope) or `on_topic` (only when the message shares a word).
        #[arg(long)]
        apply: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum AgentsCmd {
    List,
    Show {
        name: String,
    },
    /// Check agent specs: unreadable files, unknown fields, mismatched names. No argument checks
    /// every spec in the agent directories; otherwise an agent name or a file path.
    Validate {
        target: Option<String>,
        /// Print the JSON Schema of an agent spec and exit.
        #[arg(long)]
        print_schema: bool,
        /// Do not warn about unknown fields.
        #[arg(long)]
        allow_unknown_fields: bool,
    },
    /// Scaffold a new agent spec (JSON, or Markdown with --md).
    Create {
        name: String,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long, default_value = "")]
        prompt: String,
        /// Tool allow-list entries (repeatable); omit for all tools.
        #[arg(long = "tool")]
        tools: Vec<String>,
        /// Write `<name>.md` (YAML frontmatter + prompt body) instead of JSON.
        #[arg(long)]
        md: bool,
        /// Create under <cwd>/.dev-team/agents instead of ~/.dev-team/agents.
        #[arg(long)]
        project: bool,
    },
    /// Open an agent spec file in $EDITOR (or print its path with --path).
    Edit {
        name: String,
        #[arg(long)]
        path: bool,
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
        /// Zone for cron expressions: local (default), utc, an offset like +05:30 or an IANA name (America/New_York).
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
        /// Label for lists and notifications.
        #[arg(long)]
        name: Option<String>,
        /// Caption placed above every delivered result.
        #[arg(long)]
        header: Option<String>,
        /// Reminder: deliver the text as is, no model turn.
        #[arg(long = "notify-only")]
        notify_only: bool,
        /// No jitter: fire exactly on the slot.
        #[arg(long)]
        strict: bool,
        /// Start a fresh chat for every run (default: one persistent session per job).
        #[arg(long = "new-chat-per-run")]
        new_chat_per_run: bool,
        /// Do not post completion results (failures still alert).
        #[arg(long)]
        silent: bool,
        /// Results go to the inbox only, never to a chat.
        #[arg(long = "hide-in-chat")]
        hide_in_chat: bool,
        /// inbox | silent | messaging | slack:ID | telegram:ID | dashboard:chat-N
        #[arg(long)]
        deliver: Option<String>,
        /// Approval mode for this job's turns: ask | auto | readonly.
        #[arg(long)]
        approval: Option<String>,
        /// Pre-check run before every turn: work-ledger | gh-pr:owner/repo#N.
        #[arg(long)]
        probe: Option<String>,
        /// File the job under a cron folder id (see the dashboard's cron folders).
        #[arg(long)]
        folder: Option<String>,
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
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        header: Option<String>,
        #[arg(long = "notify-only")]
        notify_only: Option<bool>,
        #[arg(long)]
        strict: Option<bool>,
        #[arg(long)]
        persistent: Option<bool>,
        #[arg(long)]
        silent: Option<bool>,
        #[arg(long = "hide-in-chat")]
        hide_in_chat: Option<bool>,
        #[arg(long)]
        deliver: Option<String>,
        #[arg(long)]
        approval: Option<String>,
        #[arg(long)]
        probe: Option<String>,
        #[arg(long, short)]
        agent: Option<String>,
        #[arg(long)]
        command: Option<String>,
        /// Cron folder id; an empty value un-files the job.
        #[arg(long)]
        folder: Option<String>,
    },
    /// Acknowledge a job's latest failure (repeat alerts stay quiet until it succeeds).
    Ack {
        id: String,
    },
    /// Undo `cron ack`.
    Unack {
        id: String,
    },
    /// Run a job now, regardless of its schedule (alias of `run`).
    Trigger {
        id: String,
    },
    /// Show recent run history (all jobs, or one).
    History {
        id: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Hide runs skipped because their probe found nothing to do.
        #[arg(long)]
        hide_idle: bool,
    },
    List {
        /// Only jobs filed under this cron folder id.
        #[arg(long)]
        folder: Option<String>,
    },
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
        /// Validation shell command that must pass on the final step (in addition to any per-step check
        /// the planner adds; it is never replaced by one).
        #[arg(long)]
        validate: Option<String>,
        /// Skip `taskrunner.test_command` for this run.
        #[arg(long = "no-test")]
        no_test: bool,
        /// Limit one agent turn of a step, in seconds.
        #[arg(long)]
        timeout: Option<u64>,
        /// Approve every approval gate.
        #[arg(long, short)]
        yes: bool,
    },
    /// Rewrite rough text into a structured task spec (one tool-less model call); prints
    /// Markdown for `task run FILE`. `-` reads stdin.
    Refine {
        text: String,
        /// Write the spec to this file instead of stdout.
        #[arg(long, short)]
        output: Option<PathBuf>,
        /// Agent to record in the spec's front matter.
        #[arg(long, short)]
        agent: Option<String>,
    },
    /// Continue a paused, interrupted or failed run.
    Resume {
        id: String,
        /// Reset every step to pending before continuing.
        #[arg(long)]
        fresh: bool,
        #[arg(long = "no-test")]
        no_test: bool,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long, short)]
        yes: bool,
    },
    Status {
        id: Option<String>,
    },
    /// List every run with its state.
    List,
    /// Stop a run: the turn is cancelled and open steps are marked cancelled.
    Cancel {
        id: String,
    },
    /// Pause a run at the current step; `resume` continues.
    Pause {
        id: String,
    },
    /// Answer an approval gate of a run started elsewhere (STEP is the step number).
    Approve {
        id: String,
        step: u32,
    },
    Deny {
        id: String,
        step: u32,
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
    if let Some(Cmd::Extra(cmd)) = cli.command {
        let code = crate::cli_extra::run(cmd, &cwd)?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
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
    if let Some(Cmd::Files { cmd }) = &cli.command {
        return crate::files_cmd::run(cmd.clone(), &cwd);
    }
    if let Some(Cmd::Secrets { cmd }) = cli.command {
        println!("{}", crate::secrets::run_cmd(cmd)?);
        return Ok(());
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
    if !matches!(command, Cmd::Hook { .. } | Cmd::Runtime { .. }) {
        // End process groups leaked by a previous dev-team that died without cleanup.
        let n = crate::runtime::reap_orphans();
        if n > 0 {
            eprintln!("note: ended {n} orphaned process group(s) from a previous run");
        }
    }
    match command {
        Cmd::Hook {
            cmd: HookCmd::Pretooluse,
        } => {
            std::process::exit(crate::tools::gate::hook_main());
        }
        Cmd::Doctor { offline, bundle } => return doctor(&cfg, offline, bundle).await,
        Cmd::Governance { cmd } => return crate::governance::run_cmd(cmd),
        Cmd::Runtime { cmd } => return crate::runtime::run_cmd(cmd),
        Cmd::Steering { cmd } => return crate::steering_cmd::run(cmd, &cwd),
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
            let (text, up) = crate::gwctl::status(&cfg).await?;
            print!("{text}");
            if !up {
                std::process::exit(1);
            }
            return Ok(());
        }
        Cmd::Logs {
            session,
            lines,
            gateway,
            follow,
            level,
        } => {
            if lines < 0 {
                eprintln!("error: -n must be 0 or more");
                std::process::exit(2);
            }
            let lines = lines as usize;
            if gateway || follow || level.is_some() {
                return crate::gwctl::gateway_logs(lines, level.as_deref(), follow).await;
            }
            println!("{}", crate::ops::logs_report(session.as_deref(), lines)?);
            return Ok(());
        }
        Cmd::GatewayPid => {
            let (v, code) = crate::gwctl::gateway_pid_report();
            println!("{v}");
            if code != 0 {
                std::process::exit(code);
            }
            return Ok(());
        }
        Cmd::Restart { port } => {
            println!("{}", crate::gwctl::restart_cmd(port).await?);
            return Ok(());
        }
        Cmd::Resume { names, all, port } => {
            println!(
                "{}",
                crate::gwctl::resume_cmd(&crate::paths::home(), port, all, names).await?
            );
            return Ok(());
        }
        Cmd::Spawn { cmd } => {
            println!(
                "{}",
                crate::gwctl::spawn_cmd(&crate::paths::home(), cmd).await?
            );
            return Ok(());
        }
        Cmd::Snapshot {
            out,
            include_secrets,
        } => {
            println!(
                "{}",
                crate::gwctl::snapshot_cmd(&crate::paths::home(), out, include_secrets)?
            );
            return Ok(());
        }
        Cmd::Restore { file, list, force } => {
            println!(
                "{}",
                crate::gwctl::restore_cmd(&crate::paths::home(), file, list, force)?
            );
            return Ok(());
        }
        Cmd::Update { yes } => {
            println!("{}", crate::gwctl::update_cmd(yes)?);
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
            since,
            json,
        } => {
            let by = match by.as_str() {
                "session" => crate::usage::GroupBy::Session,
                "day" => crate::usage::GroupBy::Day,
                "model" => crate::usage::GroupBy::Model,
                "agent" => crate::usage::GroupBy::Agent,
                "channel" => crate::usage::GroupBy::Channel,
                o => bail!("unknown --by `{o}` (session|day|model|agent|channel)"),
            };
            let (days, since) = match crate::gwctl::usage_window(days, since.as_deref()) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(2);
                }
            };
            let sid = match session {
                Some(p) => {
                    Some(crate::store::sessions::SessionStore::default_location().resolve(&p)?)
                }
                None => None,
            };
            let store = crate::usage::UsageStore::default_location();
            let records = match sid.as_deref() {
                Some(id) => store.load_session(id)?,
                None => store.load_all()?,
            };
            let lower = since
                .or_else(|| days.map(|d| crate::store::days_before(chrono::Utc::now(), d as i64)));
            println!(
                "{}",
                crate::usage::usage_report_from(&records, lower, by, json)?.trim_end()
            );
            return Ok(());
        }
        _ => {}
    }
    cfg.validate()?;
    crate::usage::set_footer_settings(cfg.show_turn_stats, cfg.turn_cache_estimate);
    crate::workflows::set_default_run_timeout(cfg.agent.workflow_run_timeout_secs);
    match command {
        Cmd::Chat(a) => chat(cfg, &cwd, a).await,
        Cmd::Run(a) => run_cmd(cfg, &cwd, a).await.map(|_| ()),
        Cmd::Sessions { cmd } => sessions_cmd(&engine(cfg, false), cmd).await,
        Cmd::Consolidate { id, idle_mins } => {
            sessions_cmd(
                &engine(cfg, false),
                SessionsCmd::Consolidate { id, idle_mins },
            )
            .await
        }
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
        Cmd::Token {
            ttl,
            no_refresh,
            url_only,
        } => {
            println!(
                "{}",
                crate::httpgw::token_cmd::token_cmd(ttl, no_refresh, url_only)?
            );
            Ok(())
        }
        Cmd::Logout { link } => {
            println!("{}", crate::httpgw::token_cmd::logout_cmd(link.as_deref())?);
            Ok(())
        }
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
            let eng = engine(cfg, false);
            let runner: Arc<dyn AgentRunner> = Arc::new(EngineRunner {
                engine: eng.clone(),
                cwd: cwd.clone(),
            });
            let mode = std::env::var("DEV_TEAM_APPROVAL_MODE")
                .ok()
                .and_then(|m| m.parse().ok())
                .unwrap_or_default();
            let sid = std::env::var("DEV_TEAM_SESSION").unwrap_or_else(|_| "mcp".into());
            let host = eng.mcp_host(&sid, &cwd, mode);
            crate::mcp::serve_stdio(Arc::new(
                crate::mcp::CrewTools::new(runner, cwd).with_host(host),
            ))
            .await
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
            show_prompt,
        } => {
            if show_prompt {
                println!(
                    "{}",
                    crate::optimizer::show_prompt(&crate::optimizer::OptimizerConfig::load())
                );
                return Ok(());
            }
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
        | Cmd::Runtime { .. }
        | Cmd::Doctor { .. }
        | Cmd::Setup(_)
        | Cmd::Models { .. }
        | Cmd::Config { .. }
        | Cmd::Plugins { .. }
        | Cmd::Import { .. }
        | Cmd::Audit { .. }
        | Cmd::Secrets { .. }
        | Cmd::Files { .. }
        | Cmd::Log { .. }
        | Cmd::Improve { .. }
        | Cmd::Radar { .. }
        | Cmd::Ops { .. }
        | Cmd::Status
        | Cmd::Steering { .. }
        | Cmd::GatewayPid
        | Cmd::Restart { .. }
        | Cmd::Resume { .. }
        | Cmd::Spawn { .. }
        | Cmd::Snapshot { .. }
        | Cmd::Restore { .. }
        | Cmd::Update { .. }
        | Cmd::Logs { .. }
        | Cmd::Usage { .. }
        | Cmd::Notify { .. }
        | Cmd::Worktree { .. }
        | Cmd::Service { .. }
        | Cmd::Extra(_)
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
        let o = self.run_full(agent, prompt, session, cwd).await?;
        match o.ended_abnormally() {
            Some(r) if o.text.is_empty() => anyhow::bail!("turn ended without a reply ({r})"),
            _ => Ok(o.text),
        }
    }

    fn cancel_session(&self, session: &str) {
        let _ = crate::lifecycle::global().stop(session, "unattended-timeout");
    }

    async fn run_full(
        &self,
        agent: &str,
        prompt: &str,
        session: Option<String>,
        cwd: &Path,
    ) -> Result<crate::cron::TurnOutcome> {
        crate::crews::check_session_not_paused(&self.engine, session.as_deref())?;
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
        match res {
            Ok(r) => Ok(crate::cron::TurnOutcome {
                tokens: Some(r.usage.input_tokens + r.usage.output_tokens),
                text: r.text,
                stop_reason: r.stop_reason,
            }),
            // A refusal or a cancelled turn is an abnormal end, not a failure to retry blindly:
            // surface it with its reason.
            Err(e) => {
                let refused = e
                    .chain()
                    .find_map(|c| c.downcast_ref::<crate::backend::Refusal>())
                    .map(|r| r.0.clone());
                let reason = refused.or_else(|| {
                    (crate::ctl::classify(&e) == crate::ctl::ErrKind::Cancelled)
                        .then(|| "cancelled".to_string())
                });
                match reason {
                    Some(r) => Ok(crate::cron::TurnOutcome {
                        text: String::new(),
                        stop_reason: Some(r),
                        tokens: None,
                    }),
                    None => Err(e),
                }
            }
        }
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
        if !crate::usage::footer_enabled() {
            return;
        }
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

async fn run_cmd(cfg: Config, cwd: &Path, a: RunArgs) -> Result<String> {
    let mut prompt = a.prompt.join(" ");
    if prompt.trim().is_empty() || prompt.trim() == "-" {
        prompt = read_stdin()?;
    }
    if prompt.trim().is_empty() {
        bail!("empty prompt");
    }
    let ask = crate::cli_extra::AskFlag::default();
    let asked = ask.asked.clone();
    let eng = Engine::new(cfg, Arc::new(ask));
    let id = match &a.session {
        Some(p) => eng.sessions().resolve(p)?,
        None => eng.new_session(a.agent.as_deref(), cwd)?.id,
    };
    set_title(&eng, &id, &prompt);
    let sent = expand_prompt(&prompt, cwd);
    let r = Renderer::spawn(!a.json, !a.json && !a.quiet);
    let mut timed_out = false;
    let res = {
        let turn = eng.run_turn(&id, &sent, r.tx.clone());
        tokio::pin!(turn);
        let mut interrupted = false;
        let deadline = tokio::time::sleep(Duration::from_secs(
            a.timeout
                .filter(|t| *t > 0)
                .unwrap_or(DEFAULT_RUN_TIMEOUT_SECS),
        ));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                r = &mut turn => break r,
                _ = &mut deadline, if !timed_out => {
                    timed_out = true;
                    eprintln!("\n[timed out; stopping turn]");
                    let _ = crate::lifecycle::global().stop(&id, "timeout");
                }
                _ = tokio::signal::ctrl_c() => {
                    if interrupted {
                        let killed = crate::runtime::kill_owner(&id);
                        eprintln!("\n[forced exit; {killed} child process group(s) killed]");
                        std::process::exit(130);
                    }
                    interrupted = true;
                    eprintln!("\n[interrupted: stopping turn; Ctrl-C again to force exit]");
                    let _ = crate::lifecycle::global().stop(&id, "cli");
                }
            }
        }
    };
    let sum = r.finish().await;
    if timed_out {
        eprintln!("[timed out; partial transcript kept in session {id}]");
        std::process::exit(EXIT_TIMEOUT);
    }
    if let Err(e) = &res {
        if crate::ctl::classify(e) == crate::ctl::ErrKind::Cancelled {
            if a.json {
                println!(
                    "{}",
                    json!({"session_id": id, "cancelled": true, "text": ""})
                );
            } else {
                eprintln!("[cancelled; partial transcript kept in session {id}]");
            }
            std::process::exit(130);
        }
    }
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
    let needed: Vec<String> = asked.lock().map(|a| a.clone()).unwrap_or_default();
    if !needed.is_empty() {
        eprintln!(
            "[needs a person: approval was required for {} and refused; rerun with --approval auto, or use `dev-team chat --resume {id}`]",
            needed.join(", ")
        );
        std::process::exit(EXIT_NEEDS_PERSON);
    }
    if let (Some(cap), Some(cost)) = (a.budget, sum.stats.as_ref().and_then(|s| s.cost_usd)) {
        if cost > cap {
            eprintln!("[over budget: ${cost:.4} spent, cap ${cap:.4}]");
            std::process::exit(EXIT_BUDGET);
        }
    }
    Ok(id)
}

/// Input seen while a turn ran that the chat loop must still honour afterwards.
#[derive(Default)]
struct BusyState {
    /// Slash commands typed mid-turn, run in order once the turn ends.
    deferred: std::collections::VecDeque<String>,
    /// stdin reached EOF (or closed) during the turn: quit after the deferred lines.
    eof: bool,
}

/// Run a turn while still reading the terminal: Ctrl-C soft-cancels the turn (transcript repaired,
/// owned process groups killed); a second Ctrl-C exits. Lines typed meanwhile steer (`!text`,
/// `/steer text`) or queue (anything else), `/stop` cancels and `/queue` lists the queue.
async fn run_interruptible_turn(
    eng: &Engine,
    id: &str,
    text: &str,
    tx: crate::types::EventTx,
    input: &mut tokio::sync::mpsc::UnboundedReceiver<Option<String>>,
    busy: &mut BusyState,
) -> Result<crate::types::TurnResult> {
    use crate::lifecycle::{global, SendMode, SendOutcome, StopOutcome};
    use crate::repl_input::{classify_busy, BusyInput};
    let turn = eng.run_turn(id, text, tx);
    tokio::pin!(turn);
    let caller = "cli";
    loop {
        tokio::select! {
            r = &mut turn => return r,
            _ = tokio::signal::ctrl_c() => match global().stop(id, caller) {
                StopOutcome::Cancelled => eprintln!("\n[stopping turn; Ctrl-C again to force exit]"),
                StopOutcome::NotRunning => {}
                StopOutcome::AlreadyStopping | StopOutcome::Escalated { .. } => {
                    let killed = crate::runtime::kill_owner(id);
                    eprintln!("\n[forced exit; {killed} child process group(s) killed]");
                    std::process::exit(130);
                }
            },
            l = input.recv(), if !busy.eof => {
                let Some(Some(l)) = l else {
                    // EOF marker or closed channel: remember it so the chat loop ends after this
                    // turn, and stop polling (a closed channel would otherwise spin).
                    busy.eof = true;
                    continue;
                };
                match classify_busy(&l) {
                    BusyInput::Empty => {}
                    BusyInput::Defer(c) => {
                        eprintln!("[{c} will run when the turn ends]");
                        busy.deferred.push_back(c);
                    }
                    BusyInput::Stop => {
                        let _ = global().stop(id, caller);
                        eprintln!("[stopping turn]");
                    }
                    BusyInput::QueueList => {
                        let q = global().queue_list(id);
                        if q.is_empty() { eprintln!("[queue empty]"); }
                        for (i, m) in q.iter().enumerate() { eprintln!("[queue {i}] {}", clip(&m.text, 100)); }
                    }
                    BusyInput::Steer(t) => match global().send(id, &t, SendMode::Steer, None) {
                        // The turn has not registered as running yet (piped input arrives before
                        // the first poll): keep the line for the chat loop instead of dropping it.
                        Ok(SendOutcome::Idle) => {
                            eprintln!("[queued: will run when the turn ends]");
                            busy.deferred.push_back(t);
                        }
                        Ok(_) => eprintln!("[steer sent]"),
                        Err(e) => eprintln!("[steer failed: {e}]"),
                    },
                    BusyInput::Queue(t) => {
                        // message.steer decision (consent-gated): a refusal keeps the queue.
                        let mode = match eng.sessions().meta(id) {
                            Ok(m) => {
                                let g = crate::decide_hooks::gate_for(eng, &m.backend, &m.cwd);
                                crate::decide_hooks::resolve_send_mode(g.as_deref(), id, &t, SendMode::Queue).await
                            }
                            Err(_) => SendMode::Queue,
                        };
                        match global().send(id, &t, mode, None) {
                            Ok(SendOutcome::Queued(n)) => eprintln!("[queued at position {n}]"),
                            Ok(SendOutcome::Steered) => eprintln!("[steer sent (auto)]"),
                            // Not registered as running yet (race with the turn's first poll):
                            // the chat loop runs it next rather than losing it.
                            Ok(SendOutcome::Idle) => {
                                eprintln!("[queued: will run when the turn ends]");
                                busy.deferred.push_back(t);
                            }
                            Err(e) => eprintln!("[queue failed: {e}]"),
                        }
                    }
                }
            }
        }
    }
}

/// Reopen the session `--resume` names, or the latest one here for `--continue`. With
/// `--or-new` a session that cannot be reopened is explained and replaced by a fresh one.
fn pick_chat_session(eng: &Engine, cwd: &Path, a: &ChatArgs) -> Result<SessionMeta> {
    let reopened: Result<Option<SessionMeta>> = if let Some(p) = &a.resume {
        eng.sessions()
            .resolve(p)
            .and_then(|id| eng.sessions().meta(&id))
            .map(Some)
    } else if a.continue_latest {
        eng.sessions().latest_for_cwd(cwd)
    } else {
        Ok(None)
    };
    match reopened {
        Ok(Some(m)) => Ok(m),
        Ok(None) => eng.new_session(a.agent.as_deref(), cwd),
        Err(e) if a.or_new => {
            eprintln!("note: cannot reopen the session ({e:#}); starting a new one");
            eng.new_session(a.agent.as_deref(), cwd)
        }
        Err(e) => Err(e),
    }
}

async fn chat(cfg: Config, cwd: &Path, a: ChatArgs) -> Result<()> {
    if a.list {
        println!(
            "{}",
            crate::cli_extra::render_chat_runs(&crate::cli_extra::load_chat_runs(
                &crate::cli_extra::chat_runs_file()
            ))
        );
        return Ok(());
    }
    let message = match (&a.message, &a.message_file) {
        (Some(m), _) => Some(crate::cli_extra::read_message(m, &mut std::io::stdin())?),
        (None, Some(f)) => {
            Some(std::fs::read_to_string(f).with_context(|| format!("read {}", f.display()))?)
        }
        _ => None,
    };
    if let Some(msg) = message {
        if msg.trim().is_empty() {
            bail!("empty message");
        }
        let meta = pick_chat_session(&engine(cfg.clone(), false), cwd, &a)?;
        let agent = meta.agent.clone();
        let sid = run_cmd(
            cfg,
            cwd,
            RunArgs {
                prompt: vec![msg.clone()],
                agent: None,
                session: Some(meta.id.clone()),
                json: false,
                quiet: false,
                timeout: a.timeout,
                budget: a.budget,
            },
        )
        .await?;
        let _ = crate::cli_extra::record_chat_run(
            &crate::cli_extra::chat_runs_file(),
            &sid,
            cwd,
            &agent,
            &msg,
        );
        return Ok(());
    }
    let eng = engine(cfg, true);
    let mut meta: SessionMeta = pick_chat_session(&eng, cwd, &a)?;
    eprintln!(
        "dev-team chat: agent={} backend={} session={} (/help for commands)",
        meta.agent, meta.backend, meta.id
    );
    if let Some(w) = eng
        .load_agent(cwd, &meta.agent)
        .ok()
        .and_then(|a| a.welcome_message)
        .filter(|w| !w.trim().is_empty())
    {
        eprintln!("{}", w.trim());
    }
    let _ = crate::runs::recover_and_notify(&eng);
    let restored = crate::lifecycle::global().status(&meta.id).restored_queue;
    if restored > 0 {
        eprintln!("restored {restored} queued message(s); they run after your next turn");
    }
    let mut input = crate::repl_input::start();
    let mut last_idle_int: Option<std::time::Instant> = None;
    let mut busy = BusyState::default();
    // A rewritten draft waiting for Enter (`/optimize`, or `[optimizer] before_send`).
    let mut pending_draft: Option<String> = None;
    loop {
        let line = if let Some(l) = busy.deferred.pop_front() {
            Some(l)
        } else if busy.eof {
            None
        } else {
            eprint!("> ");
            let _ = std::io::stderr().flush();
            loop {
                tokio::select! {
                    l = input.recv() => break l.flatten(),
                    _ = tokio::signal::ctrl_c() => {
                        if last_idle_int.map(|t| t.elapsed() < std::time::Duration::from_secs(2)).unwrap_or(false) {
                            eprintln!();
                            return Ok(());
                        }
                        last_idle_int = Some(std::time::Instant::now());
                        eprint!("\n(press Ctrl-C again or /quit to exit)\n> ");
                        let _ = std::io::stderr().flush();
                    }
                }
            }
        };
        let Some(line) = line else {
            break;
        };
        let line = line.trim().to_string();
        let before_send =
            !line.starts_with('/') && crate::optimizer::OptimizerConfig::load().before_send;
        let line = match crate::optimizer::draft_step(&mut pending_draft, &line, before_send) {
            crate::optimizer::DraftStep::Ignore => continue,
            crate::optimizer::DraftStep::Send(t) | crate::optimizer::DraftStep::Command(t) => t,
            crate::optimizer::DraftStep::Optimize(t) => {
                match crate::optimizer::chat_optimize_result(&eng, &meta, &t).await {
                    Ok(r) if r.changed => {
                        eprintln!("{}", r.optimized);
                        eprintln!("(optimized: Enter sends this, type text to send that instead)");
                        pending_draft = Some(r.optimized);
                        continue;
                    }
                    _ => t,
                }
            }
        };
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
                "optimize" => {
                    match crate::optimizer::chat_optimize_result(&eng, &meta, arg).await {
                        Ok(r) => {
                            eprintln!("{}", crate::optimizer::describe(&r));
                            if r.changed {
                                eprintln!(
                                    "(Enter sends the rewrite, or type text to send that instead)"
                                );
                                pending_draft = Some(r.optimized);
                            }
                        }
                        Err(e) => eprintln!("error: {e:#}"),
                    }
                }
                "help" | "?" | "commands" => eprintln!("{}", crate::cmdbar::help_text(arg)),
                "cron" | "schedule" | "schedules" | "lessons" => {
                    if let Some(t) = crate::cmdbar::chat_view(cmd, arg) {
                        eprintln!("{t}");
                    }
                }
                "new" | "clear" => {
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
                    let (hits, _) = crate::filesearch::search_indexed(
                        cwd,
                        arg,
                        crate::filesearch::Kinds::All,
                        crate::filesearch::DEFAULT_LIMIT,
                    );
                    for h in hits {
                        eprintln!("{}", crate::filesearch::describe_hit(&h));
                    }
                }
                other => {
                    if !crate::session_cmds::chat_slash(&eng, &meta, other, arg).await? {
                        eprintln!("{}", crate::cmdbar::unknown_message(other));
                    }
                }
            }
            continue;
        }
        set_title(&eng, &meta.id, &line);
        let sent = expand_prompt(&line, cwd);
        let r = Renderer::spawn(true, true);
        let res =
            run_interruptible_turn(&eng, &meta.id, &sent, r.tx.clone(), &mut input, &mut busy)
                .await;
        let sum = r.finish().await;
        match res {
            Ok(res) => {
                if !sum.printed_text {
                    println!("{}", res.text);
                } else if !sum.ended_with_newline {
                    println!();
                }
                sum.print_footer();
                let _ = crate::cli_extra::record_chat_run(
                    &crate::cli_extra::chat_runs_file(),
                    &meta.id,
                    cwd,
                    &meta.agent,
                    &line,
                );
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
    {
        let (sid, wd) = (meta.id.clone(), cwd.to_path_buf());
        let _ = tokio::task::spawn_blocking(move || {
            crate::hooks::fire_session_event("SessionEnd", &sid, &wd)
        })
        .await;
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
        SessionsCmd::List { folder, tag } => {
            let tag = tag
                .map(|t| crate::store::sessions::clean_tag(&t))
                .transpose()?;
            let folder = folder
                .map(|f| crate::store::sessions::clean_folder(&f))
                .transpose()?
                .flatten();
            for m in eng.sessions().list()? {
                if folder.as_deref().is_some_and(|f| !m.in_folder(f))
                    || tag.as_ref().is_some_and(|t| !m.tags.contains(t))
                {
                    continue;
                }
                println!(
                    "{}\t{}\t{}\t{}\t{}{}",
                    m.id,
                    m.agent,
                    m.backend,
                    m.updated.format("%Y-%m-%d %H:%M"),
                    m.title,
                    match (&m.folder, m.tags.is_empty()) {
                        (None, true) => String::new(),
                        (f, _) =>
                            format!("\t[{}] {}", f.as_deref().unwrap_or("-"), m.tags.join(",")),
                    }
                );
            }
        }
        SessionsCmd::Folder { id, folder } => {
            let id = eng.sessions().resolve(&id)?;
            let f = crate::store::sessions::clean_folder(&folder)?;
            eng.sessions().update_meta(&id, |m| m.folder = f.clone())?;
            println!(
                "{id}: {}",
                f.map(|f| format!("filed under {f}"))
                    .unwrap_or_else(|| "unfiled".into())
            );
        }
        SessionsCmd::Tag { id, action, tag } => {
            let id = eng.sessions().resolve(&id)?;
            let t = crate::store::sessions::clean_tag(&tag)?;
            let add = match action.as_str() {
                "add" => true,
                "rm" | "remove" => false,
                a => bail!("unknown tag action `{a}` (add|rm)"),
            };
            let m = eng.sessions().update_meta(&id, |m| {
                m.tags.retain(|x| *x != t);
                if add && m.tags.len() < 20 {
                    m.tags.push(t.clone());
                }
            })?;
            println!("{id}: tags [{}]", m.tags.join(", "));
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
        SessionsCmd::Summary { id, generate, json } => {
            crate::session_cmds::summary_cmd_json(eng, &id, generate, json).await?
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
            valid_from,
            valid_until,
            key,
            confidence,
        } => {
            let text = text.join(" ");
            if text.trim().is_empty() {
                bail!("empty text");
            }
            if valid_from.is_none()
                && valid_until.is_none()
                && key.is_none()
                && confidence.is_none()
            {
                let e = eng.remember(&kind, &text, tags, cwd, global)?;
                println!("{}", e.id);
            } else {
                let out = eng.memory().add_with(crate::store::memory::AddOpts {
                    kind,
                    text,
                    tags,
                    repo_scope: (!global).then(|| cwd.to_string_lossy().to_string()),
                    valid_from: valid_from
                        .as_deref()
                        .map(crate::memrecall::parse_time)
                        .transpose()?,
                    valid_until: valid_until
                        .as_deref()
                        .map(crate::memrecall::parse_time)
                        .transpose()?,
                    key,
                    confidence,
                })?;
                match (&out.entry, &out.rejected) {
                    (Some(e), _) => {
                        println!("{}", e.id);
                        for old in &out.superseded {
                            eprintln!("superseded {old}");
                        }
                    }
                    (None, Some(why)) => bail!("{why}"),
                    _ => {}
                }
            }
        }
        MemoryCmd::List { store } => crate::memverbs::list(eng.memory(), store.as_deref())?,
        MemoryCmd::Search {
            query,
            layer,
            store,
        } => crate::memverbs::search(
            eng.memory(),
            cwd,
            &query.join(" "),
            layer.as_deref(),
            store.as_deref(),
        )?,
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
        MemoryCmd::Ext(c) => crate::memlayers::run_ext(eng.memory(), c)?,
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
        LessonsCmd::List { limit, offset } => {
            let all = eng.lessons().list()?;
            let total = all.len();
            for l in all
                .into_iter()
                .skip(offset)
                .take(limit.unwrap_or(usize::MAX))
            {
                println!(
                    "{}\t{}\t{}",
                    l.id,
                    l.repo_scope.as_deref().unwrap_or("global"),
                    l.text
                );
            }
            if limit.is_some() {
                eprintln!("({total} lesson(s) total, offset {offset})");
            }
        }
        LessonsCmd::Sweep { .. } => unreachable!("handled in run()"),
        LessonsCmd::Rm { id } => {
            if !eng.lessons().remove(&id)? {
                bail!("no lesson {id}");
            }
            println!("removed {id}");
        }
        LessonsCmd::Update { id, text, apply } => {
            match eng
                .lessons()
                .update(&id, text.as_deref(), apply.as_deref())?
            {
                Some(l) => println!(
                    "updated {} (apply: {})",
                    l.id,
                    l.apply.as_deref().unwrap_or("always")
                ),
                None => bail!("no lesson {id}"),
            }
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
        AgentsCmd::Validate {
            target,
            print_schema,
            allow_unknown_fields,
        } => {
            let code = crate::cli_extra::validate_agents(
                cwd,
                target.as_deref(),
                print_schema,
                allow_unknown_fields,
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        AgentsCmd::Create {
            name,
            description,
            prompt,
            tools,
            md,
            project,
        } => {
            let dir = if project {
                cwd.join(".dev-team").join("agents")
            } else {
                crate::paths::agents_dir()
            };
            let p = crate::agent_spec::create(
                &dir,
                &crate::agent_spec::NewAgent {
                    name: &name,
                    description: &description,
                    prompt: &prompt,
                    tools: (!tools.is_empty()).then_some(tools),
                    markdown: md,
                },
            )?;
            println!("created {}", p.display());
        }
        AgentsCmd::Edit { name, path } => {
            let p = crate::agent_spec::find_file(&crate::agents::agent_dirs(cwd), &name)?;
            if path {
                println!("{}", p.display());
            } else {
                let ed = std::env::var("VISUAL")
                    .or_else(|_| std::env::var("EDITOR"))
                    .unwrap_or_else(|_| "vi".into());
                let st = std::process::Command::new(&ed).arg(&p).status()?;
                if !st.success() {
                    bail!("{ed} exited with {st}");
                }
            }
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
    let cmd_kind = match &cmd {
        CronCmd::Ack { .. } => "ack",
        _ => "",
    };
    let store = crate::delivery::wire_cron(CronStore::default_location());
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
            name,
            header,
            notify_only,
            strict,
            new_chat_per_run,
            silent,
            hide_in_chat,
            deliver,
            approval,
            probe,
            folder,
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
                name,
                header,
                notify_only,
                strict_schedule: strict,
                persistent_session: Some(!new_chat_per_run),
                deliver,
                silent,
                hide_in_chat,
                approval_mode: approval,
                probe,
            })?;
            let job = match folder.filter(|f| !f.trim().is_empty()) {
                Some(f) => store.update_job(
                    &job.id,
                    crate::cron::JobPatch {
                        folder_id: Some(f),
                        ..Default::default()
                    },
                )?,
                None => job,
            };
            if job.parsed_schedule().is_ok_and(|s| s.never_fires()) {
                eprintln!("warning: schedule never fires");
            }
            println!("{}", job.id);
            eprintln!("next: {}", job.next_in_zone());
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
            name,
            header,
            notify_only,
            strict,
            persistent,
            silent,
            hide_in_chat,
            deliver,
            approval,
            probe,
            agent,
            command,
            folder,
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
                    name,
                    header,
                    notify_only,
                    strict_schedule: strict,
                    persistent_session: persistent,
                    deliver,
                    silent,
                    hide_in_chat,
                    approval_mode: approval,
                    probe,
                    agent,
                    command,
                    cwd: None,
                    folder_id: folder,
                },
            )?;
            println!("updated {} (next: {})", j.id, j.next_in_zone());
        }
        CronCmd::History {
            id,
            limit,
            hide_idle,
        } => {
            for r in store
                .history(id.as_deref(), usize::MAX)?
                .into_iter()
                .rev()
                .filter(|r| !(hide_idle && r.idle))
                .take(limit)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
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
        CronCmd::List { folder } => {
            for j in store.list()?.into_iter().filter(|j| {
                folder
                    .as_ref()
                    .is_none_or(|f| j.folder_id.as_deref() == Some(f.as_str()))
            }) {
                println!(
                    "{}\t{}\t{}\t{}\tnext={}\tlast={}",
                    j.label(),
                    if j.auto_paused {
                        "auto-paused"
                    } else if j.enabled {
                        "on"
                    } else {
                        "off"
                    },
                    j.schedule,
                    j.command.clone().unwrap_or_else(|| clip(&j.prompt, 40)),
                    j.next_in_zone(),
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
        CronCmd::Ack { id } | CronCmd::Unack { id } => {
            let ack = matches!(cmd_kind, "ack");
            if !store.set_acked(&id, ack)? {
                bail!("no such job {id}");
            }
            println!(
                "{} {id}",
                if ack {
                    "acknowledged"
                } else {
                    "unacknowledged"
                }
            );
        }
        CronCmd::Run { id } | CronCmd::Trigger { id } => {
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
    use crate::taskrunner::Control;
    // `refine` is one tool-less model call; it needs the engine, not the runner.
    let cmd = match cmd {
        TaskCmd::Refine {
            text,
            output,
            agent,
        } => {
            let text = if text == "-" { read_stdin()? } else { text };
            let backend = cfg.backend.clone();
            let spec =
                crate::task_refine::refine(&engine(cfg, false), &backend, cwd, &text, None).await?;
            let md = crate::task_refine::render(&spec, agent.as_deref());
            match output {
                Some(p) => {
                    std::fs::write(&p, &md)?;
                    eprintln!(
                        "wrote {} (edit it, then `dev-team task run {}`)",
                        p.display(),
                        p.display()
                    );
                }
                None => print!("{md}"),
            }
            return Ok(());
        }
        other => other,
    };
    let runner = runner_for(cfg, cwd);
    let cancel = crate::ctl::CancelToken::new();
    let mut tr = TaskRunner::default_location(runner)
        .with_progress(|m| eprintln!("[task] {m}"))
        .with_cancel(cancel.clone())
        .with_notify(crate::task_cmd::notifier());
    // Runs whose driver died (crash, kill) settle before anything else looks at them.
    for id in tr.settle_stale().unwrap_or_default() {
        eprintln!("[task] settled interrupted run {id}");
    }
    let dir = crate::paths::tasks_dir();
    let gate = |yes: bool| -> crate::taskrunner::ApprovalFn {
        use std::io::IsTerminal;
        if yes {
            crate::task_cmd::approve_all()
        } else if std::io::stdin().is_terminal() {
            crate::task_cmd::tty_approval()
        } else {
            crate::taskrunner::file_approval(
                crate::paths::tasks_dir(),
                Duration::from_secs(600),
                Arc::new(|m| eprintln!("[task] {m}")),
            )
        }
    };
    let on_ctrl_c = |c: crate::ctl::CancelToken| {
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            c.cancel();
        });
    };
    match cmd {
        TaskCmd::Run {
            file,
            goal,
            agent,
            validate,
            no_test,
            timeout,
            yes,
        } => {
            tr = tr
                .with_no_test(no_test)
                .with_step_timeout(timeout.map(Duration::from_secs))
                .with_approval(gate(yes));
            on_ctrl_c(cancel);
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
        TaskCmd::Resume {
            id,
            fresh,
            no_test,
            timeout,
            yes,
        } => {
            tr = tr
                .with_no_test(no_test)
                .with_step_timeout(timeout.map(Duration::from_secs))
                .with_approval(gate(yes));
            on_ctrl_c(cancel);
            let st = tr.resume_with(&id, fresh).await?;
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
        TaskCmd::List => {
            let all = tr.list()?;
            for st in &all {
                println!(
                    "{}\t{:?}\t{}\t{}",
                    st.id,
                    st.status,
                    st.updated.format("%Y-%m-%d %H:%M"),
                    clip(st.spec.title.as_deref().unwrap_or(&st.spec.goal), 60)
                );
            }
            for (id, n, title) in crate::taskrunner::pending_approvals(&dir) {
                println!("awaiting approval: {id} step {n} '{title}'");
            }
            if all.is_empty() {
                println!("no tasks");
            }
        }
        TaskCmd::Cancel { id } => {
            let st = tr.request(&id, Control::Cancel)?;
            println!("{}", st.summary());
        }
        TaskCmd::Pause { id } => {
            let st = tr.request(&id, Control::Pause)?;
            println!("{}", st.summary());
        }
        TaskCmd::Refine { .. } => unreachable!("handled above"),
        TaskCmd::Approve { id, step } => {
            let id = tr.status(&id)?.id;
            crate::taskrunner::decide_approval(&dir, &id, step, true)?;
            println!("approved {id} step {step}");
        }
        TaskCmd::Deny { id, step } => {
            let id = tr.status(&id)?.id;
            crate::taskrunner::decide_approval(&dir, &id, step, false)?;
            println!("denied {id} step {step}");
        }
    }
    Ok(())
}

async fn gateway(cfg: Config, cwd: &Path, tick: u64, listen: Option<String>) -> Result<()> {
    // Make Live: a staged checkout's binary replaces this process before anything starts.
    crate::devfleet::maybe_reexec();
    let _pid = crate::ops::PidGuard::acquire()?;
    let http_cfg = cfg.clone();
    let hb_engine = engine(cfg.clone(), false);
    let n = crate::runs::recover_and_notify(&hb_engine);
    if n > 0 {
        eprintln!("dev-team gateway: {n} interrupted subagent run(s) reported to their parents");
    }
    let runner = runner_for(cfg, cwd);
    // Task runs whose driver died with the last gateway settle now (running -> paused, ...).
    match TaskRunner::default_location(runner.clone()).settle_stale() {
        Ok(ids) if !ids.is_empty() => {
            eprintln!(
                "dev-team gateway: settled {} interrupted task run(s)",
                ids.len()
            )
        }
        _ => {}
    }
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
    let mut gw_handle: Option<Arc<crate::httpgw::Gateway>> = None;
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
        let _ = crate::gwctl::write_gateway_record(&crate::paths::home(), &bound.to_string(), tick);
        gw_handle = Some(gw.clone());
        if !crate::httpgw::is_loopback_addr(addr) {
            eprintln!("warning: listening on a non-loopback address over plain HTTP; put TLS in front of it");
        }
    }
    // Centrally distributed policy: refresh on a loop; a new document swaps in live.
    if let Some(d) = crate::governance::boot().distribution() {
        let secs = d.refresh_secs;
        let mut stop = stop_rx.clone();
        tokio::spawn(async move {
            loop {
                match crate::governance::boot().refresh_distribution(false).await {
                    Ok(Some(crate::policy_dist::FetchOutcome::Updated { .. })) => {
                        eprintln!("dev-team gateway: central policy updated")
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("dev-team gateway: central policy refresh failed: {e:#}"),
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(secs)) => {}
                    _ = stop.changed() => break,
                }
            }
        });
    }
    // Unattended side services share the scheduler's stop signal.
    let hb_cfg = crate::heartbeat::HeartbeatSettings::from_env(cwd);
    let heartbeat = crate::heartbeat::Heartbeat::new(
        runner.clone(),
        Arc::new(crate::heartbeat::RoutingSink::real()),
        hb_cfg,
    );
    // Unattended upkeep: consolidation each beat, lesson sweep, index rebuild, retention, backup.
    // Knowledge: periodic folder re-sync, extraction backfill and duplicate sweeps.
    {
        let kw_engine = hb_engine.clone();
        tokio::spawn(crate::knowledge::watcher::run_loop(
            move || crate::knowledge::watcher::library_for(&kw_engine),
            stop_rx.clone(),
        ));
    }
    let heartbeat = crate::maintenance::register(heartbeat, hb_engine);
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
    let res = crate::cron::run_scheduler(
        crate::delivery::wire_cron(CronStore::default_location()),
        runner,
        Duration::from_secs(tick.max(1)),
        stop_rx,
    )
    .await;
    // Leave a record of the chats this stop cut, for `dev-team resume`.
    let cut = gw_handle
        .as_ref()
        .map(|g| g.active_sessions())
        .unwrap_or_default();
    let _ = crate::gwctl::write_last_stop(&crate::paths::home(), &cut);
    crate::gwctl::clear_gateway_record(&crate::paths::home());
    res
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
    if crate::sandbox::default_tier() == crate::sandbox::Tier::Off && !cfg!(test) {
        v.push(chk(
            Level::Warn,
            "sandbox",
            "no OS sandbox backend (sandbox-exec/bwrap); commands run unconfined, with credential env vars scrubbed",
        ));
    }
    v
}

async fn doctor(cfg: &Config, offline: bool, bundle: Option<Option<PathBuf>>) -> Result<()> {
    use crate::doctor_extra::Lv;
    let env = |k: &str| std::env::var(k).ok();
    let checks = doctor_checks(cfg, offline, &env).await;
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut rows: Vec<(Lv, String, String, Option<String>)> = checks
        .iter()
        .map(|c| {
            let l = match c.level {
                Level::Ok => Lv::Ok,
                Level::Warn => Lv::Warn,
                Level::Fail => Lv::Fail,
            };
            (l, c.name.clone(), c.detail.clone(), None)
        })
        .collect();
    rows.extend(
        crate::doctor_extra::collect(cfg, &cwd, &env)
            .into_iter()
            .map(|r| (r.level, r.name, r.detail, r.fix)),
    );
    rows.extend(
        crate::doctor_creds::collect(&env)
            .into_iter()
            .map(|r| (r.level, r.name, r.detail, r.fix)),
    );
    let mut failed = false;
    let mut text = String::new();
    for (l, name, detail, _) in &rows {
        let tag = match l {
            Lv::Ok => "ok",
            Lv::Warn => "warn",
            Lv::Fail => {
                failed = true;
                "fail"
            }
        };
        let line = format!("[{tag:<4}] {name}: {detail}");
        println!("{line}");
        text.push_str(&line);
        text.push('\n');
    }
    let fixes = crate::doctor_extra::fix_lines(&rows);
    if !fixes.is_empty() {
        println!("\nFix these issues:");
        for l in &fixes {
            println!("{l}");
        }
    }
    if let Some(dest) = bundle {
        let out = dest.unwrap_or_else(|| {
            PathBuf::from(format!(
                "dev-team-doctor-{}.zip",
                chrono::Utc::now().format("%Y%m%d-%H%M%S")
            ))
        });
        let p = crate::doctor_extra::write_bundle(&out, &text)?;
        println!("wrote redacted diagnostics bundle {}", p.display());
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
    // No `claude` CLI to drive: the Bedrock backend is the one that can work.
    if cfg.backend == "claude"
        && std::process::Command::new(&cfg.claude_bin)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_err()
    {
        println!(
            "note: `{}` not found; defaulting the backend to bedrock",
            cfg.claude_bin
        );
        cfg.backend = "bedrock".into();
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
