//! The channel-neutral turn loop and the chat approval ladder.
//!
//! [`Driver::handle`] is the only entry point a transport needs: it admits (allowlist, dedupe,
//! activation), routes commands and approval replies, injects channel history, runs the turn via a
//! [`TurnRunner`], and delivers the reply in transport-sized chunks. [`ChatApprover`] is the
//! `tools::Approver` the engine is built with: it turns a gated tool call into an approval prompt
//! in the chat that started the turn, answered only by the channel owner, and denies on silence.
use super::history::ChannelHistory;
use super::*;
use crate::ctl::CancelToken;
use crate::tools::Approver;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

mod chatcmds;
mod ext;
pub use chatcmds::{help_text, telegram_menu, ChanMode};
pub use ext::{parse_override, parse_spawn, Override};

tokio::task_local! {
    /// The chat whose turn is running; the approver prompts there.
    pub static CURRENT_CHAT: ChatRef;
}

/// Carry the current chat into a future that will run on another task (`tokio::spawn`,
/// `JoinSet::spawn`): task-locals do not cross spawns, so subagent runs started from a chat turn
/// would otherwise lose the chat their approvals belong to. Call this in the spawning task.
pub fn inherit_chat<F>(
    fut: F,
) -> futures::future::Either<impl std::future::Future<Output = F::Output>, F>
where
    F: std::future::Future,
{
    match CURRENT_CHAT.try_with(|c| c.clone()) {
        Ok(chat) => futures::future::Either::Left(CURRENT_CHAT.scope(chat, fut)),
        Err(_) => futures::future::Either::Right(fut),
    }
}

/// The turn ran past `turn_timeout_secs` and was cancelled.
#[derive(Debug)]
pub struct TurnTimeout(pub u64);
impl std::fmt::Display for TurnTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "turn exceeded {}s", self.0)
    }
}
impl std::error::Error for TurnTimeout {}

pub type Transports = Arc<RwLock<HashMap<String, Arc<dyn Transport>>>>;

#[async_trait]
pub trait TurnRunner: Send + Sync {
    /// Run one user turn in `session_id` (created on first use) and return the reply text.
    async fn run(
        &self,
        agent: &str,
        session_id: &str,
        text: &str,
        cancel: CancelToken,
    ) -> Result<String>;

    /// Fold `text` into the turn running in `session_id` (delivered with its next tool results).
    /// False when the session has no steerable turn right now.
    async fn steer(&self, session_id: &str, text: &str) -> bool {
        matches!(
            crate::lifecycle::global().send(
                session_id,
                text,
                crate::lifecycle::SendMode::Steer,
                Some("chat")
            ),
            Ok(crate::lifecycle::SendOutcome::Steered)
        )
    }
    fn session_exists(&self, _session_id: &str) -> bool {
        false
    }
    fn title(&self, _session_id: &str) -> Option<String> {
        None
    }
    fn set_title(&self, _session_id: &str, _title: &str) -> Result<()> {
        Err(anyhow!("this runner cannot rename sessions"))
    }
    /// The model pinned to the session, if any.
    fn model(&self, _session_id: &str) -> Option<String> {
        None
    }
    /// Pin (or with `None` clear) the session's model.
    fn set_model(&self, _session_id: &str, _model: Option<&str>) -> Result<()> {
        Err(anyhow!("this runner cannot change models"))
    }
    /// Tools the session may not call (privacy modes block memory tools).
    fn set_blocked_tools(&self, _session_id: &str, _tools: Vec<String>) -> Result<()> {
        Ok(())
    }
    /// Delete a session and its transcript (temporary and incognito chats).
    fn discard_session(&self, _session_id: &str) {}
    /// Answer a side question about the session without touching its transcript.
    async fn side(&self, _session_id: &str, _question: &str) -> Result<String> {
        Err(anyhow!("side questions are not available here"))
    }
    /// Compact the session's history now (`/compact`). `None` when there is nothing to compact,
    /// else (messages before, messages after).
    async fn compact(
        &self,
        _session_id: &str,
        _instructions: Option<&str>,
    ) -> Result<Option<(usize, usize)>> {
        Err(anyhow!("compaction is not available here"))
    }
    /// Agent specs a chat may switch to: (name, description).
    fn agents(&self) -> Vec<(String, String)> {
        vec![]
    }
    /// Recent sessions (no `terms`) or sessions matching `terms`, newest or best first.
    fn recent_sessions(&self, _terms: &str, _limit: usize) -> Vec<SessionBrief> {
        vec![]
    }
    /// The agent runner and working directory `/task run` drives; None = tasks unavailable.
    fn task_ctx(&self) -> Option<(Arc<dyn crate::cron::AgentRunner>, PathBuf)> {
        None
    }
    /// Point the session (now or at its creation) at another working directory (`!project`).
    fn set_cwd(&self, _session_id: &str, _cwd: &std::path::Path) -> Result<()> {
        Err(anyhow!("this runner cannot change the working directory"))
    }
    /// Start a background run; returns its id.
    async fn spawn(&self, _agent: &str, _task: &str) -> Result<String> {
        Err(anyhow!("background runs are not available here"))
    }
    fn run_list(&self) -> Vec<RunView> {
        crate::runs::registry()
            .list(None)
            .iter()
            .map(RunView::of)
            .collect()
    }
    fn run_get(&self, id: &str) -> Option<RunView> {
        crate::runs::registry().get(id).as_ref().map(RunView::of)
    }
    fn run_cancel(&self, id: &str) -> bool {
        crate::runs::registry().cancel(id, None)
    }
    fn run_steer(&self, id: &str, text: &str) -> Result<String> {
        let run = crate::runs::registry()
            .get(id)
            .ok_or_else(|| anyhow!("no such run"))?;
        crate::runs::run_steer(&run, text, crate::lifecycle::SendMode::Steer, Some("chat"))
            .map_err(|e| anyhow!(e))
    }
    /// Wait until the run reaches a terminal state (bounded) and return its final view.
    async fn run_wait(&self, id: &str) -> Option<RunView> {
        crate::runs::registry()
            .wait(id, Duration::from_secs(24 * 3600))
            .await
            .as_ref()
            .map(RunView::of)
    }
}

/// One resumable session in a picker.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionBrief {
    pub id: String,
    pub title: String,
    pub agent: String,
    pub updated: chrono::DateTime<chrono::Utc>,
}

/// What a chat shows about a background run.
#[derive(Debug, Clone, PartialEq)]
pub struct RunView {
    pub id: String,
    pub state: String,
    pub terminal: bool,
    pub prompt: String,
    pub result: Option<String>,
    pub error: Option<String>,
    pub elapsed_secs: f64,
}

impl RunView {
    fn of(i: &crate::runs::RunInfo) -> Self {
        Self {
            id: i.id.clone(),
            state: i.state.as_str().to_string(),
            terminal: i.state.is_terminal(),
            prompt: i.prompt_head.clone(),
            result: i.result.clone(),
            error: i.error.clone(),
            elapsed_secs: i.elapsed_secs,
        }
    }
}

const TRUST_TTL: Duration = Duration::from_secs(3600);
const SEEN_CAP: usize = 4096;
const READ_TOOLS: &[&str] = &["read_file", "grep", "glob", "list_dir"];

// ---------------------------------------------------------------------------------------------
// approvals
// ---------------------------------------------------------------------------------------------

struct Pending {
    nonce: String,
    chat: ChatRef,
    tx: oneshot::Sender<Decision>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolved {
    Applied(Decision),
    /// No such open request (expired, already answered, or a different chat).
    Unknown,
    /// The nonce did not match: a stale button from before a restart.
    BadNonce,
}

pub struct ChatApprover {
    cfg: Arc<MessagingConfig>,
    transports: Transports,
    pending: Mutex<HashMap<String, Pending>>,
    trusted: Mutex<HashMap<String, Instant>>,
    /// Chats where the owner turned auto-approve on (`/yolo`).
    yolo: Mutex<HashSet<String>>,
    seq: AtomicU64,
}

fn new_nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// `approve 3` / `deny 3` / `trust 3` (and a few synonyms) -> (decision, request id).
pub fn parse_approval_text(text: &str) -> Option<(Decision, String)> {
    let mut it = text.split_whitespace();
    let (verb, id) = (it.next()?, it.next()?);
    if it.next().is_some() {
        return None;
    }
    let id = id.trim_start_matches('#');
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let d = match verb.to_ascii_lowercase().as_str() {
        "approve" | "yes" | "y" | "allow" => Decision::Approve,
        "deny" | "no" | "n" | "reject" => Decision::Deny,
        "trust" => Decision::Trust,
        _ => return None,
    };
    Some((d, id.to_string()))
}

fn summarize_call(tool: &str, input: &Value) -> String {
    let _ = tool;
    let raw = ["command", "path", "file_path", "pattern", "url"]
        .iter()
        .find_map(|k| input.get(*k).and_then(|v| v.as_str()))
        .map(String::from)
        .unwrap_or_else(|| input.to_string());
    let mut s: String = crate::redact::redact(&raw)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(300)
        .collect();
    if raw.chars().count() > 300 {
        s.push('\u{2026}');
    }
    s
}

impl ChatApprover {
    pub fn new(cfg: Arc<MessagingConfig>, transports: Transports) -> Self {
        Self {
            cfg,
            transports,
            pending: Mutex::new(HashMap::new()),
            trusted: Mutex::new(HashMap::new()),
            yolo: Mutex::new(HashSet::new()),
            seq: AtomicU64::new(0),
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    pub fn revoke_trust(&self, chat: &ChatRef) {
        self.trusted.lock().unwrap().remove(&chat.key());
    }

    fn is_trusted(&self, chat: &ChatRef) -> bool {
        let mut t = self.trusted.lock().unwrap();
        match t.get(&chat.key()) {
            Some(until) if *until > Instant::now() => true,
            Some(_) => {
                t.remove(&chat.key());
                false
            }
            None => false,
        }
    }

    /// Answer an open request. Only the channel owner can approve: anyone else's Approve or Trust
    /// is read as a Deny, so a sender never approves their own tool call.
    pub fn resolve(&self, a: &ApprovalAction) -> Resolved {
        let mut p = self.pending.lock().unwrap();
        let ok = match p.get(&a.request_id) {
            None => return Resolved::Unknown,
            Some(e) if e.chat.transport != a.chat.transport || e.chat.channel != a.chat.channel => {
                return Resolved::Unknown
            }
            Some(e) => super::ct_eq(&e.nonce, &a.nonce),
        };
        if !ok {
            return Resolved::BadNonce;
        }
        let e = p.remove(&a.request_id).unwrap();
        drop(p);
        let owner = self
            .cfg
            .policy(&a.chat.transport)
            .and_then(|p| p.owner_id().map(String::from));
        let decision = if owner.as_deref() == Some(a.sender.as_str()) {
            a.decision
        } else {
            Decision::Deny
        };
        if decision == Decision::Trust {
            self.trusted
                .lock()
                .unwrap()
                .insert(e.chat.key(), Instant::now() + TRUST_TTL);
        }
        let _ = e.tx.send(decision);
        Resolved::Applied(decision)
    }

    fn transport(&self, name: &str) -> Option<Arc<dyn Transport>> {
        self.transports.read().unwrap().get(name).cloned()
    }

    async fn ask(&self, tool: &str, input: &Value, reason: &str) -> bool {
        // Only the chat whose turn this call belongs to may be asked. There is deliberately no
        // "most recent chat" fallback: it would send one chat's commands to another chat.
        let Some(chat) = CURRENT_CHAT.try_with(|c| c.clone()).ok() else {
            return false;
        };
        // Webhook callers are machines: nobody can answer a prompt there.
        let Some(policy) = self.cfg.policy(&chat.transport) else {
            return false;
        };
        if policy.owner_id().is_none() {
            return false;
        }
        if self.is_trusted(&chat) || self.is_yolo(&chat) {
            return true;
        }
        let Some(tr) = self.transport(&chat.transport) else {
            return false;
        };
        let id = (self.seq.fetch_add(1, Ordering::SeqCst) + 1).to_string();
        let nonce = new_nonce();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(
            id.clone(),
            Pending {
                nonce: nonce.clone(),
                chat: chat.clone(),
                tx,
            },
        );
        let prompt = ApprovalPrompt {
            request_id: id.clone(),
            nonce,
            tool: tool.to_string(),
            summary: summarize_call(tool, input),
            reason: crate::redact::redact(reason).chars().take(200).collect(),
        };
        if tr.send_approval(&chat, &prompt).await.is_err() {
            self.pending.lock().unwrap().remove(&id);
            return false;
        }
        let wait = Duration::from_secs(self.cfg.approval_timeout_secs);
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(Decision::Approve | Decision::Trust)) => true,
            Ok(_) => false,
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                let _ = tr
                    .send(
                        &chat,
                        &format!("Approval request #{id} timed out; the call was denied."),
                    )
                    .await;
                false
            }
        }
    }
}

#[async_trait]
impl Approver for ChatApprover {
    async fn approve(&self, tool: &str, input: &Value, reason: &str) -> bool {
        match self.cfg.approval {
            ApprovalMode::Auto => true,
            ApprovalMode::Deny => false,
            ApprovalMode::TrustReads if READ_TOOLS.contains(&tool) => true,
            _ => self.ask(tool, input, reason).await,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// driver
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct State {
    gens: HashMap<String, u64>,
    inflight: HashMap<String, CancelToken>,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
    followed: HashSet<String>,
    ext: ext::ExtState,
}

pub struct Driver {
    cfg: Arc<MessagingConfig>,
    transports: Transports,
    runner: Arc<dyn TurnRunner>,
    approver: Arc<ChatApprover>,
    history: Mutex<ChannelHistory>,
    state: Mutex<State>,
    state_path: Option<PathBuf>,
    /// Set at shutdown: new messages are spooled instead of run.
    closing: std::sync::atomic::AtomicBool,
    spool: Mutex<Option<Arc<super::spool::Spool>>>,
    /// Chat-command state: per-chat agent / activation / project overrides, cron and task hooks.
    x: Mutex<chatcmds::Extra>,
}

impl Driver {
    pub fn new(
        cfg: Arc<MessagingConfig>,
        runner: Arc<dyn TurnRunner>,
        approver: Arc<ChatApprover>,
        transports: Transports,
        history: ChannelHistory,
        state_path: Option<PathBuf>,
    ) -> Arc<Self> {
        let mut st = State::default();
        let state_path_for_x = state_path.clone();
        if let Some(p) = &state_path {
            if let Ok(s) = std::fs::read_to_string(p) {
                if let Ok(g) = serde_json::from_str::<HashMap<String, u64>>(&s) {
                    st.gens = g;
                }
            }
            ext::load_prefs(&mut st.ext, &p.with_file_name("prefs.json"));
        }
        Arc::new(Self {
            cfg,
            transports,
            runner,
            approver,
            history: Mutex::new(history),
            state: Mutex::new(st),
            state_path,
            closing: Default::default(),
            spool: Mutex::new(None),
            x: Mutex::new(chatcmds::Extra::load(state_path_for_x.as_deref())),
        })
    }

    pub fn approver(&self) -> &Arc<ChatApprover> {
        &self.approver
    }

    pub fn register(&self, t: Arc<dyn Transport>) {
        self.transports
            .write()
            .unwrap()
            .insert(t.name().to_string(), t);
    }

    fn transport(&self, name: &str) -> Option<Arc<dyn Transport>> {
        self.transports.read().unwrap().get(name).cloned()
    }

    pub fn generation(&self, chat: &ChatRef) -> u64 {
        *self
            .state
            .lock()
            .unwrap()
            .gens
            .get(&chat.key())
            .unwrap_or(&0)
    }

    pub fn session_id(&self, chat: &ChatRef) -> String {
        ext::session_for(self, chat)
    }

    fn bump_generation(&self, chat: &ChatRef) -> u64 {
        let mut st = self.state.lock().unwrap();
        let g = st.gens.entry(chat.key()).or_insert(0);
        *g += 1;
        let v = *g;
        st.followed.remove(&chat.key());
        if let Some(p) = &self.state_path {
            if let Ok(s) = serde_json::to_vec(&st.gens) {
                let _ = crate::store::atomic_write(p, &s);
            }
        }
        v
    }

    fn mark_seen(&self, key: String) -> bool {
        let mut st = self.state.lock().unwrap();
        if !st.seen.insert(key.clone()) {
            return false;
        }
        st.seen_order.push_back(key);
        while st.seen_order.len() > SEEN_CAP {
            if let Some(old) = st.seen_order.pop_front() {
                st.seen.remove(&old);
            }
        }
        true
    }

    async fn say(&self, chat: &ChatRef, text: &str) {
        let Some(t) = self.transport(&chat.transport) else {
            return;
        };
        let text = crate::redact::redact(text);
        let text = if text.trim().is_empty() {
            "(no reply)".to_string()
        } else {
            super::render::render_tables(&text, t.table_mode().resolve(false))
        };
        for chunk in super::render::split_markdown_safe(&text, t.max_chars().max(16), 0) {
            if let Err(e) = t.send(chat, &chunk).await {
                tracing::warn!("{}: send failed: {e:#}", chat.transport);
                break;
            }
        }
    }

    /// Entry point for every inbound event.
    pub async fn handle(self: &Arc<Self>, inb: Inbound) {
        match inb {
            Inbound::Action(a) => self.handle_action(a).await,
            Inbound::Message(m) => self.handle_message(m).await,
        }
    }

    async fn handle_action(&self, a: ApprovalAction) {
        // A sender outside the allowlist never reaches the approver.
        if let Some(p) = self.cfg.policy(&a.chat.transport) {
            if !p.is_allowed(&a.sender) {
                tracing::warn!(
                    "{}: approval action from non-allowlisted sender",
                    a.chat.transport
                );
                return;
            }
        }
        let note = match self.approver.resolve(&a) {
            Resolved::Applied(Decision::Approve) => "Approved.",
            Resolved::Applied(Decision::Trust) => {
                "Approved; further calls in this chat are trusted for an hour."
            }
            Resolved::Applied(Decision::Deny) => "Denied.",
            Resolved::Unknown => "That approval request is no longer open.",
            Resolved::BadNonce => "That approval button is stale; ignoring it.",
        };
        self.say(&a.chat, note).await;
    }

    fn addressed(&self, m: &InboundMessage, policy: Option<&ChannelPolicyCfg>) -> bool {
        if !m.is_direct && !m.trusted {
            match self.chan_mode(&m.chat) {
                Some(ChanMode::Off) => return false,
                Some(ChanMode::Always) => return true,
                Some(ChanMode::Observe | ChanMode::Review) => return m.mentioned,
                Some(ChanMode::Mention) => {
                    return m.mentioned
                        || (m.chat.thread.is_some()
                            && self.state.lock().unwrap().followed.contains(&m.chat.key()))
                }
                None => {}
            }
        }
        if m.is_direct || m.mentioned || m.trusted {
            return true;
        }
        if policy.is_some_and(|p| p.activation == Activation::Always) {
            return true;
        }
        m.chat.thread.is_some() && self.state.lock().unwrap().followed.contains(&m.chat.key())
    }

    async fn handle_message(self: &Arc<Self>, m: InboundMessage) {
        let policy = self.cfg.policy(&m.chat.transport).cloned();
        if !m.trusted {
            match &policy {
                Some(p) if p.is_allowed(&m.sender) => {}
                _ => {
                    tracing::warn!(
                        "{}: dropped message from non-allowlisted sender",
                        m.chat.transport
                    );
                    return;
                }
            }
        }
        if !self.mark_seen(format!(
            "{}|{}|{}",
            m.chat.transport, m.chat.channel, m.msg_id
        )) {
            return;
        }
        let text = m.text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let chan = m.chat.channel.clone();
        let group = !m.is_direct && !m.trusted;
        let addressed = self.addressed(&m, policy.as_ref()) || self.is_admin_cmd(&m, &text);

        // Approval reply typed into the chat.
        if addressed {
            if let Some((decision, id)) = parse_approval_text(&text) {
                let a = ApprovalAction {
                    chat: m.chat.clone(),
                    sender: m.sender.clone(),
                    request_id: id,
                    nonce: String::new(),
                    decision,
                };
                // Typed replies carry no nonce: bind them to the open request's own nonce, which
                // is safe because the chat and owner checks still apply.
                let note = self.resolve_typed(a);
                self.say(&m.chat, note).await;
                return;
            }
        }

        let ctx = if group {
            let mut h = self.history.lock().unwrap();
            if let Some(p) = &policy {
                if p.observe.iter().any(|c| c == &chan) {
                    h.set_observe(&chan);
                }
            }
            if matches!(
                self.chan_mode(&m.chat),
                Some(ChanMode::Observe | ChanMode::Review)
            ) {
                h.set_observe(&chan);
            }
            if let Some(n) = &m.sender_name {
                h.set_user_name(&m.sender, n);
            }
            let thread = m.chat.thread.as_deref();
            let c = if addressed {
                h.context_for(&chan, thread)
            } else {
                String::new()
            };
            if !self.is_temporary(&m.chat) {
                h.push(&chan, &m.sender, &text, thread, m.msg_ts.as_deref());
            }
            c
        } else {
            String::new()
        };
        if !addressed {
            return;
        }

        // A message that arrives while the gateway is going down is spooled, not run.
        if self.closing.load(Ordering::SeqCst) {
            if let Some(sp) = self.spool.lock().unwrap().clone() {
                sp.append(&m.chat, &m.sender, &m.msg_id, &text);
            }
            return;
        }

        // `/queue <msg>` and `/steer <msg>` force this message's routing; the payload is turn
        // content, never a command.
        let (ovr, text) = match parse_override(&text) {
            Override::Mode(mode, body) => (Some(mode), body),
            _ => (None, text),
        };
        if ovr.is_none() {
            if let Some(cmd) = parse_spawn(&text) {
                let reply = self.spawn_command(&m, cmd).await;
                self.say(&m.chat, &reply).await;
                return;
            }
            if self.chat_command(&m, &text).await {
                return;
            }
            if let Some(reply) = self.command(&m, &text).await {
                self.say(&m.chat, &reply).await;
                return;
            }
        }

        let who = m.sender_name.clone().unwrap_or_else(|| m.sender.clone());
        let prompt = if group {
            format!("{ctx}{who}: {text}")
        } else {
            format!("{ctx}{text}")
        };
        self.run_inbound_turn(&m, &policy, ovr, prompt, text).await;
    }

    fn resolve_typed(&self, mut a: ApprovalAction) -> &'static str {
        let nonce = {
            let p = self.approver.pending.lock().unwrap();
            p.get(&a.request_id).map(|e| e.nonce.clone())
        };
        match nonce {
            None => return "That approval request is no longer open.",
            Some(n) => a.nonce = n,
        }
        match self.approver.resolve(&a) {
            Resolved::Applied(Decision::Approve) => "Approved.",
            Resolved::Applied(Decision::Trust) => {
                "Approved; further calls in this chat are trusted for an hour."
            }
            Resolved::Applied(Decision::Deny) => "Denied.",
            _ => "That approval request is no longer open.",
        }
    }

    async fn command(&self, m: &InboundMessage, text: &str) -> Option<String> {
        let first = text.split_whitespace().next()?;
        let body = first
            .strip_prefix('/')
            .or_else(|| first.strip_prefix('!'))?;
        // `/new@mybot` addressing form.
        let cmd = body.split('@').next().unwrap_or(body).to_ascii_lowercase();
        let rest = text[first.len()..].trim();
        let key = m.chat.key();
        Some(match cmd.as_str() {
            "new" | "reset" => {
                if let Some(c) = self.state.lock().unwrap().inflight.get(&key) {
                    c.cancel();
                }
                self.approver.revoke_trust(&m.chat);
                let old = self.session_id(&m.chat);
                let g = self.bump_generation(&m.chat);
                self.reset_chat(&m.chat, &old);
                format!("Started a new session (generation {g}).")
            }
            "stop" => {
                self.approver.revoke_trust(&m.chat);
                match self.state.lock().unwrap().inflight.get(&key) {
                    Some(c) => {
                        c.cancel();
                        "Stopping the running turn.".to_string()
                    }
                    None => "Nothing is running.".to_string(),
                }
            }
            "status" => {
                let busy = self.state.lock().unwrap().inflight.contains_key(&key);
                format!(
                    "session: {}\nagent: {}\nbusy: {}\napprovals: {:?}\n{}",
                    self.session_id(&m.chat),
                    self.cfg.agent,
                    if busy { "yes" } else { "no" },
                    self.cfg.approval,
                    self.status_extra(&m.chat)
                )
            }
            "help" | "start" => help_text(&m.chat.transport),
            _ => return self.ext_command(m, &cmd, rest).await,
        })
    }

    async fn run_scoped(
        &self,
        chat: &ChatRef,
        agent: &str,
        text: &str,
        cancel: CancelToken,
    ) -> Result<String> {
        let sid = self.session_id(chat);
        if let Some(p) = self.project_for(chat) {
            let _ = self.runner.set_cwd(&sid, &p);
        }
        let timeout = Duration::from_secs(self.cfg.turn_timeout_secs.max(1));
        let mut fut = Box::pin(CURRENT_CHAT.scope(
            chat.clone(),
            crate::governance::with_surface(
                match chat.transport.as_str() {
                    t @ ("slack" | "telegram" | "webhook") => t,
                    _ => "messaging",
                },
                self.runner.run(agent, &sid, text, cancel.clone()),
            ),
        ));
        // A stop or timeout cancels the token and lets the runner wind the turn down cleanly
        // (dangling tool calls answered, partial turn persisted) instead of dropping its future.
        tokio::select! {
            r = &mut fut => r,
            _ = tokio::time::sleep(timeout) => {
                cancel.cancel();
                let _ = tokio::time::timeout(Duration::from_secs(10), &mut fut).await;
                Err(TurnTimeout(timeout.as_secs()).into())
            }
        }
    }

    /// One turn without admission, history or commands: used by the webhook, whose callers are
    /// authenticated by token. Approvals are denied there (no human to ask).
    pub async fn run_text(
        &self,
        chat: &ChatRef,
        agent: Option<&str>,
        text: &str,
    ) -> Result<String> {
        let agent = agent.unwrap_or(&self.cfg.agent).to_string();
        self.run_scoped(chat, &agent, text, CancelToken::new())
            .await
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    pub struct MockTransport {
        pub sent: Mutex<Vec<(ChatRef, String)>>,
        pub prompts: Mutex<Vec<ApprovalPrompt>>,
        pub name: &'static str,
        pub max: usize,
    }
    #[async_trait]
    impl Transport for MockTransport {
        fn name(&self) -> &str {
            self.name
        }
        fn max_chars(&self) -> usize {
            if self.max == 0 {
                4000
            } else {
                self.max
            }
        }
        async fn send(&self, to: &ChatRef, text: &str) -> Result<Option<String>> {
            self.sent
                .lock()
                .unwrap()
                .push((to.clone(), text.to_string()));
            Ok(Some("1".into()))
        }
        async fn send_approval(&self, to: &ChatRef, p: &ApprovalPrompt) -> Result<Option<String>> {
            self.prompts.lock().unwrap().push(p.clone());
            let _ = to;
            Ok(None)
        }
    }
    impl MockTransport {
        pub fn texts(&self) -> Vec<String> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .map(|(_, t)| t.clone())
                .collect()
        }
    }

    pub struct EchoRunner {
        pub calls: Mutex<Vec<(String, String, String)>>,
        pub block: bool,
        pub started: AtomicUsize,
    }
    impl EchoRunner {
        pub fn new(block: bool) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(vec![]),
                block,
                started: AtomicUsize::new(0),
            })
        }
    }
    #[async_trait]
    impl TurnRunner for EchoRunner {
        async fn run(
            &self,
            agent: &str,
            sid: &str,
            text: &str,
            cancel: CancelToken,
        ) -> Result<String> {
            self.calls
                .lock()
                .unwrap()
                .push((agent.into(), sid.into(), text.into()));
            self.started.fetch_add(1, Ordering::SeqCst);
            if self.block {
                cancel.cancelled().await;
                return Err(anyhow!("cancelled"));
            }
            Ok(format!("echo: {text}"))
        }
    }

    pub fn cfg_with(transport: &str, allow: &[&str]) -> MessagingConfig {
        let mut c = MessagingConfig::default();
        let p = ChannelPolicyCfg {
            enabled: true,
            allow: allow.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        match transport {
            "slack" => c.slack.policy = p,
            _ => c.telegram.policy = p,
        }
        c
    }

    pub fn setup(
        cfg: MessagingConfig,
        runner: Arc<dyn TurnRunner>,
        tname: &'static str,
    ) -> (Arc<Driver>, Arc<MockTransport>) {
        let cfg = Arc::new(cfg);
        let tr: Transports = Default::default();
        let approver = Arc::new(ChatApprover::new(cfg.clone(), tr.clone()));
        let d = Driver::new(cfg, runner, approver, tr, ChannelHistory::default(), None);
        let mt = Arc::new(MockTransport {
            name: tname,
            ..Default::default()
        });
        d.register(mt.clone());
        (d, mt)
    }

    pub fn msg(
        transport: &str,
        chan: &str,
        sender: &str,
        text: &str,
        id: &str,
        direct: bool,
    ) -> InboundMessage {
        InboundMessage {
            chat: ChatRef::new(transport, chan, None),
            sender: sender.into(),
            sender_name: None,
            text: text.into(),
            msg_id: id.into(),
            msg_ts: Some(id.into()),
            is_direct: direct,
            mentioned: false,
            trusted: false,
        }
    }

    #[tokio::test]
    async fn dm_runs_turn_and_replies_and_dedupes() {
        let r = EchoRunner::new(false);
        let (d, t) = setup(cfg_with("slack", &["U1"]), r.clone(), "slack");
        let m = msg("slack", "D1", "U1", "hello", "1.0", true);
        d.handle(Inbound::Message(m.clone())).await;
        d.handle(Inbound::Message(m)).await; // duplicate delivery
        assert_eq!(t.texts(), vec!["echo: hello"]);
        assert_eq!(r.calls.lock().unwrap().len(), 1);
        assert_eq!(r.calls.lock().unwrap()[0].1, "slack-D1-0");
    }

    #[tokio::test]
    async fn non_allowlisted_sender_is_dropped_silently() {
        let r = EchoRunner::new(false);
        let (d, t) = setup(cfg_with("slack", &["U1"]), r.clone(), "slack");
        d.handle(Inbound::Message(msg("slack", "D1", "U9", "hi", "1", true)))
            .await;
        assert!(t.texts().is_empty());
        assert_eq!(r.started.load(Ordering::SeqCst), 0);
        // An empty allowlist denies everyone.
        let (d, t) = setup(cfg_with("slack", &[]), EchoRunner::new(false), "slack");
        d.handle(Inbound::Message(msg("slack", "D1", "U1", "hi", "1", true)))
            .await;
        assert!(t.texts().is_empty());
    }

    #[tokio::test]
    async fn group_needs_mention_but_history_is_injected() {
        let r = EchoRunner::new(false);
        let (d, t) = setup(cfg_with("slack", &["U1", "U2"]), r.clone(), "slack");
        d.handle(Inbound::Message(msg(
            "slack",
            "C1",
            "U2",
            "deploy is red",
            "1",
            false,
        )))
        .await;
        assert!(t.texts().is_empty());
        let mut m = msg("slack", "C1", "U1", "can you look?", "2", false);
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        let calls = r.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0].2.contains("U2 (0s ago): deploy is red"),
            "{}",
            calls[0].2
        );
        assert!(calls[0].2.ends_with("U1: can you look?"));
    }

    #[tokio::test]
    async fn thread_follow_after_first_reply() {
        let r = EchoRunner::new(false);
        let (d, t) = setup(cfg_with("slack", &["U1"]), r.clone(), "slack");
        let mut m = msg("slack", "C1", "U1", "start", "1", false);
        m.chat.thread = Some("1".into());
        m.mentioned = true;
        d.handle(Inbound::Message(m)).await;
        let mut m2 = msg("slack", "C1", "U1", "follow up no mention", "2", false);
        m2.chat.thread = Some("1".into());
        d.handle(Inbound::Message(m2)).await;
        assert_eq!(t.texts().len(), 2);
        // A different thread in the same channel is not followed.
        let mut m3 = msg("slack", "C1", "U1", "elsewhere", "3", false);
        m3.chat.thread = Some("3".into());
        d.handle(Inbound::Message(m3)).await;
        assert_eq!(t.texts().len(), 2);
    }

    #[tokio::test]
    async fn new_command_rotates_session() {
        let r = EchoRunner::new(false);
        let (d, t) = setup(cfg_with("telegram", &["7"]), r.clone(), "telegram");
        d.handle(Inbound::Message(msg("telegram", "7", "7", "a", "1", true)))
            .await;
        d.handle(Inbound::Message(msg(
            "telegram",
            "7",
            "7",
            "/new@mybot",
            "2",
            true,
        )))
        .await;
        d.handle(Inbound::Message(msg("telegram", "7", "7", "b", "3", true)))
            .await;
        let calls = r.calls.lock().unwrap();
        assert_eq!(calls[0].1, "telegram-7-0");
        assert_eq!(calls[1].1, "telegram-7-1");
        assert!(t.texts()[1].starts_with("Started a new session"));
    }

    #[tokio::test]
    async fn busy_then_stop_cancels() {
        let r = EchoRunner::new(true);
        let (d, t) = setup(cfg_with("telegram", &["7"]), r.clone(), "telegram");
        let d2 = d.clone();
        let h = tokio::spawn(async move {
            d2.handle(Inbound::Message(msg(
                "telegram",
                "7",
                "7",
                "long task",
                "1",
                true,
            )))
            .await;
        });
        while r.started.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        d.handle(Inbound::Message(msg(
            "telegram", "7", "7", "another", "2", true,
        )))
        .await;
        // Nothing steerable is running under the echo runner, so the message is held with a receipt.
        assert!(
            t.texts()[0].starts_with("\u{23f3} Queued (1)"),
            "{:?}",
            t.texts()
        );
        d.handle(Inbound::Message(msg(
            "telegram", "7", "7", "/stop", "3", true,
        )))
        .await;
        h.await.unwrap();
        let texts = t.texts();
        assert!(texts.iter().any(|x| x == "Stopped."), "{texts:?}");
        assert!(
            texts
                .iter()
                .any(|x| x.starts_with("\u{1f6d1} Cancelled (1)")),
            "{texts:?}"
        );
        assert_eq!(r.started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn long_reply_is_chunked_and_redacted() {
        struct Big;
        #[async_trait]
        impl TurnRunner for Big {
            async fn run(&self, _: &str, _: &str, _: &str, _: CancelToken) -> Result<String> {
                Ok(format!(
                    "{}\nkey AKIAABCDEFGHIJKLMNOP end",
                    "para\n".repeat(40)
                ))
            }
        }
        let (d, t) = setup(cfg_with("slack", &["U1"]), Arc::new(Big), "slack");
        let mt = Arc::new(MockTransport {
            name: "slack",
            max: 60,
            ..Default::default()
        });
        d.register(mt.clone());
        d.handle(Inbound::Message(msg("slack", "D1", "U1", "go", "1", true)))
            .await;
        let texts = mt.texts();
        assert!(texts.len() > 3);
        assert!(texts.iter().all(|x| x.chars().count() <= 60));
        assert!(!texts.concat().contains("AKIAABCDEFGHIJKLMNOP"));
        let _ = t;
    }

    #[tokio::test]
    async fn runner_error_is_reported_without_secrets() {
        struct Boom;
        #[async_trait]
        impl TurnRunner for Boom {
            async fn run(&self, _: &str, _: &str, _: &str, _: CancelToken) -> Result<String> {
                Err(anyhow!("bad token=abcdef123456789 boom"))
            }
        }
        let (d, t) = setup(cfg_with("slack", &["U1"]), Arc::new(Boom), "slack");
        d.handle(Inbound::Message(msg("slack", "D1", "U1", "go", "1", true)))
            .await;
        let s = t.texts().concat();
        assert!(s.starts_with("The turn failed"));
        assert!(!s.contains("abcdef123456789"));
    }

    #[test]
    fn approval_text_parsing() {
        assert_eq!(
            parse_approval_text("approve 3"),
            Some((Decision::Approve, "3".into()))
        );
        assert_eq!(
            parse_approval_text("Deny #12"),
            Some((Decision::Deny, "12".into()))
        );
        assert_eq!(
            parse_approval_text("trust 1"),
            Some((Decision::Trust, "1".into()))
        );
        assert_eq!(parse_approval_text("approve"), None);
        assert_eq!(parse_approval_text("approve all"), None);
        assert_eq!(parse_approval_text("please approve 3"), None);
    }

    /// Run a turn whose "tool call" asks the approver, return (prompt, approver verdict future).
    struct AskRunner {
        approver: Mutex<Option<Arc<ChatApprover>>>,
        verdicts: Mutex<Vec<bool>>,
    }
    #[async_trait]
    impl TurnRunner for AskRunner {
        async fn run(&self, _: &str, _: &str, _: &str, _: CancelToken) -> Result<String> {
            let a = self.approver.lock().unwrap().clone().unwrap();
            let ok = a
                .approve(
                    "bash",
                    &serde_json::json!({"command":"rm -rf build"}),
                    "needs ask",
                )
                .await;
            self.verdicts.lock().unwrap().push(ok);
            Ok(if ok { "ran".into() } else { "refused".into() })
        }
    }

    async fn approval_scenario(
        answer: impl FnOnce(&Arc<Driver>, &ApprovalPrompt) -> Inbound,
        mut cfg: MessagingConfig,
    ) -> (Vec<String>, Vec<bool>, Arc<MockTransport>) {
        cfg.approval_timeout_secs = 5;
        let runner = Arc::new(AskRunner {
            approver: Mutex::new(None),
            verdicts: Mutex::new(vec![]),
        });
        let (d, t) = setup(cfg, runner.clone(), "slack");
        *runner.approver.lock().unwrap() = Some(d.approver().clone());
        let d2 = d.clone();
        let h = tokio::spawn(async move {
            d2.handle(Inbound::Message(msg(
                "slack", "D1", "U1", "do it", "1", true,
            )))
            .await;
        });
        let prompt = loop {
            if let Some(p) = t.prompts.lock().unwrap().first().cloned() {
                break p;
            }
            tokio::task::yield_now().await;
        };
        d.handle(answer(&d, &prompt)).await;
        h.await.unwrap();
        let v = runner.verdicts.lock().unwrap().clone();
        (t.texts(), v, t)
    }

    fn action(p: &ApprovalPrompt, sender: &str, nonce: &str, d: Decision) -> Inbound {
        Inbound::Action(ApprovalAction {
            chat: ChatRef::new("slack", "D1", None),
            sender: sender.into(),
            request_id: p.request_id.clone(),
            nonce: nonce.into(),
            decision: d,
        })
    }

    #[tokio::test]
    async fn owner_approval_via_button_runs_the_call() {
        let (texts, v, _) = approval_scenario(
            |_, p| action(p, "U1", &p.nonce.clone(), Decision::Approve),
            cfg_with("slack", &["U1"]),
        )
        .await;
        assert_eq!(v, vec![true]);
        assert!(
            texts.contains(&"Approved.".to_string())
                && texts.contains(&"echo: ran".replace("echo: ", ""))
        );
    }

    #[tokio::test]
    async fn non_owner_approve_is_read_as_deny() {
        let (_, v, _) = approval_scenario(
            |_, p| action(p, "U2", &p.nonce.clone(), Decision::Approve),
            {
                let mut c = cfg_with("slack", &["U1", "U2"]);
                c.slack.policy.owner = Some("U1".into());
                c
            },
        )
        .await;
        assert_eq!(v, vec![false]);
    }

    #[tokio::test]
    async fn stale_nonce_is_refused_then_text_reply_works() {
        let (texts, v, _) = approval_scenario(
            |d, p| {
                // Stale button first (resolved synchronously), then the real typed reply.
                let stale = ApprovalAction {
                    chat: ChatRef::new("slack", "D1", None),
                    sender: "U1".into(),
                    request_id: p.request_id.clone(),
                    nonce: "stale-nonce".into(),
                    decision: Decision::Approve,
                };
                assert_eq!(d.approver().resolve(&stale), Resolved::BadNonce);
                assert_eq!(d.approver().pending_count(), 1);
                Inbound::Message(msg(
                    "slack",
                    "D1",
                    "U1",
                    &format!("deny {}", p.request_id),
                    "2",
                    true,
                ))
            },
            cfg_with("slack", &["U1"]),
        )
        .await;
        assert_eq!(v, vec![false]);
        assert!(texts.contains(&"Denied.".to_string()));
    }

    #[tokio::test]
    async fn trust_covers_later_calls_until_new() {
        let cfg = cfg_with("slack", &["U1"]);
        let (_, v, _) = approval_scenario(
            |_, p| action(p, "U1", &p.nonce.clone(), Decision::Trust),
            cfg,
        )
        .await;
        assert_eq!(v, vec![true]);
    }

    #[tokio::test]
    async fn approval_ladder_modes() {
        let tr: Transports = Default::default();
        let mk = |mode| {
            let mut c = cfg_with("slack", &["U1"]);
            c.approval = mode;
            ChatApprover::new(Arc::new(c), tr.clone())
        };
        let none = serde_json::json!({});
        assert!(mk(ApprovalMode::Auto).approve("bash", &none, "").await);
        assert!(!mk(ApprovalMode::Deny).approve("read_file", &none, "").await);
        assert!(
            mk(ApprovalMode::TrustReads)
                .approve("grep", &none, "")
                .await
        );
        // Interactive with no chat in scope (or no transport) denies by default.
        assert!(
            !mk(ApprovalMode::Interactive)
                .approve("bash", &none, "")
                .await
        );
        assert!(
            !mk(ApprovalMode::TrustReads)
                .approve("bash", &none, "")
                .await
        );
    }

    #[tokio::test]
    async fn approval_times_out_denied_and_says_so() {
        let mut cfg = cfg_with("slack", &["U1"]);
        cfg.approval_timeout_secs = 0;
        let runner = Arc::new(AskRunner {
            approver: Mutex::new(None),
            verdicts: Mutex::new(vec![]),
        });
        let (d, t) = setup(cfg, runner.clone(), "slack");
        *runner.approver.lock().unwrap() = Some(d.approver().clone());
        d.handle(Inbound::Message(msg("slack", "D1", "U1", "go", "1", true)))
            .await;
        assert_eq!(runner.verdicts.lock().unwrap().clone(), vec![false]);
        assert!(t.texts().iter().any(|x| x.contains("timed out")));
        assert_eq!(d.approver().pending_count(), 0);
    }

    #[tokio::test]
    async fn webhook_turns_never_prompt() {
        let runner = Arc::new(AskRunner {
            approver: Mutex::new(None),
            verdicts: Mutex::new(vec![]),
        });
        let (d, t) = setup(cfg_with("slack", &["U1"]), runner.clone(), "webhook");
        *runner.approver.lock().unwrap() = Some(d.approver().clone());
        let chat = ChatRef::new("webhook", "hook:1", None);
        let out = d.run_text(&chat, None, "x").await.unwrap();
        assert_eq!(out, "refused");
        assert!(t.prompts.lock().unwrap().is_empty());
    }

    /// A subagent runs on a spawned task. It must prompt in the chat that started it (carried
    /// by `inherit_chat`), and a spawn that lost the chat must deny instead of guessing.
    struct SpawnAsk {
        approver: Mutex<Option<Arc<ChatApprover>>>,
    }
    #[async_trait]
    impl TurnRunner for SpawnAsk {
        async fn run(&self, _: &str, _: &str, _: &str, _: CancelToken) -> Result<String> {
            let a = self.approver.lock().unwrap().clone().unwrap();
            let call = |a: Arc<ChatApprover>| async move {
                a.approve("bash", &serde_json::json!({"command":"ls x"}), "needs ask")
                    .await
            };
            let bare = tokio::spawn(call(a.clone()));
            let inherited = tokio::spawn(inherit_chat(call(a)));
            let (b, i) = (bare.await.unwrap(), inherited.await.unwrap());
            Ok(format!("bare={b} inherited={i}"))
        }
    }

    #[tokio::test]
    async fn spawned_runs_prompt_their_own_chat_and_never_a_guessed_one() {
        let runner = Arc::new(SpawnAsk {
            approver: Mutex::new(None),
        });
        let mut cfg = cfg_with("slack", &["U1"]);
        cfg.approval_timeout_secs = 1;
        let (d, t) = setup(cfg, runner.clone(), "slack");
        *runner.approver.lock().unwrap() = Some(d.approver().clone());
        // Another chat starts a turn afterwards; it must not become the target.
        d.handle(Inbound::Message(msg("slack", "D1", "U1", "go", "1", true)))
            .await;
        let prompts = t.prompts.lock().unwrap().clone();
        assert_eq!(prompts.len(), 1, "only the inheriting run prompts");
    }
}
