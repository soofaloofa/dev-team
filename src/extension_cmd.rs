//! CLI for `dev-team plugins` and `dev-team import`.
use crate::onboarding_import as oi;
use crate::plugin_import::Conflict;
use crate::plugins;
use anyhow::{anyhow, Result};
use clap::{Args, Subcommand};
use std::path::PathBuf;

#[derive(Subcommand, Debug)]
pub enum PluginsCmd {
    /// List installed Agent Plugins (read-only; nothing is loaded).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Convert a plugin package (Codex/Claude/Cursor vendor dir or plugin.json) into skills and
    /// disabled MCP entries.
    Import {
        /// Package directory.
        dir: PathBuf,
        /// Override the derived plugin name.
        #[arg(long)]
        name: Option<String>,
        /// On collision: skip | rename | overwrite.
        #[arg(long, default_value = "skip")]
        conflict: String,
        /// Report what would happen without writing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Convert a Claude Code / Codex / Cursor plugin package into a standard Agent Plugin folder.
    Convert {
        src: PathBuf,
        /// New folder to create (must not exist).
        dest: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Print the powers home that `plugins list` reads.
    Path,
    /// Turn an installed plugin on: its MCP servers and skills become available to sessions.
    Enable { name: String },
    /// Turn an installed plugin off.
    Disable { name: String },
    /// Check plugin manifests (one folder, or every installed plugin); exit 1 on any failure.
    Validate { path: Option<PathBuf> },
    /// Show one installed plugin (JSON).
    Info { name: String },
}

#[derive(Args, Debug, Default, Clone)]
pub struct ImportOpts {
    /// Limit to a source: claude_code | kiro (repeatable). Default: every detected source.
    #[arg(long = "source")]
    pub sources: Vec<String>,
    /// Limit to a category: instructions | memories | skills | mcp_servers | agents | settings.
    #[arg(long = "category")]
    pub categories: Vec<String>,
    /// On collision: skip | rename | overwrite.
    #[arg(long, default_value = "skip")]
    pub conflict: String,
    /// Re-check destinations instead of trusting the import ledger.
    #[arg(long)]
    pub ignore_ledger: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum ImportCmd {
    /// Show which foreign setups exist and what each holds.
    Detect {
        #[arg(long)]
        json: bool,
    },
    /// Dry run: show what `apply` would do. Never writes.
    Preview(ImportOpts),
    /// Import (merge-only; MCP servers land disabled).
    Apply(ImportOpts),
}

pub fn run_plugins(cmd: PluginsCmd) -> Result<()> {
    match cmd {
        PluginsCmd::List { json } => {
            let mut d = plugins::discover();
            crate::plugin_activate::apply_state(&mut d, &crate::paths::home());
            if json {
                println!("{}", serde_json::to_string_pretty(&plugins::to_json(&d))?);
            } else {
                print!("{}", plugins::render(&d));
            }
            Ok(())
        }
        PluginsCmd::Import {
            dir,
            name,
            conflict,
            dry_run,
            json,
        } => crate::plugin_import::run_cli(&dir, name, &conflict, dry_run, json),
        PluginsCmd::Convert { src, dest, json } => {
            crate::plugin_convert::run_cli(&src, &dest, json)
        }
        PluginsCmd::Path => {
            println!("{}", plugins::powers_home().display());
            Ok(())
        }
        PluginsCmd::Enable { name } => {
            println!(
                "{}",
                crate::plugin_activate::enable(
                    &plugins::powers_home(),
                    &crate::paths::home(),
                    &name
                )?
            );
            Ok(())
        }
        PluginsCmd::Disable { name } => {
            println!(
                "{}",
                crate::plugin_activate::disable(&crate::paths::home(), &name)?
            );
            Ok(())
        }
        PluginsCmd::Validate { path } => {
            let (text, bad) =
                crate::plugin_activate::validate(&plugins::powers_home(), path.as_deref());
            print!("{text}");
            if bad > 0 {
                std::process::exit(1);
            }
            Ok(())
        }
        PluginsCmd::Info { name } => {
            let v = crate::plugin_activate::info(
                &plugins::powers_home(),
                &crate::paths::home(),
                &name,
            )?;
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
    }
}

fn request(o: &ImportOpts, dry: bool) -> Result<oi::Request> {
    Ok(oi::Request {
        sources: o.sources.clone(),
        categories: o.categories.clone(),
        conflict: o.conflict.parse::<Conflict>().map_err(|e| anyhow!(e))?,
        dry_run: dry,
        use_ledger: !o.ignore_ledger,
    })
}

pub fn run_import(cmd: ImportCmd) -> Result<()> {
    let roots = oi::Roots::from_env();
    let dest = oi::Dest::default_location();
    match cmd {
        ImportCmd::Detect { json } => {
            let d = oi::detect(&roots);
            if json {
                println!("{}", serde_json::to_string_pretty(&d)?);
            } else if d.is_empty() {
                println!("No supported setup found (looked for ~/.claude and ~/.kiro).");
            } else {
                for x in d {
                    let c: Vec<String> = x.counts.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    println!("{}\t{}\t{}", x.source, x.root, c.join(" "));
                }
            }
        }
        ImportCmd::Preview(o) => emit(oi::run(&roots, &dest, &request(&o, true)?)?, o.json)?,
        ImportCmd::Apply(o) => emit(oi::run(&roots, &dest, &request(&o, false)?)?, o.json)?,
    }
    Ok(())
}

fn emit(rep: oi::Report, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        print!("{}", oi::render(&rep));
    }
    Ok(())
}
