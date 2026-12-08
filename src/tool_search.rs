//! Lazy tool loading. With `[agent] tool_search`, a turn carrying many MCP tools advertises only
//! the core tools plus a `tool_search` tool; with `[agent] tools = "lean"` every tool outside the
//! builtins, `spawn_run` and the agent's `tools_extra` is deferred this way. The model asks for the
//! rest by keyword, pack name or `select:a,b`, and the matches join the request from the next
//! model call on. Loaded tools are sticky: the engine saves them in the session meta.

use crate::types::ToolSpec;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};

pub const TOOL_NAME: &str = "tool_search";
const DEFAULT_THRESHOLD: usize = 30;
const DEFAULT_MAX_RESULTS: usize = 8;
/// Without `tools = "lean"` only tools from MCP servers are deferred.
const DEFERRED_PREFIX: &str = "mcp__";
/// Besides the builtins, lean mode advertises the spawn tool (under either name).
const LEAN_CORE: [&str; 2] = ["spawn_run", "run_spawn"];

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

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct AgentSection {
    tool_search: bool,
    tool_search_threshold: Option<usize>,
    tool_search_max_results: Option<usize>,
    tools: Option<String>,
    tools_extra: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    /// Defer only when the turn carries more than this many tools (ignored in lean mode).
    pub threshold: usize,
    pub max_results: usize,
    /// `[agent] tools = "lean"`: defer everything but the core tools and `extra`.
    pub lean: bool,
    /// Pack or tool names kept advertised in lean mode (`[agent] tools_extra`, plus the agent's).
    pub extra: Vec<String>,
    /// Tools loaded earlier in this session; advertised from the first request on.
    pub loaded: Vec<String>,
}

impl Settings {
    /// `None` unless `[agent] tool_search = true` or `[agent] tools = "lean"`.
    pub fn load() -> Option<Self> {
        let a: AgentSection = crate::memcfg::section("agent");
        let lean = a.tools.as_deref() == Some("lean");
        (a.tool_search || lean).then(|| Self {
            threshold: a.tool_search_threshold.unwrap_or(DEFAULT_THRESHOLD),
            max_results: a
                .tool_search_max_results
                .unwrap_or(DEFAULT_MAX_RESULTS)
                .clamp(1, 50),
            lean,
            extra: a.tools_extra,
            loaded: Vec::new(),
        })
    }
}

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL_NAME.into(),
        description: "Load deferred tools. Many MCP tools are not advertised up front (see the \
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
    lean: bool,
}

impl Deferral {
    /// `None` when nothing is worth deferring (few tools, or no MCP tools; lean mode defers
    /// everything outside the core and `extra` whatever the count).
    pub fn plan(specs: &[ToolSpec], s: &Settings) -> Option<Self> {
        let deferred: Vec<ToolSpec> = if s.lean {
            let keep = |n: &str| {
                crate::tools::builtin::builtin_specs()
                    .iter()
                    .any(|t| t.name == n)
                    || LEAN_CORE.contains(&n)
                    || s.extra.iter().any(|e| e == n || e == pack_of(n))
            };
            specs.iter().filter(|t| !keep(&t.name)).cloned().collect()
        } else if specs.len() <= s.threshold {
            return None;
        } else {
            specs
                .iter()
                .filter(|t| t.name.starts_with(DEFERRED_PREFIX))
                .cloned()
                .collect()
        };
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
            lean: s.lean,
        })
    }

    /// Tools to advertise now: everything not deferred, `tool_search`, and what was loaded.
    pub fn active(&self, all: &[ToolSpec]) -> Vec<ToolSpec> {
        let mut v: Vec<ToolSpec> = all
            .iter()
            .filter(|t| !self.is_deferred(&t.name) || self.loaded.contains(&t.name))
            .cloned()
            .map(|t| if self.lean { trim_spawn(t) } else { t })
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

/// Lean mode's trimmed `spawn_run`: a short description and only the core properties.
fn trim_spawn(mut t: ToolSpec) -> ToolSpec {
    if LEAN_CORE.contains(&t.name.as_str()) {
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

    fn many() -> Vec<ToolSpec> {
        let mut v = vec![t("read_file", "read"), t("write_file", "write")];
        v.push(t("mcp__gh__create_issue", "Create a GitHub issue"));
        v.push(t("mcp__gh__list_prs", "List pull requests"));
        v.push(t("mcp__db__query", "Run a SQL query"));
        v
    }

    fn s(threshold: usize) -> Settings {
        Settings {
            threshold,
            max_results: 2,
            ..Default::default()
        }
    }

    #[test]
    fn below_threshold_or_without_mcp_tools_nothing_is_deferred() {
        assert!(Deferral::plan(&many(), &s(5)).is_none());
        assert!(Deferral::plan(&many()[..2], &s(0)).is_none());
    }

    #[test]
    fn deferred_tools_load_on_search_and_stay_loaded() {
        let all = many();
        let mut d = Deferral::plan(&all, &s(2)).unwrap();
        let names =
            |d: &Deferral| -> Vec<String> { d.active(&all).into_iter().map(|t| t.name).collect() };
        assert_eq!(names(&d), ["read_file", "write_file", "tool_search"]);
        assert!(d.is_unloaded("mcp__db__query"));
        let r = d.search(&json!({"query": "github issue"}));
        assert!(r.contains("mcp__gh__create_issue"), "{r}");
        assert!(names(&d).contains(&"mcp__gh__create_issue".to_string()));
        assert!(!names(&d).contains(&"mcp__db__query".to_string()));
        assert!(!d.is_unloaded("mcp__gh__create_issue"));
        // The note is the same before and after a load, so the system block stays cached.
        assert!(d.system_note().contains("mcp__db__query"));
        assert!(d.system_note().contains("mcp__gh__create_issue"));
        assert_eq!(d.loaded_sorted(), ["mcp__gh__create_issue"]);
    }

    #[test]
    fn select_loads_exact_names_and_unknown_names_match_nothing() {
        let all = many();
        let mut d = Deferral::plan(&all, &s(2)).unwrap();
        let r = d.search(&json!({"query": "select:mcp__db__query, nope, read_file"}));
        assert!(r.starts_with("Loaded 1 tool"), "{r}");
        assert!(d
            .search(&json!({"query": "zzz"}))
            .starts_with("No deferred"));
        assert!(d.search(&json!({})).starts_with("No deferred"));
    }

    #[test]
    fn results_are_capped_and_ranked() {
        let all = many();
        let mut d = Deferral::plan(&all, &s(2)).unwrap();
        let r = d.search(&json!({"query": "mcp"}));
        assert!(r.starts_with("Loaded 2 tool"), "{r}");
    }

    fn lean(extra: &[&str], loaded: &[&str]) -> Settings {
        Settings {
            max_results: 5,
            lean: true,
            extra: extra.iter().map(|s| s.to_string()).collect(),
            loaded: loaded.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn lean_specs() -> Vec<ToolSpec> {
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
    fn lean_defers_everything_but_core_and_extra_packs() {
        let all = lean_specs();
        let d = Deferral::plan(&all, &lean(&[], &[])).unwrap();
        let names = active_names(&d, &all);
        assert!(names.len() <= 10, "{names:?}");
        assert!(names.contains(&"bash".into()) && names.contains(&"spawn_run".into()));
        assert!(names.contains(&TOOL_NAME.into()) && !names.contains(&"cron_add".into()));
        assert!(d.is_unloaded("cron_add") && !d.is_unloaded("bash"));
        // A pack, or a single tool, named in `tools_extra` stays advertised.
        let d = Deferral::plan(&all, &lean(&["cron", "notify"], &[])).unwrap();
        let names = active_names(&d, &all);
        assert!(names.contains(&"cron_add".into()) && names.contains(&"cron_list".into()));
        assert!(names.contains(&"notify".into()) && !names.contains(&"artifact_get".into()));
    }

    #[test]
    fn lean_note_is_static_by_pack_and_sticky_loads_come_back() {
        let all = lean_specs();
        let mut d = Deferral::plan(&all, &lean(&[], &[])).unwrap();
        let before = d.system_note();
        assert!(before.contains("cron: cron_add, cron_list"), "{before}");
        let r = d.search(&json!({"query": "select:cron"}));
        assert!(r.starts_with("Loaded 2 tool"), "{r}");
        assert_eq!(d.system_note(), before);
        // A later turn starts from the saved list; names that no longer exist are dropped.
        let saved = d.loaded_sorted();
        assert_eq!(saved, ["cron_add", "cron_list"]);
        let again = Deferral::plan(&all, &lean(&[], &["cron_list", "gone"])).unwrap();
        let names = active_names(&again, &all);
        assert!(names.contains(&"cron_list".into()) && !names.contains(&"cron_add".into()));
        assert_eq!(again.system_note(), before);
    }

    #[test]
    fn lean_trims_the_spawn_spec() {
        let mut all = lean_specs();
        all.iter_mut()
            .find(|t| t.name == "spawn_run")
            .unwrap()
            .input_schema = json!({"type": "object", "properties": {"prompt": {}, "model": {}}});
        let d = Deferral::plan(&all, &lean(&[], &[])).unwrap();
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
        let all: Vec<ToolSpec> = lean_specs()
            .into_iter()
            .filter(|t| t.name != "notify")
            .collect();
        let mut d = Deferral::plan(&all, &lean(&["notify"], &[])).unwrap();
        assert!(d
            .search(&json!({"query": "select:notify"}))
            .starts_with("No deferred"));
        assert!(!d.system_note().contains("notify"));
        assert!(!active_names(&d, &all).contains(&"notify".into()));
    }
}
