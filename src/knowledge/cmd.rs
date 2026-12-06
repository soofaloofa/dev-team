//! `dev-team knowledge ...` CLI and the `knowledge_search` agent tool.
use super::{format_results, Library};
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use anyhow::{bail, Result};
use async_trait::async_trait;
use clap::Subcommand;
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Subcommand, Debug, Clone)]
pub enum KnowledgeCmd {
    /// Add a file, folder (synced), web page (host must be in knowledge.doc_ingest_hosts) or --text.
    Add {
        /// File, directory or https:// link.
        target: Option<String>,
        /// Literal text to index instead of a path.
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        title: Option<String>,
    },
    /// List sources.
    List,
    /// Re-read sources (all when no id is given).
    Sync { id: Option<i64> },
    /// Search the library.
    Search {
        query: Vec<String>,
        #[arg(long, default_value_t = 8)]
        limit: usize,
    },
    /// Remove a source and everything derived from it (permanent).
    Rm { id: i64 },
    /// Index/entity/embedding counts.
    Stats {
        #[arg(long)]
        json: bool,
    },
    /// Embed chunks that have no vector in the current embedding space.
    Reindex,
}

pub async fn run(cmd: KnowledgeCmd) -> Result<()> {
    run_with(&Library::open_default()?, cmd).await
}

pub async fn run_with(lib: &Library, cmd: KnowledgeCmd) -> Result<()> {
    match cmd {
        KnowledgeCmd::Add {
            target,
            text,
            title,
        } => {
            let sid = if let Some(t) = text {
                lib.add_text(title.as_deref().unwrap_or("note"), &t).await?
            } else {
                let Some(t) = target else {
                    bail!("usage: knowledge add <path|url> | --text <text>")
                };
                if t.starts_with("http://") || t.starts_with("https://") {
                    lib.add_url(&t).await?
                } else {
                    let p = PathBuf::from(&t);
                    if p.is_dir() {
                        let (sid, rep) = lib.add_folder(&p).await?;
                        println!(
                            "indexed folder: {} added, {} updated, {} unchanged, {} failed",
                            rep.added,
                            rep.updated,
                            rep.unchanged,
                            rep.failed.len()
                        );
                        for f in rep.failed.iter().take(5) {
                            eprintln!("  failed: {f}");
                        }
                        sid
                    } else {
                        lib.add_file(&p).await?
                    }
                }
            };
            println!("source {sid}");
        }
        KnowledgeCmd::List => {
            for s in lib.store.list_sources()? {
                println!(
                    "{}\t{}\t{} items\t{} chunks\t{}",
                    s.id, s.kind, s.items, s.chunks, s.title
                );
            }
        }
        KnowledgeCmd::Sync { id } => {
            let ids: Vec<i64> = match id {
                Some(i) => vec![i],
                None => lib
                    .store
                    .list_sources()?
                    .into_iter()
                    .map(|s| s.id)
                    .collect(),
            };
            for i in ids {
                let r = lib.sync_source(i).await?;
                println!(
                    "source {i}: {} added, {} updated, {} unchanged, {} removed, {} failed",
                    r.added,
                    r.updated,
                    r.unchanged,
                    r.removed,
                    r.failed.len()
                );
            }
        }
        KnowledgeCmd::Search { query, limit } => {
            let q = query.join(" ");
            if q.trim().is_empty() {
                bail!("empty query");
            }
            println!(
                "{}",
                format_results(&lib.search(&q, limit).await?).trim_end()
            );
        }
        KnowledgeCmd::Rm { id } => match lib.store.remove_source(id)? {
            Some((i, c)) => println!("removed source {id} ({i} items, {c} chunks)"),
            None => bail!("no such source {id}"),
        },
        KnowledgeCmd::Stats { json } => {
            let s = lib.store.stats()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&s)?);
            } else {
                println!(
                    "sources {}\nitems {}\nchunks {}\nentities {}\nedges {}\nembedded {}",
                    s.sources, s.items, s.chunks, s.entities, s.edges, s.embedded
                );
                for (k, v) in &s.embedding_sigs {
                    println!("  {k}: {v}");
                }
            }
        }
        KnowledgeCmd::Reindex => println!("embedded {} chunk(s)", lib.reindex().await?),
    }
    Ok(())
}

/// Agent tool: search the knowledge library.
#[derive(Default)]
pub struct KnowledgeSearchTool {
    /// Library database override (tests); `None` = the home default.
    pub db: Option<PathBuf>,
}

#[async_trait]
impl ExtraTool for KnowledgeSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "knowledge_search".into(),
            description: "Search the user's knowledge library (indexed documents, synced folders, saved artifacts, \
                          web pages) by keyword, entity graph and meaning. Returns cited passages."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "query": {"type": "string", "description": "What to look for."},
                "limit": {"type": "integer", "description": "Max passages (default 6, max 20)."}
            }, "required": ["query"]}),
        }
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let q = input
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if q.is_empty() {
            return ToolOutput::err("`query` is required");
        }
        let limit = input
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(6)
            .min(20) as usize;
        let lib = match match &self.db {
            Some(p) => Library::open_at(p),
            None => Library::open_default(),
        } {
            Ok(l) => l,
            Err(e) => return ToolOutput::err(format!("knowledge library unavailable: {e}")),
        };
        match lib.search(&q, limit).await {
            // Library text is untrusted data; mark it so it cannot pose as instructions.
            Ok(o) => ToolOutput::ok(crate::redact::mark_untrusted(
                "knowledge_search",
                &crate::redact::redact(&format_results(&o)),
            )),
            Err(e) => ToolOutput::err(format!("search failed: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::{embed::HashEmbedder, store::Store, KnowledgeConfig};
    use std::sync::Arc;

    #[tokio::test]
    async fn cli_flow() {
        let l = Library::with_parts(
            Store::open_memory().unwrap(),
            Some(Arc::new(HashEmbedder::default())),
            KnowledgeConfig::default(),
        )
        .unwrap();
        run_with(
            &l,
            KnowledgeCmd::Add {
                target: None,
                text: Some("rust ownership and borrowing".into()),
                title: Some("t".into()),
            },
        )
        .await
        .unwrap();
        run_with(
            &l,
            KnowledgeCmd::Search {
                query: vec!["borrowing".into()],
                limit: 3,
            },
        )
        .await
        .unwrap();
        run_with(&l, KnowledgeCmd::Stats { json: true })
            .await
            .unwrap();
        run_with(&l, KnowledgeCmd::Reindex).await.unwrap();
        assert!(run_with(
            &l,
            KnowledgeCmd::Add {
                target: None,
                text: None,
                title: None
            }
        )
        .await
        .is_err());
        assert!(run_with(&l, KnowledgeCmd::Rm { id: 99 }).await.is_err());
        run_with(&l, KnowledgeCmd::Rm { id: 1 }).await.unwrap();
    }

    #[tokio::test]
    async fn tool_uses_home_db_and_marks_untrusted() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("k.db");
        let tool = KnowledgeSearchTool {
            db: Some(db.clone()),
        };
        let lib = Library::open_at(&db).unwrap();
        lib.add_text("Doc", "the quick brown fox").await.unwrap();
        drop(lib);
        let out = tool.call(json!({"query": "fox"})).await;
        assert!(!out.is_error);
        assert!(out.content.contains("quick brown fox") && out.content.contains("**Source:** Doc"));
        assert!(crate::redact::is_marked(&out.content));
        assert!(tool.call(json!({})).await.is_error);
    }
}
