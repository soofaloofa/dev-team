//! Agent spec files beyond plain JSON: Markdown with a `---` fenced YAML frontmatter (the body is
//! the prompt), a deliberately small YAML subset parser (anchors, aliases, tags and merge keys
//! are refused), discovery rules (JSON wins over a same-named .md), `agents validate` and
//! `agents create` scaffolding, and the optional `.kiro/agents` directories.
use crate::agents::AgentConfig;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// `~/.kiro/agents` and `<cwd>/.kiro/agents` are read (below the dev-team dirs) when
/// `DEV_TEAM_KIRO_COMPAT` is truthy or `kiro_compat = true` is set in config.toml.
pub fn kiro_compat() -> bool {
    if let Ok(v) = std::env::var("DEV_TEAM_KIRO_COMPAT") {
        return matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
    }
    std::fs::read_to_string(crate::paths::config_file())
        .ok()
        .and_then(|t| t.parse::<toml::Table>().ok())
        .and_then(|t| t.get("kiro_compat").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

pub fn kiro_user_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".kiro").join("agents"))
}

// ------------------------------------------------------------------ YAML subset

struct Line {
    indent: usize,
    text: String,
}

fn strip_comment(s: &str) -> String {
    let (mut out, mut q) = (String::new(), None::<char>);
    let mut prev = ' ';
    for c in s.chars() {
        match q {
            Some(qc) => {
                if c == qc {
                    q = None;
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    q = Some(c);
                } else if c == '#' && prev.is_whitespace() {
                    break;
                }
            }
        }
        out.push(c);
        prev = c;
    }
    out.trim_end().to_string()
}

fn lines_of(text: &str) -> Result<Vec<Line>> {
    let mut v = Vec::new();
    for raw in text.lines() {
        if raw.contains('\t') && raw.trim_start_matches(' ').starts_with('\t') {
            bail!("tab indentation is not allowed");
        }
        let t = strip_comment(raw);
        if t.trim().is_empty() {
            continue;
        }
        let indent = t.len() - t.trim_start().len();
        v.push(Line {
            indent,
            text: t.trim().to_string(),
        });
    }
    Ok(v)
}

fn split_top(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut depth, mut q) = (vec![], String::new(), 0i32, None::<char>);
    for c in s.chars() {
        match q {
            Some(qc) => {
                cur.push(c);
                if c == qc {
                    q = None;
                }
            }
            None => match c {
                '"' | '\'' => {
                    q = Some(c);
                    cur.push(c);
                }
                '[' | '{' => {
                    depth += 1;
                    cur.push(c);
                }
                ']' | '}' => {
                    depth -= 1;
                    cur.push(c);
                }
                ',' if depth == 0 => out.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            },
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn scalar(s: &str) -> Result<Value> {
    let s = s.trim();
    if s.starts_with('&') || s.starts_with('*') || s.starts_with('!') {
        bail!("YAML anchors, aliases and tags are not allowed ({s})");
    }
    if (s.starts_with('[') && !s.ends_with(']')) || (s.starts_with('{') && !s.ends_with('}')) {
        bail!("unterminated flow collection `{s}`");
    }
    if let Some(inner) = s.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        return Ok(Value::Array(
            split_top(inner)
                .iter()
                .map(|x| scalar(x))
                .collect::<Result<_>>()?,
        ));
    }
    if s.starts_with('{') {
        return serde_json::from_str(s).map_err(|e| anyhow!("flow mapping must be JSON: {e}"));
    }
    if s.starts_with('"') {
        return serde_json::from_str::<Value>(s).map_err(|e| anyhow!("bad quoted string: {e}"));
    }
    if let Some(r) = s.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
        return Ok(Value::String(r.replace("''", "'")));
    }
    Ok(match s {
        "" | "~" | "null" => Value::Null,
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => match s.parse::<i64>() {
            Ok(n) => Value::from(n),
            Err(_) => Value::String(s.to_string()),
        },
    })
}

/// `key: rest` split at the first unquoted `: ` (or trailing `:`).
fn split_key(t: &str) -> Option<(String, String)> {
    let b = t.as_bytes();
    let mut q = None::<u8>;
    for i in 0..b.len() {
        match q {
            Some(c) => {
                if b[i] == c {
                    q = None;
                }
            }
            None => {
                if b[i] == b'"' || b[i] == b'\'' {
                    q = Some(b[i]);
                } else if b[i] == b':' && (i + 1 == b.len() || b[i + 1] == b' ') {
                    let k = t[..i]
                        .trim()
                        .trim_matches(|c| c == '"' || c == '\'')
                        .to_string();
                    return Some((k, t[i + 1..].trim().to_string()));
                }
            }
        }
    }
    None
}

fn parse_node(ls: &[Line], i: &mut usize, indent: usize) -> Result<Value> {
    if *i >= ls.len() {
        return Ok(Value::Null);
    }
    if ls[*i].text == "-" || ls[*i].text.starts_with("- ") {
        let mut arr = vec![];
        while *i < ls.len()
            && ls[*i].indent == indent
            && (ls[*i].text == "-" || ls[*i].text.starts_with("- "))
        {
            let rest = ls[*i]
                .text
                .strip_prefix('-')
                .unwrap_or("")
                .trim()
                .to_string();
            if rest.is_empty() {
                *i += 1;
                if *i < ls.len() && ls[*i].indent > indent {
                    let ni = ls[*i].indent;
                    arr.push(parse_node(ls, i, ni)?);
                } else {
                    arr.push(Value::Null);
                }
            } else if split_key(&rest).is_some() && !rest.starts_with('"') && !rest.starts_with('[')
            {
                // `- key: v` opens a map whose later keys sit two columns in.
                let inner = indent + 2;
                let mut sub = vec![Line {
                    indent: inner,
                    text: rest,
                }];
                *i += 1;
                while *i < ls.len() && ls[*i].indent >= inner {
                    sub.push(Line {
                        indent: ls[*i].indent,
                        text: ls[*i].text.clone(),
                    });
                    *i += 1;
                }
                let mut j = 0;
                arr.push(parse_node(&sub, &mut j, inner)?);
            } else {
                arr.push(scalar(&rest)?);
                *i += 1;
            }
        }
        return Ok(Value::Array(arr));
    }
    let mut map = Map::new();
    while *i < ls.len() && ls[*i].indent == indent {
        let line = &ls[*i];
        let Some((k, rest)) = split_key(&line.text) else {
            bail!("expected `key: value`, found `{}`", line.text);
        };
        if k == "<<" {
            bail!("YAML merge keys are not allowed");
        }
        *i += 1;
        let val = if rest.is_empty() {
            if *i < ls.len()
                && (ls[*i].indent > indent
                    || (ls[*i].indent == indent && ls[*i].text.starts_with("- ")))
            {
                let ni = ls[*i].indent;
                parse_node(ls, i, ni)?
            } else {
                Value::Null
            }
        } else if rest == "|" || rest == ">" || rest == "|-" || rest == ">-" {
            let mut parts = vec![];
            while *i < ls.len() && ls[*i].indent > indent {
                parts.push(ls[*i].text.clone());
                *i += 1;
            }
            Value::String(parts.join(if rest.starts_with('|') { "\n" } else { " " }))
        } else {
            scalar(&rest)?
        };
        map.insert(k, val);
    }
    if *i < ls.len() && ls[*i].indent != indent && ls[*i].indent > indent {
        bail!("unexpected indentation near `{}`", ls[*i].text);
    }
    Ok(Value::Object(map))
}

/// Parse the YAML subset used by agent frontmatter into JSON.
pub fn parse_yaml(text: &str) -> Result<Value> {
    let ls = lines_of(text)?;
    if ls.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let mut i = 0;
    let base = ls[0].indent;
    let v = parse_node(&ls, &mut i, base)?;
    if i < ls.len() {
        bail!("unexpected content near `{}`", ls[i].text);
    }
    Ok(v)
}

const LIST_FIELDS: &[&str] = &[
    "tools",
    "allowedTools",
    "allowed_tools",
    "autoApprove",
    "disabledTools",
    "disabled_tools",
    "excludedTools",
    "resources",
    "skills",
];

/// A Markdown agent spec: `---` fenced YAML frontmatter, then the prompt body. A scalar in a
/// list-valued field (`tools: read, write`) is split on commas. An unparseable fenced block is an
/// error (the file is reported as an unreadable spec), never silently treated as prose.
pub fn parse_markdown(text: &str) -> Result<Value> {
    let t = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut it = t.split_inclusive('\n');
    let first = it.next().unwrap_or("");
    if first.trim_end() != "---" {
        bail!("no `---` frontmatter fence at the top of the file");
    }
    let mut fm = String::new();
    let mut closed = false;
    let mut body = String::new();
    for l in it {
        if !closed {
            if l.trim_end() == "---" {
                closed = true;
            } else {
                fm.push_str(l);
            }
        } else {
            body.push_str(l);
        }
    }
    if !closed {
        bail!("frontmatter fence is not closed");
    }
    let mut v = parse_yaml(&fm).context("frontmatter")?;
    let Value::Object(m) = &mut v else {
        bail!("frontmatter must be a mapping");
    };
    for f in LIST_FIELDS {
        if let Some(Value::String(s)) = m.get(*f) {
            let items: Vec<Value> = s
                .split(',')
                .map(|x| x.trim())
                .filter(|x| !x.is_empty())
                .map(|x| Value::String(x.to_string()))
                .collect();
            m.insert((*f).to_string(), Value::Array(items));
        }
    }
    let has_prompt = ["prompt", "systemPrompt", "promptFile", "prompt_file"]
        .iter()
        .any(|k| m.get(*k).is_some_and(|v| !v.is_null()));
    if !has_prompt && !body.trim().is_empty() {
        m.insert("prompt".into(), Value::String(body.trim().to_string()));
    }
    Ok(v)
}

pub fn parse_spec_text(path: &Path, text: &str) -> Result<AgentConfig> {
    let v = if path.extension().is_some_and(|e| e == "md") {
        parse_markdown(text)?
    } else {
        serde_json::from_str(text)?
    };
    Ok(serde_json::from_value(v)?)
}

/// Spec files of one directory: `*.json` and `*.md`; a `.md` is dropped when a `.json` of the
/// same stem exists. Sorted by file name.
pub fn spec_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let all: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json" || x == "md"))
        .collect();
    let mut out: Vec<PathBuf> = all
        .iter()
        .filter(|p| {
            p.extension().is_some_and(|x| x == "json")
                || !all.iter().any(|q| {
                    q.extension().is_some_and(|x| x == "json") && q.file_stem() == p.file_stem()
                })
        })
        .cloned()
        .collect();
    out.sort();
    out
}

// ------------------------------------------------------------------ validate

/// Keys an agent spec may carry beyond the typed fields.
const KNOWN_EXTRA: &[&str] = &[
    "fallback_model",
    "fallbackModel",
    "reasoning_effort",
    "reasoningEffort",
    "keyboardShortcut",
    "icon",
    "color",
    "includeMcpJson",
    "useLegacyMcpJson",
    "version",
    "$schema",
    "subagent_memory",
    "subagent_max_turns",
    "toolAliases",
    "managedToolPolicy",
    "permissions",
];

/// Extra (non-typed) spec keys the validator accepts.
pub fn known_extra_keys() -> &'static [&'static str] {
    KNOWN_EXTRA
}

#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub file: PathBuf,
    pub error: bool,
    pub message: String,
}

fn check_file(path: &Path) -> Vec<Finding> {
    let f = |error: bool, m: String| Finding {
        file: path.to_path_buf(),
        error,
        message: m,
    };
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => return vec![f(true, format!("unreadable spec: {e}"))],
    };
    let a = match parse_spec_text(path, &text) {
        Ok(a) => a,
        Err(e) => return vec![f(true, format!("unreadable spec: {e:#}"))],
    };
    let mut out = vec![];
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    if a.name.is_empty() {
        out.push(f(false, "no `name`; the file name is used".into()));
    } else if a.name != stem {
        out.push(f(
            false,
            format!(
                "declared name `{}` differs from file name `{stem}` (the declared name wins)",
                a.name
            ),
        ));
    }
    for k in a.extra.keys() {
        if !KNOWN_EXTRA.contains(&k.as_str()) {
            out.push(f(false, format!("unknown field `{k}` (ignored)")));
        }
    }
    if a.prompt.is_empty() && a.prompt_file.is_none() {
        out.push(f(
            false,
            "no prompt (frontmatter `prompt` or the Markdown body)".into(),
        ));
    }
    if let Some(m) = &a.approval_mode {
        if m.parse::<crate::tools::gate::Mode>().is_err() {
            out.push(f(
                true,
                format!("approval mode `{m}` is not ask|auto|readonly"),
            ));
        }
    }
    if let Some(m) = &a.memory_mode {
        if !matches!(m.as_str(), "persistent" | "incognito") {
            out.push(f(
                true,
                format!("memoryMode `{m}` is not persistent|incognito"),
            ));
        }
    }
    if let Some(Value::Object(h)) = &a.hooks {
        for k in h.keys() {
            if !matches!(
                k.to_ascii_lowercase().as_str(),
                "agentspawn" | "userpromptsubmit" | "pretooluse" | "posttooluse" | "stop"
            ) {
                out.push(f(false, format!("hook event `{k}` never fires")));
            }
        }
    }
    out
}

/// Validate every spec in `dirs`, or just `target` (an agent name or a file path).
pub fn validate(dirs: &[PathBuf], target: Option<&str>) -> Result<Vec<Finding>> {
    if let Some(t) = target {
        let p = Path::new(t);
        if p.is_file() {
            return Ok(check_file(p));
        }
        for d in dirs.iter().rev() {
            for f in spec_files(d) {
                let stem = f
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                let declared = std::fs::read_to_string(&f)
                    .ok()
                    .and_then(|x| parse_spec_text(&f, &x).ok())
                    .map(|a| a.name);
                if stem == t || declared.as_deref() == Some(t) {
                    return Ok(check_file(&f));
                }
            }
        }
        bail!("no agent spec named `{t}`");
    }
    Ok(dirs
        .iter()
        .flat_map(|d| spec_files(d))
        .flat_map(|f| check_file(&f))
        .collect())
}

/// The spec file for an agent (declared name first, then file stem; later dirs win).
pub fn find_file(dirs: &[PathBuf], name: &str) -> Result<PathBuf> {
    let mut by_stem = None;
    for d in dirs.iter().rev() {
        for f in spec_files(d) {
            let stem = f
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let declared = std::fs::read_to_string(&f)
                .ok()
                .and_then(|x| parse_spec_text(&f, &x).ok())
                .map(|a| a.name);
            if declared.as_deref() == Some(name) {
                return Ok(f);
            }
            if stem == name && by_stem.is_none() {
                by_stem = Some(f);
            }
        }
    }
    by_stem.ok_or_else(|| anyhow!("no agent spec file for `{name}` (built-in agents have none)"))
}

pub fn render_findings(fs: &[Finding]) -> String {
    if fs.is_empty() {
        return "ok: no problems found".into();
    }
    fs.iter()
        .map(|f| {
            format!(
                "{}: {}: {}",
                if f.error { "error" } else { "warning" },
                f.file.display(),
                f.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ------------------------------------------------------------------ create

pub struct NewAgent<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub prompt: &'a str,
    pub tools: Option<Vec<String>>,
    pub markdown: bool,
}

/// Write a new spec into `dir`. Refuses an existing name (either format) and unsafe names.
pub fn create(dir: &Path, n: &NewAgent) -> Result<PathBuf> {
    let ok = !n.name.is_empty()
        && n.name.len() <= 64
        && n.name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok {
        bail!("agent name must be 1-64 letters, digits, `-` or `_`");
    }
    std::fs::create_dir_all(dir)?;
    for ext in ["json", "md"] {
        let p = dir.join(format!("{}.{ext}", n.name));
        if p.exists() {
            bail!("{} already exists", p.display());
        }
    }
    let prompt = if n.prompt.trim().is_empty() {
        format!(
            "You are {}. Work carefully and report what you verified.",
            n.name
        )
    } else {
        n.prompt.trim().to_string()
    };
    let path = dir.join(format!(
        "{}.{}",
        n.name,
        if n.markdown { "md" } else { "json" }
    ));
    let body = if n.markdown {
        let mut s = format!(
            "---\nname: {}\ndescription: {}\n",
            n.name,
            serde_json::to_string(n.description)?
        );
        if let Some(t) = &n.tools {
            s.push_str(&format!("tools: [{}]\n", t.join(", ")));
        }
        s.push_str(&format!("---\n{prompt}\n"));
        s
    } else {
        let mut m = Map::new();
        m.insert("name".into(), n.name.into());
        m.insert("description".into(), n.description.into());
        m.insert("prompt".into(), prompt.into());
        if let Some(t) = &n.tools {
            m.insert("tools".into(), t.clone().into());
        }
        serde_json::to_string_pretty(&Value::Object(m))? + "\n"
    };
    std::fs::write(&path, body)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn yaml_subset_scalars_lists_and_maps() {
        let v = parse_yaml(
            "name: reviewer\ndescription: \"Reviews: carefully\"\nmodel: 'x''y'\nmax: 7\nflag: true\ntools:\n  - read\n  - write\nallowed: [a, \"b c\"]\ntoolsSettings:\n  shell:\n    allowedCommands:\n      - git status\n      - ls *\nhooks:\n  preToolUse:\n    - matcher: shell\n      command: ./check.sh\n    - command: other # trailing comment\nprompt: |\n  line one\n  line two\n",
        )
        .unwrap();
        assert_eq!(v["name"], "reviewer");
        assert_eq!(v["description"], "Reviews: carefully");
        assert_eq!(v["model"], "x'y");
        assert_eq!(
            (v["max"].as_i64(), v["flag"].as_bool()),
            (Some(7), Some(true))
        );
        assert_eq!(v["tools"], json!(["read", "write"]));
        assert_eq!(v["allowed"], json!(["a", "b c"]));
        assert_eq!(
            v["toolsSettings"]["shell"]["allowedCommands"],
            json!(["git status", "ls *"])
        );
        assert_eq!(v["hooks"]["preToolUse"][0]["matcher"], "shell");
        assert_eq!(v["hooks"]["preToolUse"][1]["command"], "other");
        assert_eq!(v["prompt"], "line one\nline two");
    }

    #[test]
    fn anchors_aliases_tags_and_merge_keys_are_refused() {
        for bad in [
            "a: &x 1\nb: *x",
            "a: *x",
            "a: !!str 1",
            "base: 1\n<<: {a: 1}",
            "a:\n\t- b",
        ] {
            assert!(parse_yaml(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn markdown_spec_body_is_prompt_and_comma_tools_split() {
        let v = parse_markdown(
            "---\nname: doc\ntools: read, write\n---\nYou write docs.\n\nBe brief.\n",
        )
        .unwrap();
        assert_eq!(v["tools"], json!(["read", "write"]));
        assert_eq!(v["prompt"], "You write docs.\n\nBe brief.");
        let a = parse_spec_text(
            Path::new("doc.md"),
            "---\nname: doc\nallowedTools: [read]\nwelcomeMessage: hi\n---\nbody",
        )
        .unwrap();
        assert_eq!((a.name.as_str(), a.prompt.as_str()), ("doc", "body"));
        assert_eq!(a.allowed_tools, Some(vec!["read".into()]));
        assert_eq!(a.welcome_message.as_deref(), Some("hi"));
        // an explicit prompt wins over the body
        let v = parse_markdown("---\nprompt: explicit\n---\nbody").unwrap();
        assert_eq!(v["prompt"], "explicit");
        assert!(parse_markdown("no fence").is_err());
        assert!(parse_markdown("---\nname: x\nno close").is_err());
        assert!(parse_markdown("---\nname: &a x\n---\nb").is_err());
    }

    #[test]
    fn json_wins_over_same_named_markdown() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.json"), r#"{"name":"a","prompt":"json"}"#).unwrap();
        std::fs::write(d.path().join("a.md"), "---\nname: a\n---\nmd").unwrap();
        std::fs::write(d.path().join("b.md"), "---\nname: b\n---\nonly md").unwrap();
        std::fs::write(d.path().join("c.txt"), "x").unwrap();
        let names: Vec<_> = spec_files(d.path())
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["a.json", "b.md"]);
    }

    #[test]
    fn validate_reports_unreadable_unknown_and_mismatched() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        std::fs::write(p.join("good.json"), r#"{"name":"good","prompt":"x"}"#).unwrap();
        std::fs::write(
            p.join("odd.json"),
            r#"{"name":"other","prompt":"x","bogusField":1,"approvalMode":"yolo2"}"#,
        )
        .unwrap();
        std::fs::write(p.join("broken.md"), "---\nname: [oops\n---\nbody").unwrap();
        std::fs::write(p.join("alias.md"), "---\nname: &x a\n---\nbody").unwrap();
        let all = validate(&[p.to_path_buf()], None).unwrap();
        let msgs: Vec<String> = all.iter().map(|f| f.message.clone()).collect();
        assert!(
            msgs.iter()
                .any(|m| m.contains("unreadable spec") && m.contains("anchors")),
            "{msgs:?}"
        );
        assert!(
            all.iter()
                .filter(|f| f.message.starts_with("unreadable spec"))
                .count()
                >= 2,
            "{msgs:?}"
        );
        assert!(msgs
            .iter()
            .any(|m| m.contains("unknown field `bogusField`")));
        assert!(msgs
            .iter()
            .any(|m| m.contains("declared name `other` differs")));
        assert!(msgs.iter().any(|m| m.contains("approval mode `yolo2`")));
        assert!(!all.iter().any(|f| f.file.ends_with("good.json")));
        // by declared name and by path
        assert!(validate(&[p.to_path_buf()], Some("other"))
            .unwrap()
            .iter()
            .any(|f| f.file.ends_with("odd.json")));
        assert!(validate(&[p.to_path_buf()], Some("good"))
            .unwrap()
            .is_empty());
        assert!(
            validate(
                &[p.to_path_buf()],
                Some(p.join("odd.json").to_str().unwrap())
            )
            .unwrap()
            .len()
                >= 3
        );
        assert!(validate(&[p.to_path_buf()], Some("nope")).is_err());
        assert!(render_findings(&[]).starts_with("ok"));
    }

    #[test]
    fn create_scaffolds_both_formats_and_refuses_overwrite() {
        let d = tempfile::tempdir().unwrap();
        let j = create(
            d.path(),
            &NewAgent {
                name: "alpha",
                description: "d",
                prompt: "",
                tools: Some(vec!["read".into()]),
                markdown: false,
            },
        )
        .unwrap();
        let a: AgentConfig = serde_json::from_str(&std::fs::read_to_string(&j).unwrap()).unwrap();
        assert_eq!(
            (a.name.as_str(), a.tools.clone()),
            ("alpha", Some(vec!["read".into()]))
        );
        let m = create(
            d.path(),
            &NewAgent {
                name: "beta",
                description: "has \"quotes\"",
                prompt: "Be beta.",
                tools: None,
                markdown: true,
            },
        )
        .unwrap();
        let b = parse_spec_text(&m, &std::fs::read_to_string(&m).unwrap()).unwrap();
        assert_eq!(
            (b.name.as_str(), b.prompt.as_str(), b.description.as_str()),
            ("beta", "Be beta.", "has \"quotes\"")
        );
        assert!(create(
            d.path(),
            &NewAgent {
                name: "alpha",
                description: "",
                prompt: "",
                tools: None,
                markdown: true
            }
        )
        .is_err());
        assert!(create(
            d.path(),
            &NewAgent {
                name: "../evil",
                description: "",
                prompt: "",
                tools: None,
                markdown: false
            }
        )
        .is_err());
        assert!(validate(&[d.path().to_path_buf()], None)
            .unwrap()
            .iter()
            .all(|f| !f.error));
    }
}
