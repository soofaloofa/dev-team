//! Lazy tool loading (`[agent] tool_search`): when a turn carries many MCP tools, only the core
//! tools plus a `tool_search` tool are advertised; the model asks for the rest by keyword (or
//! `select:a,b`) and the matches join the request from the next model call on.

use crate::types::ToolSpec;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;

pub const TOOL_NAME: &str = "tool_search";
const DEFAULT_THRESHOLD: usize = 30;
const DEFAULT_MAX_RESULTS: usize = 8;
/// Only tools from MCP servers are deferred; built-in and crew tools are always advertised.
const DEFERRED_PREFIX: &str = "mcp__";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct AgentSection {
    tool_search: bool,
    tool_search_threshold: Option<usize>,
    tool_search_max_results: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// Defer only when the turn carries more than this many tools.
    pub threshold: usize,
    pub max_results: usize,
}

impl Settings {
    /// `None` unless `[agent] tool_search = true`.
    pub fn load() -> Option<Self> {
        let a: AgentSection = crate::memcfg::section("agent");
        a.tool_search.then(|| Self {
            threshold: a.tool_search_threshold.unwrap_or(DEFAULT_THRESHOLD),
            max_results: a
                .tool_search_max_results
                .unwrap_or(DEFAULT_MAX_RESULTS)
                .clamp(1, 50),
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
}

impl Deferral {
    /// `None` when nothing is worth deferring (few tools, or no MCP tools).
    pub fn plan(specs: &[ToolSpec], s: &Settings) -> Option<Self> {
        if specs.len() <= s.threshold {
            return None;
        }
        let deferred: Vec<ToolSpec> = specs
            .iter()
            .filter(|t| t.name.starts_with(DEFERRED_PREFIX))
            .cloned()
            .collect();
        (!deferred.is_empty()).then_some(Self {
            deferred,
            loaded: HashSet::new(),
            max_results: s.max_results,
        })
    }

    /// Tools to advertise now: everything not deferred, `tool_search`, and what was loaded.
    pub fn active(&self, all: &[ToolSpec]) -> Vec<ToolSpec> {
        let mut v: Vec<ToolSpec> = all
            .iter()
            .filter(|t| !self.is_deferred(&t.name) || self.loaded.contains(&t.name))
            .cloned()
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

    /// Appended to the system prompt: names of what `tool_search` can load.
    pub fn system_note(&self) -> String {
        let names: Vec<&str> = self
            .deferred
            .iter()
            .filter(|t| !self.loaded.contains(&t.name))
            .map(|t| t.name.as_str())
            .collect();
        format!(
            "\n\nDeferred tools ({}): not callable until loaded with `{TOOL_NAME}`.\n{}",
            names.len(),
            names.join(", ")
        )
    }

    /// Run a `tool_search` call; returns the text for the tool result.
    pub fn search(&mut self, input: &Value) -> String {
        let q = input
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let picked: Vec<String> = if let Some(list) = q.strip_prefix("select:") {
            list.split(',')
                .map(str::trim)
                .filter(|n| self.is_deferred(n))
                .map(String::from)
                .collect()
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
        assert!(d.system_note().contains("mcp__db__query"));
        assert!(!d.system_note().contains("mcp__gh__create_issue"));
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
}
