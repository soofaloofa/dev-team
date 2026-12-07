//! Persistent agent channels (port of KiroCrew `persistent-agent-channels.md`): a durable shared
//! workspace where an orchestrator coordinates specialist agents through channel messages,
//! threads and @mentions.
//!
//! [`Channel`] is the pure data model plus routing (no I/O): who receives which message, the
//! directed exchange budget, the 200-message ring and the thread-pair invariant. [`Hub`] owns the
//! live side: one task per member holding a persistent engine session, an inbox, persistence under
//! `<home>/channels/<id>.json`, capacity limits and quiescence waiting for the CLI.
//!
//! Routing (see `Channel::post`):
//! 1. an unmentioned top-level human message goes to the orchestrator (and any `all` listener);
//! 2. a valid @mention goes only to the named member;
//! 3. a thread reply without a mention goes to the parent's sender (a human reply to a system or
//!    human parent falls back to the orchestrator);
//! 4. `silent` members receive nothing; a terminal (`done`/`failed`) target produces a system bounce;
//! 5. agent-to-agent delivery spends a directed exchange budget that a human message resets;
//! 6. `notify=false` records a message without queueing it for anyone.
//!
//! Members hold no dispatch tools: the engine blocklist stored in the member's session binding
//! removes `spawn_run`, `run_spawn`, `session_*`, `crew_message` and the work-ledger tools, so a
//! member coordinates only through channel posts.
use crate::engine::Engine;
use crate::store::{atomic_write, FileLock};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};

/// Newest messages retained (and persisted).
pub const MESSAGE_CAP: usize = 200;
/// Tools a channel member never holds (see module docs).
pub const BLOCKED_TOOLS: &[&str] = &[
    // dispatch verbs
    "spawn_run",
    "spawn_status",
    "spawn_wait",
    "spawn_cancel",
    "run_spawn",
    "run_*",
    "spawn_sub_agents",
    "spawn_continue",
    "spawn_steer",
    "spawn_release",
    "spawn_list",
    "task_run",
    "task_status",
    "task_cancel",
    "workflow_*",
    // session and crew control
    "session_*",
    "crew_message",
    "select_crew",
    "update_self",
    // work ledger
    "ledger_*",
    "work_*",
    // direct messaging and notification
    "notify*",
    "send_message",
    "ask_question",
    "nothing_to_do",
    // arming recurring or event-driven work
    "monitor_*",
    "cron_*",
    "taskq_*",
    "heartbeat*",
    "autonudge_*",
    "webhook_*",
    // mission-control dispatch ops
    "ops_mission_control*",
];
pub const HUMAN: &str = "human";
pub const SYSTEM: &str = "system";

// ---------------------------------------------------------------- settings

/// `[channels]` in config.toml.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct ChannelSettings {
    /// Channels that may exist at once (clamped 1-5).
    pub max_channels: usize,
    /// Members per channel (clamped 1-10).
    pub max_channel_agents: usize,
    /// Directed agent-to-agent deliveries per ordered pair before a human message resets them.
    pub max_exchanges: u32,
}

impl Default for ChannelSettings {
    fn default() -> Self {
        Self {
            max_channels: 1,
            max_channel_agents: 3,
            max_exchanges: 6,
        }
    }
}

impl ChannelSettings {
    pub fn load() -> Self {
        crate::memcfg::section("channels")
    }
    pub fn clamped(mut self) -> Self {
        self.max_channels = self.max_channels.clamp(1, 5);
        self.max_channel_agents = self.max_channel_agents.clamp(1, 10);
        self.max_exchanges = self.max_exchanges.max(1);
        self
    }
}

// ---------------------------------------------------------------- model

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentState {
    Pending,
    Working,
    Listening,
    Done,
    Failed,
}

impl AgentState {
    pub fn is_terminal(self) -> bool {
        matches!(self, AgentState::Done | AgentState::Failed)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            AgentState::Pending => "pending",
            AgentState::Working => "working",
            AgentState::Listening => "listening",
            AgentState::Done => "done",
            AgentState::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListenMode {
    All,
    Mention,
    Silent,
}

impl std::str::FromStr for ListenMode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "mention" => Ok(Self::Mention),
            "silent" => Ok(Self::Silent),
            o => bail!("listen mode must be all, mention or silent (got `{o}`)"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelAgent {
    /// Member handle used in @mentions.
    pub id: String,
    /// Engine agent (`dev-team`, a custom agent, or `crew:<name>` for a crew member identity).
    pub agent: String,
    pub role: String,
    #[serde(default)]
    pub task: String,
    #[serde(default)]
    pub orchestrator: bool,
    pub listen: ListenMode,
    #[serde(default)]
    pub session_id: Option<String>,
    pub state: AgentState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelMessage {
    pub id: String,
    pub sender: String,
    /// `human` | `agent` | `system`.
    pub kind: String,
    pub text: String,
    #[serde(default)]
    pub mentions: Vec<String>,
    /// Root of the thread; set together with `reply_to`, or neither.
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub reply_to: Option<String>,
    pub ts: DateTime<Utc>,
}

/// One routed delivery: the message is to be queued for member `to`.
#[derive(Debug, Clone, PartialEq)]
pub struct Delivery {
    pub to: String,
    pub msg: ChannelMessage,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Channel {
    pub id: String,
    pub topic: String,
    pub cwd: PathBuf,
    pub orchestrator_id: Option<String>,
    pub members: Vec<ChannelAgent>,
    pub messages: Vec<ChannelMessage>,
    /// `from->to` -> directed deliveries since the last human message.
    #[serde(default)]
    pub exchange_counts: BTreeMap<String, u32>,
    pub max_exchanges: u32,
    pub created: DateTime<Utc>,
}

fn new_id(prefix: &str) -> String {
    format!(
        "{prefix}{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    )
}

fn mention_re() -> &'static Regex {
    static R: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?:^|[^A-Za-z0-9_.@-])@([A-Za-z0-9][A-Za-z0-9_.-]*)").unwrap())
}

/// A message to post.
#[derive(Debug, Clone, Default)]
pub struct Post {
    pub sender: String,
    pub text: String,
    /// Extra explicit mentions (besides @names in the text).
    pub mentions: Vec<String>,
    /// Id of the message this replies to.
    pub reply_to: Option<String>,
    /// Record without queueing for any member (display-only notices).
    pub silent: bool,
}

impl Channel {
    pub fn new(topic: &str, cwd: &Path, max_exchanges: u32) -> Self {
        Self {
            id: new_id("ch-"),
            topic: topic.trim().to_string(),
            cwd: cwd.to_path_buf(),
            orchestrator_id: None,
            members: vec![],
            messages: vec![],
            exchange_counts: BTreeMap::new(),
            max_exchanges,
            created: Utc::now(),
        }
    }

    pub fn member(&self, id: &str) -> Option<&ChannelAgent> {
        self.members.iter().find(|m| m.id.eq_ignore_ascii_case(id))
    }

    fn member_mut(&mut self, id: &str) -> Option<&mut ChannelAgent> {
        self.members
            .iter_mut()
            .find(|m| m.id.eq_ignore_ascii_case(id))
    }

    /// Add a member. The first member (or the one flagged) is the orchestrator and always
    /// listens to everything, so an unmentioned human request has a coordinator.
    pub fn add_agent(&mut self, mut a: ChannelAgent, max_members: usize) -> Result<()> {
        crate::crews::valid_name(&a.id).context("member id")?;
        if a.id.eq_ignore_ascii_case(HUMAN) || a.id.eq_ignore_ascii_case(SYSTEM) {
            bail!("`{}` is a reserved member id", a.id);
        }
        if self.member(&a.id).is_some() {
            bail!("member `{}` already exists", a.id);
        }
        if self.members.len() >= max_members {
            bail!(
                "channel_agent_limit_reached: a channel holds at most {max_members} agents; dismiss one first"
            );
        }
        if self.orchestrator_id.is_none() && (a.orchestrator || self.members.is_empty()) {
            a.orchestrator = true;
        } else if self.orchestrator_id.is_some() {
            a.orchestrator = false;
        }
        if a.orchestrator {
            a.listen = ListenMode::All;
            self.orchestrator_id = Some(a.id.clone());
        }
        self.members.push(a);
        Ok(())
    }

    fn mentioned(&self, p: &Post) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        let from_text = mention_re()
            .captures_iter(&p.text)
            .map(|c| c[1].to_string());
        for n in p.mentions.iter().cloned().chain(from_text) {
            let n = n.trim_start_matches('@');
            if let Some(m) = self.member(n) {
                if !m.id.eq_ignore_ascii_case(&p.sender) && !out.contains(&m.id) {
                    out.push(m.id.clone());
                }
            }
        }
        out
    }

    /// Append a message with the thread pair resolved, evicting beyond the cap. Returns it.
    fn append(
        &mut self,
        sender: &str,
        kind: &str,
        text: &str,
        mentions: Vec<String>,
        reply_to: Option<&str>,
    ) -> ChannelMessage {
        // The pair is decidable only against the index the append writes to: a parent that is
        // gone (rolled off or cleared) means top-level with both fields cleared.
        let (thread_id, reply_to) =
            match reply_to.and_then(|r| self.messages.iter().find(|m| m.id == r)) {
                Some(p) => (
                    Some(p.thread_id.clone().unwrap_or_else(|| p.id.clone())),
                    Some(p.id.clone()),
                ),
                None => (None, None),
            };
        let msg = ChannelMessage {
            id: new_id("m-"),
            sender: sender.to_string(),
            kind: kind.to_string(),
            text: text.to_string(),
            mentions,
            thread_id,
            reply_to,
            ts: Utc::now(),
        };
        self.messages.push(msg.clone());
        while self.messages.len() > MESSAGE_CAP {
            let gone = self.messages.remove(0);
            // Every eviction clears the pair on all retained replies to the evicted message.
            for m in self.messages.iter_mut() {
                if m.reply_to.as_deref() == Some(&gone.id)
                    || m.thread_id.as_deref() == Some(&gone.id)
                {
                    m.reply_to = None;
                    m.thread_id = None;
                }
            }
        }
        msg
    }

    fn system(&mut self, text: String, reply_to: Option<&str>) -> ChannelMessage {
        self.append(SYSTEM, "system", &text, vec![], reply_to)
    }

    /// Record `p` and decide its deliveries. System bounces are appended as display-only notices.
    /// Returns the stored message and who must receive it.
    pub fn post(&mut self, p: Post) -> (ChannelMessage, Vec<Delivery>) {
        let is_human = p.sender == HUMAN || self.member(&p.sender).is_none() && p.sender != SYSTEM;
        let kind = if p.sender == SYSTEM {
            "system"
        } else if is_human {
            "human"
        } else {
            "agent"
        };
        let mentions = self.mentioned(&p);
        let parent = p
            .reply_to
            .as_deref()
            .and_then(|r| self.messages.iter().find(|m| m.id == r))
            .cloned();
        let msg = self.append(
            &p.sender,
            kind,
            &p.text,
            mentions.clone(),
            p.reply_to.as_deref(),
        );
        if kind == "human" {
            self.exchange_counts.clear();
        }
        if p.silent || kind == "system" {
            return (msg, vec![]);
        }
        // Targets.
        let mut targets: Vec<String> = vec![];
        if !mentions.is_empty() {
            targets = mentions;
        } else if msg.reply_to.is_some() {
            match parent.as_ref().map(|m| m.sender.as_str()) {
                Some(s) if self.member(s).is_some() && !s.eq_ignore_ascii_case(&p.sender) => {
                    targets.push(self.member(s).map(|m| m.id.clone()).unwrap_or_default())
                }
                _ if kind == "human" => targets.extend(self.orchestrator_id.clone()),
                _ => {}
            }
        } else if kind == "human" {
            targets = self
                .members
                .iter()
                .filter(|m| m.listen == ListenMode::All || m.orchestrator)
                .map(|m| m.id.clone())
                .collect();
        }
        let mut out = vec![];
        let mut bounces = vec![];
        for t in targets {
            let Some(m) = self.member(&t).cloned() else {
                continue;
            };
            if m.listen == ListenMode::Silent && !m.orchestrator {
                continue;
            }
            if m.state.is_terminal() {
                bounces.push(format!(
                    "@{} is {} and cannot receive messages (wake it first)",
                    m.id,
                    m.state.as_str()
                ));
                continue;
            }
            if kind == "agent" {
                let key = format!("{}->{}", p.sender.to_lowercase(), m.id.to_lowercase());
                let n = self.exchange_counts.entry(key).or_insert(0);
                if *n >= self.max_exchanges {
                    bounces.push(format!(
                        "exchange budget between {} and @{} is spent ({}); a human message resets it",
                        p.sender, m.id, self.max_exchanges
                    ));
                    continue;
                }
                *n += 1;
            }
            out.push(Delivery {
                to: m.id,
                msg: msg.clone(),
            });
        }
        for b in bounces {
            self.system(b, Some(&msg.id));
        }
        (msg, out)
    }

    /// Messages after `since` (a message id), newest `limit` at most.
    pub fn since(&self, since: Option<&str>, limit: usize) -> Vec<&ChannelMessage> {
        let start = since
            .and_then(|s| self.messages.iter().position(|m| m.id == s))
            .map(|i| i + 1)
            .unwrap_or(0);
        let tail = &self.messages[start..];
        tail.iter().skip(tail.len().saturating_sub(limit)).collect()
    }

    /// Restored channels start every member terminal; they run again when activated.
    fn after_load(&mut self) {
        for m in &mut self.members {
            m.state = AgentState::Done;
        }
    }
}

// ---------------------------------------------------------------- store

fn channel_file(dir: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    Some(dir.join(format!("{id}.json")))
}

pub fn save_channel(dir: &Path, c: &Channel) -> Result<()> {
    let p = channel_file(dir, &c.id).ok_or_else(|| anyhow!("bad channel id"))?;
    atomic_write(&p, &serde_json::to_vec_pretty(c)?)
}

pub fn load_channels(dir: &Path) -> Vec<Channel> {
    let mut v: Vec<Channel> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| serde_json::from_str::<Channel>(&std::fs::read_to_string(p).ok()?).ok())
        .map(|mut c| {
            c.after_load();
            c
        })
        .collect();
    v.sort_by_key(|c| c.created);
    v
}

// ---------------------------------------------------------------- hub (live runtime)

struct MemberHandle {
    tx: mpsc::UnboundedSender<ChannelMessage>,
    task: tokio::task::JoinHandle<()>,
    /// Unprocessed inbox messages, plus one start-up token until the member announced itself.
    pending: Arc<AtomicUsize>,
}

struct HubInner {
    engine: Engine,
    dir: PathBuf,
    settings: ChannelSettings,
    channels: Mutex<HashMap<String, Channel>>,
    members: Mutex<HashMap<(String, String), MemberHandle>>,
    inflight: AtomicUsize,
    idle: Notify,
}

/// Cheaply cloneable handle on the live channels of this process.
#[derive(Clone)]
pub struct Hub {
    inner: Arc<HubInner>,
}

/// A member to create.
#[derive(Debug, Clone)]
pub struct AgentSpec {
    pub id: String,
    pub agent: String,
    pub role: String,
    pub task: String,
    pub orchestrator: bool,
    pub listen: ListenMode,
}

impl AgentSpec {
    pub fn new(id: &str, agent: &str) -> Self {
        Self {
            id: id.into(),
            agent: agent.into(),
            role: id.into(),
            task: String::new(),
            orchestrator: false,
            listen: ListenMode::Mention,
        }
    }
}

impl Hub {
    pub fn new(engine: Engine, dir: PathBuf, settings: ChannelSettings) -> Self {
        let loaded: HashMap<String, Channel> = load_channels(&dir)
            .into_iter()
            .map(|c| (c.id.clone(), c))
            .collect();
        Self {
            inner: Arc::new(HubInner {
                engine,
                dir,
                settings: settings.clamped(),
                channels: Mutex::new(loaded),
                members: Mutex::new(HashMap::new()),
                inflight: AtomicUsize::new(0),
                idle: Notify::new(),
            }),
        }
    }

    /// Default location: `<home>/channels`, settings from `[channels]`.
    pub fn default_for(engine: Engine) -> Self {
        let dir = crate::crews::state_dir(engine.sessions().root()).join("channels");
        Self::new(engine, dir, ChannelSettings::load())
    }

    fn with<T>(&self, id: &str, f: impl FnOnce(&mut Channel) -> T) -> Result<T> {
        let mut g = self.inner.channels.lock().unwrap();
        let c = g
            .get_mut(id)
            .ok_or_else(|| anyhow!("channel `{id}` not found"))?;
        Ok(f(c))
    }

    fn persist(&self, id: &str) {
        let c = self.inner.channels.lock().unwrap().get(id).cloned();
        if let Some(c) = c {
            let _g = channel_file(&self.inner.dir, id).and_then(|p| FileLock::acquire(&p).ok());
            if let Err(e) = save_channel(&self.inner.dir, &c) {
                tracing::warn!("channel {id} not saved: {e:#}");
            }
        }
    }

    pub fn resolve(&self, prefix: &str) -> Result<String> {
        let g = self.inner.channels.lock().unwrap();
        if g.contains_key(prefix) {
            return Ok(prefix.to_string());
        }
        let hits: Vec<&String> = g.keys().filter(|k| k.starts_with(prefix)).collect();
        match hits.as_slice() {
            [one] => Ok((*one).clone()),
            [] => bail!("channel `{prefix}` not found"),
            _ => bail!("channel prefix `{prefix}` is ambiguous"),
        }
    }

    pub fn list(&self) -> Vec<Channel> {
        let mut v: Vec<Channel> = self
            .inner
            .channels
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        v.sort_by_key(|c| c.created);
        v
    }

    pub fn get(&self, id: &str) -> Result<Channel> {
        self.with(id, |c| c.clone())
    }

    /// Create a channel and its members (not started). Enforces the channel and member caps.
    pub fn create(&self, topic: &str, agents: Vec<AgentSpec>, cwd: &Path) -> Result<String> {
        if topic.trim().is_empty() {
            bail!("a channel needs a topic");
        }
        {
            let n = self.inner.channels.lock().unwrap().len();
            if n >= self.inner.settings.max_channels {
                bail!(
                    "channel_limit_reached: at most {} channel(s) may exist; close one first",
                    self.inner.settings.max_channels
                );
            }
        }
        let mut c = Channel::new(topic, cwd, self.inner.settings.max_exchanges);
        let mut specs = agents;
        // Explicit orchestrator first so it is the one injected.
        specs.sort_by_key(|s| !s.orchestrator);
        for s in specs {
            c.add_agent(
                ChannelAgent {
                    id: s.id,
                    agent: s.agent,
                    role: s.role,
                    task: s.task,
                    orchestrator: s.orchestrator,
                    listen: s.listen,
                    session_id: None,
                    state: AgentState::Done,
                },
                self.inner.settings.max_channel_agents,
            )?;
        }
        let id = c.id.clone();
        self.inner.channels.lock().unwrap().insert(id.clone(), c);
        self.persist(&id);
        Ok(id)
    }

    /// Add a member to a live channel (started on the next `activate`/`wake`).
    pub fn add_agent(&self, chan: &str, s: AgentSpec) -> Result<()> {
        let max = self.inner.settings.max_channel_agents;
        self.with(chan, |c| {
            c.add_agent(
                ChannelAgent {
                    id: s.id,
                    agent: s.agent,
                    role: s.role,
                    task: s.task,
                    orchestrator: false,
                    listen: s.listen,
                    session_id: None,
                    state: AgentState::Done,
                },
                max,
            )
        })??;
        self.persist(chan);
        Ok(())
    }

    pub fn set_listen(&self, chan: &str, member: &str, mode: ListenMode) -> Result<()> {
        self.with(chan, |c| {
            let m = c
                .member_mut(member)
                .ok_or_else(|| anyhow!("no member `{member}`"))?;
            if m.orchestrator && mode != ListenMode::All {
                bail!("the orchestrator always listens to all messages");
            }
            m.listen = mode;
            Ok(())
        })??;
        self.persist(chan);
        Ok(())
    }

    /// Remove a member and stop its task. Frees a slot under the member cap.
    pub fn dismiss(&self, chan: &str, member: &str) -> Result<()> {
        let id = self.with(chan, |c| {
            let i = c
                .members
                .iter()
                .position(|m| m.id.eq_ignore_ascii_case(member))
                .ok_or_else(|| anyhow!("no member `{member}`"))?;
            let m = c.members.remove(i);
            if m.orchestrator {
                c.orchestrator_id = None;
                if let Some(n) = c.members.first_mut() {
                    n.orchestrator = true;
                    n.listen = ListenMode::All;
                    c.orchestrator_id = Some(n.id.clone());
                }
            }
            Ok::<_, anyhow::Error>(m.id)
        })??;
        self.stop_member(chan, &id);
        self.persist(chan);
        Ok(())
    }

    fn stop_member(&self, chan: &str, member: &str) {
        let h = self
            .inner
            .members
            .lock()
            .unwrap()
            .remove(&(chan.to_string(), member.to_string()));
        if let Some(h) = h {
            h.task.abort();
            self.settle_all(&h.pending);
        }
    }

    /// Close a channel: cancel its members and delete its record.
    pub fn close(&self, chan: &str) -> Result<()> {
        let c = self
            .inner
            .channels
            .lock()
            .unwrap()
            .remove(chan)
            .ok_or_else(|| anyhow!("channel `{chan}` not found"))?;
        for m in &c.members {
            self.stop_member(chan, &m.id);
        }
        if let Some(p) = channel_file(&self.inner.dir, chan) {
            let _ = std::fs::remove_file(p);
        }
        self.inner.idle.notify_waiters();
        Ok(())
    }

    /// Start every terminal (`done`) member that has no task: restored channels run again.
    pub fn activate(&self, chan: &str) -> Result<()> {
        let ids: Vec<String> = self.with(chan, |c| {
            c.members
                .iter()
                .filter(|m| m.state == AgentState::Done)
                .map(|m| m.id.clone())
                .collect()
        })?;
        for id in ids {
            self.start_member(chan, &id);
        }
        Ok(())
    }

    /// Restart a terminal member (the only way a `failed` one runs again).
    pub fn wake(&self, chan: &str, member: &str) -> Result<()> {
        let id = self.with(chan, |c| {
            let m = c
                .member(member)
                .ok_or_else(|| anyhow!("no member `{member}`"))?;
            if !m.state.is_terminal() {
                bail!(
                    "member `{}` is {} (only terminal members can be woken)",
                    m.id,
                    m.state.as_str()
                );
            }
            Ok(m.id.clone())
        })??;
        self.start_member(chan, &id);
        Ok(())
    }

    fn set_state(&self, chan: &str, member: &str, st: AgentState) {
        let _ = self.with(chan, |c| {
            if let Some(m) = c.member_mut(member) {
                m.state = st;
            }
        });
    }

    fn start_member(&self, chan: &str, member: &str) {
        self.stop_member(chan, member);
        self.set_state(chan, member, AgentState::Pending);
        let (tx, rx) = mpsc::unbounded_channel();
        let hub = self.clone();
        let (c, m) = (chan.to_string(), member.to_string());
        // The start-up token keeps `wait_idle` from returning before the member announced itself.
        let pending = Arc::new(AtomicUsize::new(1));
        self.inner.inflight.fetch_add(1, Ordering::SeqCst);
        let p2 = pending.clone();
        let task = tokio::spawn(async move { hub.member_loop(c, m, rx, p2).await });
        self.inner.members.lock().unwrap().insert(
            (chan.to_string(), member.to_string()),
            MemberHandle { tx, task, pending },
        );
    }

    fn inflight_sub(&self, n: usize) {
        if n > 0 && self.inner.inflight.fetch_sub(n, Ordering::SeqCst) == n {
            self.inner.idle.notify_waiters();
        }
    }

    /// One unit of a member's pending work is finished.
    #[allow(deprecated)] // `try_update` needs a newer toolchain than the MSRV
    fn settle_one(&self, pending: &AtomicUsize) {
        if pending
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |p| p.checked_sub(1))
            .is_ok()
        {
            self.inflight_sub(1);
        }
    }

    /// Everything a member still owed is void (stopped, failed, dismissed).
    fn settle_all(&self, pending: &AtomicUsize) {
        self.inflight_sub(pending.swap(0, Ordering::SeqCst));
    }

    /// Queue deliveries into member inboxes. A member without a live task bounces.
    fn dispatch(&self, chan: &str, deliveries: Vec<Delivery>) {
        for d in deliveries {
            let sent = {
                let g = self.inner.members.lock().unwrap();
                g.get(&(chan.to_string(), d.to.clone()))
                    .map(|h| {
                        h.pending.fetch_add(1, Ordering::SeqCst);
                        self.inner.inflight.fetch_add(1, Ordering::SeqCst);
                        let ok = h.tx.send(d.msg.clone()).is_ok();
                        if !ok {
                            self.settle_one(&h.pending);
                        }
                        ok
                    })
                    .unwrap_or(false)
            };
            if !sent {
                let _ = self.with(chan, |c| {
                    c.system(
                        format!("@{} is not running (wake it first)", d.to),
                        Some(&d.msg.id),
                    )
                });
            }
        }
    }

    /// Post a message as `sender` (a human name or a member id) and route it.
    pub fn post(&self, chan: &str, p: Post) -> Result<ChannelMessage> {
        let (msg, deliveries) = self.with(chan, |c| c.post(p))?;
        self.persist(chan);
        self.dispatch(chan, deliveries);
        self.persist(chan);
        Ok(msg)
    }

    /// Wait until no delivered message is unprocessed. False on timeout.
    pub async fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.inner.idle.notified();
            tokio::pin!(notified);
            // Register interest before checking, so a wake between check and await is not lost.
            notified.as_mut().enable();
            if self.inner.inflight.load(Ordering::SeqCst) == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.inner.inflight.load(Ordering::SeqCst) == 0;
            }
        }
    }

    /// Discard one member's conversation (or, with `member = None`, every member's plus the
    /// shared log). A member mid-turn is refused rather than destroyed.
    pub fn clear_context(&self, chan: &str, member: Option<&str>) -> Result<Vec<String>> {
        let busy: Vec<String> = self.with(chan, |c| {
            c.members
                .iter()
                .filter(|m| member.is_none_or(|x| m.id.eq_ignore_ascii_case(x)))
                .filter(|m| matches!(m.state, AgentState::Working | AgentState::Pending))
                .map(|m| m.id.clone())
                .collect()
        })?;
        if !busy.is_empty() {
            bail!("turn_in_flight: {} still working", busy.join(", "));
        }
        let cleared = self.with(chan, |c| {
            let mut out = vec![];
            for m in c.members.iter_mut() {
                if member.is_none_or(|x| m.id.eq_ignore_ascii_case(x)) {
                    m.session_id = None;
                    out.push(m.id.clone());
                }
            }
            if member.is_none() {
                c.messages.clear();
                c.exchange_counts.clear();
            }
            out
        })?;
        self.persist(chan);
        for m in &cleared {
            if let Some(sink) = crate::crewlog_emit::MemberSink::new(
                &crate::crewlog_emit::root_beside_sessions(self.inner.engine.sessions().root()),
                m,
            ) {
                sink.reset();
            }
        }
        Ok(cleared)
    }

    // ------------------------------------------------------------ member task

    fn ensure_session(&self, chan: &str, member: &str) -> Result<String> {
        let (existing, agent, cwd) = self.with(chan, |c| {
            let m = c.member(member).cloned();
            (
                m.as_ref().and_then(|m| m.session_id.clone()),
                m.map(|m| m.agent).unwrap_or_default(),
                c.cwd.clone(),
            )
        })?;
        let eng = &self.inner.engine;
        if let Some(sid) = existing {
            if eng.sessions().meta(&sid).is_ok() {
                return Ok(sid);
            }
        }
        let meta = eng.new_session(Some(&agent), &cwd)?;
        let sid = meta.id;
        let _ = eng.sessions().update_meta(&sid, |m| {
            m.title = format!("channel member {member}");
        });
        self.with(chan, |c| {
            if let Some(m) = c.member_mut(member) {
                m.session_id = Some(sid.clone());
            }
        })?;
        Ok(sid)
    }

    /// Refresh the member's identity text (roster, rules) and containment in its session binding.
    fn refresh_identity(&self, chan: &str, member: &str, sid: &str) {
        let Ok(text) = self.with(chan, |c| {
            let roster: Vec<String> = c
                .members
                .iter()
                .map(|m| {
                    format!(
                        "- @{} ({}){}",
                        m.id,
                        m.role,
                        if m.orchestrator { " orchestrator" } else { "" }
                    )
                })
                .collect();
            let me = c.member(member).cloned();
            format!(
                "# Channel\nYou are `{member}`{} in the shared channel \"{}\" with:\n{}\n\
                 Coordinate only through your reply: it is posted to the channel. Hand work to a teammate by \
                 writing @name in your reply. Do not try to spawn subagents or control other sessions; those \
                 tools are not available. Keep replies short and say when you are done.",
                me.map(|m| format!(" ({})", m.role)).unwrap_or_default(),
                c.topic,
                roster.join("\n")
            )
        }) else {
            return;
        };
        let _ =
            crate::crews::update_session_binding(self.inner.engine.sessions().root(), sid, |b| {
                b.identity = Some(text);
                b.blocked_tools = BLOCKED_TOOLS.iter().map(|s| s.to_string()).collect();
            });
    }

    async fn member_loop(
        self,
        chan: String,
        member: String,
        mut rx: mpsc::UnboundedReceiver<ChannelMessage>,
        pending: Arc<AtomicUsize>,
    ) {
        let sid = match self.ensure_session(&chan, &member) {
            Ok(s) => s,
            Err(e) => {
                self.fail_member(
                    &chan,
                    &member,
                    &format!("could not start: {e:#}"),
                    &mut rx,
                    &pending,
                );
                return;
            }
        };
        self.set_state(&chan, &member, AgentState::Listening);
        self.persist(&chan);
        // A new member announces itself: the orchestrator says it is ready, a specialist posts its
        // task and @mentions the orchestrator.
        let intro = self
            .with(&chan, |c| {
                let m = c.member(&member).cloned()?;
                if c.messages.iter().any(|x| x.sender == m.id) {
                    return None;
                }
                Some(if m.orchestrator {
                    format!("{} is ready.", m.id)
                } else if !m.task.trim().is_empty() {
                    let orch = c.orchestrator_id.clone().unwrap_or_default();
                    format!("Task: {} @{orch}", m.task.trim())
                } else {
                    return None;
                })
            })
            .ok()
            .flatten();
        if let Some(text) = intro {
            let silent = self
                .with(&chan, |c| c.member(&member).is_some_and(|m| m.orchestrator))
                .unwrap_or(true);
            let _ = self.post(
                &chan,
                Post {
                    sender: member.clone(),
                    text,
                    silent,
                    ..Default::default()
                },
            );
        }
        self.settle_one(&pending); // the start-up token
        while let Some(msg) = rx.recv().await {
            self.set_state(&chan, &member, AgentState::Working);
            self.refresh_identity(&chan, &member, &sid);
            let prompt = format!(
                "{} said{}:\n{}",
                msg.sender,
                if msg.thread_id.is_some() {
                    " (in a thread)"
                } else {
                    ""
                },
                msg.text
            );
            let (tx, mut erx) = tokio::sync::mpsc::unbounded_channel();
            let drain = tokio::spawn(async move { while erx.recv().await.is_some() {} });
            let res = self.inner.engine.run_turn(&sid, &prompt, tx).await;
            drain.abort();
            match res {
                Ok(r) => {
                    let text = crate::redact::redact(r.text.trim());
                    if !text.is_empty() {
                        let top_level_human = msg.kind == "human" && msg.reply_to.is_none();
                        let is_orch = self
                            .with(&chan, |c| {
                                c.orchestrator_id.as_deref() == Some(member.as_str())
                            })
                            .unwrap_or(false);
                        // The orchestrator answers a top-level human request, and reports back
                        // after a specialist's work, at the top level; everything else
                        // coordinates in the trigger's thread.
                        let reply_to = if is_orch && (top_level_human || msg.kind == "agent") {
                            None
                        } else {
                            Some(msg.id.clone())
                        };
                        let redactions = text.matches("[REDACTED").count();
                        let posted = self.post(
                            &chan,
                            Post {
                                sender: member.clone(),
                                text,
                                reply_to,
                                ..Default::default()
                            },
                        );
                        // A reply that carried a redaction placeholder is followed by a display-only
                        // notice (never delivered to a member), in the same thread.
                        if redactions > 0 {
                            let anchor = posted.ok().map(|m| m.id);
                            let _ = self.with(&chan, |c| {
                                c.system(
                                    format!(
                                        "redaction_notice: @{member}'s reply contained {redactions} secret-looking value(s), replaced with [REDACTED] tags"
                                    ),
                                    anchor.as_deref(),
                                )
                            });
                        }
                    }
                    self.set_state(&chan, &member, AgentState::Listening);
                    self.persist(&chan);
                    self.settle_one(&pending);
                }
                Err(e) => {
                    self.fail_member(&chan, &member, &format!("error: {e:#}"), &mut rx, &pending);
                    return;
                }
            }
        }
    }

    /// Post one system message, mark the member failed and settle its unread inbox.
    fn fail_member(
        &self,
        chan: &str,
        member: &str,
        why: &str,
        rx: &mut mpsc::UnboundedReceiver<ChannelMessage>,
        pending: &AtomicUsize,
    ) {
        let _ = self.with(chan, |c| {
            c.system(format!("@{member} {}", crate::redact::redact(why)), None);
            if let Some(m) = c.member_mut(member) {
                m.state = AgentState::Failed;
            }
        });
        self.persist(chan);
        rx.close();
        while rx.try_recv().is_ok() {}
        self.settle_all(pending);
        self.inner.idle.notify_waiters();
    }
}

// ---------------------------------------------------------------- CLI

#[derive(clap::Subcommand, Debug, Clone)]
pub enum ChannelCmd {
    /// Create a channel. Members are `name` or `name=agent` (agent may be `crew:<crew>`).
    Create {
        topic: String,
        #[arg(long = "member")]
        members: Vec<String>,
        /// Start from a preset (`channel presets` lists them); --member/--task add to or override it.
        #[arg(long)]
        preset: Option<String>,
        /// Member that coordinates (default: the first).
        #[arg(long)]
        orchestrator: Option<String>,
        /// `member=task text` (the member introduces itself with it).
        #[arg(long = "task")]
        tasks: Vec<String>,
    },
    /// List the channel presets (built-in and `[channel_presets.<name>]` in config.toml).
    Presets,
    /// List channels.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show a channel's members and recent messages.
    Show {
        id: String,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Post a human message, run the members it reaches, and print what they said.
    Post {
        id: String,
        text: Vec<String>,
        /// Reply in the thread of this message id.
        #[arg(long)]
        thread: Option<String>,
        /// Post as this name (default `human`).
        #[arg(long = "as", default_value = HUMAN)]
        sender: String,
        /// Record only; do not start members or wait.
        #[arg(long)]
        no_wait: bool,
        /// Seconds to wait for the members to settle.
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// Add a member.
    AddAgent {
        id: String,
        name: String,
        #[arg(long, default_value = "dev-team")]
        agent: String,
        #[arg(long)]
        role: Option<String>,
        #[arg(long, default_value = "")]
        task: String,
        #[arg(long, default_value = "mention")]
        listen: String,
    },
    /// Change a member's listen mode (all | mention | silent).
    Listen {
        id: String,
        member: String,
        mode: String,
    },
    /// Remove a member.
    Dismiss { id: String, member: String },
    /// Restart a terminal member and let it run.
    Wake {
        id: String,
        member: String,
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Discard one member's context (`--member`) or every member's plus the shared log.
    ClearContext {
        id: String,
        #[arg(long)]
        member: Option<String>,
    },
    /// Close a channel and delete its record.
    Close { id: String },
}

fn fmt_msg(m: &ChannelMessage) -> String {
    let th = match (&m.thread_id, &m.reply_to) {
        (Some(t), Some(r)) => format!(" (thread {t}, reply to {r})"),
        _ => String::new(),
    };
    format!(
        "[{}] {} {}{}: {}",
        m.ts.format("%H:%M:%S"),
        m.id,
        m.sender,
        th,
        m.text.trim()
    )
}

fn parse_member(s: &str) -> Result<AgentSpec> {
    let (id, agent) = s.split_once('=').unwrap_or((s, "dev-team"));
    crate::crews::valid_name(id.trim())?;
    Ok(AgentSpec::new(id.trim(), agent.trim()))
}

/// A named channel layout: members (`name` or `name=agent`), orchestrator and starting tasks.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Preset {
    pub members: Vec<String>,
    pub orchestrator: Option<String>,
    pub tasks: BTreeMap<String, String>,
}

fn builtin_presets() -> BTreeMap<String, Preset> {
    let t = |a: &[(&str, &str)]| {
        a.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    BTreeMap::from([
        (
            "dev-review".to_string(),
            Preset {
                members: vec!["lead".into(), "dev".into(), "reviewer".into()],
                orchestrator: Some("lead".into()),
                tasks: t(&[
                    (
                        "dev",
                        "Implement what the lead assigns and report what changed.",
                    ),
                    (
                        "reviewer",
                        "Review the dev's changes for bugs and missing tests; report findings.",
                    ),
                ]),
            },
        ),
        (
            "research".to_string(),
            Preset {
                members: vec!["lead".into(), "researcher".into(), "critic".into()],
                orchestrator: Some("lead".into()),
                tasks: t(&[
                    (
                        "researcher",
                        "Gather and summarise evidence on the lead's question.",
                    ),
                    (
                        "critic",
                        "Challenge the researcher's claims and look for gaps.",
                    ),
                ]),
            },
        ),
    ])
}

/// Built-in presets overlaid with `[channel_presets.<name>]` from the user's config.toml.
pub fn presets_from(cfg: Option<&toml::Table>) -> BTreeMap<String, Preset> {
    let mut all = builtin_presets();
    if let Some(toml::Value::Table(t)) = cfg.and_then(|c| c.get("channel_presets")) {
        for (k, v) in t {
            if crate::crews::valid_name(k).is_err() {
                continue;
            }
            if let Ok(p) = v.clone().try_into::<Preset>() {
                if !p.members.is_empty() {
                    all.insert(k.clone(), p);
                }
            }
        }
    }
    all
}

pub fn presets() -> BTreeMap<String, Preset> {
    let cfg = std::fs::read_to_string(crate::paths::config_file())
        .ok()
        .and_then(|s| s.parse::<toml::Table>().ok());
    presets_from(cfg.as_ref())
}

pub async fn run_cmd(cmd: ChannelCmd, engine: Engine, cwd: &Path) -> Result<()> {
    let hub = Hub::default_for(engine);
    match cmd {
        ChannelCmd::Presets => {
            for (name, p) in presets() {
                println!(
                    "{name}: members {} (orchestrator {})",
                    p.members.join(", "),
                    p.orchestrator.as_deref().unwrap_or("first")
                );
            }
        }
        ChannelCmd::Create {
            topic,
            mut members,
            preset,
            mut orchestrator,
            mut tasks,
        } => {
            if let Some(name) = &preset {
                let p = presets()
                    .remove(name.as_str())
                    .ok_or_else(|| anyhow!("unknown preset `{name}` (see `channel presets`)"))?;
                let mut m = p.members.clone();
                m.extend(members);
                members = m;
                orchestrator = orchestrator.or(p.orchestrator);
                let mut t: Vec<String> = p.tasks.iter().map(|(k, v)| format!("{k}={v}")).collect();
                t.extend(tasks);
                tasks = t;
            }
            if members.is_empty() {
                bail!("give --member (repeatable) or --preset");
            }
            let mut specs = members
                .iter()
                .map(|m| parse_member(m))
                .collect::<Result<Vec<_>>>()?;
            if let Some(o) = &orchestrator {
                specs
                    .iter_mut()
                    .find(|s| s.id.eq_ignore_ascii_case(o))
                    .ok_or_else(|| anyhow!("orchestrator `{o}` is not among --member"))?
                    .orchestrator = true;
            }
            for t in tasks {
                let (who, text) = t
                    .split_once('=')
                    .ok_or_else(|| anyhow!("--task wants member=text"))?;
                specs
                    .iter_mut()
                    .find(|s| s.id.eq_ignore_ascii_case(who))
                    .ok_or_else(|| anyhow!("no member `{who}` for --task"))?
                    .task = text.into();
            }
            let id = hub.create(&topic, specs, cwd)?;
            println!("{id}");
        }
        ChannelCmd::List { json } => {
            let all = hub.list();
            if json {
                println!("{}", serde_json::to_string_pretty(&all)?);
            } else if all.is_empty() {
                println!("no channels (dev-team channel create ...)");
            }
            if !json {
                for c in all {
                    println!(
                        "{}  {}  members: {}  messages: {}",
                        c.id,
                        c.topic,
                        c.members
                            .iter()
                            .map(|m| m.id.as_str())
                            .collect::<Vec<_>>()
                            .join(","),
                        c.messages.len()
                    );
                }
            }
        }
        ChannelCmd::Show { id, limit, json } => {
            let c = hub.get(&hub.resolve(&id)?)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&c)?);
            } else {
                println!("{} - {}", c.id, c.topic);
                for m in &c.members {
                    println!(
                        "  @{} agent={} role={} listen={:?}{}",
                        m.id,
                        m.agent,
                        m.role,
                        m.listen,
                        if m.orchestrator {
                            " [orchestrator]"
                        } else {
                            ""
                        }
                    );
                }
                for m in c.since(None, limit) {
                    println!("{}", fmt_msg(m));
                }
            }
        }
        ChannelCmd::Post {
            id,
            text,
            thread,
            sender,
            no_wait,
            timeout,
        } => {
            let id = hub.resolve(&id)?;
            let text = text.join(" ");
            if text.trim().is_empty() {
                bail!("empty message");
            }
            if !no_wait {
                hub.activate(&id)?;
            }
            let before = hub.get(&id)?.messages.last().map(|m| m.id.clone());
            let posted = hub.post(
                &id,
                Post {
                    sender,
                    text: crate::redact::redact(&text),
                    reply_to: thread,
                    silent: no_wait,
                    ..Default::default()
                },
            )?;
            if !no_wait && !hub.wait_idle(Duration::from_secs(timeout)).await {
                eprintln!("(timed out after {timeout}s; members may still be working)");
            }
            let c = hub.get(&id)?;
            let since = before.or(Some(posted.id.clone()));
            let from = c.since(since.as_deref(), MESSAGE_CAP);
            for m in from {
                println!("{}", fmt_msg(m));
            }
        }
        ChannelCmd::AddAgent {
            id,
            name,
            agent,
            role,
            task,
            listen,
        } => {
            let id = hub.resolve(&id)?;
            crate::crews::valid_name(&name)?;
            let mut s = AgentSpec::new(&name, &agent);
            if let Some(r) = role {
                s.role = r;
            }
            s.task = task;
            s.listen = listen.parse()?;
            hub.add_agent(&id, s)?;
            println!("added @{name}");
        }
        ChannelCmd::Listen { id, member, mode } => {
            let id = hub.resolve(&id)?;
            hub.set_listen(&id, &member, mode.parse()?)?;
        }
        ChannelCmd::Dismiss { id, member } => {
            let id = hub.resolve(&id)?;
            hub.dismiss(&id, &member)?;
            println!("dismissed @{member}");
        }
        ChannelCmd::Wake {
            id,
            member,
            timeout,
        } => {
            let id = hub.resolve(&id)?;
            hub.wake(&id, &member)?;
            hub.wait_idle(Duration::from_secs(timeout)).await;
            println!("woke @{member}");
        }
        ChannelCmd::ClearContext { id, member } => {
            let id = hub.resolve(&id)?;
            let done = hub.clear_context(&id, member.as_deref())?;
            println!("cleared: {}", done.join(", "));
        }
        ChannelCmd::Close { id } => {
            let id = hub.resolve(&id)?;
            hub.close(&id)?;
            println!("closed {id}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
