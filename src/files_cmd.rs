//! `dev-team files search|complete|grep`: the file-search surfaces without a model.
use crate::filesearch::{self, grep, Kinds};
use anyhow::{bail, Result};
use clap::Subcommand;
use serde_json::json;
use std::path::Path;

#[derive(Subcommand, Debug, Clone)]
pub enum FilesCmd {
    /// Fuzzy-find files and directories by name.
    Search {
        query: String,
        /// all | files | dirs
        #[arg(long, default_value = "all")]
        kinds: String,
        #[arg(long, default_value_t = filesearch::DEFAULT_LIMIT)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// One-level path completion of a typed prefix (`src/ma`, `./`, `../x/`).
    Complete {
        prefix: String,
        #[arg(long)]
        json: bool,
    },
    /// Literal case-insensitive content search, including .docx/.pdf/.pptx/.xlsx documents.
    Grep {
        text: String,
        #[arg(long)]
        json: bool,
    },
}

pub fn run(cmd: FilesCmd, cwd: &Path) -> Result<()> {
    match cmd {
        FilesCmd::Search {
            query,
            kinds,
            limit,
            json,
        } => {
            let (hits, truncated) =
                filesearch::search_indexed(cwd, &query, Kinds::parse(&kinds), limit);
            if json {
                let rows: Vec<_> = hits
                    .iter()
                    .map(|h| json!({"path": h.path, "name": h.name, "kind": if h.is_dir {"dir"} else {"file"},
                                    "size": h.size, "mtime": h.mtime, "score": h.score}))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"results": rows, "truncated": truncated})
                    )?
                );
            } else if hits.is_empty() {
                println!("no matches");
            } else {
                for h in &hits {
                    println!("{}", filesearch::describe_hit(h));
                }
            }
        }
        FilesCmd::Complete { prefix, json } => {
            let (dir, q) = match prefix.rfind(['/', '\\']) {
                Some(i) => (&prefix[..=i], &prefix[i + 1..]),
                None => ("", prefix.as_str()),
            };
            let c = filesearch::path_complete(cwd, dir, q);
            if json {
                let rows: Vec<_> = c
                    .results
                    .iter()
                    .map(|e| json!({"path": e.path, "name": e.name, "kind": e.kind, "size": e.size, "mtime": e.mtime}))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"results": rows, "outside": c.outside}))?
                );
            } else {
                if c.outside {
                    bail!("{prefix:?} is outside the project");
                }
                for e in &c.results {
                    println!("{dir}{}{}", e.name, if e.kind == "dir" { "/" } else { "" });
                }
            }
        }
        FilesCmd::Grep { text, json } => {
            // An out-of-range query (too short or too long) is an empty result, not an error.
            let n = text.trim().chars().count();
            if !(2..=200).contains(&n) {
                if json {
                    println!("{}", json!({"results": [], "truncated": false}));
                } else {
                    println!("no matches");
                }
                return Ok(());
            }
            let r = match grep::grep(cwd, &text, grep::TIME_BUDGET) {
                Ok(r) => r,
                Err(e) => bail!("{e}"),
            };
            if json {
                let rows: Vec<_> = r
                    .results
                    .iter()
                    .map(|h| json!({"file": h.file, "line": h.line, "preview": h.preview, "label": h.label}))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"results": rows, "truncated": r.truncated,
                        "engine": r.engine, "skipped_docs": r.skipped_docs})
                    )?
                );
            } else {
                println!("{}", grep::render(&r));
            }
        }
    }
    Ok(())
}
