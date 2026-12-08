//! System prompt assembly: agent prompt + environment + project instructions + relevant memory +
//! lessons + skills index.
use crate::agents::{AgentConfig, Skill};
use crate::store::lessons::LessonStore;
use crate::store::memory::MemoryStore;
use std::path::Path;

const MAX_INSTRUCTIONS_CHARS: usize = 8_000;
const MEMORY_LIMIT: usize = 8;
const LESSON_LIMIT: usize = 10;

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
    let min_score = settings.semantic_min_score;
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

    let lessons = crate::vecmem::recall_lessons(
        i.lessons,
        embedder.as_deref(),
        i.cwd,
        i.query,
        LESSON_LIMIT,
        min_score,
    )
    .unwrap_or_default();
    let qtoks: std::collections::HashSet<String> = i
        .query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 2)
        .map(String::from)
        .collect();
    // `apply: on_topic` lessons ride along only when the message touches their topic.
    let lessons: Vec<_> = lessons
        .into_iter()
        .filter(|l| {
            !l.is_on_topic()
                || l.text
                    .to_lowercase()
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|t| t.len() >= 2 && qtoks.contains(t))
        })
        .collect();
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
