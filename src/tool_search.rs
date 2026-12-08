//! Lazy tool loading. Every tool outside the builtins, `spawn_run` and the agent's `tools_extra`
//! is deferred: the request advertises the core tools plus a `tool_search` tool. The model asks
//! for the rest by keyword, pack name or `select:a,b`, and the matches join the request from the
//! next model call on. Loaded tools are sticky: the engine saves them in the session meta.

use crate::types::ToolSpec;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};

pub const TOOL_NAME: &str = "tool_search";
pub const DEFAULT_MAX_RESULTS: usize = 8;
/// Besides the builtins, the spawn tool (under either name) stays advertised.
const CORE: [&str; 2] = ["spawn_run", "run_spawn"];

/// The pack a tool belongs to: the unit `tools_extra` and `select:` can name.
pub fn pack_of(name: &str) -> &'static str {
    const PREFIXES: [(&str, &str); 12] = [
        ("mcp__", "mcp"),
        ("work_", "work"),
        ("session_", "session"),
        ("artifact_", "artifact"),
        ("spawn_", "run"),
        ("run_", "run"),
        ("cron_", "cron"),
        ("monitor_", "monitor"),
        ("workflow_", "workflow"),
        ("learn_", "memory"),
        ("memory_", "memory"),
        ("crew_log_", "crew_log"),
    ];
    if let Some((_, p)) = PREFIXES.iter().find(|(pre, _)| name.starts_with(pre)) {
        return p;
    }
    match name {
        "remember" | "learn" => "memory",
        "list_sessions" => "session",
        "resource_status" => "run",
        "task_run" | "task_status" | "task_cancel" | "task_refine" | "heartbeat_add"
        | "heartbeat_list" => "cron",
        "knowledge_add_document" | "knowledge_search" | "local_knowledge_search" => "knowledge",
        "notify" | "send_notification" | "dismiss_notification" | "send_message" => "notify",
        _ => "other",
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub max_results: usize,
    /// Pack or tool names kept advertised (`[agent] tools_extra`, plus the agent's).
    pub extra: Vec<String>,
    /// Tools loaded earlier in this session; advertised from the first request on.
    pub loaded: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_results: DEFAULT_MAX_RESULTS,
            extra: Vec::new(),
            loaded: Vec::new(),
        }
    }
}

impl Settings {
    pub fn from_cfg(a: &crate::config::AgentCfg) -> Self {
        Self {
            max_results: a.tool_search_max_results.clamp(1, 50),
            extra: a.tools_extra.clone(),
            loaded: Vec::new(),
        }
    }
}

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL_NAME.into(),
        description: "Load deferred tools. Most tools are not advertised up front (see the \
            list in the system prompt); call this with keywords, or `select:name1,name2` for \
            exact names, and the matching tools become callable on your next step."
            .into(),
        input_schema: json!({
            "type": "object",
            "properties": {"query": {"type": "string",
                "description": "Keywords, or `select:tool_a,tool_b` to load exact tools"}},
            "required": ["query"],
        }),
    }
}

/// Per-turn deferral state.
#[derive(Debug)]
pub struct Deferral {
    deferred: Vec<ToolSpec>,
    loaded: HashSet<String>,
    max_results: usize,
}

impl Deferral {
    /// `None` when nothing is deferred (only core and `extra` tools exist).
    pub fn plan(specs: &[ToolSpec], s: &Settings) -> Option<Self> {
        let keep = |n: &str| {
            crate::tools::builtin::builtin_specs()
                .iter()
                .any(|t| t.name == n)
                || CORE.contains(&n)
                || s.extra.iter().any(|e| e == n || e == pack_of(n))
        };
        let deferred: Vec<ToolSpec> = specs.iter().filter(|t| !keep(&t.name)).cloned().collect();
        let loaded = s
            .loaded
            .iter()
            .filter(|n| deferred.iter().any(|t| &t.name == *n))
            .cloned()
            .collect();
        (!deferred.is_empty()).then_some(Self {
            deferred,
            loaded,
            max_results: s.max_results,
        })
    }

    /// Tools to advertise now: everything not deferred, `tool_search`, and what was loaded.
    pub fn active(&self, all: &[ToolSpec]) -> Vec<ToolSpec> {
        let mut v: Vec<ToolSpec> = all
            .iter()
            .filter(|t| !self.is_deferred(&t.name) || self.loaded.contains(&t.name))
            .cloned()
            .map(trim_spawn)
            .collect();
        v.push(spec());
        v
    }

    fn is_deferred(&self, name: &str) -> bool {
        self.deferred.iter().any(|t| t.name == name)
    }

    /// A deferred tool the model has not loaded yet.
    pub fn is_unloaded(&self, name: &str) -> bool {
        self.is_deferred(name) && !self.loaded.contains(name)
    }

    /// Tools loaded so far, sorted: what the engine saves in the session meta.
    pub fn loaded_sorted(&self) -> Vec<String> {
        let mut v: Vec<String> = self.loaded.iter().cloned().collect();
        v.sort();
        v
    }

    /// Appended to the system prompt: every deferred tool by pack, names only. It lists loaded
    /// tools too, so the system block never changes when `tool_search` loads one.
    pub fn system_note(&self) -> String {
        let mut packs: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for t in &self.deferred {
            packs.entry(pack_of(&t.name)).or_default().insert(&t.name);
        }
        let mut out = format!(
            "\n\nDeferred tools ({}): not callable until loaded with `{TOOL_NAME}`.",
            self.deferred.len()
        );
        for (pack, names) in packs {
            let names: Vec<&str> = names.into_iter().collect();
            out.push_str(&format!("\n{pack}: {}", names.join(", ")));
        }
        out
    }

    /// Run a `tool_search` call; returns the text for the tool result.
    pub fn search(&mut self, input: &Value) -> String {
        let q = input
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let picked: Vec<String> = if let Some(list) = q.strip_prefix("select:") {
            let mut v: Vec<String> = Vec::new();
            for n in list.split(',').map(str::trim) {
                // A tool name, or a pack name for every tool in the pack.
                let hits = self
                    .deferred
                    .iter()
                    .filter(|t| t.name == n || pack_of(&t.name) == n)
                    .map(|t| t.name.clone());
                v.extend(hits);
            }
            v
        } else {
            self.rank(q)
        };
        if picked.is_empty() {
            return format!(
                "No deferred tool matches `{q}`. Try other keywords or `select:<name>`."
            );
        }
        let mut out = format!("Loaded {} tool(s); callable now:\n", picked.len());
        for n in picked {
            let d = self
                .deferred
                .iter()
                .find(|t| t.name == n)
                .map(|t| t.description.lines().next().unwrap_or("").to_string())
                .unwrap_or_default();
            out.push_str(&format!("- {n}: {d}\n"));
            self.loaded.insert(n);
        }
        out
    }

    fn rank(&self, q: &str) -> Vec<String> {
        let terms: Vec<String> = q
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(String::from)
            .collect();
        if terms.is_empty() {
            return Vec::new();
        }
        let mut scored: Vec<(usize, &str)> = self
            .deferred
            .iter()
            .map(|t| {
                let name = t.name.to_lowercase();
                let desc = t.description.to_lowercase();
                let s: usize = terms
                    .iter()
                    .map(|w| {
                        (if name.contains(w.as_str()) { 3 } else { 0 })
                            + usize::from(desc.contains(w.as_str()))
                    })
                    .sum();
                (s, t.name.as_str())
            })
            .filter(|(s, _)| *s > 0)
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        scored
            .into_iter()
            .take(self.max_results)
            .map(|(_, n)| n.to_string())
            .collect()
    }
}

/// The trimmed `spawn_run`: a short description and only the core properties.
fn trim_spawn(mut t: ToolSpec) -> ToolSpec {
    if CORE.contains(&t.name.as_str()) {
        t.description = "Start subagents in the background and return run ids. Subagents do not \
            see this conversation, so each prompt must be self-contained. Collect results with \
            run_wait (load the run pack with tool_search)."
            .into();
        if let Some(p) = t.input_schema["properties"].as_object_mut() {
            p.retain(|k, _| ["prompt", "agent", "crew", "tasks"].contains(&k.as_str()));
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(n: &str, d: &str) -> ToolSpec {
        ToolSpec {
            name: n.into(),
            description: d.into(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn s(extra: &[&str], loaded: &[&str]) -> Settings {
        Settings {
            max_results: 5,
            extra: extra.iter().map(|s| s.to_string()).collect(),
            loaded: loaded.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn specs() -> Vec<ToolSpec> {
        let mut v = crate::tools::builtin::builtin_specs();
        for n in [
            "spawn_run",
            "cron_add",
            "cron_list",
            "notify",
            "artifact_get",
        ] {
            v.push(t(n, &format!("the {n} tool")));
        }
        v
    }

    fn active_names(d: &Deferral, all: &[ToolSpec]) -> Vec<String> {
        d.active(all).into_iter().map(|t| t.name).collect()
    }

    #[test]
    fn search_loads_by_keyword_and_select_and_caps_results() {
        let mut all = specs();
        all.push(t("mcp__gh__create_issue", "Create a GitHub issue"));
        all.push(t("mcp__gh__list_prs", "List pull requests"));
        let mut d = Deferral::plan(
            &all,
            &Settings {
                max_results: 1,
                ..s(&[], &[])
            },
        )
        .unwrap();
        let r = d.search(&json!({"query": "github issue"}));
        assert!(
            r.starts_with("Loaded 1 tool") && r.contains("mcp__gh__create_issue"),
            "{r}"
        );
        assert!(!d.is_unloaded("mcp__gh__create_issue"));
        let r = d.search(&json!({"query": "select:mcp__gh__list_prs, nope, read_file"}));
        assert!(r.starts_with("Loaded 1 tool"), "{r}");
        assert!(d
            .search(&json!({"query": "zzz"}))
            .starts_with("No deferred"));
        assert!(d.search(&json!({})).starts_with("No deferred"));
    }

    #[test]
    fn nothing_is_deferred_when_only_core_tools_exist() {
        assert!(Deferral::plan(&crate::tools::builtin::builtin_specs(), &s(&[], &[])).is_none());
    }

    #[test]
    fn defers_everything_but_core_and_extra_packs() {
        let all = specs();
        let d = Deferral::plan(&all, &s(&[], &[])).unwrap();
        let names = active_names(&d, &all);
        assert!(names.len() <= 10, "{names:?}");
        assert!(names.contains(&"bash".into()) && names.contains(&"spawn_run".into()));
        assert!(names.contains(&TOOL_NAME.into()) && !names.contains(&"cron_add".into()));
        assert!(d.is_unloaded("cron_add") && !d.is_unloaded("bash"));
        // A pack, or a single tool, named in `tools_extra` stays advertised.
        let d = Deferral::plan(&all, &s(&["cron", "notify"], &[])).unwrap();
        let names = active_names(&d, &all);
        assert!(names.contains(&"cron_add".into()) && names.contains(&"cron_list".into()));
        assert!(names.contains(&"notify".into()) && !names.contains(&"artifact_get".into()));
    }

    #[test]
    fn note_is_static_by_pack_and_sticky_loads_come_back() {
        let all = specs();
        let mut d = Deferral::plan(&all, &s(&[], &[])).unwrap();
        let before = d.system_note();
        assert!(before.contains("cron: cron_add, cron_list"), "{before}");
        let r = d.search(&json!({"query": "select:cron"}));
        assert!(r.starts_with("Loaded 2 tool"), "{r}");
        assert_eq!(d.system_note(), before);
        // A later turn starts from the saved list; names that no longer exist are dropped.
        let saved = d.loaded_sorted();
        assert_eq!(saved, ["cron_add", "cron_list"]);
        let again = Deferral::plan(&all, &s(&[], &["cron_list", "gone"])).unwrap();
        let names = active_names(&again, &all);
        assert!(names.contains(&"cron_list".into()) && !names.contains(&"cron_add".into()));
        assert_eq!(again.system_note(), before);
    }

    #[test]
    fn trims_the_spawn_spec() {
        let mut all = specs();
        all.iter_mut()
            .find(|t| t.name == "spawn_run")
            .unwrap()
            .input_schema = json!({"type": "object", "properties": {"prompt": {}, "model": {}}});
        let d = Deferral::plan(&all, &s(&[], &[])).unwrap();
        let sp = d
            .active(&all)
            .into_iter()
            .find(|t| t.name == "spawn_run")
            .unwrap();
        assert!(sp.input_schema["properties"].get("prompt").is_some());
        assert!(sp.input_schema["properties"].get("model").is_none());
    }

    #[test]
    fn a_tool_missing_from_the_specs_is_never_loadable() {
        // Blocked tools are removed from the host's specs before planning.
        let all: Vec<ToolSpec> = specs().into_iter().filter(|t| t.name != "notify").collect();
        let mut d = Deferral::plan(&all, &s(&["notify"], &[])).unwrap();
        assert!(d
            .search(&json!({"query": "select:notify"}))
            .starts_with("No deferred"));
        assert!(!d.system_note().contains("notify"));
        assert!(!active_names(&d, &all).contains(&"notify".into()));
    }
}
