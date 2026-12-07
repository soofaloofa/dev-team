//! `dev-team messaging ...`: run the inbound services and manage webhook tokens.
use super::driver::{ChatApprover, Driver, SessionBrief, Transports, TurnRunner};
use super::history::ChannelHistory;
use super::http::Router;
use super::slack::{self, SlackIngress, SlackTransport};
use super::telegram::{Poller, TelegramClient, TelegramTransport};
use super::webhook::{self, RunStore, TokenStore, WebhookService, WebhookTransport};
use super::*;
use crate::config::Config;
use crate::ctl::CancelToken;
use crate::engine::Engine;
use clap::Subcommand;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Subcommand, Debug)]
pub enum MessagingCmd {
    /// Run the inbound services (webhook, Slack Events API, Telegram polling) until interrupted.
    Serve {
        /// Override `listen` from messaging.toml (host:port).
        #[arg(long)]
        listen: Option<String>,
    },
    /// Show which transports are configured and whether their secrets are present.
    Status,
    /// Manage inbound webhook tokens.
    WebhookToken {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
}

#[derive(Subcommand, Debug)]
pub enum TokenCmd {
    /// Mint a token (printed once). `--require-signature` also mints an HMAC signing secret.
    Create {
        label: String,
        /// Agent every request from this source runs as.
        #[arg(long, default_value = "")]
        agent: String,
        #[arg(long)]
        require_signature: bool,
    },
    List,
    Revoke {
        id: String,
    },
    Enable {
        id: String,
    },
    Disable {
        id: String,
    },
}

/// Adapts the engine to the driver's [`TurnRunner`], creating the session on first use.
pub struct EngineTurnRunner {
    pub engine: Engine,
    pub cwd: PathBuf,
    /// Per-session working directory chosen with `!project`; used when the session is created.
    pub cwd_overrides: std::sync::Mutex<std::collections::HashMap<String, PathBuf>>,
}

#[async_trait]
impl TurnRunner for EngineTurnRunner {
    async fn run(
        &self,
        agent: &str,
        session_id: &str,
        text: &str,
        cancel: CancelToken,
    ) -> Result<String> {
        if self.engine.sessions().meta(session_id).is_err() {
            let a = self.engine.load_agent(&self.cwd, agent)?;
            let backend = a
                .backend
                .clone()
                .unwrap_or_else(|| self.engine.config().backend.clone());
            let cwd = self
                .cwd_overrides
                .lock()
                .unwrap()
                .get(session_id)
                .cloned()
                .unwrap_or_else(|| self.cwd.clone());
            let mut m = self.engine.sessions().create(&a.name, &backend, &cwd)?;
            let old = m.id.clone();
            m.id = session_id.to_string();
            self.engine.sessions().save_meta(&m)?;
            self.engine.sessions().remove(&old)?;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let res = self
            .engine
            .run_turn_cancellable(session_id, text, tx, cancel)
            .await;
        drain.abort();
        Ok(res?.text)
    }

    fn session_exists(&self, session_id: &str) -> bool {
        self.engine.sessions().meta(session_id).is_ok()
    }

    fn title(&self, session_id: &str) -> Option<String> {
        self.engine
            .sessions()
            .meta(session_id)
            .ok()
            .map(|m| m.title)
            .filter(|t| !t.trim().is_empty())
    }

    fn set_title(&self, session_id: &str, title: &str) -> Result<()> {
        self.engine
            .sessions()
            .update_meta(session_id, |m| m.title = title.to_string())
            .map(|_| ())
    }

    fn model(&self, session_id: &str) -> Option<String> {
        crate::crews::session_binding(self.engine.sessions().root(), session_id)
            .and_then(|b| b.model)
    }

    fn set_model(&self, session_id: &str, model: Option<&str>) -> Result<()> {
        crate::crews::update_session_binding(self.engine.sessions().root(), session_id, |b| {
            b.model = model.map(String::from)
        })
    }

    fn set_blocked_tools(&self, session_id: &str, tools: Vec<String>) -> Result<()> {
        crate::crews::update_session_binding(self.engine.sessions().root(), session_id, |b| {
            b.blocked_tools = tools
        })
    }

    fn discard_session(&self, session_id: &str) {
        let _ = self.engine.sessions().remove(session_id);
    }

    async fn side(&self, session_id: &str, question: &str) -> Result<String> {
        crate::side::ask(&self.engine, session_id, question).await
    }

    async fn compact(
        &self,
        session_id: &str,
        _instructions: Option<&str>,
    ) -> Result<Option<(usize, usize)>> {
        self.engine.compact_session(session_id).await
    }

    fn agents(&self) -> Vec<(String, String)> {
        self.engine
            .list_agents(&self.cwd)
            .into_iter()
            .map(|a| (a.name, a.description))
            .collect()
    }

    fn recent_sessions(&self, terms: &str, limit: usize) -> Vec<SessionBrief> {
        let brief = |m: &crate::store::sessions::SessionMeta| SessionBrief {
            id: m.id.clone(),
            title: m.title.clone(),
            agent: m.agent.clone(),
            updated: m.updated,
        };
        let store = self.engine.sessions();
        if terms.trim().is_empty() {
            let mut all: Vec<_> = store
                .list()
                .unwrap_or_default()
                .into_iter()
                .filter(|m| !m.closed && m.parent.is_none())
                .collect();
            all.sort_by_key(|b| std::cmp::Reverse(b.updated));
            return all.iter().take(limit).map(brief).collect();
        }
        let q = crate::session_search::Query {
            terms: crate::session_search::parse_terms(terms),
            limit,
            ..Default::default()
        };
        crate::session_search::search(store, &q)
            .unwrap_or_default()
            .iter()
            .take(limit)
            .map(|h| brief(&h.meta))
            .collect()
    }

    fn task_ctx(&self) -> Option<(Arc<dyn crate::cron::AgentRunner>, PathBuf)> {
        Some((
            Arc::new(crate::cli::EngineRunner {
                engine: self.engine.clone(),
                cwd: self.cwd.clone(),
            }),
            self.cwd.clone(),
        ))
    }

    fn set_cwd(&self, session_id: &str, cwd: &Path) -> Result<()> {
        self.cwd_overrides
            .lock()
            .unwrap()
            .insert(session_id.to_string(), cwd.to_path_buf());
        // An existing session moves too.
        let _ = self
            .engine
            .sessions()
            .update_meta(session_id, |m| m.cwd = cwd.to_path_buf());
        Ok(())
    }

    async fn spawn(&self, agent: &str, task: &str) -> Result<String> {
        self.engine.load_agent(&self.cwd, agent)?;
        Ok(crate::runs::spawn_background(
            &self.engine,
            agent,
            task,
            self.cwd.clone(),
            None,
            1,
        ))
    }
}

fn secret(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|s| !s.trim().is_empty())
}

pub async fn run_cmd(cmd: MessagingCmd, cfg: Config, cwd: &Path) -> Result<()> {
    match cmd {
        MessagingCmd::Status => {
            print!("{}", status_report(&MessagingConfig::load()?));
            Ok(())
        }
        MessagingCmd::WebhookToken { cmd } => token_cmd(cmd),
        MessagingCmd::Serve { listen } => serve(cfg, cwd, listen).await,
    }
}

pub fn status_report(m: &MessagingConfig) -> String {
    let yn = |b: bool| if b { "yes" } else { "no" };
    let mut s = format!(
        "config: {}\nlisten: {}\napproval: {:?}\n",
        MessagingConfig::path().display(),
        m.listen,
        m.approval
    );
    s += &format!(
        "webhook:  enabled={} path={} tokens={}\n",
        yn(m.webhook.enabled),
        m.webhook.path,
        TokenStore::default_location().list().len()
    );
    s += &format!(
        "slack:    enabled={} allow={} token({})={} signing-secret({})={}\n",
        yn(m.slack.policy.enabled),
        m.slack.policy.allow.len(),
        m.slack.bot_token_env,
        yn(secret(&m.slack.bot_token_env).is_some()),
        m.slack.signing_secret_env,
        yn(secret(&m.slack.signing_secret_env).is_some())
    );
    s += &format!(
        "telegram: enabled={} allow={} token({})={}\n",
        yn(m.telegram.policy.enabled),
        m.telegram.policy.allow.len(),
        m.telegram.bot_token_env,
        yn(secret(&m.telegram.bot_token_env).is_some())
    );
    s
}

fn token_cmd(cmd: TokenCmd) -> Result<()> {
    let store = TokenStore::default_location();
    match cmd {
        TokenCmd::Create {
            label,
            agent,
            require_signature,
        } => {
            let m = store.create(&label, &agent, require_signature)?;
            println!("id:      {}", m.entry.id);
            println!("token:   {}   (shown once)", m.token);
            if let Some(s) = &m.signing_secret {
                println!("signing: {s}   (shown once; HMAC-SHA256 over \"<timestamp>.<body>\")");
            }
        }
        TokenCmd::List => {
            for e in store.list() {
                println!(
                    "{}  {}  agent={}  enabled={}  signed={}  last_used={}",
                    e.id,
                    e.label,
                    if e.agent.is_empty() {
                        "(default)"
                    } else {
                        &e.agent
                    },
                    e.enabled,
                    e.require_signature,
                    e.last_used.as_deref().unwrap_or("never")
                );
            }
        }
        TokenCmd::Revoke { id } => {
            if !store.remove(&id)? {
                anyhow::bail!("no such token: {id}");
            }
            println!("revoked {id}");
        }
        TokenCmd::Enable { id } => set_enabled(&store, &id, true)?,
        TokenCmd::Disable { id } => set_enabled(&store, &id, false)?,
    }
    Ok(())
}

fn set_enabled(store: &TokenStore, id: &str, on: bool) -> Result<()> {
    if !store.set_enabled(id, on)? {
        anyhow::bail!("no such token: {id}");
    }
    println!("{} {id}", if on { "enabled" } else { "disabled" });
    Ok(())
}

async fn serve(cfg: Config, cwd: &Path, listen: Option<String>) -> Result<()> {
    let mcfg = Arc::new(MessagingConfig::load()?);
    let transports: Transports = Default::default();
    let approver = Arc::new(ChatApprover::new(mcfg.clone(), transports.clone()));
    let engine = Engine::new(cfg, approver.clone());
    let runner = Arc::new(EngineTurnRunner {
        engine,
        cwd: cwd.to_path_buf(),
        cwd_overrides: Default::default(),
    });
    let state = crate::paths::home().join("messaging");
    let spool = Arc::new(super::spool::Spool::new(state.join("spool.jsonl")));
    let driver = Driver::new(
        mcfg.clone(),
        runner,
        approver,
        transports,
        ChannelHistory::new(Some(state.join("history"))),
        Some(state.join("state.json")),
    );
    driver.set_spool(spool);
    driver.set_sel(crate::store::sel::Sel::default_location());
    let mut router = Router::new();
    let mut http_needed = false;
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut started = Vec::new();

    if mcfg.webhook.enabled {
        let wt = Arc::new(WebhookTransport::new());
        driver.register(wt.clone());
        let svc = WebhookService::new(
            mcfg.webhook.clone(),
            mcfg.agent.clone(),
            TokenStore::default_location(),
            Arc::new(RunStore::new(Some(
                crate::paths::home().join("webhooks").join("runs.json"),
            ))),
            driver.clone(),
            wt,
        );
        router = webhook::mount(router, &svc);
        http_needed = true;
        started.push(format!("webhook {}", mcfg.webhook.path));
    }
    if mcfg.slack.policy.enabled {
        match (
            secret(&mcfg.slack.bot_token_env),
            secret(&mcfg.slack.signing_secret_env),
        ) {
            (Some(tok), Some(sign)) => {
                let t = SlackTransport::new(&tok, &mcfg.slack.api_base);
                let mut bot = mcfg.slack.bot_user_id.clone();
                if bot.is_empty() {
                    bot = t.whoami().await.unwrap_or_default();
                }
                driver.register(Arc::new(t));
                router = slack::mount(router, &SlackIngress::new(driver.clone(), &sign, &bot));
                http_needed = true;
                started.push("slack /slack/events /slack/interactive".to_string());
            }
            _ => eprintln!(
                "warning: slack enabled but {} / {} not set; skipping",
                mcfg.slack.bot_token_env, mcfg.slack.signing_secret_env
            ),
        }
    }
    if mcfg.telegram.policy.enabled {
        match secret(&mcfg.telegram.bot_token_env) {
            Some(tok) => {
                let poll = mcfg.telegram.poll_timeout_secs;
                let client = Arc::new(TelegramClient::new(
                    &tok,
                    &mcfg.telegram.api_base,
                    Duration::from_secs(poll + 15),
                ));
                let (mut name, mut id) = (mcfg.telegram.bot_username.clone(), 0);
                if let Ok(me) = client.api("getMe", &serde_json::json!({})).await {
                    id = me.get("id").and_then(|i| i.as_i64()).unwrap_or(0);
                    if name.is_empty() {
                        name = me
                            .get("username")
                            .and_then(|u| u.as_str())
                            .unwrap_or("")
                            .to_string();
                    }
                }
                driver.register(Arc::new(TelegramTransport::new(client.clone())));
                let poller = Poller::new(
                    client,
                    driver.clone(),
                    &name,
                    id,
                    Some(state.join("telegram_offset.json")),
                    poll,
                );
                tokio::spawn(poller.run(stop_rx.clone()));
                started.push(format!("telegram @{name}"));
            }
            None => eprintln!(
                "warning: telegram enabled but {} not set; skipping",
                mcfg.telegram.bot_token_env
            ),
        }
    }
    if started.is_empty() {
        anyhow::bail!(
            "nothing to serve: enable [webhook], [slack] or [telegram] in {}",
            MessagingConfig::path().display()
        );
    }
    if http_needed {
        let addr = listen.unwrap_or_else(|| mcfg.listen.clone());
        let l = tokio::net::TcpListener::bind(&addr).await?;
        eprintln!("dev-team messaging: listening on {addr}");
        tokio::spawn(http::serve(
            l,
            Arc::new(router),
            mcfg.webhook.max_body_bytes,
            stop_rx.clone(),
        ));
    }
    eprintln!(
        "dev-team messaging: {} (ctrl-c to stop)",
        started.join(", ")
    );
    // Tell anyone whose message was refused at the last shutdown that it was never processed.
    let sent = driver.replay_spool().await;
    if sent > 0 {
        eprintln!("dev-team messaging: told {sent} user(s) about messages missed while restarting");
    }
    tokio::signal::ctrl_c().await?;
    // From here new messages are spooled, not run; give in-flight handlers a moment.
    driver.begin_shutdown();
    let _ = stop_tx.send(true);
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok(())
}
