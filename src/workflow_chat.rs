//! `/workflow` in chat: list the saved workflows, or start one in the background with the rest
//! of the line as its input.
use crate::workflows::store::Store;
use crate::workflows::Definition;
use serde_json::{Map, Value};
use std::path::Path;

/// Positional argument names of a workflow: tokens of the input line fill them in order, the
/// last name takes the remainder. Workflows without a declared order take the whole line as `input`.
pub fn positional_names(name: &str, def: &Definition) -> Vec<String> {
    match name {
        "ci-red-triage" => vec!["pr".into(), "repo".into(), "base".into()],
        _ if def.args.contains_key("input") => vec!["input".into()],
        _ if def.args.len() == 1 => def.args.keys().cloned().collect(),
        _ => vec!["input".into()],
    }
}

/// Fill `names` from `line`: all but the last name take one token each, the last the remainder.
pub fn map_input(names: &[String], line: &str) -> Map<String, Value> {
    let mut m = Map::new();
    let mut rest = line.trim();
    for (i, n) in names.iter().enumerate() {
        if rest.is_empty() {
            break;
        }
        if i + 1 == names.len() {
            m.insert(n.clone(), Value::String(rest.to_string()));
            break;
        }
        let (tok, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        m.insert(n.clone(), Value::String(tok.to_string()));
        rest = tail.trim_start();
    }
    m
}

/// Listing for a bare `/workflow`.
pub fn list_text(store: &Store, cwd: &Path) -> String {
    let rows = store.list(cwd);
    if rows.is_empty() {
        return "no workflows saved (see `dev-team workflow list`)".into();
    }
    let mut o = String::from("workflows (run with /workflow <name> [input]):\n");
    for (n, src, desc) in rows {
        o += &format!("  {n:<22} {src:<8} {desc}\n");
    }
    o.trim_end().to_string()
}

/// Parse `/workflow <name> [input...]` into the definition and args.
pub fn prepare(
    store: &Store,
    cwd: &Path,
    arg: &str,
) -> anyhow::Result<(Definition, Map<String, Value>)> {
    let arg = arg.trim();
    let (name, input) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
    let def = store.find(name, cwd)?;
    let names = positional_names(name, &def);
    let args = map_input(&names, input);
    Ok((def, args))
}

/// Start the run in the background; the summary is printed when it ends.
pub fn start_background(
    eng: &crate::engine::Engine,
    cwd: &Path,
    def: Definition,
    args: Map<String, Value>,
) {
    use crate::workflows::runner::{RunOptions, Runner};
    let runner: std::sync::Arc<dyn crate::cron::AgentRunner> =
        std::sync::Arc::new(crate::cli::EngineRunner {
            engine: eng.clone(),
            cwd: cwd.to_path_buf(),
        });
    let cwd = cwd.to_path_buf();
    tokio::spawn(async move {
        let store = Store::default_location();
        let ports = std::sync::Arc::new(crate::workflows::ports::LocalPorts::default_location(
            cwd.clone(),
            None,
        ));
        let mut opts = RunOptions::new(&cwd);
        opts.args = args;
        let r = Runner::new(runner, ports, store);
        match r.start(&def, opts).await {
            Ok(s) => match s.status {
                crate::workflows::store::RunStatus::Finished => println!(
                    "\nworkflow {} finished:\n{}",
                    def.name,
                    serde_json::to_string_pretty(&s.result).unwrap_or_default()
                ),
                other => eprintln!(
                    "\nworkflow {} {} ({}); resume with `dev-team workflow resume {}`",
                    def.name,
                    other.as_str(),
                    s.error.clone().unwrap_or_default(),
                    s.run_id
                ),
            },
            Err(e) => eprintln!("\nworkflow {} failed to start: {e:#}", def.name),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_maps_tokens_then_remainder() {
        let n: Vec<String> = ["pr", "repo", "base"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let m = map_input(&n, "123");
        assert_eq!(m["pr"], "123");
        assert!(!m.contains_key("repo"));
        let m = map_input(&n, "123 ../svc release/2.1 extra words");
        assert_eq!(
            (m["pr"].as_str(), m["repo"].as_str()),
            (Some("123"), Some("../svc"))
        );
        assert_eq!(m["base"], "release/2.1 extra words");
        let one = map_input(&["input".to_string()], "  do the thing now ");
        assert_eq!(one["input"], "do the thing now");
        assert!(map_input(&n, "   ").is_empty());
    }

    #[test]
    fn builtin_ci_red_triage_is_listed_and_mapped() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(d.path().join("wf"));
        assert!(list_text(&store, d.path()).contains("ci-red-triage"));
        let (def, args) = prepare(&store, d.path(), "ci-red-triage 42 ../repo develop").unwrap();
        assert_eq!(def.name, "ci-red-triage");
        assert_eq!(args["pr"], "42");
        assert_eq!(args["base"], "develop");
        assert!(prepare(&store, d.path(), "nope-nothing").is_err());
        // read-only: no agent prompt asks for a mutation
        let text = include_str!("../workflows/builtin/ci-red-triage.json");
        assert!(text.matches("READ-ONLY").count() >= 2);
    }
}
