//! System prompt assembly: agent prompt + environment + project instructions + relevant memory +
//! lessons + skills index.
use crate::agents::{AgentConfig, Skill};
use crate::store::lessons::LessonStore;
use crate::store::memory::MemoryStore;
use std::path::Path;

const MAX_INSTRUCTIONS_CHARS: usize = 8_000;
const MEMORY_LIMIT: usize = 8;
const LESSON_LIMIT: usize = 10;
/// Cap on the per-turn `<context>` block prepended to the user message.
const CONTEXT_BLOCK_MAX_CHARS: usize = 6_000;

pub struct ContextInput<'a> {
    pub agent: &'a AgentConfig,
    pub cwd: &'a Path,
    /// Text used to pick relevant memory/lessons (usually the user's message).
    pub query: &'a str,
    pub memory: &'a MemoryStore,
    pub lessons: &'a LessonStore,
    pub skills: &'a [Skill],
    /// True for the first turn of a session (fires `AgentSpawn` hooks).
    pub first_turn: bool,
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max).collect();
        t.push_str("\n[truncated]");
        t
    }
}

/// Optional decider-driven adjustments to the system prompt. `Default` is the baseline: every
/// field unset produces byte-identical output to the pre-decisions path.
#[derive(Default, Debug, Clone)]
pub struct Extras {
    /// `memory.recall`: ids of recalled memories to keep (subset only; `None` keeps all).
    pub memory_keep: Option<std::collections::BTreeSet<String>>,
    /// `skills.select`: a pre-rendered "Selected skill" section appended after the skills index.
    pub skill_note: Option<String>,
    /// Spawn options (`include_memory`/`include_lessons`/`include_project` = false): leave the
    /// section out of a child's prompt.
    pub omit_memory: bool,
    pub omit_lessons: bool,
    pub omit_project: bool,
    /// Text of the session's earlier messages; `build_turn_context` skips memories and lessons
    /// whose id already appears in it.
    pub seen: String,
}

/// The recalled memories `build_system` would inject (before any decider screening).
pub fn memory_candidates(i: &ContextInput) -> Vec<crate::store::memory::MemoryEntry> {
    let settings = crate::memcfg::MemorySettings::load();
    let essential = crate::essential::build(i.cwd, i.memory, settings.essential_chars);
    recall_for(i, &settings, &essential.ids, essential.ids.len())
}

fn recall_for(
    i: &ContextInput,
    settings: &crate::memcfg::MemorySettings,
    essential_ids: &std::collections::HashSet<String>,
    n_essential: usize,
) -> Vec<crate::store::memory::MemoryEntry> {
    let embedder = crate::embeddings::default_embedder();
    crate::vecmem::recall_memory(
        i.memory,
        embedder.as_deref(),
        i.query,
        Some(i.cwd),
        MEMORY_LIMIT + n_essential,
        settings.semantic_min_score,
    )
    .unwrap_or_default()
    .into_iter()
    .filter(|m| !essential_ids.contains(&m.id))
    .take(MEMORY_LIMIT)
    .collect()
}

/// Lessons relevant to the query; `apply: on_topic` ones only when the message touches their topic.
fn recalled_lessons(
    i: &ContextInput,
    settings: &crate::memcfg::MemorySettings,
    embedder: Option<&dyn crate::embeddings::Embedder>,
) -> Vec<crate::store::lessons::Lesson> {
    let lessons = crate::vecmem::recall_lessons(
        i.lessons,
        embedder,
        i.cwd,
        i.query,
        LESSON_LIMIT,
        settings.semantic_min_score,
    )
    .unwrap_or_default();
    let qtoks: std::collections::HashSet<String> = i
        .query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 2)
        .map(String::from)
        .collect();
    lessons
        .into_iter()
        .filter(|l| {
            !l.is_on_topic()
                || l.text
                    .to_lowercase()
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|t| t.len() >= 2 && qtoks.contains(t))
        })
        .collect()
}

/// `[agent] static_system` (default off): keep the system prompt identical across turns so the
/// provider's prompt cache holds; per-query context rides in the user message instead.
pub fn static_system() -> bool {
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Agent {
        static_system: bool,
    }
    let a: Agent = crate::memcfg::section("agent");
    a.static_system
}

/// The part of the system prompt that does not depend on the query: agent prompt, environment
/// (date only), AGENTS.md, always-on steering, essential context and a skills index.
pub fn build_system_static(i: &ContextInput, ex: &Extras) -> String {
    let mut out = String::new();
    out.push_str(i.agent.prompt.trim());
    out.push_str("\n\n# Environment\n");
    out.push_str(&format!(
        "- Date: {}\n- Working directory: {}\n- OS: {}\n",
        chrono::Local::now().format("%Y-%m-%d (%A)"),
        i.cwd.display(),
        std::env::consts::OS
    ));
    if !ex.omit_project {
        if let Ok(text) = std::fs::read_to_string(i.cwd.join("AGENTS.md")) {
            if !text.trim().is_empty() {
                out.push_str("\n# Project instructions (AGENTS.md)\n");
                out.push_str(&clip(text.trim(), MAX_INSTRUCTIONS_CHARS));
                out.push('\n');
            }
        }
    }
    if let Some(s) = crate::steering::section(i.cwd, "") {
        out.push('\n');
        out.push_str(&s);
        out.push('\n');
    }
    let settings = crate::memcfg::MemorySettings::load();
    let essential = crate::essential::build(i.cwd, i.memory, settings.essential_chars);
    if !essential.is_empty() && !ex.omit_memory {
        out.push_str("\n# Essential context\n");
        out.push_str(&essential.text);
    }
    if !i.skills.is_empty() {
        // Skills usually share one base dir; name it once and list paths relative to it.
        let base = i
            .skills
            .iter()
            .map(|s| s.path.parent().and_then(|d| d.parent()))
            .reduce(|a, b| if a == b { a } else { None })
            .flatten();
        out.push_str("\n# Skills\nRead a skill's SKILL.md with read_file when its description matches the task.\n");
        if let Some(b) = base {
            out.push_str(&format!("Skills directory: {}\n", b.display()));
        }
        for s in i.skills {
            let p = base
                .and_then(|b| s.path.strip_prefix(b).ok())
                .unwrap_or(&s.path);
            out.push_str(&format!(
                "- {}: {} ({})\n",
                s.name,
                s.description,
                p.display()
            ));
        }
    }
    out
}

/// The query-dependent context for one turn as a `<context>` block to prepend to the user
/// message, or `None` when there is nothing to add. Memories and lessons already present in
/// `ex.seen` are skipped; their ids are written into the block so later turns can find them.
pub fn build_turn_context(i: &ContextInput, ex: &Extras) -> Option<String> {
    let mut out = String::new();
    // Query-specific steering (fileMatch/auto rules) beyond the always-on set in the static prompt.
    if let Some(s) = crate::steering::section(i.cwd, i.query) {
        if crate::steering::section(i.cwd, "").as_deref() != Some(s.as_str()) {
            out.push_str(&s);
            out.push('\n');
        }
    }
    if i.first_turn && !ex.omit_memory {
        if let Some(dir) = i.memory.path().parent() {
            out.push_str(&crate::memlayers::activity_block(dir, chrono::Utc::now()));
        }
    }
    if let Some(h) = crate::hooks::context_section_with(
        &crate::agent_tools::merged_hooks(i.agent),
        i.cwd,
        i.query,
        i.first_turn,
    ) {
        out.push_str("\n# Hook context\n");
        out.push_str(&h);
    }
    let settings = crate::memcfg::MemorySettings::load();
    let essential = crate::essential::build(i.cwd, i.memory, settings.essential_chars);
    let mut mem = recall_for(i, &settings, &essential.ids, essential.ids.len());
    if let Some(keep) = &ex.memory_keep {
        mem.retain(|m| keep.contains(&m.id));
    }
    mem.retain(|m| !ex.omit_memory && !ex.seen.contains(&m.id));
    if !mem.is_empty() {
        out.push_str("\n# Relevant memory\n");
        for m in mem {
            out.push_str(&format!(
                "- [{}] {} (id {})\n",
                m.kind,
                m.text.replace('\n', " "),
                m.id
            ));
        }
    }
    let embedder = crate::embeddings::default_embedder();
    let mut lessons = recalled_lessons(i, &settings, embedder.as_deref());
    lessons.retain(|l| !ex.omit_lessons && !ex.seen.contains(&l.id));
    if !lessons.is_empty() {
        out.push_str("\n# Lessons learned (follow these)\n");
        for l in lessons {
            out.push_str(&format!("- {} (id {})\n", l.text.replace('\n', " "), l.id));
        }
    }
    if let Some(n) = &ex.skill_note {
        out.push_str(n);
    }
    let body = out.trim();
    (!body.is_empty()).then(|| {
        format!(
            "<context>\n{}\n</context>",
            clip(body, CONTEXT_BLOCK_MAX_CHARS)
        )
    })
}

pub fn build_system(i: &ContextInput) -> String {
    build_system_with(i, &Extras::default())
}

pub fn build_system_with(i: &ContextInput, ex: &Extras) -> String {
    let mut out = String::new();
    out.push_str(i.agent.prompt.trim());
    out.push_str("\n\n# Environment\n");
    out.push_str(&format!(
        "- Date: {}\n- Working directory: {}\n- OS: {}\n",
        chrono::Local::now().format("%Y-%m-%d (%A)"),
        i.cwd.display(),
        std::env::consts::OS
    ));

    if let Ok(text) = std::fs::read_to_string(i.cwd.join("AGENTS.md")).map(|t| {
        if ex.omit_project {
            String::new()
        } else {
            t
        }
    }) {
        if !text.trim().is_empty() {
            out.push_str("\n# Project instructions (AGENTS.md)\n");
            out.push_str(&clip(text.trim(), MAX_INSTRUCTIONS_CHARS));
            out.push('\n');
        }
    }

    // Steering outranks memory and lessons: it is injected before both.
    if let Some(s) = crate::steering::section(i.cwd, i.query) {
        out.push('\n');
        out.push_str(&s);
        out.push('\n');
    }

    // First-turn `[Memory activity]` block (`memory.inject_activity`, default off).
    if i.first_turn && !ex.omit_memory {
        if let Some(dir) = i.memory.path().parent() {
            out.push_str(&crate::memlayers::activity_block(dir, chrono::Utc::now()));
        }
    }

    // Essential context: always on, independent of the query.
    let settings = crate::memcfg::MemorySettings::load();
    let essential = crate::essential::build(i.cwd, i.memory, settings.essential_chars);
    if !essential.is_empty() && !ex.omit_memory {
        out.push_str("\n# Essential context\n");
        out.push_str(&essential.text);
    }

    // exit-0 stdout of AgentSpawn (first turn) and UserPromptSubmit hooks
    if let Some(h) = crate::hooks::context_section_with(
        &crate::agent_tools::merged_hooks(i.agent),
        i.cwd,
        i.query,
        i.first_turn,
    ) {
        out.push_str("\n# Hook context\n");
        out.push_str(&h);
    }

    let embedder = crate::embeddings::default_embedder();
    let mut mem = recall_for(i, &settings, &essential.ids, essential.ids.len());
    if let Some(keep) = &ex.memory_keep {
        mem.retain(|m| keep.contains(&m.id));
    }
    if ex.omit_memory {
        mem.clear();
    }
    if !mem.is_empty() {
        out.push_str("\n# Relevant memory\n");
        for m in mem {
            out.push_str(&format!("- [{}] {}\n", m.kind, m.text.replace('\n', " ")));
        }
    }

    let lessons = recalled_lessons(i, &settings, embedder.as_deref());
    if !lessons.is_empty() && !ex.omit_lessons {
        out.push_str("\n# Lessons learned (follow these)\n");
        for l in lessons {
            out.push_str(&format!("- {}\n", l.text.replace('\n', " ")));
        }
    }

    if !i.skills.is_empty() {
        out.push_str("\n# Skills\nRead a skill's SKILL.md with read_file when its description matches the task.\n");
        for s in i.skills {
            out.push_str(&format!(
                "- {}: {} ({})\n",
                s.name,
                s.description,
                s.path.display()
            ));
        }
    }
    if let Some(n) = &ex.skill_note {
        out.push_str(n);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::default_agent;

    #[test]
    fn assembles_sections() {
        let d = tempfile::tempdir().unwrap();
        let mem = MemoryStore::new(d.path().join("mem"));
        let les = LessonStore::new(d.path().join("l.jsonl"));
        mem.add("fact", "deploys use terraform", vec![], None)
            .unwrap();
        mem.add("fact", "unrelated banana", vec![], None).unwrap();
        les.add("Always run cargo fmt", None).unwrap();
        std::fs::write(d.path().join("AGENTS.md"), "be nice").unwrap();
        let skills = vec![Skill {
            name: "s".into(),
            description: "does x".into(),
            path: "/p/SKILL.md".into(),
        }];
        let agent = default_agent();
        let s = build_system(&ContextInput {
            agent: &agent,
            cwd: d.path(),
            query: "how do deploys work",
            memory: &mem,
            lessons: &les,
            skills: &skills,
            first_turn: true,
        });
        assert!(s.starts_with("You are dev-team"));
        assert!(s.contains("Working directory"));
        assert!(s.contains("be nice"));
        assert!(s.contains("deploys use terraform"));
        assert!(!s.contains("banana"));
        assert!(s.contains("Always run cargo fmt"));
        assert!(s.contains("- s: does x (/p/SKILL.md)"));
    }

    #[test]
    fn steering_precedes_memory_and_honours_inclusion() {
        let d = tempfile::tempdir().unwrap();
        let st = d.path().join(".dev-team/steering");
        std::fs::create_dir_all(&st).unwrap();
        std::fs::write(st.join("a.md"), "always use snake_case").unwrap();
        std::fs::write(
            st.join("m.md"),
            "---\ninclusion: manual\n---\nmanual only rule",
        )
        .unwrap();
        let mem = MemoryStore::new(d.path().join("mem"));
        let les = LessonStore::new(d.path().join("l.jsonl"));
        mem.add("fact", "deploys use terraform", vec![], None)
            .unwrap();
        let agent = default_agent();
        let s = build_system(&ContextInput {
            agent: &agent,
            cwd: d.path(),
            query: "how do deploys work",
            memory: &mem,
            lessons: &les,
            skills: &[],
            first_turn: false,
        });
        assert!(s.contains("always use snake_case"));
        assert!(!s.contains("manual only rule"));
        assert!(s.find("snake_case").unwrap() < s.find("# Relevant memory").unwrap());
    }

    #[test]
    fn static_system_is_stable_and_turn_context_carries_the_recall() {
        let d = tempfile::tempdir().unwrap();
        let mem = MemoryStore::new(d.path().join("mem"));
        let les = LessonStore::new(d.path().join("l.jsonl"));
        let m = mem
            .add("fact", "deploys use terraform", vec![], None)
            .unwrap();
        mem.add("fact", "tests run with nextest", vec![], None)
            .unwrap();
        les.add("Always run cargo fmt", None).unwrap();
        let skills = vec![Skill {
            name: "s".into(),
            description: "does x".into(),
            path: "/p/s/SKILL.md".into(),
        }];
        let agent = default_agent();
        let input = |query| ContextInput {
            agent: &agent,
            cwd: d.path(),
            query,
            memory: &mem,
            lessons: &les,
            skills: &skills,
            first_turn: false,
        };
        let ex = Extras::default();
        let a = build_system_static(&input("how do deploys work"), &ex);
        let b = build_system_static(&input("how do we run nextest tests"), &ex);
        assert_eq!(a, b);
        assert!(!a.contains("terraform") && !a.contains("cargo fmt"));
        assert!(a.contains("Skills directory: /p\n") && a.contains("- s: does x (s/SKILL.md)"));

        let ca = build_turn_context(&input("how do deploys work"), &ex).unwrap();
        let cb = build_turn_context(&input("how do we run nextest tests"), &ex).unwrap();
        assert!(ca.starts_with("<context>") && ca.ends_with("</context>"));
        assert!(ca.contains("deploys use terraform") && !ca.contains("nextest"));
        assert!(cb.contains("tests run with nextest") && !cb.contains("terraform"));

        // Ids already in the session's history are not injected again.
        let seen = Extras {
            seen: ca.clone(),
            ..Extras::default()
        };
        let again = build_turn_context(&input("how do deploys work"), &seen);
        assert!(again.is_none_or(|c| !c.contains(&m.id)), "memory repeated");
    }

    #[test]
    fn turn_context_is_capped() {
        let d = tempfile::tempdir().unwrap();
        let mem = MemoryStore::new(d.path().join("mem"));
        let les = LessonStore::new(d.path().join("l.jsonl"));
        for n in 0..8 {
            mem.add(
                "fact",
                &format!("deploy note {n} {}", "x".repeat(2_000)),
                vec![],
                None,
            )
            .unwrap();
        }
        let agent = default_agent();
        let c = build_turn_context(
            &ContextInput {
                agent: &agent,
                cwd: d.path(),
                query: "deploy note",
                memory: &mem,
                lessons: &les,
                skills: &[],
                first_turn: false,
            },
            &Extras::default(),
        )
        .unwrap();
        assert!(c.len() < CONTEXT_BLOCK_MAX_CHARS + 200, "{}", c.len());
    }

    #[test]
    fn omits_empty_sections() {
        let d = tempfile::tempdir().unwrap();
        let mem = MemoryStore::new(d.path().join("mem"));
        let les = LessonStore::new(d.path().join("l.jsonl"));
        let agent = default_agent();
        let s = build_system(&ContextInput {
            agent: &agent,
            cwd: d.path(),
            query: "",
            memory: &mem,
            lessons: &les,
            skills: &[],
            first_turn: false,
        });
        assert!(!s.contains("# Relevant memory"));
        assert!(!s.contains("# Lessons"));
        assert!(!s.contains("# Skills"));
    }
}
