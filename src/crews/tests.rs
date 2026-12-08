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
use std::sync::{Arc, Mutex};

fn def(triggers: &str) -> CrewDef {
    CrewDef {
        triggers: triggers.into(),
        description: format!("crew for {triggers}"),
        ..Default::default()
    }
}

fn settings() -> CrewSettings {
    let mut s = CrewSettings {
        default_agent: Some("default".into()),
        ..Default::default()
    };
    s.crews.insert("default".into(), def("anything at all"));
    s.crews
        .insert("oncall".into(), def("incident, prod outage"));
    s.crews.insert("docs".into(), def("documentation, readme"));
    s.crews.insert("silent".into(), def("   "));
    s.crews.insert(
        "bad-store".into(),
        CrewDef {
            triggers: "outage".into(),
            memory_store: Some("../escape".into()),
            ..Default::default()
        },
    );
    let mut labelled = def("billing invoice");
    labelled.display_name = Some("Billing Bot".into());
    s.crews.insert("billing".into(), labelled);
    s
}

#[test]
fn name_grammar_refuses_paths_and_secrets() {
    assert!(valid_name("oncall-1").is_ok());
    for bad in ["", "../x", "a/b", "a..b", "-lead", "with space"] {
        assert!(valid_name(bad).is_err(), "{bad}");
    }
    assert!(valid_name("AKIAIOSFODNN7EXAMPLE").is_err());
}

#[test]
fn settings_load_user_then_project_and_skip_malformed() {
    let d = tempfile::tempdir().unwrap();
    let user = d.path().join("user.toml");
    let proj = d.path().join("proj.toml");
    std::fs::write(
        &user,
        "[crew]\ndefault_agent = \"gen\"\nconductor_agent = \"boss\"\n[crews.a]\ntriggers = \"alpha\"\n[crews.b]\ntriggers = \"beta\"\n[crews.bad]\ntriggers = 5\n[crews.\"../x\"]\ntriggers = \"x\"\n",
    )
    .unwrap();
    std::fs::write(&proj, "[crews.a]\ntriggers = \"project alpha\"\n").unwrap();
    let s = CrewSettings::load_files(&[user, proj]);
    assert_eq!(s.default_agent.as_deref(), Some("gen"));
    assert_eq!(s.conductor(), "boss");
    assert_eq!(s.crews["a"].triggers, "project alpha");
    assert!(s.crews.contains_key("b"));
    assert!(!s.crews.contains_key("bad") && !s.crews.contains_key("../x"));
    assert_eq!(s.warnings.len(), 2);
    assert_eq!(CrewSettings::default().conductor(), CONDUCTOR_NAME);
}

#[test]
fn resolve_gives_private_store_and_own_workspace() {
    let d = tempfile::tempdir().unwrap();
    let s = settings();
    let b = resolve(&s, d.path(), "oncall").unwrap();
    assert_eq!(b.memory_store, "oncall");
    assert_eq!(b.memory_dir, d.path().join("memory-stores/oncall"));
    assert_eq!(b.workspace, d.path().join("workspace-member-oncall"));
    assert_eq!(b.template, "dev-team");
    let e = resolve(&s, d.path(), "nope").unwrap_err().to_string();
    assert!(e.contains("unknown crew 'nope'") && e.contains("oncall"));
    assert!(resolve(&s, d.path(), "bad-store").is_err());
}

#[test]
fn select_crew_roster_omits_default_and_triggerless() {
    let d = tempfile::tempdir().unwrap();
    let v = do_select_crew(&settings(), d.path(), None, &json!({}));
    let names: Vec<&str> = v["crews"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"oncall") && names.contains(&"docs"));
    assert!(!names.contains(&"default"), "{names:?}");
    assert!(!names.contains(&"silent"));
    assert_eq!(v["default_agent"], "default");
    assert!(v["guidance"].as_str().unwrap().contains("ONLY"));
    let billing = v["crews"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "billing")
        .unwrap();
    assert_eq!(billing["display_name"], "Billing Bot");
}

#[test]
fn route_crew_ranks_by_triggers_and_reports_unavailable() {
    let d = tempfile::tempdir().unwrap();
    let v = do_select_crew(
        &settings(),
        d.path(),
        None,
        &json!({"task": "There is a prod outage and an incident in checkout"}),
    );
    let m = v["matches"].as_array().unwrap();
    assert_eq!(m[0]["crew"], "oncall");
    assert_eq!(m[0]["memory_store"], "oncall");
    assert!(m
        .iter()
        .all(|x| x["crew"] != "docs" && x["crew"] != "default"));
    // `bad-store` matches "outage" but its memory cannot resolve: unavailable, never Global memory.
    let u = v["unavailable"].as_array().unwrap();
    assert_eq!(u[0]["crew"], "bad-store");
    assert!(!u[0]["reason"].as_str().unwrap().is_empty());
    // No trigger match is a distinct, empty outcome.
    let none = do_select_crew(
        &settings(),
        d.path(),
        None,
        &json!({"task": "quantum zebra"}),
    );
    assert!(none["matches"].as_array().unwrap().is_empty());
    // Blank task refused.
    let e = do_select_crew(
        &settings(),
        d.path(),
        None,
        &json!({"mode": "route_crew", "task": " "}),
    );
    assert_eq!(e["error"], "task must be a non-empty string");
}

#[test]
fn bind_returns_binding_records_decision_and_denies_unknown() {
    let d = tempfile::tempdir().unwrap();
    let s = settings();
    let v = do_select_crew(&s, d.path(), Some("sess1"), &json!({"crew": "oncall"}));
    assert_eq!(v["bound"]["agent"], "dev-team");
    assert_eq!(v["bound"]["memory_store"], "oncall");
    let act = read_activity(d.path(), "oncall");
    assert_eq!(act.len(), 1);
    assert_eq!(act[0]["via"], "select_crew");
    assert_eq!(act[0]["decided_in"], "sess1");
    assert!(act[0].get("session").is_none());
    // A display label maps back to the key.
    let v = do_select_crew(&s, d.path(), None, &json!({"crew": "Billing Bot"}));
    assert_eq!(v["crew"], "billing");
    let v = do_select_crew(&s, d.path(), None, &json!({"crew": "ghost"}));
    assert!(v["error"].as_str().unwrap().contains("unknown crew"));
    assert!(v["available"]
        .as_str()
        .unwrap()
        .contains("billing (Billing Bot)"));
    // A failing bind records nothing.
    let v = do_select_crew(&s, d.path(), Some("s"), &json!({"crew": "bad-store"}));
    assert!(v.get("error").is_some());
    assert!(read_activity(d.path(), "bad-store").is_empty());
}

#[test]
fn trigger_score_prefers_phrases() {
    assert!(
        trigger_score("prod outage, incident", "a prod outage today")
            > trigger_score("prod outage", "outage")
    );
    assert_eq!(trigger_score("", "x"), 0);
}

#[test]
fn config_edit_roundtrip() {
    let mut t = toml::Table::new();
    add_crew_to(&mut t, "ops", &def("deploy")).unwrap();
    assert!(add_crew_to(&mut t, "../x", &def("a")).is_err());
    let s = toml::to_string(&t).unwrap();
    assert!(s.contains("[crews.ops]"));
    assert!(remove_crew_from(&mut t, "ops"));
    assert!(!remove_crew_from(&mut t, "ops"));
}

#[test]
fn blocklist_matches_exact_and_prefix() {
    let b = vec!["spawn_run".to_string(), "session_*".to_string()];
    assert!(is_blocked(&b, "spawn_run"));
    assert!(is_blocked(&b, "session_send"));
    assert!(!is_blocked(&b, "remember"));
}

// ---- engine integration ------------------------------------------------------------------

/// Echoes "echo: <last user>" and records each request's system prompt and model.
struct Mock {
    reqs: Mutex<Vec<TurnRequest>>,
}

#[async_trait]
impl Backend for Mock {
    fn name(&self) -> &'static str {
        "mock"
    }
    async fn run_turn(
        &self,
        req: TurnRequest,
        tools: Arc<dyn ToolHost>,
        _e: EventTx,
    ) -> anyhow::Result<TurnResult> {
        self.reqs.lock().unwrap().push(req.clone());
        let last = req.messages.last().map(|m| m.text()).unwrap_or_default();
        let text = if let Some(f) = last.strip_prefix("do-remember ") {
            let o = tools.execute("remember", json!({"text": f})).await;
            format!("remembered: {}", o.content)
        } else {
            format!("echo: {last}")
        };
        Ok(TurnResult {
            text: text.clone(),
            new_messages: vec![Message::assistant_text(text)],
            ..Default::default()
        })
    }
}

fn engine(d: &Path, mock: Arc<Mock>) -> Engine {
    let cfg = Config {
        approval_mode: "auto".into(),
        ..Config::default()
    };
    let factory: BackendFactory = Arc::new(move |_, _| Ok(mock.clone() as Arc<dyn Backend>));
    Engine::with_parts(
        cfg,
        SessionStore::new(d.join("sessions")),
        MemoryStore::new(d.join("memory")),
        LessonStore::new(d.join("l.jsonl")),
        factory,
        Arc::new(AutoDeny),
    )
    .with_dirs(vec![], vec![])
}

fn with_settings(s: CrewSettings) {
    TEST_SETTINGS.with(|t| *t.borrow_mut() = Some(s));
}

fn live_settings() -> CrewSettings {
    let mut s = CrewSettings::default();
    let mut a = def("billing invoice");
    a.model = Some("pinned-model".into());
    s.crews.insert("alpha".into(), a);
    s.crews.insert("beta".into(), def("deploy"));
    s
}

#[tokio::test]
async fn crew_session_uses_private_memory_workspace_and_model() {
    let d = tempfile::tempdir().unwrap();
    with_settings(live_settings());
    let mock = Arc::new(Mock {
        reqs: Mutex::new(vec![]),
    });
    let e = engine(d.path(), mock.clone());
    e.memory()
        .add("fact", "zebra global secret", vec![], None)
        .unwrap();
    MemoryStore::new(d.path().join("memory-stores/alpha"))
        .add("fact", "zebra alpha private", vec![], None)
        .unwrap();
    MemoryStore::new(d.path().join("memory-stores/beta"))
        .add("fact", "zebra beta private", vec![], None)
        .unwrap();

    let m = e.new_session(Some("crew:alpha"), d.path()).unwrap();
    assert_eq!(m.cwd, d.path().join("workspace-member-alpha"));
    assert!(m.cwd.is_dir());
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    e.run_turn(&m.id, "tell me about zebra", tx).await.unwrap();
    let req = mock.reqs.lock().unwrap().last().cloned().unwrap();
    assert!(
        crate::types::prompt_seen(&req).contains("zebra alpha private"),
        "{}",
        crate::types::prompt_seen(&req)
    );
    assert!(!crate::types::prompt_seen(&req).contains("zebra global secret"));
    assert!(!crate::types::prompt_seen(&req).contains("zebra beta private"));
    assert!(crate::types::prompt_seen(&req).contains("crew member `alpha`"));
    assert_eq!(req.model.as_deref(), Some("pinned-model"));

    // A plain session still sees Global memory only.
    let p = e.new_session(None, d.path()).unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    e.run_turn(&p.id, "tell me about zebra", tx).await.unwrap();
    let req = mock.reqs.lock().unwrap().last().cloned().unwrap();
    assert!(crate::types::prompt_seen(&req).contains("zebra global secret"));
    assert!(!crate::types::prompt_seen(&req).contains("alpha private"));
}

#[tokio::test]
async fn remember_in_crew_session_writes_only_the_member_store() {
    let d = tempfile::tempdir().unwrap();
    with_settings(live_settings());
    let mock = Arc::new(Mock {
        reqs: Mutex::new(vec![]),
    });
    let e = engine(d.path(), mock);
    let m = e.new_session(Some("crew:beta"), d.path()).unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let r = e
        .run_turn(&m.id, "do-remember the vault is blue", tx)
        .await
        .unwrap();
    assert!(r.text.contains("Remembered"), "{}", r.text);
    let own = MemoryStore::new(d.path().join("memory-stores/beta"))
        .list()
        .unwrap();
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].text, "the vault is blue");
    assert!(e.memory().list().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_crew_session_is_refused_with_roster() {
    let d = tempfile::tempdir().unwrap();
    with_settings(live_settings());
    let e = engine(
        d.path(),
        Arc::new(Mock {
            reqs: Mutex::new(vec![]),
        }),
    );
    let err = e
        .new_session(Some("crew:ghost"), d.path())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("unknown crew") && err.contains("alpha"),
        "{err}"
    );
}

#[tokio::test]
async fn spawn_run_tool_accepts_crew_argument() {
    let d = tempfile::tempdir().unwrap();
    with_settings(live_settings());
    let mock = Arc::new(Mock {
        reqs: Mutex::new(vec![]),
    });
    let e = engine(d.path(), mock.clone());
    let parent = e.new_session(None, d.path()).unwrap();
    let tools = e.crew_tools(&parent.id, d.path(), crate::tools::gate::Mode::Auto);
    let spawn = tools.iter().find(|t| t.spec().name == "spawn_run").unwrap();
    let out = spawn
        .call(json!({"prompt": "sub: hi", "crew": "alpha"}))
        .await;
    assert!(!out.is_error, "{}", out.content);
    // `spawn_run` is non-blocking: it returns run ids and the run proceeds in the background.
    assert!(out.content.contains("started"), "{}", out.content);
    for _ in 0..200 {
        if mock
            .reqs
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.system.contains("crew member `alpha`"))
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let req = mock
        .reqs
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.system.contains("crew member `alpha`"))
        .cloned()
        .unwrap();
    assert_eq!(req.model.as_deref(), Some("pinned-model"));
    let bad = spawn.call(json!({"prompt": "x", "crew": "ghost"})).await;
    // The unknown crew is rejected when the background run starts, not by the spawn call.
    let rid = bad.content.split_whitespace().next().unwrap().to_string();
    let mut err = String::new();
    for _ in 0..200 {
        if let Some(i) = crate::runs::registry().get(&rid) {
            if let Some(e) = i.error {
                err = e;
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(err.contains("unknown crew"), "{err} / {}", bad.content);
    // Crew-mode tools are offered when crews are configured.
    let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();
    assert!(
        names.contains(&"select_crew".to_string()) && names.contains(&"crew_message".to_string())
    );
    let sel = tools
        .iter()
        .find(|t| t.spec().name == "select_crew")
        .unwrap();
    let o = sel.call(json!({"task": "please send the invoice"})).await;
    assert!(o.content.contains("alpha"), "{}", o.content);
}

#[tokio::test]
async fn member_thread_is_reused_and_messages_run_through_session_send() {
    let d = tempfile::tempdir().unwrap();
    with_settings(live_settings());
    let mock = Arc::new(Mock {
        reqs: Mutex::new(vec![]),
    });
    let e = engine(d.path(), mock);
    let t1 = thread_session(&e, "alpha", d.path(), Some("conductor")).unwrap();
    let t2 = thread_session(&e, "alpha", d.path(), Some("other")).unwrap();
    assert_eq!(t1.id, t2.id);
    assert_eq!(t1.created_by.as_deref(), Some("conductor"));
    // Idle member: the message starts a turn on its thread.
    let dl = message_member(
        &e,
        "alpha",
        "first job",
        SendMode::Queue,
        d.path(),
        Some("conductor"),
    )
    .unwrap();
    assert!(dl.started && dl.session == t1.id);
    for _ in 0..100 {
        if e.sessions().load(&t1.id).unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let h = e.sessions().load(&t1.id).unwrap();
    assert!(h[0].text().contains("first job"));
    assert!(h.last().unwrap().text().contains("echo:"));
    // The conductor's session_send fence accepts the thread because it created it.
    let m = e.sessions().meta(&t1.id).unwrap();
    assert_eq!(m.created_by.as_deref(), Some("conductor"));
}

#[test]
fn conductor_is_a_builtin_agent() {
    let a = crate::agents::load_agent_in(&[], CONDUCTOR_NAME).unwrap();
    assert!(a.prompt.contains("select_crew") && a.prompt.contains("crew_message"));
}
