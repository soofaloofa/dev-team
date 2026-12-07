//! `dev-team config get|set|unset|list|path`.
use crate::config_layers::{self as cl, CliOverrides};
use anyhow::{bail, Result};
use clap::Subcommand;
use std::path::Path;

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Print every effective setting (`--origin` shows which layer set it).
    List {
        #[arg(long)]
        origin: bool,
        #[arg(long)]
        json: bool,
    },
    /// Print one effective setting (a section prints as JSON).
    Get {
        key: String,
        #[arg(long)]
        origin: bool,
    },
    /// Write a setting to the user config (or `--project` for ./.dev-team/config.toml).
    Set {
        key: String,
        /// New value (omit with --file).
        value: Option<String>,
        /// Read the value from a file (trailing newline trimmed).
        #[arg(long, conflicts_with = "value")]
        file: Option<std::path::PathBuf>,
        #[arg(long, conflicts_with = "local")]
        project: bool,
        /// Write to `config.local.toml` (wins over config.toml; not touched by the dashboard).
        #[arg(long)]
        local: bool,
    },
    /// Remove a setting from the user config (or `--project` / `--local`).
    Unset {
        key: String,
        #[arg(long, conflicts_with = "local")]
        project: bool,
        #[arg(long)]
        local: bool,
    },
    /// Show config file locations.
    Path,
    /// Open the config file in $VISUAL/$EDITOR, then validate it; an invalid edit is rolled back.
    Edit {
        #[arg(long)]
        project: bool,
    },
    /// Report stored values that still hold a superseded default (`--adopt` takes the new
    /// default, `--keep` pins the stored value).
    Defaults {
        #[arg(long, conflicts_with = "keep")]
        adopt: bool,
        #[arg(long)]
        keep: bool,
    },
    /// Changes to the project config made outside `dev-team config` (`apply` accepts them,
    /// `discard` restores the last accepted copy).
    Pending {
        /// apply | discard (default: show)
        action: Option<String>,
    },
}

/// Config keys whose default changed: (key, old default, new default, release).
/// A stored value equal to the old default was most likely never chosen by the user.
pub const SUPERSEDED_DEFAULTS: &[(&str, &str, &str, &str)] = &[];

fn digest(s: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(s.as_bytes())[..6])
}

/// Audit a config change (hash of the value only: values can be secrets).
fn audit(op: &str, key: &str, layer: &str, value: &str) {
    use crate::store::sel::{outcome, SecurityEvent, Sel};
    let ev = SecurityEvent::new(op, op, outcome::INVOKED)
        .with_source("cli")
        .with_resources(key)
        .with_metadata(
            serde_json::json!({"key": key, "layer": layer, "value_hash": digest(value)}),
        );
    let _ = Sel::default_location().append(ev);
}

fn pending_dir() -> std::path::PathBuf {
    crate::paths::home().join("config-accepted")
}

fn accepted_copy(file: &Path) -> std::path::PathBuf {
    pending_dir().join(format!("{}.toml", digest(&file.display().to_string())))
}

/// Unified-ish line diff: lines only in `old` (-) and only in `new` (+).
pub fn line_diff(old: &str, new: &str) -> Vec<String> {
    let o: Vec<&str> = old.lines().collect();
    let n: Vec<&str> = new.lines().collect();
    let mut out = vec![];
    for l in &o {
        if !n.contains(l) {
            out.push(format!("- {l}"));
        }
    }
    for l in &n {
        if !o.contains(l) {
            out.push(format!("+ {l}"));
        }
    }
    out
}

/// Open `file` in the editor; keep the result only if it still validates.
pub fn edit_file(file: &Path, editor: &str) -> Result<bool> {
    let before = std::fs::read_to_string(file).unwrap_or_default();
    if !file.exists() {
        if let Some(d) = file.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(file, "")?;
    }
    let mut parts = editor.split_whitespace();
    let prog = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("no editor configured"))?;
    let st = std::process::Command::new(prog)
        .args(parts)
        .arg(file)
        .status()
        .map_err(|e| anyhow::anyhow!("cannot run editor `{editor}`: {e}"))?;
    if !st.success() {
        crate::store::atomic_write(file, before.as_bytes())?;
        bail!("editor exited with {st}; file restored");
    }
    let after = std::fs::read_to_string(file).unwrap_or_default();
    if after == before {
        return Ok(false);
    }
    if let Err(e) = cl::validate_file(file) {
        crate::store::atomic_write(file, before.as_bytes())?;
        bail!("edited config is invalid, change rolled back: {e:#}");
    }
    Ok(true)
}

pub fn run(cmd: ConfigCmd, cwd: &Path, cli: &CliOverrides) -> Result<()> {
    match cmd {
        ConfigCmd::Path => {
            for l in cl::path_lines(cwd) {
                println!("{l}");
            }
        }
        ConfigCmd::List { origin, json } => {
            let r = cl::load(cwd, cli)?;
            for w in &r.warnings {
                eprintln!("warning: {w}");
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&cl::effective_json(&r))?);
            } else {
                for l in cl::list_lines(&r, origin) {
                    println!("{l}");
                }
            }
        }
        ConfigCmd::Get { key, origin } => {
            let r = cl::load(cwd, cli)?;
            let v = cl::get_value(&r, &key)?;
            let s = if v.is_object() {
                serde_json::to_string_pretty(&v)?
            } else {
                cl::render(&v)
            };
            if origin {
                println!("{s}  [{}]", r.origin(&key).label());
            } else {
                println!("{s}");
            }
        }
        ConfigCmd::Edit { project } => {
            let f = target(cwd, project);
            let editor = std::env::var("VISUAL")
                .or_else(|_| std::env::var("EDITOR"))
                .unwrap_or_else(|_| "vi".into());
            let changed = edit_file(&f, &editor)?;
            if changed {
                audit(
                    "config_edit",
                    &f.display().to_string(),
                    if project { "project" } else { "user" },
                    &std::fs::read_to_string(&f).unwrap_or_default(),
                );
                println!("{} updated", f.display());
                if crate::ops::gateway_running().is_some() {
                    eprintln!("note: a running gateway keeps its old settings; `dev-team restart` to apply");
                }
            } else {
                println!("no changes");
            }
        }
        ConfigCmd::Defaults { adopt, keep } => {
            let r = cl::load(cwd, cli)?;
            let mut hits = 0;
            for (k, old, new, rel) in SUPERSEDED_DEFAULTS {
                let stored = cl::render(&cl::get_value(&r, k).unwrap_or_default());
                if r.origin(k) != cl::Source::Default && stored == *old {
                    hits += 1;
                    println!(
                        "{k} = {stored} holds the default from before {rel}; new default is {new}"
                    );
                    if adopt {
                        cl::unset_key(&crate::paths::config_file(), k)?;
                        println!("  adopted: stored value removed");
                    } else if keep {
                        println!("  kept");
                    }
                }
            }
            if hits == 0 {
                println!("no stored value holds a superseded default");
            }
        }
        ConfigCmd::Pending { action } => {
            let f = target(cwd, true);
            let acc = accepted_copy(&f);
            let now = std::fs::read_to_string(&f).unwrap_or_default();
            let was = std::fs::read_to_string(&acc).unwrap_or_default();
            let diff = line_diff(&was, &now);
            match action.as_deref() {
                None => {
                    if diff.is_empty() {
                        println!("no pending project config changes ({})", f.display());
                    } else {
                        println!("pending changes in {}:", f.display());
                        for l in diff {
                            println!("  {l}");
                        }
                        println!("accept with `dev-team config pending apply`, or revert with `... discard`");
                    }
                }
                Some("apply") => {
                    cl::validate_file(&f)?;
                    if let Some(d) = acc.parent() {
                        std::fs::create_dir_all(d)?;
                    }
                    crate::store::atomic_write(&acc, now.as_bytes())?;
                    audit("config_set", "project-config", "project", &now);
                    println!("accepted {} change line(s)", diff.len());
                }
                Some("discard") => {
                    if diff.is_empty() {
                        println!("nothing to discard");
                    } else if was.is_empty() && !acc.exists() {
                        std::fs::remove_file(&f)?;
                        println!("removed {} (no accepted copy existed)", f.display());
                    } else {
                        crate::store::atomic_write(&f, was.as_bytes())?;
                        println!("restored {}", f.display());
                    }
                }
                Some(o) => bail!("unknown action `{o}` (apply | discard)"),
            }
        }
        ConfigCmd::Set {
            key,
            value,
            file,
            project,
            local,
        } => {
            let value = match (value, file) {
                (Some(v), None) => v,
                (None, Some(p)) => std::fs::read_to_string(&p)
                    .map_err(|e| anyhow::anyhow!("read {}: {e}", p.display()))?
                    .trim_end_matches(['\n', '\r'])
                    .to_string(),
                _ => bail!("give a value, or --file <path>"),
            };
            let f = target_for(cwd, project, local);
            let (_, dropped) = cl::set_key_report(&f, &key, &value)?;
            let layer_name = if project {
                "project"
            } else if local {
                "local"
            } else {
                "user"
            };
            audit("config_set", &key, layer_name, &value);
            if !dropped.is_empty() {
                eprintln!(
                    "note: replacing `{key}` dropped {} key(s): {}",
                    dropped.len(),
                    dropped.join(", ")
                );
            }
            println!("{key} set in {}", f.display());
            if crate::ops::gateway_running().is_some() {
                eprintln!(
                    "note: a running gateway keeps its old settings; `dev-team restart` to apply"
                );
            }
            // Warn when a higher layer will mask the write.
            if let Ok(r) = cl::load(cwd, cli) {
                let layer = if project {
                    cl::Source::Project
                } else if local {
                    cl::Source::Local
                } else {
                    cl::Source::User
                };
                if r.origin(&key) > layer {
                    eprintln!(
                        "warning: `{key}` is overridden by {} and will not take effect there",
                        r.origin(&key).label()
                    );
                }
            }
        }
        ConfigCmd::Unset {
            key,
            project,
            local,
        } => {
            let f = target_for(cwd, project, local);
            if cl::unset_key(&f, &key)? {
                audit(
                    "config_unset",
                    &key,
                    if project {
                        "project"
                    } else if local {
                        "local"
                    } else {
                        "user"
                    },
                    "",
                );
                println!("{key} removed from {}", f.display());
            } else {
                bail!("{key} is not set in {}", f.display());
            }
        }
    }
    Ok(())
}

fn target_for(cwd: &Path, project: bool, local: bool) -> std::path::PathBuf {
    if local {
        cl::local_file()
    } else {
        target(cwd, project)
    }
}

fn target(cwd: &Path, project: bool) -> std::path::PathBuf {
    if project {
        cl::find_project_config(cwd, &crate::paths::config_file())
            .unwrap_or_else(|| cl::project_file_for(cwd))
    } else {
        crate::paths::config_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(dir: &Path, body: &str) -> String {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let p = dir.join(format!(
            "ed{}.sh",
            N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.display().to_string()
    }

    #[test]
    fn diff_lists_added_and_removed_lines() {
        let d = line_diff("a = 1\nb = 2\n", "a = 1\nb = 3\n");
        assert_eq!(d, vec!["- b = 2", "+ b = 3"]);
        assert!(line_diff("x\n", "x\n").is_empty());
    }

    #[test]
    fn edit_keeps_valid_and_rolls_back_invalid() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("config.toml");
        std::fs::write(&f, "max_iterations = 10\n").unwrap();
        let good = script(d.path(), "printf 'max_iterations = 20\\n' > \"$1\"");
        assert!(edit_file(&f, &good).unwrap());
        assert!(std::fs::read_to_string(&f).unwrap().contains("20"));
        let bad = script(d.path(), "printf 'max_iterations = \"lots\"\\n' > \"$1\"");
        let err = edit_file(&f, &bad).unwrap_err().to_string();
        assert!(err.contains("rolled back"), "{err}");
        assert!(std::fs::read_to_string(&f).unwrap().contains("20"));
        let noop = script(d.path(), "true");
        assert!(!edit_file(&f, &noop).unwrap());
        let fail = script(d.path(), "printf 'zzz' > \"$1\"; exit 3");
        assert!(edit_file(&f, &fail).is_err());
        assert!(std::fs::read_to_string(&f).unwrap().contains("20"));
        assert!(edit_file(&d.path().join("sub/new.toml"), &noop).is_ok());
    }

    #[test]
    fn superseded_table_ships_empty() {
        assert!(SUPERSEDED_DEFAULTS.is_empty());
        assert_eq!(digest("x").len(), 12);
    }
}
