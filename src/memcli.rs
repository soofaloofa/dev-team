//! CLI surface of the memory / skills / hooks / metrics stream: `memory reindex|semantic|
//! essential|pin`, `lessons failures`, `skills ...`, `hooks ...`, `metrics ...`.
use crate::autoskill::{self, ApproveError, AutoSkills};
use crate::config::Config;
use crate::engine::Engine;
use crate::hooks::{self, Hook};
use crate::memcfg::{MemorySettings, SkillSettings, TelemetrySettings};
use crate::metrics::{self, Metrics};
use anyhow::{bail, Result};
use chrono::Utc;
use clap::Subcommand;
use std::path::Path;
use std::sync::Arc;

// ---------------------------------------------------------------------------------------------
// memory / lessons

pub fn memory_reindex(eng: &Engine) -> Result<()> {
    let Some(emb) = crate::embeddings::default_embedder() else {
        bail!("embeddings are off ([memory] embedding_provider = \"off\")");
    };
    let (m, l) = crate::vecmem::reindex(eng.memory(), eng.lessons(), emb.as_ref())?;
    println!(
        "provider {}: memory {} entries ({} embedded, {} reused), lessons {} ({} embedded, {} reused)",
        emb.id(),
        m.total,
        m.embedded,
        m.reused,
        l.total,
        l.embedded,
        l.reused
    );
    for r in [&m, &l] {
        if let Some(e) = &r.error {
            eprintln!("warning: {e}");
        }
    }
    Ok(())
}

pub fn memory_semantic(eng: &Engine, cwd: &Path, query: &str) -> Result<()> {
    let Some(emb) = crate::embeddings::default_embedder() else {
        bail!("embeddings are off ([memory] embedding_provider = \"off\")");
    };
    let min = MemorySettings::load().semantic_min_score;
    for (e, score) in
        crate::vecmem::semantic_memory(eng.memory(), emb.as_ref(), query, Some(cwd), 20, min)?
    {
        println!(
            "{:.3}\t{}\t{}\t{}",
            score,
            e.id,
            e.kind,
            e.text.replace('\n', " ")
        );
    }
    Ok(())
}

pub fn memory_essential(eng: &Engine, cwd: &Path) -> Result<()> {
    let s = MemorySettings::load();
    let e = crate::essential::build(cwd, eng.memory(), s.essential_chars);
    if e.is_empty() {
        println!("(no essential context; pin facts with `memory pin` or write essential.md)");
    } else {
        print!("{}", e.text);
    }
    Ok(())
}

pub fn memory_pin(eng: &Engine, cwd: &Path, text: &str, global: bool) -> Result<()> {
    if text.trim().is_empty() {
        bail!("empty text");
    }
    let e = eng.remember("pinned", text, vec![], cwd, global)?;
    println!("{}", e.id);
    Ok(())
}

pub fn lessons_failures(
    eng: &Engine,
    days: i64,
    json: bool,
    save: Option<usize>,
    text: Option<String>,
) -> Result<()> {
    let sel = crate::store::sel::Sel::default_location();
    let found = crate::failures::scan(&sel, Utc::now(), days, crate::failures::DEFAULT_READ_LIMIT)?;
    if let Some(n) = save {
        let Some(r) = n.checked_sub(1).and_then(|i| found.get(i)) else {
            bail!("no finding #{n} (there are {})", found.len());
        };
        let t = text.unwrap_or_else(|| crate::failures::draft_lesson(r));
        let l = eng.lessons().add(&t, None)?;
        println!("saved lesson {}: {}", l.id, l.text);
        return Ok(());
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&found)?);
        return Ok(());
    }
    if found.is_empty() {
        println!("no recurring failures in the last {days} day(s)");
    }
    for (i, r) in found.iter().enumerate() {
        println!(
            "{}. {} x{} ({} session(s), {} day(s), {}) {}\n   draft: {}",
            i + 1,
            r.tool_name.clone().unwrap_or_else(|| r.tool_kind.clone()),
            r.count,
            r.sessions,
            r.days,
            r.trend,
            r.error,
            crate::failures::draft_lesson(r)
        );
    }
    if !found.is_empty() {
        println!("Save one with: dev-team lessons failures --save <n> [--text \"...\"]");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// skills

#[derive(Subcommand, Debug)]
pub enum SkillsCmd {
    /// Discovered skills (user, project and live auto skills).
    List,
    /// Auto-skill candidates waiting for approval.
    Pending,
    /// Show a pending candidate's SKILL.md and its digest.
    Show {
        slug: String,
    },
    /// Promote a pending candidate to a live auto skill.
    Approve {
        slug: String,
        /// Digest from `show`; refuses if the candidate changed since you read it.
        #[arg(long)]
        sha: Option<String>,
    },
    /// Delete a pending candidate.
    Dismiss {
        slug: String,
    },
    /// Mine recent sessions for repeated tool-use patterns and stage candidates.
    Detect {
        /// Run even when `[skills] auto_create_from_sessions` is off or ran recently.
        #[arg(long)]
        force: bool,
    },
    /// Live auto skills.
    Live,
    /// Archived auto skills.
    Archived,
    Archive {
        slug: String,
    },
    Restore {
        slug: String,
    },
    /// Expire stale pending candidates and archive unused auto skills.
    Lifecycle,
}

pub async fn skills_cmd(cfg: Config, cwd: &Path, cmd: SkillsCmd) -> Result<()> {
    let store = AutoSkills::default_location();
    let s = SkillSettings::load();
    match cmd {
        SkillsCmd::List => {
            for k in crate::agents::discover_skills(cwd) {
                println!("{}\t{}\t{}", k.name, k.description, k.path.display());
            }
        }
        SkillsCmd::Pending => {
            let p = store.list_pending();
            if p.is_empty() {
                println!("no pending skills");
            }
            for i in p {
                println!("{}\t{} session(s)\t{}", i.slug, i.sessions, i.description);
            }
        }
        SkillsCmd::Show { slug } => match store.read_pending(&slug) {
            Some(t) => {
                println!(
                    "sha256: {}\n",
                    hex::encode(<sha2::Sha256 as sha2::Digest>::digest(t.as_bytes()))
                );
                for l in crate::redact::redact(&t).lines() {
                    println!("| {l}");
                }
            }
            None => bail!("no pending skill {slug}"),
        },
        SkillsCmd::Approve { slug, sha } => {
            match store.approve(&slug, sha.as_deref(), Utc::now()) {
                Ok(p) => println!("approved {slug} -> {}", p.display()),
                Err(e @ (ApproveError::NotFound | ApproveError::InvalidSlug)) => {
                    bail!("{e}: {slug}")
                }
                Err(e) => bail!("refused: {e}"),
            }
        }
        SkillsCmd::Dismiss { slug } => {
            if !store.dismiss(&slug) {
                bail!("no pending skill {slug}");
            }
            println!("dismissed {slug}");
        }
        SkillsCmd::Detect { force } => {
            if !s.auto_create_from_sessions && !force {
                bail!("auto skills are off; `dev-team config set skills.auto_create_from_sessions true` or pass --force");
            }
            let eng = Engine::new(cfg, Arc::new(crate::tools::builtin::AutoDeny));
            let r = autoskill::detect(&eng, &store, &s, true).await?;
            println!(
                "{} pattern(s); staged {:?}; published {:?}; rejected {:?}",
                r.patterns, r.staged, r.published, r.rejected
            );
        }
        SkillsCmd::Live => print_infos(store.list_live()),
        SkillsCmd::Archived => print_infos(store.list_archived()),
        SkillsCmd::Archive { slug } => {
            if !store.archive(&slug) {
                bail!("could not archive {slug}");
            }
            println!("archived {slug}");
        }
        SkillsCmd::Restore { slug } => match store.restore(&slug) {
            Some(p) => println!("restored {slug} -> {}", p.display()),
            None => bail!("could not restore {slug} (missing, or the name is taken)"),
        },
        SkillsCmd::Lifecycle => {
            let sessions = crate::store::sessions::SessionStore::default_location();
            let loaded: Vec<_> = sessions
                .list()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|m| sessions.load(&m.id).ok().map(|msgs| (m.updated, msgs)))
                .collect();
            let r = store.lifecycle(&s, &autoskill::skill_usage(&loaded), Utc::now());
            println!(
                "pending expired {:?}; stale {:?}; archived {:?}",
                r.pending_expired, r.stale, r.archived
            );
        }
    }
    Ok(())
}

fn print_infos(v: Vec<autoskill::SkillInfo>) {
    if v.is_empty() {
        println!("(none)");
    }
    for i in v {
        println!("{}\t{}", i.slug, i.description);
    }
}

// ---------------------------------------------------------------------------------------------
// hooks

#[derive(Subcommand, Debug)]
pub enum HooksCmd {
    /// List configured hooks.
    List,
    /// Add (or replace by name) a hook.
    Add {
        name: String,
        /// AgentSpawn | UserPromptSubmit | PreToolUse | PostToolUse | Stop | FileEdited
        event: String,
        /// Shell command (gets the event JSON on stdin).
        command: String,
        #[arg(long, default_value = "")]
        matcher: String,
        /// glob | regex | contains (message events)
        #[arg(long, default_value = "")]
        mode: String,
        #[arg(long)]
        timeout: Option<u64>,
    },
    Rm {
        name: String,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    /// Run one hook against a synthetic event.
    Test {
        name: String,
        /// Tool name, path, prompt or assistant text, depending on the event.
        #[arg(default_value = "test")]
        subject: String,
    },
}

pub fn hooks_cmd(cwd: &Path, cmd: HooksCmd) -> Result<()> {
    let file = hooks::hooks_file();
    match cmd {
        HooksCmd::List => {
            let all = hooks::load();
            let cfg_rules = crate::hookcfg::HookRules::load().describe();
            if all.is_empty() && cfg_rules.is_empty() {
                println!("no hooks ({})", file.display());
            }
            for l in cfg_rules {
                println!("{l}");
            }
            for h in all {
                println!(
                    "{}\t{}\t{}\t{}\t{}s\t{}",
                    h.name,
                    h.event,
                    if h.enabled { "on" } else { "off" },
                    if h.matcher.is_empty() {
                        "*"
                    } else {
                        &h.matcher
                    },
                    h.timeout_secs(),
                    h.command
                );
            }
        }
        HooksCmd::Add {
            name,
            event,
            command,
            matcher,
            mode,
            timeout,
        } => {
            hooks::add_to(
                &file,
                Hook {
                    name: name.clone(),
                    event,
                    matcher,
                    matcher_mode: mode,
                    command,
                    timeout,
                    enabled: true,
                },
            )?;
            println!("added {name}");
        }
        HooksCmd::Rm { name } => {
            if !hooks::remove_from(&file, &name)? {
                bail!("no hook {name}");
            }
            println!("removed {name}");
        }
        HooksCmd::Enable { name } => hooks_toggle(&name, true)?,
        HooksCmd::Disable { name } => hooks_toggle(&name, false)?,
        HooksCmd::Test { name, subject } => {
            let all = hooks::load();
            let Some(h) = all.iter().find(|h| h.name == name) else {
                bail!("no hook {name}");
            };
            let r = hooks::dry_run(h, &subject, cwd);
            println!(
                "exit={:?} timed_out={} accepted_by_matcher={}",
                r.exit,
                r.timed_out,
                hooks::matches(h, &subject)
            );
            if let Some(e) = r.error {
                println!("error: {e}");
            }
            if !r.stdout.trim().is_empty() {
                println!("stdout:\n{}", r.stdout.trim_end());
            }
            if !r.stderr.trim().is_empty() {
                println!("stderr:\n{}", r.stderr.trim_end());
            }
        }
    }
    Ok(())
}

fn hooks_toggle(name: &str, enabled: bool) -> Result<()> {
    if !hooks::set_enabled_in(&hooks::hooks_file(), name, enabled)? {
        bail!("no hook {name}");
    }
    println!("{} {name}", if enabled { "enabled" } else { "disabled" });
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// metrics

#[derive(Subcommand, Debug)]
pub enum MetricsCmd {
    /// Whether recording is on, where it writes and how much is stored.
    Status,
    /// Aggregate recorded metrics.
    Report {
        #[arg(long, default_value_t = 7)]
        days: i64,
        /// Group by one attribute (agent, backend, model, tool, outcome).
        #[arg(long)]
        by: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Apply retention now.
    Prune,
}

pub fn metrics_cmd(cmd: MetricsCmd) -> Result<()> {
    let m = Metrics::default_location();
    let s = TelemetrySettings::load();
    match cmd {
        MetricsCmd::Status => println!(
            "{}",
            serde_json::to_string_pretty(&metrics::status(&m, &s))?
        ),
        MetricsCmd::Report { days, by, json } => {
            let pts = m.read(days, Utc::now());
            println!(
                "{}",
                metrics::render_report(
                    &metrics::aggregate(&pts, by.as_deref()),
                    by.as_deref(),
                    json
                )
                .trim_end()
            );
        }
        MetricsCmd::Prune => println!("removed {} shard(s)", m.prune(Utc::now())?),
    }
    Ok(())
}
