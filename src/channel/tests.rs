use super::*;
use crate::backend::Backend;
use crate::config::Config;
use crate::engine::BackendFactory;
use crate::store::lessons::LessonStore;
use crate::store::memory::MemoryStore;
use crate::store::sessions::SessionStore;
use crate::tools::builtin::AutoDeny;
use crate::tools::ToolHost;
use crate::types::{EventTx, Message, TurnRequest, TurnResult};
use async_trait::async_trait;

fn agent(id: &str) -> ChannelAgent {
    ChannelAgent {
        id: id.into(),
        agent: "dev-team".into(),
        role: id.into(),
        task: String::new(),
        orchestrator: false,
        listen: ListenMode::Mention,
        session_id: None,
        state: AgentState::Listening,
    }
}

fn chan() -> Channel {
    let mut c = Channel::new("topic", Path::new("/tmp"), 3);
    for id in ["lead", "dev", "rev"] {
        c.add_agent(agent(id), 5).unwrap();
    }
    c
}

fn human(text: &str) -> Post {
    Post {
        sender: HUMAN.into(),
        text: text.into(),
        ..Default::default()
    }
}

fn agent_post(from: &str, text: &str, reply_to: Option<&str>) -> Post {
    Post {
        sender: from.into(),
        text: text.into(),
        reply_to: reply_to.map(String::from),
        ..Default::default()
    }
}

fn to(d: &[Delivery]) -> Vec<&str> {
    d.iter().map(|x| x.to.as_str()).collect()
}

#[test]
fn first_member_is_orchestrator_and_listens_to_all() {
    let c = chan();
    assert_eq!(c.orchestrator_id.as_deref(), Some("lead"));
    assert!(c.members[0].orchestrator && c.members[0].listen == ListenMode::All);
    assert!(!c.members[1].orchestrator);
    // An explicitly flagged orchestrator wins over order only on an empty channel.
    let mut c2 = Channel::new("t", Path::new("/tmp"), 3);
    c2.add_agent(agent("a"), 3).unwrap();
    let mut b = agent("b");
    b.orchestrator = true;
    c2.add_agent(b, 3).unwrap();
    assert_eq!(c2.orchestrator_id.as_deref(), Some("a"));
}

#[test]
fn human_no_mention_reaches_orchestrator_only() {
    let mut c = chan();
    let (_, d) = c.post(human("please build the thing"));
    assert_eq!(to(&d), ["lead"]);
}

#[test]
fn mention_reaches_only_the_named_member() {
    let mut c = chan();
    let (m, d) = c.post(human("@dev can you take this? cc nobody@example.com"));
    assert_eq!(to(&d), ["dev"]);
    assert_eq!(m.mentions, ["dev"]);
    let (_, d) = c.post(human("hey @DEV and @rev"));
    assert_eq!(to(&d), ["dev", "rev"]);
    // Self mention and unknown names deliver nothing.
    let (_, d) = c.post(agent_post("dev", "note to @dev and @ghost", None));
    assert!(d.is_empty());
}

#[test]
fn thread_reply_goes_to_parent_sender_and_human_falls_back_to_orchestrator() {
    let mut c = chan();
    let (root, _) = c.post(agent_post("lead", "@dev implement", None));
    let (reply, d) = c.post(agent_post("dev", "done", Some(&root.id)));
    assert_eq!(to(&d), ["lead"]);
    assert_eq!(reply.thread_id.as_deref(), Some(root.id.as_str()));
    assert_eq!(reply.reply_to.as_deref(), Some(root.id.as_str()));
    // A human reply to a system message goes to the orchestrator.
    let sys = c.system("notice".into(), None);
    let (_, d) = c.post(Post {
        reply_to: Some(sys.id.clone()),
        ..human("thanks")
    });
    assert_eq!(to(&d), ["lead"]);
    // A human reply to a specialist's message goes to that specialist.
    let (_, d) = c.post(Post {
        reply_to: Some(reply.id.clone()),
        ..human("one more thing")
    });
    assert_eq!(to(&d), ["dev"]);
    // An agent reply to a human parent delivers to nobody.
    let (h, _) = c.post(human("status?"));
    let (_, d) = c.post(agent_post("lead", "green", Some(&h.id)));
    assert!(d.is_empty());
}

#[test]
fn thread_pair_is_both_or_neither() {
    let mut c = chan();
    let (m, _) = c.post(agent_post("lead", "x", Some("m-missing")));
    assert!(m.thread_id.is_none() && m.reply_to.is_none());
    let (root, _) = c.post(human("root"));
    let (r1, _) = c.post(agent_post("lead", "r1", Some(&root.id)));
    let (r2, _) = c.post(agent_post("dev", "r2", Some(&r1.id)));
    // Replies to a reply stay in the root's thread.
    assert_eq!(r2.thread_id.as_deref(), Some(root.id.as_str()));
    assert_eq!(r2.reply_to.as_deref(), Some(r1.id.as_str()));
}

#[test]
fn silent_members_receive_nothing_even_when_mentioned() {
    let mut c = chan();
    c.member_mut("dev").unwrap().listen = ListenMode::Silent;
    let (_, d) = c.post(human("@dev ping"));
    assert!(d.is_empty());
}

#[test]
fn terminal_target_produces_a_system_bounce() {
    let mut c = chan();
    c.member_mut("rev").unwrap().state = AgentState::Failed;
    let (m, d) = c.post(human("@rev look"));
    assert!(d.is_empty());
    let last = c.messages.last().unwrap();
    assert_eq!(last.sender, SYSTEM);
    assert!(last.text.contains("@rev") && last.text.contains("failed"));
    assert_eq!(last.reply_to.as_deref(), Some(m.id.as_str()));
}

#[test]
fn exchange_budget_limits_agent_pairs_and_human_resets_it() {
    let mut c = chan(); // budget 3
    for _ in 0..3 {
        let (_, d) = c.post(agent_post("dev", "@rev look", None));
        assert_eq!(to(&d), ["rev"]);
    }
    let (_, d) = c.post(agent_post("dev", "@rev look again", None));
    assert!(d.is_empty());
    assert!(c.messages.last().unwrap().text.contains("budget"));
    // The reverse direction has its own budget.
    let (_, d) = c.post(agent_post("rev", "@dev ok", None));
    assert_eq!(to(&d), ["dev"]);
    // Human messages are never budgeted and reset the counts.
    let (_, d) = c.post(human("@rev go on"));
    assert_eq!(to(&d), ["rev"]);
    assert!(c.exchange_counts.is_empty());
    let (_, d) = c.post(agent_post("dev", "@rev look", None));
    assert_eq!(to(&d), ["rev"]);
}

#[test]
fn silent_post_notifies_nobody() {
    let mut c = chan();
    let (_, d) = c.post(Post {
        silent: true,
        ..human("@dev fyi")
    });
    assert!(d.is_empty());
    assert_eq!(c.messages.len(), 1);
}

#[test]
fn ring_keeps_newest_and_clears_orphaned_pairs() {
    let mut c = chan();
    let (root, _) = c.post(Post {
        silent: true,
        ..human("root")
    });
    let (reply, _) = c.post(Post {
        silent: true,
        reply_to: Some(root.id.clone()),
        ..human("reply")
    });
    assert!(reply.thread_id.is_some());
    for i in 0..MESSAGE_CAP {
        c.post(Post {
            silent: true,
            ..human(&format!("m{i}"))
        });
    }
    assert_eq!(c.messages.len(), MESSAGE_CAP);
    assert!(c.messages.iter().all(|m| m.id != root.id));
    // The reply either rolled off too or lost the dangling pair; never half-set.
    for m in &c.messages {
        assert_eq!(m.thread_id.is_some(), m.reply_to.is_some());
    }
}

#[test]
fn capacity_and_reserved_names() {
    let mut c = Channel::new("t", Path::new("/tmp"), 3);
    c.add_agent(agent("a"), 2).unwrap();
    c.add_agent(agent("b"), 2).unwrap();
    let e = c.add_agent(agent("c"), 2).unwrap_err().to_string();
    assert!(e.contains("channel_agent_limit_reached"));
    assert!(c.add_agent(agent("a"), 9).is_err());
    assert!(c.add_agent(agent("human"), 9).is_err());
    assert!(c.add_agent(agent("../x"), 9).is_err());
}

#[test]
fn persistence_roundtrip_restores_members_terminal() {
    let d = tempfile::tempdir().unwrap();
    let mut c = chan();
    c.post(human("hello"));
    save_channel(d.path(), &c).unwrap();
    let loaded = load_channels(d.path());
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].messages.len(), 1);
    assert_eq!(loaded[0].orchestrator_id.as_deref(), Some("lead"));
    assert!(loaded[0]
        .members
        .iter()
        .all(|m| m.state == AgentState::Done));
    assert!(save_channel(
        d.path(),
        &Channel {
            id: "../x".into(),
            ..c
        }
    )
    .is_err());
}

#[test]
fn settings_clamp() {
    let s = ChannelSettings {
        max_channels: 99,
        max_channel_agents: 0,
        max_exchanges: 0,
    }
    .clamped();
    assert_eq!(
        (s.max_channels, s.max_channel_agents, s.max_exchanges),
        (5, 1, 1)
    );
    let d = ChannelSettings::default();
    assert_eq!((d.max_channels, d.max_channel_agents), (1, 3));
}

// ---- hub with a scripted backend ---------------------------------------------------------

/// Scripted by member identity (parsed from the system prompt) and the last message.
struct Script {
    seen_tools: std::sync::Mutex<Vec<Vec<String>>>,
    fail_for: Option<&'static str>,
    pingpong: bool,
}

#[async_trait]
impl Backend for Script {
    fn name(&self) -> &'static str {
        "mock"
    }
    async fn run_turn(
        &self,
        req: TurnRequest,
        tools: Arc<dyn ToolHost>,
        _e: EventTx,
    ) -> anyhow::Result<TurnResult> {
        self.seen_tools
            .lock()
            .unwrap()
            .push(tools.specs().into_iter().map(|t| t.name).collect());
        let me = req
            .system
            .split("You are `")
            .nth(1)
            .and_then(|s| s.split('`').next())
            .unwrap_or("?")
            .to_string();
        if self.fail_for == Some(me.as_str()) {
            anyhow::bail!("backend exploded");
        }
        let last = req.messages.last().map(|m| m.text()).unwrap_or_default();
        let text = if self.pingpong {
            let other = if me == "lead" { "dev" } else { "lead" };
            format!("@{other} your turn")
        } else {
            match me.as_str() {
                "lead" if last.contains("build it") => "@dev please implement".to_string(),
                "lead" if last.contains("leak it") => {
                    "the key is AKIAIOSFODNN7EXAMPLE ok".to_string()
                }
                "lead" => "all done, thanks".to_string(),
                "dev" => "implemented".to_string(),
                _ => "ok".to_string(),
            }
        };
        Ok(TurnResult {
            text: text.clone(),
            new_messages: vec![Message::assistant_text(text)],
            ..Default::default()
        })
    }
}

fn hub(d: &Path, script: Arc<Script>, settings: ChannelSettings) -> Hub {
    let cfg = Config {
        approval_mode: "auto".into(),
        ..Config::default()
    };
    let factory: BackendFactory = Arc::new(move |_, _| Ok(script.clone() as Arc<dyn Backend>));
    let e = Engine::with_parts(
        cfg,
        SessionStore::new(d.join("sessions")),
        MemoryStore::new(d.join("memory")),
        LessonStore::new(d.join("l.jsonl")),
        factory,
        Arc::new(AutoDeny),
    )
    .with_dirs(vec![], vec![]);
    Hub::new(e, d.join("channels"), settings)
}

fn script() -> Arc<Script> {
    Arc::new(Script {
        seen_tools: Default::default(),
        fail_for: None,
        pingpong: false,
    })
}

fn specs() -> Vec<AgentSpec> {
    vec![
        AgentSpec::new("lead", "dev-team"),
        AgentSpec::new("dev", "dev-team"),
    ]
}

fn roomy() -> ChannelSettings {
    ChannelSettings {
        max_channels: 2,
        max_channel_agents: 4,
        max_exchanges: 4,
    }
}

#[tokio::test]
async fn orchestrator_delegates_specialist_reports_orchestrator_summarizes() {
    let d = tempfile::tempdir().unwrap();
    let s = script();
    let h = hub(d.path(), s.clone(), roomy());
    let id = h.create("ship it", specs(), d.path()).unwrap();
    h.activate(&id).unwrap();
    h.post(&id, human("build it")).unwrap();
    assert!(h.wait_idle(Duration::from_secs(10)).await);
    let c = h.get(&id).unwrap();
    let texts: Vec<(&str, &str)> = c
        .messages
        .iter()
        .map(|m| (m.sender.as_str(), m.text.as_str()))
        .collect();
    assert!(
        texts.contains(&("lead", "@dev please implement")),
        "{texts:?}"
    );
    assert!(texts.contains(&("dev", "implemented")), "{texts:?}");
    assert!(texts.contains(&("lead", "all done, thanks")), "{texts:?}");
    // The specialist answered in the orchestrator's thread; the summary is top level.
    let work = c
        .messages
        .iter()
        .find(|m| m.text == "@dev please implement")
        .unwrap();
    let rep = c.messages.iter().find(|m| m.text == "implemented").unwrap();
    assert_eq!(rep.reply_to.as_deref(), Some(work.id.as_str()));
    let summary = c
        .messages
        .iter()
        .find(|m| m.text == "all done, thanks")
        .unwrap();
    assert!(summary.reply_to.is_none());
    assert!(c.members.iter().all(|m| m.state == AgentState::Listening));
    // Containment: members hold no dispatch or session-control tools.
    for t in s.seen_tools.lock().unwrap().iter() {
        for banned in [
            "spawn_run",
            "run_spawn",
            "session_send",
            "crew_message",
            "ledger_record",
        ] {
            assert!(!t.iter().any(|n| n == banned), "{banned} in {t:?}");
        }
        assert!(t.iter().any(|n| n == "remember"));
    }
    // Persisted, and members keep their sessions across a restart.
    let sid = c.member("lead").unwrap().session_id.clone().unwrap();
    drop(h);
    let h2 = hub(d.path(), s, roomy());
    let c2 = h2.get(&id).unwrap();
    assert!(c2.members.iter().all(|m| m.state == AgentState::Done));
    assert_eq!(
        c2.member("lead").unwrap().session_id.as_deref(),
        Some(sid.as_str())
    );
    assert_eq!(c2.messages.len(), c.messages.len());
    h2.activate(&id).unwrap();
    h2.post(&id, human("anything else")).unwrap();
    assert!(h2.wait_idle(Duration::from_secs(10)).await);
    assert!(h2
        .get(&id)
        .unwrap()
        .messages
        .iter()
        .any(|m| m.text == "all done, thanks" && m.ts > c.messages.last().unwrap().ts));
}

#[tokio::test]
async fn specialist_with_a_task_introduces_itself_to_the_orchestrator() {
    let d = tempfile::tempdir().unwrap();
    let h = hub(d.path(), script(), roomy());
    let mut dev = AgentSpec::new("dev", "dev-team");
    dev.task = "own the parser".into();
    let id = h
        .create("t", vec![AgentSpec::new("lead", "dev-team"), dev], d.path())
        .unwrap();
    h.activate(&id).unwrap();
    assert!(h.wait_idle(Duration::from_secs(10)).await);
    let c = h.get(&id).unwrap();
    assert!(c
        .messages
        .iter()
        .any(|m| m.sender == "lead" && m.text.contains("ready")));
    assert!(c
        .messages
        .iter()
        .any(|m| m.sender == "dev" && m.text == "Task: own the parser @lead"));
    // The orchestrator was woken by the introduction and answered.
    assert!(c
        .messages
        .iter()
        .any(|m| m.sender == "lead" && m.text == "all done, thanks"));
}

#[tokio::test]
async fn autonomous_pair_is_stopped_by_the_exchange_budget() {
    let d = tempfile::tempdir().unwrap();
    let s = Arc::new(Script {
        seen_tools: Default::default(),
        fail_for: None,
        pingpong: true,
    });
    let h = hub(d.path(), s, roomy()); // budget 4
    let id = h.create("loop", specs(), d.path()).unwrap();
    h.activate(&id).unwrap();
    h.post(&id, human("go")).unwrap();
    assert!(h.wait_idle(Duration::from_secs(20)).await);
    let c = h.get(&id).unwrap();
    assert!(c
        .messages
        .iter()
        .any(|m| m.sender == SYSTEM && m.text.contains("budget")));
    assert!(c.messages.iter().filter(|m| m.sender == "lead").count() <= 6);
}

#[tokio::test]
async fn failed_member_posts_once_stops_and_wake_restarts_it() {
    let d = tempfile::tempdir().unwrap();
    let s = Arc::new(Script {
        seen_tools: Default::default(),
        fail_for: Some("dev"),
        pingpong: false,
    });
    let h = hub(d.path(), s, roomy());
    let id = h.create("t", specs(), d.path()).unwrap();
    h.activate(&id).unwrap();
    h.post(&id, human("@dev hi")).unwrap();
    assert!(h.wait_idle(Duration::from_secs(10)).await);
    let c = h.get(&id).unwrap();
    assert_eq!(c.member("dev").unwrap().state, AgentState::Failed);
    let sys: Vec<_> = c.messages.iter().filter(|m| m.sender == SYSTEM).collect();
    assert_eq!(sys.len(), 1);
    assert!(sys[0].text.contains("backend exploded"));
    // Mentions of a failed member bounce instead of queueing.
    h.post(&id, human("@dev again")).unwrap();
    assert!(h.wait_idle(Duration::from_secs(5)).await);
    assert!(h
        .get(&id)
        .unwrap()
        .messages
        .iter()
        .any(|m| m.text.contains("failed and cannot receive")));
    // Only terminal members can be woken.
    assert!(h.wake(&id, "lead").is_err());
    h.wake(&id, "dev").unwrap();
    assert!(h.wait_idle(Duration::from_secs(5)).await);
    assert_eq!(
        h.get(&id).unwrap().member("dev").unwrap().state,
        AgentState::Listening
    );
}

#[tokio::test]
async fn capacity_dismiss_listen_clear_and_close() {
    let d = tempfile::tempdir().unwrap();
    let tight = ChannelSettings {
        max_channels: 1,
        max_channel_agents: 2,
        max_exchanges: 4,
    };
    let h = hub(d.path(), script(), tight);
    let id = h.create("t", specs(), d.path()).unwrap();
    assert!(h
        .create("second", specs(), d.path())
        .unwrap_err()
        .to_string()
        .contains("channel_limit_reached"));
    assert!(h
        .add_agent(&id, AgentSpec::new("rev", "dev-team"))
        .unwrap_err()
        .to_string()
        .contains("channel_agent_limit_reached"));
    h.dismiss(&id, "dev").unwrap();
    h.add_agent(&id, AgentSpec::new("rev", "dev-team")).unwrap();
    assert!(h.set_listen(&id, "lead", ListenMode::Silent).is_err());
    h.set_listen(&id, "rev", ListenMode::Silent).unwrap();
    assert_eq!(
        h.get(&id).unwrap().member("rev").unwrap().listen,
        ListenMode::Silent
    );

    h.activate(&id).unwrap();
    h.post(&id, human("hello")).unwrap();
    assert!(h.wait_idle(Duration::from_secs(10)).await);
    let before = h
        .get(&id)
        .unwrap()
        .member("lead")
        .unwrap()
        .session_id
        .clone();
    assert!(before.is_some());
    let cleared = h.clear_context(&id, Some("lead")).unwrap();
    assert_eq!(cleared, ["lead"]);
    assert!(h
        .get(&id)
        .unwrap()
        .member("lead")
        .unwrap()
        .session_id
        .is_none());
    assert!(!h.get(&id).unwrap().messages.is_empty());
    h.clear_context(&id, None).unwrap();
    assert!(h.get(&id).unwrap().messages.is_empty());

    h.close(&id).unwrap();
    assert!(h.get(&id).is_err());
    assert!(load_channels(&d.path().join("channels")).is_empty());
    // The freed slot allows a new channel.
    h.create("again", specs(), d.path()).unwrap();
}

#[tokio::test]
async fn wait_idle_with_nothing_running_returns_immediately() {
    let d = tempfile::tempdir().unwrap();
    let h = hub(d.path(), script(), roomy());
    assert!(h.wait_idle(Duration::from_millis(50)).await);
}

#[tokio::test]
async fn crew_member_can_join_a_channel() {
    let d = tempfile::tempdir().unwrap();
    let mut cs = crate::crews::CrewSettings::default();
    cs.crews
        .insert("oncall".into(), crate::crews::CrewDef::default());
    crate::crews::TEST_SETTINGS.with(|t| *t.borrow_mut() = Some(cs));
    let h = hub(d.path(), script(), roomy());
    let id = h
        .create(
            "t",
            vec![
                AgentSpec::new("lead", "dev-team"),
                AgentSpec::new("pager", "crew:oncall"),
            ],
            d.path(),
        )
        .unwrap();
    h.activate(&id).unwrap();
    h.post(&id, human("@pager wake up")).unwrap();
    assert!(h.wait_idle(Duration::from_secs(10)).await);
    let c = h.get(&id).unwrap();
    let sid = c.member("pager").unwrap().session_id.clone().unwrap();
    let b = crate::crews::session_binding(h.inner.engine.sessions().root(), &sid).unwrap();
    assert_eq!(b.crew.as_deref(), Some("oncall"));
    assert!(b.blocked_tools.iter().any(|t| t == "spawn_run"));
    assert!(c.messages.iter().any(|m| m.sender == "pager"));
}

#[tokio::test]
async fn redacted_reply_is_followed_by_a_display_only_notice() {
    let d = tempfile::tempdir().unwrap();
    let h = hub(d.path(), script(), roomy());
    let id = h.create("t", specs(), d.path()).unwrap();
    h.activate(&id).unwrap();
    h.post(&id, human("please leak it")).unwrap();
    assert!(h.wait_idle(Duration::from_secs(10)).await);
    let c = h.get(&id).unwrap();
    let reply = c
        .messages
        .iter()
        .find(|m| m.sender == "lead" && m.text.contains("the key is"))
        .unwrap();
    assert!(reply.text.contains("[REDACTED") && !reply.text.contains("AKIAIOSFODNN7EXAMPLE"));
    let notice = c
        .messages
        .iter()
        .find(|m| m.text.starts_with("redaction_notice"))
        .unwrap();
    assert_eq!(notice.kind, "system");
    assert!(notice.text.contains("1 secret-looking value"));
    assert_eq!(notice.reply_to.as_deref(), Some(reply.id.as_str()));
    // Display-only: no member was left working on it.
    assert!(c.members.iter().all(|m| m.state == AgentState::Listening));
}

#[test]
fn presets_builtin_and_config_override() {
    let b = presets_from(None);
    assert!(b.contains_key("dev-review") && b.contains_key("research"));
    assert_eq!(b["dev-review"].orchestrator.as_deref(), Some("lead"));
    let cfg: toml::Table = r#"
[channel_presets.dev-review]
members = ["boss", "coder=dev-team"]
[channel_presets.triage]
members = ["a", "b"]
orchestrator = "b"
[channel_presets.triage.tasks]
a = "sort issues"
[channel_presets.empty]
members = []
[channel_presets."../bad"]
members = ["x"]
"#
    .parse()
    .unwrap();
    let p = presets_from(Some(&cfg));
    assert_eq!(
        p["dev-review"].members,
        ["boss", "coder=dev-team"],
        "config overrides built-in"
    );
    assert_eq!(p["triage"].tasks["a"], "sort issues");
    assert!(!p.contains_key("empty") && !p.contains_key("../bad"));
    assert!(p.contains_key("research"));
}
