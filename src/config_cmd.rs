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
        value: String,
        #[arg(long)]
        project: bool,
    },
    /// Remove a setting from the user config (or `--project`).
    Unset {
        key: String,
        #[arg(long)]
        project: bool,
    },
    /// Show config file locations.
    Path,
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
        ConfigCmd::Set {
            key,
            value,
            project,
        } => {
            let f = target(cwd, project);
            cl::set_key(&f, &key, &value)?;
            println!("{key} set in {}", f.display());
            // Warn when a higher layer will mask the write.
            if let Ok(r) = cl::load(cwd, cli) {
                let layer = if project {
                    cl::Source::Project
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
        ConfigCmd::Unset { key, project } => {
            let f = target(cwd, project);
            if cl::unset_key(&f, &key)? {
                println!("{key} removed from {}", f.display());
            } else {
                bail!("{key} is not set in {}", f.display());
            }
        }
    }
    Ok(())
}

fn target(cwd: &Path, project: bool) -> std::path::PathBuf {
    if project {
        cl::find_project_config(cwd, &crate::paths::config_file())
            .unwrap_or_else(|| cl::project_file_for(cwd))
    } else {
        crate::paths::config_file()
    }
}
