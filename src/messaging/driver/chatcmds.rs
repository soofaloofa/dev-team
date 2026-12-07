//! The rest of the chat command surface: `/compact`, `/agent`, `/ping`, `/session(s)` + `/resume`,
//! `/cron`, `/task`, `/dashboard`, and the Slack owner commands `!channel`, `!ta`, `!project` and
//! `!trust`, plus the Slack keyword forms (`status`, `ping`, `sessions`, `cron list`, `task run`).
//!
//! [`COMMAND_SPEC`] is the single table behind `/help` and Telegram's `setMyCommands` menu.
use super::ext::one_line;
use super::*;
use crate::cron::{AgentRunner, CronStore};
use crate::taskrunner::{Control, TaskRunner, TaskSpec};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Most buttons a picker shows.
const MAX_PICK: usize = 24;
const DEFAULT_DASH_SECS: i64 = 900;

pub struct CmdSpec {
    pub name: &'static str,
    pub args: &'static str,
    pub desc: &'static str,
    pub aliases: &'static [&'static str],
    /// Listed in Telegram's bot menu.
    pub menu: bool,
    /// Only meaningful on Slack (owner channel controls).
    pub slack_only: bool,
}

const fn c(
    name: &'static str,
    args: &'static str,
    desc: &'static str,
    aliases: &'static [&'static str],
    menu: bool,
    slack_only: bool,
) -> CmdSpec {
    CmdSpec {
        name,
        args,
        desc,
        aliases,
        menu,
        slack_only,
    }
}

pub const COMMAND_SPEC: &[CmdSpec] = &[
    c(
        "new",
        "",
        "Start a fresh conversation",
        &["reset", "start"],
        true,
        false,
    ),
    c(
        "stop",
        "",
        "Cancel the running turn",
        &["cancel"],
        true,
        false,
    ),
    c(
        "compact",
        "[instructions]",
        "Compact this conversation's history now",
        &[],
        true,
        false,
    ),
    c(
        "status",
        "",
        "Show session, agent and approval state",
        &[],
        true,
        false,
    ),
    c(
        "ping",
        "",
        "Check the gateway is alive (never reaches the model)",
        &[],
        true,
        false,
    ),
    c(
        "agent",
        "[name]",
        "Pick an agent; opens a fresh conversation",
        &["agents"],
        true,
        false,
    ),
    c(
        "sessions",
        "[words]",
        "Recent or searched sessions to resume (DM only)",
        &["session"],
        true,
        false,
    ),
    c(
        "model",
        "[name|default]",
        "Show or set this chat's model (owner)",
        &[],
        true,
        false,
    ),
    c(
        "title",
        "[text]",
        "Show or set the conversation title",
        &[],
        true,
        false,
    ),
    c(
        "queue",
        "<message>",
        "Hold one message until the running turn ends",
        &[],
        false,
        false,
    ),
    c(
        "steer",
        "<message>",
        "Fold one message into the running turn",
        &[],
        false,
        false,
    ),
    c(
        "side",
        "<question>",
        "Ask a side question without touching the conversation",
        &["btw"],
        true,
        false,
    ),
    c(
        "link",
        "<session>",
        "Bind this chat to an existing session (owner)",
        &[],
        false,
        false,
    ),
    c(
        "unlink",
        "",
        "Go back to this chat's own session (owner)",
        &[],
        false,
        false,
    ),
    c(
        "yolo",
        "[on|off]",
        "Auto-approve tool calls in this chat (owner)",
        &[],
        false,
        false,
    ),
    c(
        "temporary",
        "",
        "Blank-slate chat: no memory, nothing kept",
        &[],
        false,
        false,
    ),
    c(
        "incognito",
        "",
        "Memory read-only; transcript discarded on /new",
        &[],
        false,
        false,
    ),
    c(
        "cron",
        "list|pause|resume|remove <id>|all",
        "Manage scheduled jobs (changes: owner)",
        &[],
        true,
        false,
    ),
    c(
        "task",
        "run <spec>|status|cancel",
        "Run or inspect a task (run/cancel: owner)",
        &[],
        true,
        false,
    ),
    c(
        "dashboard",
        "[<N>h|<N>m]",
        "Mint a dashboard login link (owner, DM only)",
        &[],
        true,
        false,
    ),
    c("help", "", "List commands", &[], true, false),
    c(
        "channel",
        "<always|mention|observe|review|off> | agent <name>",
        "Set how this channel is answered (owner)",
        &[],
        false,
        true,
    ),
    c(
        "ta",
        "<agent>",
        "Set the agent for this thread (owner)",
        &[],
        false,
        true,
    ),
    c(
        "project",
        "<path>|clear",
        "Set the working directory for this chat (owner)",
        &[],
        false,
        true,
    ),
    c(
        "trust",
        "",
        "Auto-approve tool calls here for an hour (owner)",
        &[],
        false,
        true,
    ),
];

/// Telegram's bot menu: (command, description) from [`COMMAND_SPEC`].
pub fn telegram_menu() -> Vec<(String, String)> {
    COMMAND_SPEC
        .iter()
        .filter(|s| s.menu && !s.slack_only)
        .take(100)
        .map(|s| {
            let d: String = if s.args.is_empty() {
                s.desc.to_string()
            } else {
                format!("{} ({})", s.desc, s.args)
            };
            (s.name.to_string(), d.chars().take(250).collect())
        })
        .collect()
}

pub fn help_text(transport: &str) -> String {
    let slack = transport == "slack";
    let p = if slack { "!" } else { "/" };
    let mut s = String::from("Commands:\n");
    for c in COMMAND_SPEC.iter().filter(|c| slack || !c.slack_only) {
        s.push_str(&format!("{p}{}", c.name));
        if !c.args.is_empty() {
            s.push_str(&format!(" {}", c.args));
        }
        s.push_str(&format!(" - {}\n", c.desc));
    }
    s.push_str(
        "`spawn <task>` / `bg <task>` starts a background run (`spawn list`, `spawn status [id]`, `spawn cancel <id>`).\n",
    );
    if slack {
        s.push_str("Plain words also work here: `status`, `ping`, `sessions`, `cron list`, `task run <spec>`.\n");
    }
    s.push_str(
        "Answer approval prompts with the buttons or `approve <n>` / `deny <n>` / `trust <n>`.",
    );
    s
}

// ---------------------------------------------------------------------------------------------
// per-channel activation

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChanMode {
    /// Answer every message.
    Always,
    /// Answer mentions and followed threads.
    Mention,
    /// Record everything with the deep history window; answer only a direct mention.
    Observe,
    /// Like `observe`, and the answer is a read-only review (write tools blocked).
    Review,
    /// Ignore the channel (the owner's `!channel` still works).
    Off,
}

impl ChanMode {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "always" => Self::Always,
            "mention" => Self::Mention,
            "observe" => Self::Observe,
            "review" => Self::Review,
            "off" => Self::Off,
            _ => return None,
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Mention => "mention",
            Self::Observe => "observe",
            Self::Review => "review",
            Self::Off => "off",
        }
    }
}

const REVIEW_BLOCKED: &[&str] = &["write_file", "edit_file", "bash"];

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    #[serde(default)]
    agents: HashMap<String, String>,
    #[serde(default)]
    modes: HashMap<String, ChanMode>,
    #[serde(default)]
    projects: HashMap<String, PathBuf>,
}

#[derive(Default)]
pub(super) struct Extra {
    path: Option<PathBuf>,
    /// Chat key (thread-level or channel-level) -> agent.
    agents: HashMap<String, String>,
    /// `transport:channel` -> activation mode.
    modes: HashMap<String, ChanMode>,
    projects: HashMap<String, PathBuf>,
    cron: Option<CronStore>,
    tasks_dir: Option<PathBuf>,
    home: Option<PathBuf>,
    task_cancels: HashMap<String, Vec<CancelToken>>,
}

impl Extra {
    pub(super) fn load(state_path: Option<&Path>) -> Self {
        let path = state_path.map(|p| p.with_file_name("chat-prefs.json"));
        let saved: Saved = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            path,
            agents: saved.agents,
            modes: saved.modes,
            projects: saved.projects,
            ..Default::default()
        }
    }
    fn save(&self) {
        let Some(p) = &self.path else { return };
        let s = Saved {
            agents: self.agents.clone(),
            modes: self.modes.clone(),
            projects: self.projects.clone(),
        };
        if let Ok(b) = serde_json::to_vec(&s) {
            let _ = crate::store::atomic_write(p, &b);
        }
    }
}

fn chan_key(chat: &ChatRef) -> String {
    format!("{}:{}", chat.transport, chat.channel)
}

fn chat_keys(chat: &ChatRef) -> [String; 2] {
    [chat.key(), chan_key(chat)]
}

fn ago(t: chrono::DateTime<chrono::Utc>) -> String {
    let s = (chrono::Utc::now() - t).num_seconds().max(0);
    match s {
        0..=89 => format!("{s}s ago"),
        90..=5399 => format!("{}m ago", s / 60),
        5400..=172_799 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86_400),
    }
}

/// `<N>h` or `<N>m` -> seconds.
pub fn parse_ttl(arg: &str) -> Option<i64> {
    let a = arg.trim().to_ascii_lowercase();
    if a.is_empty() {
        return Some(DEFAULT_DASH_SECS);
    }
    let (n, unit) = a.split_at(a.len().checked_sub(1)?);
    let n: i64 = n.parse().ok().filter(|n| *n > 0)?;
    match unit {
        "h" => n.checked_mul(3600),
        "m" => n.checked_mul(60),
        _ => None,
    }
}

/// The handled command word and its argument, for a prefixed command or (Slack) a keyword form.
fn parse_chat_command(transport: &str, text: &str) -> Option<(String, String)> {
    const WORDS: &[&str] = &[
        "ping",
        "compact",
        "agent",
        "agents",
        "session",
        "sessions",
        "resume",
        "cron",
        "task",
        "dashboard",
        "channel",
        "ta",
        "project",
        "trust",
    ];
    let t = text.trim();
    let first = t.split_whitespace().next()?;
    let rest = t[first.len()..].trim().to_string();
    if let Some(body) = first.strip_prefix('/').or_else(|| first.strip_prefix('!')) {
        let w = body.split('@').next().unwrap_or(body).to_ascii_lowercase();
        return WORDS.contains(&w.as_str()).then_some((w, rest));
    }
    if transport != "slack" {
        return None;
    }
    let w = first.to_ascii_lowercase();
    let sub = rest
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match w.as_str() {
        "ping" | "status" | "sessions" if rest.is_empty() => Some((w, rest)),
        "cron" if ["list", "pause", "resume", "remove"].contains(&sub.as_str()) => Some((w, rest)),
        "task" if ["run", "status", "cancel"].contains(&sub.as_str()) => Some((w, rest)),
        _ => None,
    }
}

struct NoRunner;
#[async_trait]
impl AgentRunner for NoRunner {
    async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
        Err(anyhow!("tasks cannot be started from here"))
    }
}

impl Driver {
    // ------------------------------------------------------------------ wiring (and tests)

    /// Cron store `/cron` manages (default: the home's `cron.json`).
    pub fn set_cron_store(&self, s: CronStore) {
        self.x.lock().unwrap().cron = Some(s);
    }
    pub fn set_tasks_dir(&self, d: PathBuf) {
        self.x.lock().unwrap().tasks_dir = Some(d);
    }
    /// Home directory `/dashboard` mints a login link for.
    pub fn set_home(&self, h: PathBuf) {
        self.x.lock().unwrap().home = Some(h);
    }

    pub(super) fn chan_mode(&self, chat: &ChatRef) -> Option<ChanMode> {
        self.x.lock().unwrap().modes.get(&chan_key(chat)).copied()
    }
    pub(super) fn agent_override(&self, chat: &ChatRef) -> Option<String> {
        let x = self.x.lock().unwrap();
        chat_keys(chat)
            .iter()
            .find_map(|k| x.agents.get(k).cloned())
    }
    pub(super) fn project_for(&self, chat: &ChatRef) -> Option<PathBuf> {
        let x = self.x.lock().unwrap();
        chat_keys(chat)
            .iter()
            .find_map(|k| x.projects.get(k).cloned())
    }

    /// An owner's Slack control command is honoured in a group without a mention.
    pub(super) fn is_admin_cmd(&self, m: &InboundMessage, text: &str) -> bool {
        if m.chat.transport != "slack" || !self.is_owner(m) {
            return false;
        }
        let first = text
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        matches!(first.as_str(), "!channel" | "!ta" | "!project" | "!trust")
    }

    fn cron_store(&self) -> CronStore {
        self.x
            .lock()
            .unwrap()
            .cron
            .clone()
            .unwrap_or_else(CronStore::default_location)
    }

    fn busy(&self, chat: &ChatRef) -> bool {
        self.state
            .lock()
            .unwrap()
            .inflight
            .contains_key(&chat.key())
    }

    /// `/new` semantics without the reply: cancel, rotate the session, shed per-chat state.
    fn fresh_conversation(&self, chat: &ChatRef) -> u64 {
        if let Some(c) = self.state.lock().unwrap().inflight.get(&chat.key()) {
            c.cancel();
        }
        self.approver.revoke_trust(chat);
        let old = self.session_id(chat);
        let g = self.bump_generation(chat);
        self.reset_chat(chat, &old);
        g
    }

    fn single_user_dm(&self, m: &InboundMessage) -> Result<(), String> {
        if !m.is_direct {
            return Err("Sessions can only be browsed and resumed in a direct message.".into());
        }
        let n = self
            .cfg
            .policy(&m.chat.transport)
            .map(|p| p.allow.len())
            .unwrap_or(0);
        if n > 1 {
            return Err(
                "Refused: more than one user is allowed on this bot, and sessions are not shared between them."
                    .into(),
            );
        }
        Ok(())
    }

    async fn send_picker(&self, chat: &ChatRef, text: &str, choices: &[Choice]) {
        let Some(t) = self.transport(&chat.transport) else {
            return;
        };
        if let Err(e) = t.send_choices(chat, text, choices).await {
            tracing::warn!("{}: picker send failed: {e:#}", chat.transport);
        }
    }

    // ------------------------------------------------------------------ dispatch

    /// Run a chat command from this module. True when `text` was one (the reply is already sent).
    pub(super) async fn chat_command(self: &Arc<Self>, m: &InboundMessage, text: &str) -> bool {
        let Some((cmd, rest)) = parse_chat_command(&m.chat.transport, text) else {
            return false;
        };
        let chat = &m.chat;
        let slack = chat.transport == "slack";
        let reply: Option<String> = match cmd.as_str() {
            "ping" => Some("pong".to_string()),
            "status" => self.command(m, "/status").await,
            "compact" => Some(self.cmd_compact(chat, &rest).await),
            "agent" | "agents" => self.cmd_agent(m, &rest).await,
            "session" | "sessions" => self.cmd_sessions(m, &rest).await,
            "resume" => Some(self.cmd_resume(m, &rest)),
            "cron" => Some(self.cmd_cron(m, &rest)),
            "task" => Some(self.cmd_task(m, &rest).await),
            "dashboard" => {
                // The sign-in link is a credential: it must reach the owner unredacted.
                let r = self.cmd_dashboard(m, &rest);
                if let Some(t) = self.transport(&chat.transport) {
                    if let Err(e) = t.send(chat, &r).await {
                        tracing::warn!("{}: send failed: {e:#}", chat.transport);
                    }
                }
                None
            }
            "channel" if slack => Some(self.cmd_channel(m, &rest).await),
            "ta" if slack => Some(self.cmd_ta(m, &rest)),
            "project" if slack => Some(self.cmd_project(m, &rest)),
            "trust" if slack => Some(self.cmd_trust(m)),
            // Slack-only commands elsewhere are ordinary text.
            "channel" | "ta" | "project" | "trust" => return false,
            _ => return false,
        };
        if let Some(r) = reply {
            self.say(chat, &r).await;
        }
        true
    }

    // ------------------------------------------------------------------ commands

    async fn cmd_compact(&self, chat: &ChatRef, rest: &str) -> String {
        let sid = self.session_id(chat);
        if !self.runner.session_exists(&sid) {
            return "Nothing to compact yet; send a message first.".into();
        }
        if self.busy(chat) {
            return "A turn is running. /stop it or wait, then /compact.".into();
        }
        let instr = Some(rest.trim()).filter(|s| !s.is_empty());
        let timeout = Duration::from_secs(self.cfg.turn_timeout_secs.max(1));
        match tokio::time::timeout(timeout, self.runner.compact(&sid, instr)).await {
            Ok(Ok(Some((a, b)))) => format!(
                "Compacted the conversation: {a} messages -> {b}.{}",
                if instr.is_some() {
                    " (Custom instructions are not applied by this backend; the default summary was used.)"
                } else {
                    ""
                }
            ),
            Ok(Ok(None)) => "Nothing to compact; the conversation is already short.".into(),
            Ok(Err(e)) => format!("Compaction failed: {e:#}"),
            Err(_) => "Compaction timed out.".into(),
        }
    }

    async fn cmd_agent(self: &Arc<Self>, m: &InboundMessage, rest: &str) -> Option<String> {
        let chat = &m.chat;
        let list = self.runner.agents();
        let rest = rest.trim();
        if rest.is_empty() {
            if list.is_empty() {
                return Some("No agents are available.".into());
            }
            let cur = self
                .agent_override(chat)
                .unwrap_or_else(|| self.cfg.agent.clone());
            let shown = list.len().min(MAX_PICK);
            let choices: Vec<Choice> = list
                .iter()
                .take(MAX_PICK)
                .map(|(n, d)| Choice {
                    label: if d.trim().is_empty() {
                        n.clone()
                    } else {
                        format!("{n} - {}", one_line(d, 40))
                    },
                    command: format!("/agent {n}"),
                })
                .collect();
            let mut text = format!("Current agent: {cur}. Pick one (opens a fresh conversation):");
            if list.len() > shown {
                text.push_str(&format!(
                    "\n({} more; use /agent <name>)",
                    list.len() - shown
                ));
            }
            self.send_picker(chat, &text, &choices).await;
            return None;
        }
        if !m.is_direct && !self.is_owner(m) {
            return Some("Only the channel owner can switch the agent here.".into());
        }
        let name = rest.split_whitespace().next().unwrap_or("");
        if !list.iter().any(|(n, _)| n == name) {
            return Some(format!("No agent named {name}. /agent lists them."));
        }
        self.set_agent(chat, name);
        let g = self.fresh_conversation(chat);
        self.audit("agent", chat, &m.sender, name);
        Some(format!(
            "Agent set to {name}; started a fresh conversation (generation {g})."
        ))
    }

    fn set_agent(&self, chat: &ChatRef, name: &str) {
        let mut x = self.x.lock().unwrap();
        x.agents.insert(chat.key(), name.to_string());
        x.save();
    }

    async fn cmd_sessions(&self, m: &InboundMessage, rest: &str) -> Option<String> {
        if let Err(e) = self.single_user_dm(m) {
            return Some(e);
        }
        let limit = self.cfg.sessions_limit(&m.chat.transport);
        let found = self.runner.recent_sessions(rest.trim(), limit);
        if found.is_empty() {
            return Some(if rest.trim().is_empty() {
                "No sessions yet.".into()
            } else {
                format!("No sessions match \"{}\".", one_line(rest, 60))
            });
        }
        let choices: Vec<Choice> = found
            .iter()
            .take(limit)
            .map(|s| Choice {
                label: format!(
                    "{} ({}, {})",
                    one_line(
                        if s.title.trim().is_empty() {
                            &s.id
                        } else {
                            &s.title
                        },
                        40
                    ),
                    s.agent,
                    ago(s.updated)
                ),
                command: format!("/resume {}", s.id),
            })
            .collect();
        let text = if rest.trim().is_empty() {
            "Recent sessions (pick one to resume):".to_string()
        } else {
            format!("Sessions matching \"{}\":", one_line(rest, 60))
        };
        self.send_picker(&m.chat, &text, &choices).await;
        None
    }

    fn cmd_resume(&self, m: &InboundMessage, rest: &str) -> String {
        if let Err(e) = self.single_user_dm(m) {
            return e;
        }
        if !self.is_owner(m) {
            return "Only the channel owner can resume a session.".into();
        }
        let target = rest.trim();
        let valid = !target.is_empty()
            && target.len() <= 80
            && target
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        if !valid {
            return "Usage: /resume <session-id> (see /sessions).".into();
        }
        if !self.runner.session_exists(target) {
            return format!("No session named {target}.");
        }
        self.state
            .lock()
            .unwrap()
            .ext
            .links
            .insert(m.chat.key(), target.to_string());
        self.save_prefs();
        self.audit("resume", &m.chat, &m.sender, target);
        format!("Resumed session {target}. /unlink goes back to this chat's own session.")
    }

    fn cmd_cron(&self, m: &InboundMessage, rest: &str) -> String {
        let store = self.cron_store();
        let mut it = rest.split_whitespace();
        let sub = it.next().unwrap_or("list").to_ascii_lowercase();
        let arg = it.next().unwrap_or("");
        match sub.as_str() {
            "list" | "ls" => match store.list() {
                Ok(jobs) if jobs.is_empty() => "No cron jobs.".into(),
                Ok(jobs) => jobs
                    .iter()
                    .map(|j| {
                        format!(
                            "{} [{}] {} - next {}",
                            j.id,
                            if j.auto_paused {
                                "auto-paused"
                            } else if j.enabled {
                                "on"
                            } else {
                                "paused"
                            },
                            one_line(&format!("{} ({})", j.label(), j.schedule), 70),
                            j.next_in_zone()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(e) => format!("Could not read the cron jobs: {e:#}"),
            },
            "pause" | "resume" | "remove" | "rm" => {
                if !self.is_owner(m) {
                    return "Only the channel owner can change cron jobs.".into();
                }
                if arg.is_empty() {
                    return format!("Usage: /cron {sub} <id>|all");
                }
                let jobs = match store.list() {
                    Ok(j) => j,
                    Err(e) => return format!("Could not read the cron jobs: {e:#}"),
                };
                let ids: Vec<String> = if arg.eq_ignore_ascii_case("all") {
                    jobs.iter().map(|j| j.id.clone()).collect()
                } else {
                    vec![arg.to_string()]
                };
                let mut done = 0;
                for id in &ids {
                    let r = match sub.as_str() {
                        "pause" => store.set_enabled(id, false),
                        "resume" => store.set_enabled(id, true),
                        _ => store.remove(id),
                    };
                    match r {
                        Ok(true) => done += 1,
                        Ok(false) if ids.len() == 1 => return format!("No cron job {id}."),
                        Ok(false) => {}
                        Err(e) => return format!("Failed on {id}: {e:#}"),
                    }
                }
                self.audit("cron", &m.chat, &m.sender, &format!("{sub} {arg}"));
                let verb = match sub.as_str() {
                    "pause" => "Paused",
                    "resume" => "Resumed",
                    _ => "Removed",
                };
                format!("{verb} {done} job{}.", if done == 1 { "" } else { "s" })
            }
            _ => "Usage: /cron list | pause <id>|all | resume <id>|all | remove <id>|all".into(),
        }
    }

    fn tasks_dir(&self) -> PathBuf {
        self.x
            .lock()
            .unwrap()
            .tasks_dir
            .clone()
            .unwrap_or_else(crate::paths::tasks_dir)
    }

    async fn cmd_task(self: &Arc<Self>, m: &InboundMessage, rest: &str) -> String {
        let mut it = rest.splitn(2, char::is_whitespace);
        let sub = it.next().unwrap_or("").to_ascii_lowercase();
        let arg = it.next().unwrap_or("").trim();
        let dir = self.tasks_dir();
        match sub.as_str() {
            "run" => {
                if !self.is_owner(m) {
                    return "Only the channel owner can start tasks.".into();
                }
                if arg.is_empty() {
                    return "Usage: /task run <goal or spec file>".into();
                }
                let Some((runner, cwd)) = self.runner.task_ctx() else {
                    return "Tasks are not available here.".into();
                };
                let spec = {
                    let p = Path::new(arg);
                    if !arg.contains('\n') && p.is_file() {
                        match std::fs::read_to_string(p)
                            .map_err(anyhow::Error::from)
                            .and_then(|t| {
                                TaskSpec::parse(
                                    &t,
                                    p.extension().is_some_and(|e| e == "json"),
                                    &cwd,
                                )
                            }) {
                            Ok(s) => s,
                            Err(e) => return format!("Could not read that spec: {e:#}"),
                        }
                    } else {
                        TaskSpec::new(arg.to_string(), cwd.clone())
                    }
                };
                let token = CancelToken::new();
                self.x
                    .lock()
                    .unwrap()
                    .task_cancels
                    .entry(m.chat.key())
                    .or_default()
                    .push(token.clone());
                let tr = TaskRunner::new(runner, dir).with_cancel(token);
                let me = self.clone();
                let chat = m.chat.clone();
                let fut = async move {
                    let msg = match tr.run(spec).await {
                        Ok(st) => format!("Task finished: {}", st.summary()),
                        Err(e) => format!("Task failed to run: {e:#}"),
                    };
                    me.say(&chat, &msg).await;
                };
                tokio::spawn(inherit_chat(fut));
                self.audit("task_run", &m.chat, &m.sender, &one_line(arg, 80));
                "Task started. `task status` shows progress; `task cancel` stops it.".into()
            }
            "status" | "" => {
                let tr = TaskRunner::new(Arc::new(NoRunner), dir);
                if !arg.is_empty() {
                    return match tr.status(arg) {
                        Ok(st) => {
                            let mut s = st.summary();
                            for (i, step) in st.steps.iter().enumerate() {
                                s.push_str(&format!(
                                    "\n{}. [{:?}] {}",
                                    i + 1,
                                    step.status,
                                    one_line(&step.title, 70)
                                ));
                            }
                            s
                        }
                        Err(e) => format!("{e:#}"),
                    };
                }
                match tr.list() {
                    Ok(v) if v.is_empty() => "No tasks yet.".into(),
                    Ok(v) => v
                        .iter()
                        .rev()
                        .take(5)
                        .map(|s| s.summary())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Err(e) => format!("Could not list tasks: {e:#}"),
                }
            }
            "cancel" => {
                if !self.is_owner(m) {
                    return "Only the channel owner can cancel tasks.".into();
                }
                if arg.is_empty() {
                    let toks = self
                        .x
                        .lock()
                        .unwrap()
                        .task_cancels
                        .remove(&m.chat.key())
                        .unwrap_or_default();
                    if toks.is_empty() {
                        return "No task was started from this chat. Use /task cancel <id>.".into();
                    }
                    toks.iter().for_each(|t| t.cancel());
                    self.audit("task_cancel", &m.chat, &m.sender, "");
                    return format!("Cancelling {} task(s) started from this chat.", toks.len());
                }
                let tr = TaskRunner::new(Arc::new(NoRunner), dir);
                match tr.request(arg, Control::Cancel) {
                    Ok(st) => {
                        self.audit("task_cancel", &m.chat, &m.sender, arg);
                        format!("Cancel requested: {}", st.summary())
                    }
                    Err(e) => format!("{e:#}"),
                }
            }
            _ => "Usage: /task run <spec> | status [id] | cancel [id]".into(),
        }
    }

    fn cmd_dashboard(&self, m: &InboundMessage, rest: &str) -> String {
        if !m.is_direct {
            return "The dashboard link is only sent in a direct message.".into();
        }
        if !self.is_owner(m) {
            return "Only the owner can mint a dashboard link.".into();
        }
        let Some(ttl) = parse_ttl(rest) else {
            return "Usage: /dashboard [<N>h|<N>m] (for example /dashboard 2h).".into();
        };
        let home = self
            .x
            .lock()
            .unwrap()
            .home
            .clone()
            .unwrap_or_else(crate::paths::home);
        match crate::httpgw::token_cmd::token_in(&home, ttl, false, true) {
            Ok(url) => {
                self.audit("dashboard", &m.chat, &m.sender, &format!("ttl={ttl}"));
                format!("Dashboard sign-in link (single use, valid {}). Treat it like a password:\n{url}", fmt_ttl(ttl))
            }
            Err(e) => format!("Could not mint a dashboard link: {e:#}"),
        }
    }

    async fn cmd_channel(self: &Arc<Self>, m: &InboundMessage, rest: &str) -> String {
        if !self.is_owner(m) {
            return "Only the channel owner can change channel settings.".into();
        }
        if m.is_direct {
            return "!channel applies to channels, not direct messages.".into();
        }
        let chat = &m.chat;
        let mut it = rest.split_whitespace();
        let Some(first) = it.next() else {
            let cur = self
                .chan_mode(chat)
                .map(|c| c.as_str())
                .unwrap_or("(configured default)");
            return format!(
                "Channel mode: {cur}. Usage: !channel <always|mention|observe|review|off> or !channel agent <name>."
            );
        };
        if first.eq_ignore_ascii_case("agent") {
            let name = it.next().unwrap_or("");
            let list = self.runner.agents();
            if name.is_empty() || !list.iter().any(|(n, _)| n == name) {
                return format!(
                    "Usage: !channel agent <name>. Available: {}",
                    list.iter()
                        .map(|(n, _)| n.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            let base = ChatRef::new(&chat.transport, &chat.channel, None);
            self.set_agent(&base, name);
            self.audit("channel_agent", chat, &m.sender, name);
            return format!("This channel now answers as {name}.");
        }
        let Some(mode) = ChanMode::parse(first) else {
            return "Modes: always, mention, observe, review, off.".into();
        };
        {
            let mut x = self.x.lock().unwrap();
            x.modes.insert(chan_key(chat), mode);
            x.save();
        }
        // Review answers are read-only; leaving review lifts the block.
        let sid = self.session_id(chat);
        if mode == ChanMode::Review {
            let _ = self
                .runner
                .set_blocked_tools(&sid, REVIEW_BLOCKED.iter().map(|s| s.to_string()).collect());
        } else if self.privacy_normal(chat) {
            let _ = self.runner.set_blocked_tools(&sid, vec![]);
        }
        self.audit("channel_mode", chat, &m.sender, mode.as_str());
        format!("Channel mode set to {}.", mode.as_str())
    }

    fn privacy_normal(&self, chat: &ChatRef) -> bool {
        !self.is_temporary(chat)
            && !self
                .state
                .lock()
                .unwrap()
                .ext
                .privacy
                .contains_key(&chat.key())
    }

    fn cmd_ta(&self, m: &InboundMessage, rest: &str) -> String {
        if !self.is_owner(m) {
            return "Only the channel owner can set the thread agent.".into();
        }
        let name = rest.split_whitespace().next().unwrap_or("");
        let list = self.runner.agents();
        if name.is_empty() {
            return match self.agent_override(&m.chat) {
                Some(a) => format!("This thread's agent: {a}. Usage: !ta <agent>."),
                None => "Usage: !ta <agent>.".into(),
            };
        }
        if !list.iter().any(|(n, _)| n == name) {
            return format!("No agent named {name}.");
        }
        self.set_agent(&m.chat, name);
        let g = self.fresh_conversation(&m.chat);
        self.audit("ta", &m.chat, &m.sender, name);
        format!("This thread now answers as {name} (fresh conversation, generation {g}).")
    }

    fn cmd_project(&self, m: &InboundMessage, rest: &str) -> String {
        if !self.is_owner(m) {
            return "Only the channel owner can set the project.".into();
        }
        let arg = rest.trim();
        if arg.is_empty() {
            return match self.project_for(&m.chat) {
                Some(p) => format!("Project: {}. `!project clear` removes it.", p.display()),
                None => "No project set. Usage: !project <path>.".into(),
            };
        }
        let key = m.chat.key();
        if matches!(
            arg.to_ascii_lowercase().as_str(),
            "clear" | "none" | "reset"
        ) {
            let mut x = self.x.lock().unwrap();
            x.projects.remove(&key);
            x.save();
            return "Project cleared (new sessions use the default directory).".into();
        }
        let expanded = match arg.strip_prefix("~/") {
            Some(r) => dirs::home_dir()
                .map(|h| h.join(r))
                .unwrap_or_else(|| PathBuf::from(arg)),
            None => PathBuf::from(arg),
        };
        let Ok(p) = expanded.canonicalize() else {
            return format!("No such directory: {arg}");
        };
        if !p.is_dir() {
            return format!("Not a directory: {arg}");
        }
        if p.starts_with(crate::paths::home()) {
            return "That directory holds dev-team's own state; pick a project directory.".into();
        }
        {
            let mut x = self.x.lock().unwrap();
            x.projects.insert(key, p.clone());
            x.save();
        }
        let sid = self.session_id(&m.chat);
        let _ = self.runner.set_cwd(&sid, &p);
        self.audit("project", &m.chat, &m.sender, &p.display().to_string());
        format!("Project set to {}.", p.display())
    }

    fn cmd_trust(&self, m: &InboundMessage) -> String {
        if !self.is_owner(m) {
            return "Only the channel owner can trust this chat.".into();
        }
        self.approver
            .trusted
            .lock()
            .unwrap()
            .insert(m.chat.key(), Instant::now() + TRUST_TTL);
        self.audit("trust", &m.chat, &m.sender, "");
        "Tool calls in this chat are auto-approved for an hour (hard deny rules still apply). !stop or /new revokes it.".into()
    }
}

fn fmt_ttl(secs: i64) -> String {
    if secs % 3600 == 0 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}m", (secs + 59) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;

    #[test]
    fn spec_drives_help_and_menu() {
        let tg = telegram_menu();
        assert!(tg.iter().any(|(c, _)| c == "compact"));
        assert!(tg.iter().any(|(c, _)| c == "ping"));
        assert!(tg.iter().any(|(c, _)| c == "agent"));
        // Slack-only and unlisted commands stay out of the menu.
        assert!(!tg
            .iter()
            .any(|(c, _)| c == "channel" || c == "trust" || c == "yolo"));
        assert!(tg.iter().all(|(c, d)| {
            c.len() <= 32
                && c.chars()
                    .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
                && !d.is_empty()
                && d.chars().count() <= 256
        }));
        let h = help_text("telegram");
        assert!(h.contains("/compact") && h.contains("/dashboard") && !h.contains("!channel"));
        let h = help_text("slack");
        assert!(h.contains("!channel") && h.contains("!ta") && h.contains("`cron list`"));
        for s in COMMAND_SPEC {
            assert!(h.contains(s.name) || !s.slack_only, "{}", s.name);
        }
    }

    #[test]
    fn parser_forms() {
        let p = parse_chat_command;
        assert_eq!(p("telegram", "/ping@bot"), Some(("ping".into(), "".into())));
        assert_eq!(
            p("slack", "!compact keep decisions"),
            Some(("compact".into(), "keep decisions".into()))
        );
        assert_eq!(p("slack", "status"), Some(("status".into(), "".into())));
        assert_eq!(p("slack", "status of the deploy"), None);
        assert_eq!(
            p("slack", "cron list"),
            Some(("cron".into(), "list".into()))
        );
        assert_eq!(p("slack", "cron jobs are failing"), None);
        assert_eq!(
            p("slack", "task run fix it"),
            Some(("task".into(), "run fix it".into()))
        );
        assert_eq!(p("telegram", "status"), None);
        assert_eq!(p("telegram", "cron list"), None);
        assert_eq!(
            p("slack", "!channel always"),
            Some(("channel".into(), "always".into()))
        );
        assert_eq!(p("slack", "/new"), None);
    }

    #[test]
    fn ttl_grammar() {
        assert_eq!(parse_ttl(""), Some(900));
        assert_eq!(parse_ttl("2h"), Some(7200));
        assert_eq!(parse_ttl("30M"), Some(1800));
        for bad in ["0h", "h", "5", "5x", "-1h", "1.5h", "2 h"] {
            assert_eq!(parse_ttl(bad), None, "{bad}");
        }
    }

    #[test]
    fn channel_modes_parse() {
        for (s, m) in [
            ("always", ChanMode::Always),
            ("MENTION", ChanMode::Mention),
            ("observe", ChanMode::Observe),
            ("review", ChanMode::Review),
            ("off", ChanMode::Off),
        ] {
            assert_eq!(ChanMode::parse(s), Some(m));
            assert_eq!(ChanMode::parse(m.as_str()), Some(m));
        }
        assert_eq!(ChanMode::parse("loud"), None);
    }

    // ------------------------------------------------------------------ driver level

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A runner with agents, sessions, compaction and a task context.
    struct Rich {
        inner: Arc<EchoRunner>,
        compacts: AtomicUsize,
        cwds: Mutex<Vec<(String, PathBuf)>>,
        blocked: Mutex<Vec<Vec<String>>>,
        exist: Vec<String>,
    }
    impl Rich {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: EchoRunner::new(false),
                compacts: AtomicUsize::new(0),
                cwds: Default::default(),
                blocked: Default::default(),
                exist: vec!["old-1".into(), "old-2".into()],
            })
        }
    }
    #[async_trait]
    impl TurnRunner for Rich {
        async fn run(&self, a: &str, s: &str, t: &str, c: CancelToken) -> Result<String> {
            self.inner.run(a, s, t, c).await
        }
        fn session_exists(&self, s: &str) -> bool {
            self.inner.calls.lock().unwrap().iter().any(|c| c.1 == s)
                || self.exist.iter().any(|e| e == s)
        }
        async fn compact(&self, _: &str, i: Option<&str>) -> Result<Option<(usize, usize)>> {
            self.compacts.fetch_add(1, Ordering::SeqCst);
            if i == Some("none") {
                return Ok(None);
            }
            Ok(Some((40, 6)))
        }
        fn agents(&self) -> Vec<(String, String)> {
            (0..30)
                .map(|i| (format!("agent{i}"), format!("does thing {i}")))
                .collect()
        }
        fn recent_sessions(&self, terms: &str, limit: usize) -> Vec<SessionBrief> {
            ["old-1", "old-2"]
                .iter()
                .filter(|id| terms.is_empty() || terms == "old-2" && **id == "old-2")
                .take(limit)
                .map(|id| SessionBrief {
                    id: id.to_string(),
                    title: format!("title of {id}"),
                    agent: "dev-team".into(),
                    updated: chrono::Utc::now(),
                })
                .collect()
        }
        fn set_cwd(&self, s: &str, p: &Path) -> Result<()> {
            self.cwds.lock().unwrap().push((s.into(), p.into()));
            Ok(())
        }
        fn set_blocked_tools(&self, _: &str, t: Vec<String>) -> Result<()> {
            self.blocked.lock().unwrap().push(t);
            Ok(())
        }
    }

    /// Transport that records the pickers it was asked to show.
    #[derive(Default)]
    struct Picks {
        inner: MockTransport,
        picks: Mutex<Vec<(String, Vec<Choice>)>>,
    }
    #[async_trait]
    impl Transport for Picks {
        fn name(&self) -> &str {
            self.inner.name
        }
        async fn send(&self, to: &ChatRef, text: &str) -> Result<Option<String>> {
            self.inner.send(to, text).await
        }
        async fn send_choices(
            &self,
            _: &ChatRef,
            text: &str,
            c: &[Choice],
        ) -> Result<Option<String>> {
            self.picks.lock().unwrap().push((text.into(), c.to_vec()));
            Ok(None)
        }
    }

    fn rig(
        transport: &'static str,
        allow: &[&str],
    ) -> (Arc<Driver>, Arc<Picks>, Arc<Rich>, tempfile::TempDir) {
        let r = Rich::new();
        let (d, _) = setup(cfg_with(transport, allow), r.clone(), transport);
        let p = Arc::new(Picks {
            inner: MockTransport {
                name: transport,
                ..Default::default()
            },
            ..Default::default()
        });
        d.register(p.clone());
        let tmp = tempfile::tempdir().unwrap();
        d.set_cron_store(CronStore::new(tmp.path().join("cron.json")));
        d.set_tasks_dir(tmp.path().join("tasks"));
        d.set_home(tmp.path().join("home"));
        (d, p, r, tmp)
    }

    async fn say(
        d: &Arc<Driver>,
        tr: &str,
        chan: &str,
        who: &str,
        text: &str,
        id: &str,
        direct: bool,
    ) {
        d.handle(Inbound::Message(msg(tr, chan, who, text, id, direct)))
            .await;
    }

    #[tokio::test]
    async fn ping_and_compact_never_reach_the_model() {
        let (d, p, r, _t) = rig("telegram", &["7"]);
        say(&d, "telegram", "7", "7", "/ping", "1", true).await;
        assert_eq!(p.inner.texts(), vec!["pong"]);
        // No session yet: nothing to compact, and the compactor is not called.
        say(&d, "telegram", "7", "7", "/compact", "2", true).await;
        assert!(p.inner.texts()[1].contains("Nothing to compact yet"));
        say(&d, "telegram", "7", "7", "hello", "3", true).await;
        say(&d, "telegram", "7", "7", "/compact", "4", true).await;
        assert!(p.inner.texts().last().unwrap().contains("40 messages -> 6"));
        say(&d, "telegram", "7", "7", "/compact none", "5", true).await;
        assert!(p.inner.texts().last().unwrap().contains("already short"));
        say(
            &d,
            "telegram",
            "7",
            "7",
            "/compact keep the plan",
            "6",
            true,
        )
        .await;
        assert!(p
            .inner
            .texts()
            .last()
            .unwrap()
            .contains("Custom instructions"));
        assert_eq!(r.compacts.load(Ordering::SeqCst), 3);
        // Only "hello" ever ran a turn.
        assert_eq!(r.inner.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn agent_picker_caps_at_24_and_pick_opens_fresh_conversation() {
        let (d, p, r, _t) = rig("telegram", &["7"]);
        say(&d, "telegram", "7", "7", "hi", "1", true).await;
        let before = d.session_id(&ChatRef::new("telegram", "7", None));
        say(&d, "telegram", "7", "7", "/agents", "2", true).await;
        let picks = p.picks.lock().unwrap().clone();
        assert_eq!(picks.len(), 1);
        assert_eq!(picks[0].1.len(), 24);
        assert!(picks[0].0.contains("6 more"));
        assert_eq!(picks[0].1[3].command, "/agent agent3");
        say(&d, "telegram", "7", "7", "/agent agent3", "3", true).await;
        assert!(p
            .inner
            .texts()
            .last()
            .unwrap()
            .contains("Agent set to agent3"));
        let after = d.session_id(&ChatRef::new("telegram", "7", None));
        assert_ne!(before, after);
        say(&d, "telegram", "7", "7", "next", "4", true).await;
        {
            let calls = r.inner.calls.lock().unwrap();
            assert_eq!(calls.last().unwrap().0, "agent3");
            assert_eq!(calls.last().unwrap().1, after);
        }
        say(&d, "telegram", "7", "7", "/agent nope", "5", true).await;
        assert!(p
            .inner
            .texts()
            .last()
            .unwrap()
            .contains("No agent named nope"));
    }

    #[tokio::test]
    async fn agent_override_survives_restart_and_group_needs_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let st = tmp.path().join("state.json");
        let mk = || {
            let r = Rich::new();
            let cfg = Arc::new(cfg_with("telegram", &["7", "8"]));
            let tr: Transports = Default::default();
            let ap = Arc::new(ChatApprover::new(cfg.clone(), tr.clone()));
            let d = Driver::new(
                cfg,
                r.clone(),
                ap,
                tr,
                ChannelHistory::default(),
                Some(st.clone()),
            );
            let mt = Arc::new(MockTransport {
                name: "telegram",
                ..Default::default()
            });
            d.register(mt.clone());
            (d, mt, r)
        };
        let (d, t, _r) = mk();
        let mut m = msg("telegram", "-100", "8", "/agent agent2", "1", false);
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        assert!(t.texts()[0].contains("Only the channel owner"));
        let mut m = msg("telegram", "-100", "7", "/agent agent2", "2", false);
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        assert!(t.texts()[1].contains("Agent set to agent2"));
        let (d2, _, _) = mk();
        assert_eq!(
            d2.agent_override(&ChatRef::new("telegram", "-100", None))
                .as_deref(),
            Some("agent2")
        );
    }

    #[tokio::test]
    async fn sessions_picker_and_resume_rules() {
        let (d, p, _r, _t) = rig("slack", &["U1"]);
        say(&d, "slack", "D1", "U1", "sessions", "1", true).await;
        let picks = p.picks.lock().unwrap().clone();
        assert_eq!(picks[0].1.len(), 2);
        assert_eq!(picks[0].1[0].command, "/resume old-1");
        assert!(picks[0].1[0].label.contains("title of old-1"));
        say(&d, "slack", "D1", "U1", "!session old-2", "2", true).await;
        assert_eq!(p.picks.lock().unwrap()[1].1.len(), 1);
        say(&d, "slack", "D1", "U1", "!resume old-2", "3", true).await;
        assert_eq!(d.session_id(&ChatRef::new("slack", "D1", None)), "old-2");
        say(&d, "slack", "D1", "U1", "!resume ../x", "4", true).await;
        assert!(p.inner.texts().last().unwrap().contains("Usage: /resume"));
        say(&d, "slack", "D1", "U1", "!resume nothing", "5", true).await;
        assert!(p.inner.texts().last().unwrap().contains("No session named"));
        // Not in a channel.
        let mut m = msg("slack", "C1", "U1", "!sessions", "6", false);
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        assert!(p.inner.texts().last().unwrap().contains("direct message"));
        // Several allowed users: refused.
        let (d, p, _r, _t) = rig("slack", &["U1", "U2"]);
        say(&d, "slack", "D1", "U1", "sessions", "1", true).await;
        assert!(p.inner.texts()[0].contains("more than one user"));
        assert!(p.picks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cron_commands_list_pause_resume_remove() {
        let (d, p, _r, _t) = rig("telegram", &["7", "8"]);
        let store = d.cron_store();
        let a = store
            .add(crate::cron::NewJob {
                schedule: "every 30m".into(),
                prompt: "a".into(),
                cwd: Some(PathBuf::from("/tmp")),
                name: Some("alpha".into()),
                ..Default::default()
            })
            .unwrap();
        let b = store
            .add(crate::cron::NewJob {
                schedule: "every 1h".into(),
                prompt: "b".into(),
                cwd: Some(PathBuf::from("/tmp")),
                ..Default::default()
            })
            .unwrap();
        say(&d, "telegram", "8", "8", "/cron list", "1", true).await;
        let t = p.inner.texts();
        assert!(t[0].contains(&a.id) && t[0].contains("alpha") && t[0].contains(&b.id));
        // A non-owner may look but not touch.
        say(
            &d,
            "telegram",
            "8",
            "8",
            &format!("/cron pause {}", a.id),
            "2",
            true,
        )
        .await;
        assert!(p.inner.texts()[1].contains("Only the channel owner"));
        assert!(store.get(&a.id).unwrap().unwrap().enabled);
        say(
            &d,
            "telegram",
            "7",
            "7",
            &format!("/cron pause {}", a.id),
            "3",
            true,
        )
        .await;
        assert!(p.inner.texts()[2].contains("Paused 1 job."));
        assert!(!store.get(&a.id).unwrap().unwrap().enabled);
        say(&d, "telegram", "7", "7", "/cron pause all", "4", true).await;
        assert!(p.inner.texts()[3].contains("Paused 2 jobs."));
        say(&d, "telegram", "7", "7", "/cron resume all", "5", true).await;
        assert!(store.list().unwrap().iter().all(|j| j.enabled));
        say(
            &d,
            "telegram",
            "7",
            "7",
            &format!("/cron remove {}", b.id),
            "6",
            true,
        )
        .await;
        assert_eq!(store.list().unwrap().len(), 1);
        say(&d, "telegram", "7", "7", "/cron remove zzzz", "7", true).await;
        assert!(p.inner.texts().last().unwrap().contains("No cron job"));
        say(&d, "telegram", "7", "7", "/cron bogus", "8", true).await;
        assert!(p.inner.texts().last().unwrap().contains("Usage: /cron"));
    }

    struct Quick;
    #[async_trait]
    impl AgentRunner for Quick {
        async fn run(&self, _: &str, prompt: &str, _: Option<String>) -> Result<String> {
            if prompt.contains("strict reviewer") {
                return Ok("PASS".into());
            }
            if prompt.contains("You are planning work") {
                return Ok(r#"{"steps":[{"title":"only","instructions":"do it"}]}"#.into());
            }
            Ok("done".into())
        }
    }
    struct WithTasks(Arc<Rich>, PathBuf);
    #[async_trait]
    impl TurnRunner for WithTasks {
        async fn run(&self, a: &str, s: &str, t: &str, c: CancelToken) -> Result<String> {
            self.0.run(a, s, t, c).await
        }
        fn task_ctx(&self) -> Option<(Arc<dyn AgentRunner>, PathBuf)> {
            Some((Arc::new(Quick), self.1.clone()))
        }
    }

    #[tokio::test]
    async fn task_commands_start_report_and_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let r = Arc::new(WithTasks(Rich::new(), tmp.path().to_path_buf()));
        let (d, _) = setup(cfg_with("telegram", &["7", "8"]), r, "telegram");
        d.set_tasks_dir(tmp.path().join("tasks"));
        let mt = Arc::new(MockTransport {
            name: "telegram",
            ..Default::default()
        });
        d.register(mt.clone());
        let send = |who: &'static str, text: &'static str, id: &'static str| {
            let d = d.clone();
            async move {
                d.handle(Inbound::Message(msg("telegram", who, who, text, id, true)))
                    .await
            }
        };
        send("8", "/task run fix everything", "1").await;
        assert!(mt.texts()[0].contains("Only the channel owner"));
        send("7", "/task status", "2").await;
        assert!(mt.texts()[1].contains("No tasks yet"));
        send("7", "/task run", "3").await;
        assert!(mt.texts()[2].contains("Usage: /task run"));
        send("7", "/task run write a haiku", "4").await;
        assert!(mt.texts()[3].contains("Task started"));
        // The completion lands in the same chat.
        for _ in 0..200 {
            if mt.texts().iter().any(|t| t.starts_with("Task finished")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            mt.texts().iter().any(|t| t.starts_with("Task finished")),
            "{:?}",
            mt.texts()
        );
        send("7", "/task status", "5").await;
        assert!(mt.texts().last().unwrap().contains("task-"));
        send("7", "/task cancel task-nope", "6").await;
        assert!(mt.texts().last().unwrap().contains("no such task"));
        send("7", "/task cancel", "7").await;
        assert!(mt.texts().last().unwrap().contains("Cancelling 1 task"));
        send("7", "/task frob", "8").await;
        assert!(mt.texts().last().unwrap().contains("Usage: /task"));
    }

    #[tokio::test]
    async fn dashboard_link_is_dm_owner_only_with_ttl() {
        let (d, p, _r, tmp) = rig("telegram", &["7", "8"]);
        std::fs::create_dir_all(tmp.path().join("home")).unwrap();
        // Group: never.
        let mut m = msg("telegram", "-1", "7", "/dashboard", "1", false);
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        assert!(p.inner.texts()[0].contains("direct message"));
        say(&d, "telegram", "8", "8", "/dashboard", "2", true).await;
        assert!(p.inner.texts()[1].contains("Only the owner"));
        say(&d, "telegram", "7", "7", "/dashboard 5x", "3", true).await;
        assert!(p.inner.texts()[2].contains("Usage: /dashboard"));
        say(&d, "telegram", "7", "7", "/dashboard 2h", "4", true).await;
        let t = p.inner.texts()[3].clone();
        assert!(t.contains("http://") && t.contains("?token=dt1."), "{t}");
        assert!(t.contains("valid 2h"));
    }

    #[tokio::test]
    async fn slack_owner_channel_commands() {
        let (d, p, r, tmp) = rig("slack", &["U1", "U2"]);
        // Non-owner's admin command in an unmentioned group message is ignored entirely.
        say(&d, "slack", "C1", "U2", "!channel always", "1", false).await;
        assert!(p.inner.texts().is_empty());
        // Owner's works without a mention.
        say(&d, "slack", "C1", "U1", "!channel always", "2", false).await;
        assert!(p.inner.texts()[0].contains("set to always"));
        // Now a plain message is answered without a mention.
        say(&d, "slack", "C1", "U2", "anyone there", "3", false).await;
        assert!(p
            .inner
            .texts()
            .last()
            .unwrap()
            .ends_with("U2: anyone there"));
        say(&d, "slack", "C1", "U1", "!channel observe", "4", false).await;
        say(&d, "slack", "C1", "U2", "quiet please", "5", false).await;
        assert_eq!(r.inner.calls.lock().unwrap().len(), 1);
        let mut m = msg("slack", "C1", "U2", "now you", "6", false);
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        assert_eq!(r.inner.calls.lock().unwrap().len(), 2);
        // Review blocks write tools; leaving it lifts the block.
        say(&d, "slack", "C1", "U1", "!channel review", "7", false).await;
        assert!(r
            .blocked
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains(&"bash".to_string()));
        say(&d, "slack", "C1", "U1", "!channel mention", "8", false).await;
        assert!(r.blocked.lock().unwrap().last().unwrap().is_empty());
        // Off silences the channel but the owner can turn it back on.
        say(&d, "slack", "C1", "U1", "!channel off", "9", false).await;
        let mut m = msg("slack", "C1", "U2", "hello?", "10", false);
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        assert_eq!(r.inner.calls.lock().unwrap().len(), 2);
        say(&d, "slack", "C1", "U1", "!channel mention", "11", false).await;
        assert!(p.inner.texts().last().unwrap().contains("set to mention"));
        say(&d, "slack", "C1", "U1", "!channel loud", "12", false).await;
        assert!(p.inner.texts().last().unwrap().contains("Modes:"));
        // Channel agent.
        say(
            &d,
            "slack",
            "C1",
            "U1",
            "!channel agent agent5",
            "13",
            false,
        )
        .await;
        let mut m = msg("slack", "C1", "U2", "who", "14", false);
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        assert_eq!(r.inner.calls.lock().unwrap().last().unwrap().0, "agent5");
        // Thread agent beats the channel agent, and only in that thread.
        let mut ta = msg("slack", "C1", "U1", "!ta agent7", "15", false);
        ta.chat.thread = Some("t1".into());
        d.handle(Inbound::Message(ta)).await;
        let mut m = msg("slack", "C1", "U2", "in thread", "16", false);
        m.chat.thread = Some("t1".into());
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        assert_eq!(r.inner.calls.lock().unwrap().last().unwrap().0, "agent7");
        let mut m = msg("slack", "C1", "U2", "in other thread", "17", false);
        m.chat.thread = Some("t2".into());
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        assert_eq!(r.inner.calls.lock().unwrap().last().unwrap().0, "agent5");
        // Project.
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        say(
            &d,
            "slack",
            "C1",
            "U1",
            &format!("!project {}", proj.display()),
            "18",
            false,
        )
        .await;
        assert!(p.inner.texts().last().unwrap().contains("Project set to"));
        let mut m = msg("slack", "C1", "U2", "work", "19", false);
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        assert_eq!(
            r.cwds.lock().unwrap().last().unwrap().1,
            proj.canonicalize().unwrap()
        );
        say(
            &d,
            "slack",
            "C1",
            "U1",
            "!project /definitely/not/here",
            "20",
            false,
        )
        .await;
        assert!(p
            .inner
            .texts()
            .last()
            .unwrap()
            .contains("No such directory"));
        say(&d, "slack", "C1", "U1", "!project clear", "21", false).await;
        assert!(d.project_for(&ChatRef::new("slack", "C1", None)).is_none());
        // Trust.
        say(&d, "slack", "C1", "U1", "!trust", "22", false).await;
        assert!(d.approver.is_trusted(&ChatRef::new("slack", "C1", None)));
        // Non-slack: these are ordinary text.
        let (d, t, _r, _t) = rig("telegram", &["7"]);
        say(&d, "telegram", "7", "7", "!channel always", "1", true).await;
        assert!(t.inner.texts()[0].starts_with("echo:"));
    }

    #[tokio::test]
    async fn slack_keywords_and_non_owner_gates() {
        let (d, p, _r, _t) = rig("slack", &["U1", "U2"]);
        say(&d, "slack", "D1", "U1", "ping", "1", true).await;
        assert_eq!(p.inner.texts()[0], "pong");
        say(&d, "slack", "D1", "U1", "status", "2", true).await;
        assert!(p.inner.texts()[1].contains("session: slack-D1-0"));
        say(&d, "slack", "D1", "U1", "cron list", "3", true).await;
        assert!(p.inner.texts()[2].contains("No cron jobs"));
        say(&d, "slack", "D1", "U1", "task status", "4", true).await;
        assert!(p.inner.texts()[3].contains("No tasks yet"));
        // Ordinary prose that starts with a keyword is a normal turn.
        say(&d, "slack", "D1", "U1", "status of the deploy?", "5", true).await;
        assert!(p.inner.texts()[4].starts_with("echo:"));
        // Admin commands from a non-owner in a DM get a refusal, not a model turn.
        say(&d, "slack", "D2", "U2", "!trust", "6", true).await;
        assert!(p.inner.texts()[5].contains("Only the channel owner"));
        say(&d, "slack", "D2", "U2", "!project /tmp", "7", true).await;
        assert!(p.inner.texts()[6].contains("Only the channel owner"));
    }

    #[test]
    fn owner_user_id_and_sessions_limit_config() {
        let t = r#"
            [telegram]
            enabled = true
            allow = ["5"]
            owner_user_id = "99"
            sessions_limit = 4
            [slack]
            sessions_limit = 500
        "#;
        let c: MessagingConfig = toml::from_str::<MessagingConfig>(t).unwrap().normalized();
        assert_eq!(c.telegram.policy.owner_id(), Some("99"));
        assert!(c.telegram.policy.is_allowed("99") && c.telegram.policy.is_allowed("5"));
        assert_eq!(c.sessions_limit("telegram"), 4);
        assert_eq!(c.sessions_limit("slack"), 50);
        assert_eq!(MessagingConfig::default().sessions_limit("slack"), 10);
        // An explicit owner is not overridden.
        let c: MessagingConfig =
            toml::from_str::<MessagingConfig>("[telegram]\nowner = \"1\"\nowner_user_id = \"2\"")
                .unwrap()
                .normalized();
        assert_eq!(c.telegram.policy.owner_id(), Some("1"));
    }
}
