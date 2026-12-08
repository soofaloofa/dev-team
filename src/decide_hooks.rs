//! Engine-facing glue for the decisions seam: builds a [`Gate`] per turn (only when consent and at
//! least one point are on), and wraps `skills.select`, `model.route`, `memory.recall` and
//! `message.steer` so every refusal returns `None` and the caller keeps its baseline behavior.
use crate::agents::Skill;
use crate::decisions::{self, Consent, DecisionProvider, DecisionsConfig, Gate, ModelProvider};
use crate::engine::Engine;
use crate::lifecycle::SendMode;
use crate::optimizer::Completer;
use crate::store::memory::MemoryEntry;
use anyhow::Result;
use async_trait::async_trait;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// A [`Completer`] that owns a handle to the engine (the gate must be `'static`).
pub struct OwnedCompleter {
    pub engine: Engine,
    pub backend: String,
    pub cwd: PathBuf,
}

#[async_trait]
impl Completer for OwnedCompleter {
    async fn complete(&self, system: &str, prompt: &str, model: Option<String>) -> Result<String> {
        self.engine
            .complete(&self.backend, system, prompt, model, &self.cwd)
            .await
    }
}

type Overrides = Mutex<HashMap<PathBuf, Arc<Gate>>>;
fn overrides() -> &'static Overrides {
    static O: OnceLock<Overrides> = OnceLock::new();
    O.get_or_init(Default::default)
}

/// Install a gate for every engine whose session store lives under `sessions_root` (tests).
pub fn set_override(sessions_root: &Path, gate: Arc<Gate>) {
    overrides()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(sessions_root.to_path_buf(), gate);
}

/// The gate for a turn, or `None` when decisions are off (not consented, no points).
pub fn gate_for(engine: &Engine, backend: &str, cwd: &Path) -> Option<Arc<Gate>> {
    if let Some(g) = overrides()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(engine.sessions().root())
    {
        return Some(g.clone());
    }
    let consent = Consent::load();
    if !consent.enabled {
        return None;
    }
    let cfg = DecisionsConfig::load();
    if cfg.points.is_empty() {
        return None;
    }
    let provider: Arc<dyn DecisionProvider> = Arc::new(ModelProvider {
        completer: Arc::new(OwnedCompleter {
            engine: engine.clone(),
            backend: backend.to_string(),
            cwd: cwd.to_path_buf(),
        }),
        model: cfg.model.clone(),
    });
    Some(Arc::new(Gate::new(cfg, consent, provider)))
}

fn words(s: &str) -> BTreeSet<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .map(|w| w.to_lowercase())
        .filter(|w| {
            w.len() > 2
                && ![
                    "the", "and", "for", "with", "that", "this", "you", "are", "now",
                ]
                .contains(&w.as_str())
        })
        .collect()
}

/// Skills sharing at least one word with the message, best overlap first (ties keep index order).
pub fn rank_skills(message: &str, skills: &[Skill]) -> Vec<(String, String)> {
    let m = words(message);
    let mut scored: Vec<(usize, usize, &Skill)> = skills
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            let n = words(&format!("{} {}", s.name, s.description))
                .intersection(&m)
                .count();
            (n > 0).then_some((n, i, s))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored
        .into_iter()
        .map(|(_, _, s)| (s.name.clone(), s.description.clone()))
        .collect()
}

/// `skills.select`: the section to append after the skills index, or `None` (baseline).
pub async fn skill_note(
    g: &Gate,
    session: &str,
    message: &str,
    skills: &[Skill],
) -> Option<String> {
    if skills.is_empty() || !g.is_enabled("skills.select") {
        return None;
    }
    let cands = rank_skills(message, skills);
    let pick = decisions::skills_select(g, session, message, &cands).await??;
    let s = skills.iter().find(|s| s.name == pick)?;
    Some(format!(
        "\n# Selected skill\nFor this message the skill `{}` applies: read {} first.\n",
        s.name,
        s.path.display()
    ))
}

/// `model.route`: `(notice, Some(model))`. The notice is `"<tier> -> <model>"` or
/// `"<tier> -> (unpinned)"` when the tier has no mapping.
pub async fn route_model(
    g: &Gate,
    session: &str,
    message: &str,
    pinned: bool,
) -> Option<(String, Option<String>)> {
    let (tier, model) = decisions::model_route_tier(g, session, message, pinned).await?;
    let label = model.clone().unwrap_or_else(|| "(unpinned)".into());
    Some((format!("model.route: {tier} -> {label}"), model))
}

/// `memory.recall`: the set of memory ids to keep (subset of `cands`), or `None` for all.
pub async fn memory_keep(
    g: &Gate,
    session: &str,
    query: &str,
    cands: &[MemoryEntry],
) -> Option<BTreeSet<String>> {
    if cands.is_empty() || !g.is_enabled("memory.recall") {
        return None;
    }
    let pairs: Vec<(String, String)> = cands
        .iter()
        .map(|m| (m.id.clone(), m.text.clone()))
        .collect();
    let kept = decisions::memory_recall(g, session, query, &pairs).await?;
    Some(kept.into_iter().collect())
}

/// `message.steer`: resolve `mode=auto` for a message sent to a RUNNING session. Falls back to
/// `fallback` whenever the decider declines.
pub async fn resolve_send_mode(
    g: Option<&Gate>,
    session: &str,
    message: &str,
    fallback: SendMode,
) -> SendMode {
    let Some(g) = g else { return fallback };
    match decisions::message_steer(g, session, message).await {
        Some(decisions::SteerRoute::Steer) => SendMode::Steer,
        Some(decisions::SteerRoute::Queue) => SendMode::Queue,
        None => fallback,
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use crate::decisions::{Answer, Question};
    use serde_json::Value;

    /// Provider answering every question with a scripted choice / yes-no, counting calls.
    pub struct Scripted {
        pub choice: Option<String>,
        pub yes: bool,
        pub fail: bool,
        pub calls: std::sync::atomic::AtomicUsize,
    }
    impl Scripted {
        pub fn new(choice: Option<&str>, yes: bool, fail: bool) -> Arc<Self> {
            Arc::new(Self {
                choice: choice.map(String::from),
                yes,
                fail,
                calls: Default::default(),
            })
        }
    }
    #[async_trait]
    impl DecisionProvider for Scripted {
        async fn ask(&self, _p: &str, _s: &Value, qs: &[Question]) -> Result<Vec<Answer>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail {
                anyhow::bail!("decider down");
            }
            Ok(qs
                .iter()
                .map(|q| match q {
                    Question::Choice { .. } => Answer::Choice {
                        choice: self.choice.clone().unwrap_or_default(),
                        p: 0.9,
                    },
                    _ => Answer::YesNo {
                        value: self.yes,
                        p: 0.9,
                    },
                })
                .collect())
        }
    }

    pub fn gate(
        points: &[&str],
        provider: Arc<dyn DecisionProvider>,
        routes: &[(&str, &str)],
    ) -> Arc<Gate> {
        let cfg = DecisionsConfig {
            points: points.iter().map(|s| s.to_string()).collect(),
            model_route: routes
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            ..Default::default()
        };
        let mut g = Gate::new(
            cfg,
            Consent {
                enabled: true,
                history_budget_chars: 0,
            },
            provider,
        );
        g.log = None;
        Arc::new(g)
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;

    fn skill(n: &str, d: &str) -> Skill {
        Skill {
            name: n.into(),
            description: d.into(),
            path: format!("/s/{n}/SKILL.md").into(),
        }
    }

    #[test]
    fn ranking_orders_by_word_overlap() {
        let sk = [
            skill("deploy", "deploy the service to kubernetes"),
            skill("cook", "boil pasta"),
            skill("k8s", "kubernetes cluster debugging"),
        ];
        let r = rank_skills("debug the kubernetes cluster", &sk);
        assert_eq!(
            r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(),
            vec!["k8s", "deploy"]
        );
    }

    #[tokio::test]
    async fn skill_note_picks_and_falls_back() {
        let sk = [skill("deploy", "deploy the service to kubernetes")];
        let g = gate(
            &["skills.select"],
            Scripted::new(Some("deploy"), true, false),
            &[],
        );
        let n = skill_note(&g, "s", "deploy to kubernetes", &sk)
            .await
            .unwrap();
        assert!(n.contains("`deploy`") && n.contains("/s/deploy/SKILL.md"));
        // explicit "no skill", provider failure, off point, no overlap: all baseline
        let none = gate(
            &["skills.select"],
            Scripted::new(Some(decisions::NO_SKILL), true, false),
            &[],
        );
        assert!(skill_note(&none, "s", "deploy to kubernetes", &sk)
            .await
            .is_none());
        let bad = gate(&["skills.select"], Scripted::new(None, true, true), &[]);
        assert!(skill_note(&bad, "s", "deploy to kubernetes", &sk)
            .await
            .is_none());
        let off = gate(
            &["model.route"],
            Scripted::new(Some("deploy"), true, false),
            &[],
        );
        assert!(skill_note(&off, "s", "deploy to kubernetes", &sk)
            .await
            .is_none());
        assert!(skill_note(&g, "s", "zzz qqq", &sk).await.is_none());
    }

    #[tokio::test]
    async fn route_reports_tier_and_respects_pin() {
        let g = gate(
            &["model.route"],
            Scripted::new(Some("complex"), true, false),
            &[("complex", "big-model")],
        );
        let (n, m) = route_model(&g, "s", "refactor everything", false)
            .await
            .unwrap();
        assert_eq!(
            (n.as_str(), m.as_deref()),
            ("model.route: complex -> big-model", Some("big-model"))
        );
        assert!(route_model(&g, "s", "x", true).await.is_none());
        let g2 = gate(
            &["model.route"],
            Scripted::new(Some("simple"), true, false),
            &[("complex", "big-model")],
        );
        // simple has no mapping: routing declines entirely (no tier notice, model kept)
        assert!(
            route_model(&g2, "s", "hi", false).await.is_none()
                || route_model(&g2, "s", "hi", false)
                    .await
                    .unwrap()
                    .1
                    .is_none()
        );
    }

    #[tokio::test]
    async fn steer_resolution_and_fallback() {
        let st = gate(
            &["message.steer"],
            Scripted::new(Some("steer"), true, false),
            &[],
        );
        assert_eq!(
            resolve_send_mode(Some(&st), "s", "use tabs", SendMode::Queue).await,
            SendMode::Steer
        );
        let q = gate(
            &["message.steer"],
            Scripted::new(Some("queue"), true, false),
            &[],
        );
        assert_eq!(
            resolve_send_mode(Some(&q), "s", "later", SendMode::Steer).await,
            SendMode::Queue
        );
        let bad = gate(&["message.steer"], Scripted::new(None, true, true), &[]);
        assert_eq!(
            resolve_send_mode(Some(&bad), "s", "m", SendMode::Queue).await,
            SendMode::Queue
        );
        assert_eq!(
            resolve_send_mode(None, "s", "m", SendMode::Steer).await,
            SendMode::Steer
        );
    }

    #[tokio::test]
    async fn memory_keep_is_a_subset() {
        let mk = |id: &str, t: &str| MemoryEntry {
            id: id.into(),
            kind: "fact".into(),
            text: t.into(),
            tags: vec![],
            repo_scope: None,
            created: chrono::Utc::now(),
            valid_from: None,
            valid_until: None,
            key: None,
            confidence: None,
        };
        let c = [mk("a", "one"), mk("b", "two")];
        let yes = gate(&["memory.recall"], Scripted::new(None, true, false), &[]);
        assert_eq!(memory_keep(&yes, "s", "q", &c).await.unwrap().len(), 2);
        let no = gate(&["memory.recall"], Scripted::new(None, false, false), &[]);
        assert!(memory_keep(&no, "s", "q", &c).await.unwrap().is_empty());
        let bad = gate(&["memory.recall"], Scripted::new(None, true, true), &[]);
        assert!(memory_keep(&bad, "s", "q", &c).await.is_none());
    }

    // ---- engine integration: every fallback is byte-identical to the non-decision path ----

    use crate::backend::Backend;
    use crate::store::{lessons::LessonStore, memory::MemoryStore, sessions::SessionStore};
    use crate::tools::builtin::AutoDeny;
    use crate::tools::ToolHost;
    use crate::types::{Message, TurnRequest, TurnResult};

    #[derive(Default)]
    struct Rec(Mutex<Vec<TurnRequest>>);
    #[async_trait]
    impl Backend for Rec {
        fn name(&self) -> &'static str {
            "mock"
        }
        async fn run_turn(
            &self,
            req: TurnRequest,
            _t: Arc<dyn ToolHost>,
            _e: crate::types::EventTx,
        ) -> Result<TurnResult> {
            self.0.lock().unwrap().push(req);
            Ok(TurnResult {
                text: "ok".into(),
                new_messages: vec![Message::assistant_text("ok")],
                ..Default::default()
            })
        }
    }

    struct Rig {
        _d: tempfile::TempDir,
        eng: Engine,
        rec: Arc<Rec>,
        cwd: PathBuf,
        sid: String,
    }

    fn rig(cwd: &Path, gate: Option<Arc<Gate>>, with_skill: bool, mem: &[&str]) -> Rig {
        let d = tempfile::tempdir().unwrap();
        let rec = Arc::new(Rec::default());
        let r2 = rec.clone();
        let factory: crate::engine::BackendFactory =
            Arc::new(move |_, _| Ok(r2.clone() as Arc<dyn Backend>));
        let skills = d.path().join("skills");
        if with_skill {
            std::fs::create_dir_all(skills.join("deploy")).unwrap();
            std::fs::write(
                skills.join("deploy/SKILL.md"),
                "---\nname: deploy\ndescription: deploy the service to kubernetes\n---\nbody",
            )
            .unwrap();
        }
        let memory = MemoryStore::new(d.path().join("m"));
        for m in mem {
            memory.add("fact", m, vec![], None).unwrap();
        }
        let eng = Engine::with_parts(
            crate::config::Config {
                approval_mode: "auto".into(),
                model: Some("base-model".into()),
                ..Default::default()
            },
            SessionStore::new(d.path().join("s")),
            memory,
            LessonStore::new(d.path().join("l.jsonl")),
            factory,
            Arc::new(AutoDeny),
        )
        .with_dirs(vec![], vec![skills]);
        if let Some(g) = gate {
            set_override(eng.sessions().root(), g);
        }
        let sid = eng.new_session(None, cwd).unwrap().id;
        Rig {
            _d: d,
            eng,
            rec,
            cwd: cwd.to_path_buf(),
            sid,
        }
    }

    async fn turn(r: &Rig, text: &str) -> (TurnRequest, Vec<String>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        r.eng.run_turn(&r.sid, text, tx).await.unwrap();
        let mut notices = vec![];
        while let Ok(e) = rx.try_recv() {
            if let crate::types::Event::Notice(n) = e {
                notices.push(n);
            }
        }
        let req = r.rec.0.lock().unwrap().last().unwrap().clone();
        let _ = &r.cwd;
        (req, notices)
    }

    /// The prompt with the per-run noise (skill dirs, memory ids) removed so two rigs compare equal.
    fn norm(s: &str) -> String {
        let s = regex::Regex::new(r"/[^ ()\n]*skills")
            .unwrap()
            .replace_all(s, "<skills>");
        let s = regex::Regex::new(r"/[^ \n]*/context\.json")
            .unwrap()
            .replace_all(&s, "<ctx>");
        regex::Regex::new(r"\(id [0-9a-f]{8}\)")
            .unwrap()
            .replace_all(&s, "(id)")
            .into_owned()
    }

    #[tokio::test]
    async fn engine_skill_route_and_memory_decisions_and_exact_fallbacks() {
        let cwd = tempfile::tempdir().unwrap();
        let msg = "deploy the service to kubernetes now";
        let mem = [
            "deploys use kubernetes rollout",
            "kubernetes deploy runs on fridays",
        ];

        // Baseline: no gate at all.
        let base = rig(cwd.path(), None, true, &mem);
        let (b_req, b_notes) = turn(&base, msg).await;
        assert!(b_notes.is_empty());
        assert!(crate::types::prompt_seen(&b_req).contains("deploys use kubernetes rollout"));
        assert!(!crate::types::prompt_seen(&b_req).contains("# Selected skill"));
        assert_eq!(b_req.model.as_deref(), Some("base-model"));

        // Every decision refuses (provider failure): byte-identical to the baseline.
        let bad = gate(
            &["skills.select", "model.route", "memory.recall"],
            Scripted::new(None, true, true),
            &[("complex", "big-model")],
        );
        let r = rig(cwd.path(), Some(bad), true, &mem);
        let (req, notes) = turn(&r, msg).await;
        assert_eq!(
            norm(&crate::types::prompt_seen(&req)),
            norm(&crate::types::prompt_seen(&b_req))
        );
        assert_eq!(req.model, b_req.model);
        assert!(notes.is_empty());

        // Decisions in force.
        let prov = Scripted::new(Some("complex"), false, false);
        let g = gate(
            &["model.route", "memory.recall"],
            prov,
            &[("complex", "big-model")],
        );
        let r = rig(cwd.path(), Some(g), true, &mem);
        let (req, notes) = turn(&r, msg).await;
        assert_eq!(req.model.as_deref(), Some("big-model"));
        assert!(
            notes
                .iter()
                .any(|n| n == "model.route: complex -> big-model"),
            "{notes:?}"
        );
        assert!(
            !crate::types::prompt_seen(&req).contains("# Relevant memory"),
            "decider dropped every memory"
        );

        // skills.select picks `deploy`.
        let g = gate(
            &["skills.select"],
            Scripted::new(Some("deploy"), true, false),
            &[],
        );
        let r = rig(cwd.path(), Some(g), true, &mem);
        let (req, _) = turn(&r, msg).await;
        assert!(
            crate::types::prompt_seen(&req).contains("# Selected skill")
                && crate::types::prompt_seen(&req).contains("`deploy`")
        );
        assert!(
            crate::types::prompt_seen(&req).contains("deploys use kubernetes rollout"),
            "memory untouched"
        );

        // An unmapped tier keeps the model and says so.
        let g = gate(
            &["model.route"],
            Scripted::new(Some("simple"), true, false),
            &[("complex", "big-model")],
        );
        let r = rig(cwd.path(), Some(g), true, &mem);
        let (req, _) = turn(&r, msg).await;
        assert_eq!(req.model.as_deref(), Some("base-model"));

        // A pinned session is never routed.
        let g = gate(
            &["model.route"],
            Scripted::new(Some("complex"), true, false),
            &[("complex", "big-model")],
        );
        let r = rig(cwd.path(), Some(g), true, &mem);
        r.eng
            .sessions()
            .update_meta(&r.sid, |m| m.model_pin = Some("pinned-model".into()))
            .unwrap();
        let (req, notes) = turn(&r, msg).await;
        assert_eq!(req.model.as_deref(), Some("pinned-model"));
        assert!(notes.is_empty());
    }

    #[test]
    fn bucket_is_per_session_and_history_budget_takes_min() {
        let mut cfg = DecisionsConfig {
            bucket: Some(50.0),
            ..Default::default()
        };
        assert_eq!(cfg.rate(), 0.5);
        let a = decisions::session_unit("sess-1");
        assert_eq!(a, decisions::session_unit("sess-1"));
        cfg.bucket = None;
        cfg.sample_rate = 0.25;
        assert_eq!(cfg.rate(), 0.25);
        let g = gate(&["memory.recall"], Scripted::new(None, true, false), &[]);
        let mut g = Arc::try_unwrap(g).ok().unwrap();
        g.consent.history_budget_chars = 5000;
        g.cfg.history_budget_chars = Some(1000);
        assert_eq!(g.history_budget(), 1000);
        g.cfg.history_budget_chars = Some(9000);
        assert_eq!(g.history_budget(), 5000);
    }
}
