//! `dev-team steering`: list, read, create, edit and delete steering documents, with the
//! front-matter rewrite rules of KiroCrew's Steering tab (only `inclusion` / `fileMatchPattern`
//! are writable, the body stays byte for byte, CRLF is kept, written values are re-parsed).
use crate::steering::{self, split_frontmatter};
use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const NAME_MAX_BYTES: usize = 200;
const MODES: &[&str] = &["always", "fileMatch", "manual", "auto"];

#[derive(Subcommand, Debug)]
pub enum SteeringCmd {
    /// List steering documents across the user, home and workspace roots.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Print one document (`scope/name`, e.g. `workspace/style`).
    Show { key: String },
    /// Create a document: `dev-team steering create workspace/style --inclusion fileMatch --pattern '*.ts' --file body.md`.
    Create {
        key: String,
        #[arg(long)]
        inclusion: Option<String>,
        #[arg(long)]
        pattern: Option<String>,
        /// Body from a file (default: stdin when piped, else an empty body).
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Change a document's `inclusion` and/or `fileMatchPattern` (empty value removes the key).
    Set {
        key: String,
        #[arg(long)]
        inclusion: Option<String>,
        #[arg(long)]
        pattern: Option<String>,
    },
    /// Delete a document.
    Rm { key: String },
}

pub type Roots = Vec<(&'static str, PathBuf)>;

/// Canonical mode name for any casing, or the `steering_unknown_inclusion` error.
pub fn canonical_inclusion(s: &str) -> Result<&'static str> {
    MODES
        .iter()
        .find(|m| m.eq_ignore_ascii_case(s.trim()))
        .copied()
        .ok_or_else(|| {
            anyhow!(
                "steering_unknown_inclusion: `{s}` is not one of always, fileMatch, manual, auto"
            )
        })
}

fn is_plain(v: &str) -> bool {
    let first_ok = v
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let rest_ok = v
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'));
    let lower = v.to_ascii_lowercase();
    let reserved = matches!(
        lower.as_str(),
        "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "y" | "n" | "~"
    );
    first_ok && rest_ok && !reserved && v.parse::<f64>().is_err()
}

/// Quote unless provably plain.
pub fn yaml_scalar(v: &str) -> String {
    if is_plain(v) {
        v.to_string()
    } else {
        format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Trailing ` # comment` of a front-matter value, if any (outside quotes).
fn inline_comment(value: &str) -> Option<String> {
    let v = value.trim_start();
    let search_from = match v.chars().next() {
        Some(q @ ('"' | '\'')) => v[1..].find(q).map(|i| i + 2).unwrap_or(v.len()),
        _ => 0,
    };
    v[search_from..]
        .find(" #")
        .map(|i| v[search_from + i..].trim().to_string())
}

type Edit<'a> = (&'a str, Option<Option<String>>);

/// Rewrite `inclusion` / `fileMatchPattern` in `text`. `None` leaves a key alone, `Some(None)`
/// removes it, `Some(Some(v))` writes it.
pub fn set_frontmatter_fields(
    text: &str,
    inclusion: Option<Option<String>>,
    pattern: Option<Option<String>>,
) -> Result<String> {
    let bom = text.starts_with('\u{feff}');
    let body_text = text.trim_start_matches('\u{feff}');
    let eol = if body_text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let edits: [Edit; 2] = [("inclusion", inclusion), ("fileMatchPattern", pattern)];
    let fence = format!("---{eol}");
    let (mut fm_lines, body): (Vec<String>, String) = if body_text.starts_with(&fence) {
        let rest = &body_text[fence.len()..];
        let mut off = 0usize;
        let mut closed = None;
        for l in rest.split_inclusive('\n') {
            if l.trim_end_matches(['\r', '\n']) == "---" {
                closed = Some(off + l.len());
                break;
            }
            off += l.len();
        }
        match closed {
            Some(end) => (
                rest[..off]
                    .split_inclusive('\n')
                    .map(str::to_string)
                    .collect(),
                rest[end..].to_string(),
            ),
            None => (vec![], body_text.to_string()),
        }
    } else {
        (vec![], body_text.to_string())
    };
    for (key, edit) in edits {
        let Some(newv) = edit else { continue };
        let idx = fm_lines.iter().position(|l| {
            !l.starts_with([' ', '\t']) && l.split_once(':').is_some_and(|(k, _)| k.trim() == key)
        });
        match (idx, newv) {
            (Some(i), None) => {
                fm_lines.remove(i);
                // drop indented continuation lines of a block scalar
                while i < fm_lines.len() && fm_lines[i].starts_with([' ', '\t']) {
                    fm_lines.remove(i);
                }
            }
            (Some(i), Some(v)) => {
                let old = fm_lines[i].split_once(':').map(|x| x.1).unwrap_or("");
                let comment = inline_comment(old.trim_end_matches(['\r', '\n']));
                let mut line = format!("{key}: {}", yaml_scalar(&v));
                if let Some(c) = comment {
                    line += &format!(" {c}");
                }
                line += eol;
                fm_lines[i] = line;
                while i + 1 < fm_lines.len() && fm_lines[i + 1].starts_with([' ', '\t']) {
                    fm_lines.remove(i + 1);
                }
            }
            (None, Some(v)) => fm_lines.push(format!("{key}: {}{eol}", yaml_scalar(&v))),
            (None, None) => {}
        }
    }
    let out = if fm_lines.is_empty() {
        body
    } else {
        format!("---{eol}{}---{eol}{body}", fm_lines.concat())
    };
    let out = if bom { format!("\u{feff}{out}") } else { out };
    // Verify: the body is untouched (values are checked by `verify_written`).
    let (_, old_body) = split_frontmatter(text);
    let (_, new_body) = split_frontmatter(&out);
    if old_body != new_body {
        bail!("internal error: steering body changed during rewrite");
    }
    Ok(out)
}

/// Re-parse `new_text` and confirm the requested edits landed.
pub fn verify_written(
    new_text: &str,
    inclusion: &Option<Option<String>>,
    pattern: &Option<Option<String>>,
) -> Result<()> {
    let (fm, _) = split_frontmatter(new_text);
    if let Some(want) = inclusion {
        if fm.inclusion.as_deref() != want.as_deref() {
            bail!(
                "inclusion did not round-trip: wrote {want:?}, read {:?}",
                fm.inclusion
            );
        }
    }
    if let Some(want) = pattern {
        if fm.file_match_pattern.as_deref() != want.as_deref() {
            bail!(
                "fileMatchPattern did not round-trip: wrote {want:?}, read {:?}",
                fm.file_match_pattern
            );
        }
    }
    Ok(())
}

fn root_of<'a>(roots: &'a Roots, scope: &str) -> Result<&'a PathBuf> {
    roots
        .iter()
        .find(|(s, _)| *s == scope)
        .map(|(_, p)| p)
        .ok_or_else(|| anyhow!("unknown scope `{scope}` (user | home | workspace)"))
}

/// Resolve `scope/name` to a file path under its root; refuses `..`, absolute names and any
/// path whose resolved location leaves the root (symlink escape).
pub fn resolve_key(roots: &Roots, key: &str, must_exist: bool) -> Result<(&'static str, PathBuf)> {
    let (scope, name) = key
        .split_once('/')
        .ok_or_else(|| anyhow!("key must look like <scope>/<name> (see `steering list`)"))?;
    let name = name.strip_suffix(".md").unwrap_or(name);
    if name.is_empty()
        || name.starts_with('/')
        || name
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ' '))
    {
        bail!("invalid document name `{name}`");
    }
    if name.len() > NAME_MAX_BYTES {
        bail!("name_too_long: document names are limited to {NAME_MAX_BYTES} bytes");
    }
    let scope_s: &'static str = roots
        .iter()
        .find(|(s, _)| *s == scope)
        .map(|(s, _)| *s)
        .ok_or_else(|| anyhow!("unknown scope `{scope}` (user | home | workspace)"))?;
    let root = root_of(roots, scope)?;
    let path = root.join(format!("{name}.md"));
    if must_exist && !path.is_file() {
        bail!("no steering document `{key}`");
    }
    // Containment: resolve the deepest existing ancestor and require it to stay in the root.
    let root_real = root.canonicalize().unwrap_or_else(|_| root.clone());
    let mut probe = path.clone();
    while !probe.exists() {
        if !probe.pop() {
            break;
        }
    }
    let real = probe.canonicalize().unwrap_or(probe);
    if root.exists() && !real.starts_with(&root_real) {
        bail!("`{key}` resolves outside the {scope} steering root");
    }
    Ok((scope_s, path))
}

/// One row of the listing.
pub fn rows(roots: &Roots, cwd: &Path) -> Vec<Value> {
    let c = steering::collect_roots(roots, cwd);
    let blocked = c.blocked.iter().map(|(scope, path)| {
        let root = roots
            .iter()
            .find(|(s, _)| s == scope)
            .map(|(_, p)| p.canonicalize().unwrap_or_else(|_| p.clone()));
        let rel = root
            .and_then(|r| path.strip_prefix(&r).ok().map(|p| p.to_path_buf()))
            .map(|p| p.with_extension("").display().to_string())
            .unwrap_or_default();
        json!({
            "scope": scope, "key": format!("{scope}/{rel}"), "name": rel,
            "inclusion": "always", "inclusion_declared": "",
            "file_match_pattern": Value::Null, "description": Value::Null,
            "size": 0, "readable": false, "linked": true, "truncated": false,
        })
    });
    c.docs
        .iter()
        .map(|d| {
            let raw = std::fs::read_to_string(&d.path).unwrap_or_default();
            let (fm, _) = split_frontmatter(&raw);
            let root = roots.iter().find(|(s, _)| *s == d.scope).map(|(_, p)| p);
            let rel = root
                .and_then(|r| {
                    d.path
                        .strip_prefix(r.canonicalize().unwrap_or_else(|_| r.clone()))
                        .ok()
                })
                .map(|p| p.with_extension("").display().to_string())
                .unwrap_or_else(|| d.name.clone());
            let inc = match d.inclusion {
                steering::Inclusion::Always => "always",
                steering::Inclusion::FileMatch => "fileMatch",
                steering::Inclusion::Manual => "manual",
                steering::Inclusion::Auto => "auto",
            };
            json!({
                "scope": d.scope, "key": format!("{}/{rel}", d.scope), "name": d.name,
                "inclusion": inc, "inclusion_declared": fm.inclusion.clone().unwrap_or_default(),
                "file_match_pattern": d.pattern, "description": d.description,
                "size": raw.len(), "readable": true,
                "linked": std::fs::symlink_metadata(&d.path).map(|m| m.file_type().is_symlink()).unwrap_or(false),
                "truncated": d.truncated,
            })
        })
        .chain(blocked)
        .collect()
}

fn write_checked(path: &Path, text: &str) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    crate::store::atomic_write(path, text.as_bytes())
}

/// Strip one symmetric quote pair; refuse control characters and any other quoting. `None` = empty.
pub fn normalize_pattern(p: &str) -> Result<Option<String>> {
    let t = p.trim();
    let t = match (t.chars().next(), t.chars().last()) {
        (Some(a), Some(b)) if t.len() >= 2 && a == b && (a == '"' || a == '\'') => {
            &t[1..t.len() - 1]
        }
        _ => t,
    };
    if t.chars().any(|c| c.is_control()) {
        bail!("steering_bad_pattern: the pattern holds a control character or newline");
    }
    if t.contains('"') || t.contains('\'') {
        bail!("steering_bad_pattern: the pattern holds a quote; give it unquoted");
    }
    Ok((!t.trim().is_empty()).then(|| t.to_string()))
}

/// Apply `set`: validate, rewrite, verify, write.
pub fn apply_set(path: &Path, inclusion: Option<&str>, pattern: Option<&str>) -> Result<String> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let inc: Option<Option<String>> = match inclusion {
        None => None,
        Some(s) if s.trim().is_empty() => Some(None),
        Some(s) => Some(Some(canonical_inclusion(s)?.to_string())),
    };
    let pat: Option<Option<String>> = match pattern {
        None => None,
        Some(p) => Some(normalize_pattern(p)?),
    };
    // fileMatch needs a pattern, given now or already declared.
    let (cur, _) = split_frontmatter(&text);
    let final_inc = match &inc {
        Some(v) => v.clone(),
        None => cur.inclusion.clone(),
    };
    let final_pat = match &pat {
        Some(v) => v.clone(),
        None => cur.file_match_pattern.clone(),
    };
    if final_inc
        .as_deref()
        .is_some_and(|i| i.eq_ignore_ascii_case("filematch"))
        && final_pat.as_deref().unwrap_or("").is_empty()
    {
        bail!("steering_file_match_needs_pattern: inclusion fileMatch needs --pattern");
    }
    let out = set_frontmatter_fields(&text, inc.clone(), pat.clone())?;
    verify_written(&out, &inc, &pat)?;
    write_checked(path, &out)?;
    Ok(out)
}

pub fn create_doc(
    roots: &Roots,
    key: &str,
    inclusion: Option<&str>,
    pattern: Option<&str>,
    body: &str,
    cwd: &Path,
) -> Result<PathBuf> {
    let (scope, path) = resolve_key(roots, key, false)?;
    if scope == "workspace" && !cwd.is_dir() {
        bail!("steering_workspace_unavailable: no workspace directory to hold the document");
    }
    if path.exists() {
        bail!("`{key}` already exists; use `steering set` or `steering rm`");
    }
    write_checked(&path, body)?;
    if inclusion.is_some() || pattern.is_some() {
        if let Err(e) = apply_set(&path, inclusion, pattern) {
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
    }
    Ok(path)
}

pub fn run_in(cmd: SteeringCmd, roots: &Roots, cwd: &Path) -> Result<String> {
    match cmd {
        SteeringCmd::List { json } => {
            let r = rows(roots, cwd);
            if json {
                return Ok(serde_json::to_string_pretty(&r)?);
            }
            if r.is_empty() {
                return Ok("no steering documents".into());
            }
            Ok(r.iter()
                .map(|d| {
                    let mut inc = d["inclusion"].as_str().unwrap_or("").to_string();
                    if let Some(decl) = d["inclusion_declared"].as_str() {
                        if !decl.is_empty() && decl != inc {
                            inc += &format!(" (declared `{decl}`)");
                        }
                    }
                    if let Some(p) = d["file_match_pattern"].as_str() {
                        inc += &format!(" [{p}]");
                    }
                    if d["readable"] == false {
                        inc = "unreadable (blocked)".into();
                    }
                    format!(
                        "{:<28} {:<24} {}",
                        d["key"].as_str().unwrap_or(""),
                        inc,
                        d["description"].as_str().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"))
        }
        SteeringCmd::Show { key } => {
            let (_, p) = resolve_key(roots, &key, true)?;
            Ok(std::fs::read_to_string(p)?)
        }
        SteeringCmd::Create {
            key,
            inclusion,
            pattern,
            file,
        } => {
            let body = match file {
                Some(f) => {
                    std::fs::read_to_string(&f).with_context(|| format!("read {}", f.display()))?
                }
                None => String::new(),
            };
            let p = create_doc(
                roots,
                &key,
                inclusion.as_deref(),
                pattern.as_deref(),
                &body,
                cwd,
            )?;
            Ok(format!("created {}", p.display()))
        }
        SteeringCmd::Set {
            key,
            inclusion,
            pattern,
        } => {
            if inclusion.is_none() && pattern.is_none() {
                bail!("give --inclusion and/or --pattern");
            }
            let (_, p) = resolve_key(roots, &key, true)?;
            apply_set(&p, inclusion.as_deref(), pattern.as_deref())?;
            Ok(format!("updated {key}"))
        }
        SteeringCmd::Rm { key } => {
            let (_, p) = resolve_key(roots, &key, true)?;
            std::fs::remove_file(&p)?;
            Ok(format!("deleted {key}"))
        }
    }
}

pub fn run(cmd: SteeringCmd, cwd: &Path) -> Result<()> {
    let out = run_in(cmd, &steering::roots(cwd), cwd)?;
    println!("{out}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots_in(d: &Path) -> Roots {
        vec![
            ("user", d.join("user")),
            ("home", d.join("home")),
            ("workspace", d.join("ws/.kiro/steering")),
        ]
    }

    #[test]
    fn inclusion_names_are_canonical_and_validated() {
        assert_eq!(canonical_inclusion("FILEMATCH").unwrap(), "fileMatch");
        assert_eq!(canonical_inclusion(" Manual ").unwrap(), "manual");
        assert!(canonical_inclusion("manaul")
            .unwrap_err()
            .to_string()
            .contains("steering_unknown_inclusion"));
    }

    #[test]
    fn scalars_quote_unless_plain() {
        assert_eq!(yaml_scalar("manual"), "manual");
        assert_eq!(yaml_scalar("src/a.ts"), "src/a.ts");
        assert_eq!(yaml_scalar("*.ts"), "\"*.ts\"");
        assert_eq!(yaml_scalar("a, b"), "\"a, b\"");
        assert_eq!(yaml_scalar("true"), "\"true\"");
        assert_eq!(yaml_scalar("123"), "\"123\"");
        assert_eq!(yaml_scalar("say \"x\""), "\"say \\\"x\\\"\"");
    }

    #[test]
    fn rewrite_keeps_body_comment_and_crlf() {
        let t = "---\ninclusion: always # keep me\nname: x\n---\n# Title\nbody  \n";
        let out = set_frontmatter_fields(t, Some(Some("manual".into())), None).unwrap();
        assert_eq!(
            out,
            "---\ninclusion: manual # keep me\nname: x\n---\n# Title\nbody  \n"
        );
        // CRLF preserved
        let crlf = "---\r\ninclusion: always\r\n---\r\nbody\r\n";
        let o = set_frontmatter_fields(crlf, Some(Some("auto".into())), Some(Some("*.rs".into())))
            .unwrap();
        assert_eq!(
            o,
            "---\r\ninclusion: auto\r\nfileMatchPattern: \"*.rs\"\r\n---\r\nbody\r\n"
        );
        // empty value removes; removing the last key drops the fence
        let o = set_frontmatter_fields(&o, Some(None), Some(None)).unwrap();
        assert_eq!(o, "body\r\n");
        // no front matter: one is created
        let n = set_frontmatter_fields("plain\n", Some(Some("manual".into())), None).unwrap();
        assert_eq!(n, "---\ninclusion: manual\n---\nplain\n");
        // BOM survives
        let b = set_frontmatter_fields(
            "\u{feff}---\ninclusion: auto\n---\nx",
            Some(Some("manual".into())),
            None,
        )
        .unwrap();
        assert!(b.starts_with('\u{feff}') && b.contains("inclusion: manual"));
        // block-scalar continuation lines are removed with their key
        let blk = "---\nfileMatchPattern: |\n  a\n  b\ninclusion: auto\n---\nz";
        let o = set_frontmatter_fields(blk, None, Some(None)).unwrap();
        assert_eq!(o, "---\ninclusion: auto\n---\nz");
    }

    #[test]
    fn keys_cannot_escape_roots() {
        let d = tempfile::tempdir().unwrap();
        let r = roots_in(d.path());
        assert!(resolve_key(&r, "workspace/../../etc/passwd", false).is_err());
        assert!(resolve_key(&r, "workspace//x", false).is_err());
        assert!(resolve_key(&r, "nowhere/x", false).is_err());
        assert!(resolve_key(&r, "x", false).is_err());
        let long = format!("home/{}", "a".repeat(201));
        assert!(resolve_key(&r, &long, false)
            .unwrap_err()
            .to_string()
            .contains("name_too_long"));
        // a symlink pointing out of the root is refused
        std::fs::create_dir_all(d.path().join("home")).unwrap();
        let outside = d.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, d.path().join("home/link")).unwrap();
        let e = resolve_key(&r, "home/link/x", false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("outside"), "{e}");
    }

    #[test]
    fn create_list_set_show_rm_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let r = roots_in(d.path());
        let body = d.path().join("b.md");
        std::fs::write(&body, "# Style\nUse tabs.\n").unwrap();
        let out = run_in(
            SteeringCmd::Create {
                key: "workspace/style".into(),
                inclusion: Some("filematch".into()),
                pattern: Some("*.ts".into()),
                file: Some(body),
            },
            &r,
            &ws,
        )
        .unwrap();
        assert!(out.contains("created"));
        let text = run_in(
            SteeringCmd::Show {
                key: "workspace/style".into(),
            },
            &r,
            &ws,
        )
        .unwrap();
        assert!(
            text.contains("inclusion: fileMatch")
                && text.contains("fileMatchPattern: \"*.ts\"")
                && text.ends_with("Use tabs.\n")
        );
        let l: Value =
            serde_json::from_str(&run_in(SteeringCmd::List { json: true }, &r, &ws).unwrap())
                .unwrap();
        assert_eq!(l[0]["key"], "workspace/style");
        assert_eq!(l[0]["inclusion"], "fileMatch");
        assert_eq!(l[0]["file_match_pattern"], "*.ts");
        assert_eq!(l[0]["description"], "Style");
        // fileMatch without a pattern is refused; unknown mode is refused
        run_in(
            SteeringCmd::Set {
                key: "workspace/style".into(),
                inclusion: None,
                pattern: Some(String::new()),
            },
            &r,
            &ws,
        )
        .unwrap_err();
        let e = run_in(
            SteeringCmd::Set {
                key: "workspace/style".into(),
                inclusion: Some("manaul".into()),
                pattern: None,
            },
            &r,
            &ws,
        )
        .unwrap_err();
        assert!(e.to_string().contains("steering_unknown_inclusion"));
        run_in(
            SteeringCmd::Set {
                key: "workspace/style".into(),
                inclusion: Some("manual".into()),
                pattern: Some(String::new()),
            },
            &r,
            &ws,
        )
        .unwrap();
        let t = run_in(
            SteeringCmd::Show {
                key: "workspace/style".into(),
            },
            &r,
            &ws,
        )
        .unwrap();
        assert!(t.contains("inclusion: manual") && !t.contains("fileMatchPattern"));
        // duplicate create refused; a failed create leaves nothing behind
        assert!(run_in(
            SteeringCmd::Create {
                key: "workspace/style".into(),
                inclusion: None,
                pattern: None,
                file: None
            },
            &r,
            &ws
        )
        .is_err());
        assert!(run_in(
            SteeringCmd::Create {
                key: "home/bad".into(),
                inclusion: Some("filematch".into()),
                pattern: None,
                file: None
            },
            &r,
            &ws
        )
        .is_err());
        assert!(!d.path().join("home/bad.md").exists());
        run_in(
            SteeringCmd::Rm {
                key: "workspace/style".into(),
            },
            &r,
            &ws,
        )
        .unwrap();
        assert!(run_in(
            SteeringCmd::Show {
                key: "workspace/style".into()
            },
            &r,
            &ws
        )
        .is_err());
    }

    #[test]
    fn typo_shows_declared_spelling() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        let r = roots_in(d.path());
        std::fs::create_dir_all(d.path().join("home")).unwrap();
        std::fs::write(
            d.path().join("home/t.md"),
            "---\ninclusion: manaul\n---\nrule\n",
        )
        .unwrap();
        let l = run_in(SteeringCmd::List { json: false }, &r, &ws).unwrap();
        assert!(l.contains("always (declared `manaul`)"), "{l}");
    }

    #[test]
    fn pattern_quotes_and_controls() {
        assert_eq!(
            normalize_pattern("\"*.ts\"").unwrap().as_deref(),
            Some("*.ts")
        );
        assert_eq!(
            normalize_pattern("'*.ts'").unwrap().as_deref(),
            Some("*.ts")
        );
        assert_eq!(normalize_pattern("  ").unwrap(), None);
        assert!(normalize_pattern("*.ts\nx").is_err());
        assert!(normalize_pattern("a\"b").is_err());
        assert!(normalize_pattern("\"a\"b\"").is_err());
    }

    #[test]
    fn absent_inclusion_declared_is_empty_string_and_sensitive_links_are_unreadable() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        let r = roots_in(d.path());
        std::fs::create_dir_all(d.path().join("home")).unwrap();
        std::fs::write(d.path().join("home/plain.md"), "rule\n").unwrap();
        // a secrets file under the root, linked from a steering entry
        std::fs::write(d.path().join("home/.env"), "TOKEN=1\n").unwrap();
        std::os::unix::fs::symlink(d.path().join("home/.env"), d.path().join("home/leak.md"))
            .unwrap();
        let v: Value =
            serde_json::from_str(&run_in(SteeringCmd::List { json: true }, &r, &ws).unwrap())
                .unwrap();
        let plain = v
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["name"] == "plain")
            .unwrap();
        assert_eq!(plain["inclusion_declared"], "");
        let leak = v
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["key"] == "home/leak");
        let leak = leak.unwrap_or_else(|| panic!("blocked entry not listed: {v}"));
        assert_eq!(leak["readable"], false);
        assert_eq!(leak["size"], 0);
    }
}
