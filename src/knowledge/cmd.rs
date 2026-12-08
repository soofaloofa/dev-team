//! `dev-team knowledge ...` CLI and the `knowledge_search` agent tool.
use super::store::Store;
use super::{format_results, Library};
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use anyhow::{bail, Result};
use async_trait::async_trait;
use clap::Subcommand;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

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
        /// Folder sources: glob (`*` crosses `/`) of relative paths to skip. Repeatable.
        #[arg(long = "ignore")]
        ignore: Vec<String>,
        /// Folder sources: only these extensions (comma-separated, e.g. md,txt).
        #[arg(long = "ext", value_delimiter = ',')]
        ext: Vec<String>,
        /// Folder sources: namespace label stored with the source.
        #[arg(long)]
        namespace: Option<String>,
        /// Register Amazon Bedrock Knowledge Base(s) (comma-separated ids or ARNs) queried live
        /// at search time; needs --region.
        #[arg(long = "bedrock-kb")]
        bedrock_kb: Option<String>,
        #[arg(long)]
        region: Option<String>,
        #[arg(long)]
        profile: Option<String>,
    },
    /// List sources.
    List {
        /// Show one source with its per-status file counts.
        #[arg(long)]
        source: Option<i64>,
        /// Sort by: id (default), added, synced, title, chunks.
        #[arg(long, default_value = "id")]
        sort: String,
        /// Only sources added on/after this date (YYYY-MM-DD or RFC 3339).
        #[arg(long)]
        from: Option<String>,
        /// Only sources added on/before this date.
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        json: bool,
    },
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
    /// Redo entity extraction with the LLM for chunks stored with fallback extraction.
    Backfill,
    /// Collapse exact and near-duplicate documents across sources.
    Dedup,
}

/// Terminal columns a string occupies (wide CJK and emoji count 2, combining marks 0).
pub fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| match c as u32 {
            0..=0x1f | 0x7f..=0x9f | 0x300..=0x36f | 0x200b..=0x200f => 0,
            0x1100..=0x115f
            | 0x2e80..=0xa4cf
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe30..=0xfe6f
            | 0xff00..=0xff60
            | 0xffe0..=0xffe6
            | 0x1f300..=0x1f64f
            | 0x1f900..=0x1f9ff
            | 0x20000..=0x3fffd => 2,
            _ => 1,
        })
        .sum()
}

fn pad(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(display_width(s))))
}

/// `knowledge stats` text or JSON: a totals line, then SOURCE / DOCS / ITEMS rows that sum to it.
pub fn render_stats(
    a: &super::store::AggStats,
    extra: &super::store::Stats,
    json: bool,
    schema_behind: bool,
) -> Result<String> {
    if json {
        let mut v = serde_json::to_value(a)?;
        v["entities"] = extra.entities.into();
        v["edges"] = extra.edges.into();
        v["embedded"] = extra.embedded.into();
        v["embedding_sigs"] = serde_json::to_value(&extra.embedding_sigs)?;
        if schema_behind {
            v["schema_behind"] = true.into();
        }
        return Ok(serde_json::to_string_pretty(&v)?);
    }
    let mut out = String::new();
    if schema_behind {
        out.push_str("The library schema is behind this build; run any `knowledge` command that opens it to migrate. Counts below may be incomplete.\n");
    }
    out.push_str(&format!(
        "{} source(s), {} document(s), {} item(s); {} entities, {} edges, {} embedded\n",
        a.sources, a.documents, a.items, extra.entities, extra.edges, extra.embedded
    ));
    let name = |p: &super::store::SourceCount| match (&p.id, p.name.is_empty()) {
        (None, _) => "(no source)".to_string(),
        (Some(id), true) => format!("#{id}"),
        (Some(id), false) => format!("#{id} {}", p.name.replace(['\n', '\t'], " ")),
    };
    let w = a
        .per_source
        .iter()
        .map(|p| display_width(&name(p)))
        .max()
        .unwrap_or(0)
        .max(6);
    out.push_str(&format!(
        "{}  {:>6}  {:>6}\n",
        pad("SOURCE", w),
        "DOCS",
        "ITEMS"
    ));
    for p in &a.per_source {
        out.push_str(&format!(
            "{}  {:>6}  {:>6}\n",
            pad(&name(p), w),
            p.documents,
            p.items
        ));
    }
    for (k, v) in &extra.embedding_sigs {
        out.push_str(&format!("  {k}: {v}\n"));
    }
    Ok(out)
}

/// Stats from an existing database opened read-only (no creation, no migration).
fn stats_read_only(json: bool) -> Result<()> {
    let path = super::db_path();
    if !path.exists() {
        let (a, s) = (Default::default(), Default::default());
        println!("{}", render_stats(&a, &s, json, false)?.trim_end());
        return Ok(());
    }
    let st = Store::open_read_only(&path)?;
    let behind = st.schema_behind();
    let (a, s) = if behind {
        (Default::default(), Default::default())
    } else {
        (st.aggregate_stats()?, st.stats()?)
    };
    println!("{}", render_stats(&a, &s, json, behind)?.trim_end());
    Ok(())
}

pub async fn run(cmd: KnowledgeCmd) -> Result<()> {
    if let KnowledgeCmd::Stats { json } = cmd {
        return stats_read_only(json);
    }
    let mut lib = Library::open_default()?;
    // LLM extraction when `knowledge.extraction_model` is set (fails soft to regex extraction).
    if lib.cfg.extraction_model.is_some() {
        if let Ok(cfg) = crate::config::Config::load() {
            let eng = crate::engine::Engine::new(cfg, Arc::new(crate::tools::builtin::AutoDeny));
            lib = lib.with_llm(Arc::new(crate::decide_hooks::OwnedCompleter {
                backend: eng.config().backend.clone(),
                engine: eng,
                cwd: std::env::current_dir().unwrap_or_else(|_| ".".into()),
            }));
        }
    }
    run_with(&lib, cmd).await
}

pub async fn run_with(lib: &Library, cmd: KnowledgeCmd) -> Result<()> {
    match cmd {
        KnowledgeCmd::Add {
            target,
            text,
            title,
            ignore,
            ext,
            namespace,
            bedrock_kb,
            region,
            profile,
        } => {
            if let Some(ids) = bedrock_kb {
                let region = region
                    .or_else(|| std::env::var("AWS_REGION").ok())
                    .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
                    .ok_or_else(|| anyhow::anyhow!("--bedrock-kb needs --region"))?;
                let sid = lib.add_bedrock_kb(&ids, &region, profile.as_deref())?;
                println!("source {sid}");
                return Ok(());
            }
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
                        let props = super::FolderProps {
                            ignore_patterns: ignore,
                            include_extensions: (!ext.is_empty()).then_some(ext),
                            namespace,
                        };
                        let (sid, rep) = lib.add_folder_with(&p, props).await?;
                        println!(
                            "indexed folder: {} added, {} updated, {} unchanged, {} duplicate, {} failed",
                            rep.added,
                            rep.updated,
                            rep.unchanged,
                            rep.deduped,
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
        KnowledgeCmd::List {
            source,
            sort,
            from,
            to,
            json,
        } => {
            let mut v = lib.store.list_sources()?;
            if let Some(id) = source {
                v.retain(|s| s.id == id);
                if v.is_empty() {
                    bail!("no such source {id}");
                }
            }
            let bound = |d: &Option<String>, end: bool| -> Result<Option<String>> {
                let Some(d) = d else { return Ok(None) };
                if d.len() == 10 {
                    let nd = chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d")
                        .map_err(|e| anyhow::anyhow!("bad date `{d}`: {e}"))?;
                    let t = if end { nd.succ_opt().unwrap_or(nd) } else { nd };
                    return Ok(Some(format!("{t}T00:00:00")));
                }
                Ok(Some(d.clone()))
            };
            let (lo, hi) = (bound(&from, false)?, bound(&to, true)?);
            v.retain(|s| {
                lo.as_ref()
                    .is_none_or(|l| s.added_at.as_str() >= l.as_str())
                    && hi.as_ref().is_none_or(|h| s.added_at.as_str() < h.as_str())
            });
            match sort.as_str() {
                "added" => v.sort_by(|a, b| b.added_at.cmp(&a.added_at)),
                "synced" => v.sort_by(|a, b| b.synced_at.cmp(&a.synced_at)),
                "title" => v.sort_by_key(|s| s.title.to_lowercase()),
                "chunks" => v.sort_by_key(|s| std::cmp::Reverse(s.chunks)),
                "id" => {}
                o => bail!("unknown sort `{o}` (id, added, synced, title, chunks)"),
            }
            if json {
                let rows: Vec<serde_json::Value> = v
                    .iter()
                    .map(|s| {
                        let mut j = serde_json::to_value(s).unwrap_or_default();
                        j["files"] = serde_json::to_value(
                            lib.store.file_status_counts(s.id).unwrap_or_default(),
                        )
                        .unwrap_or_default();
                        j["properties"] = lib.store.source_props(s.id).unwrap_or_default();
                        j
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for s in v {
                    let counts = lib.store.file_status_counts(s.id)?;
                    let extra = if counts.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "\t[{}]",
                            counts
                                .iter()
                                .map(|(k, n)| format!("{k}: {n}"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    println!(
                        "{}\t{}\t{} items\t{} chunks\t{}{extra}",
                        s.id, s.kind, s.items, s.chunks, s.title
                    );
                }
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
            let agg = lib.store.aggregate_stats()?;
            println!(
                "{}",
                render_stats(&agg, &lib.store.stats()?, json, false)?.trim_end()
            );
        }
        KnowledgeCmd::Backfill => println!(
            "re-extracted {} chunk(s)",
            lib.backfill_extractions(10_000).await?
        ),
        KnowledgeCmd::Dedup => println!("folded {} duplicate item(s)", lib.dedup_sweep()?),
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

/// The same search under its alternate tool name (`local_knowledge_search`).
#[derive(Default)]
pub struct LocalKnowledgeSearchTool(pub KnowledgeSearchTool);

#[async_trait]
impl ExtraTool for LocalKnowledgeSearchTool {
    fn spec(&self) -> ToolSpec {
        let mut s = self.0.spec();
        s.name = "local_knowledge_search".into();
        s
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        self.0.call(input).await
    }
}

/// Agent write tool: add a document to the library (verbatim long-tail durable detail). Gated
/// off unless `knowledge.auto_add_documents = true`; a path never reaches credential files and a
/// URL must be on `knowledge.doc_ingest_hosts`.
#[derive(Default)]
pub struct KnowledgeAddDocumentTool {
    pub db: Option<PathBuf>,
    /// Config override (tests); `None` = load from config.toml.
    pub cfg: Option<super::KnowledgeConfig>,
}

#[async_trait]
impl ExtraTool for KnowledgeAddDocumentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "knowledge_add_document".into(),
            description: "Store a document in the user's knowledge library so it can be found later with \
                          knowledge_search. Use for long-tail durable detail worth keeping verbatim (specs, \
                          runbooks, decisions with their reasoning) that is too long for `remember`. Give \
                          exactly one of `text`, `path` or `url`. Disabled unless knowledge.auto_add_documents is on."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "title": {"type": "string", "description": "Short title (required with `text`)."},
                "text": {"type": "string", "description": "The document body, verbatim."},
                "path": {"type": "string", "description": "A local file to index."},
                "url": {"type": "string", "description": "A page on an allow-listed host."}
            }}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let cfg = self
            .cfg
            .clone()
            .unwrap_or_else(super::KnowledgeConfig::load);
        if !cfg.auto_add_documents {
            return ToolOutput::err(
                "adding documents is disabled: set knowledge.auto_add_documents = true in config.toml",
            );
        }
        let s = |k: &str| {
            input
                .get(k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
        };
        let given = [s("text"), s("path"), s("url")]
            .iter()
            .filter(|x| x.is_some())
            .count();
        if given != 1 {
            return ToolOutput::err("give exactly one of `text`, `path` or `url`");
        }
        let lib = match match &self.db {
            Some(p) => Library::open_at(p),
            None => Library::open_default(),
        } {
            Ok(mut l) => {
                l.cfg = cfg;
                l
            }
            Err(e) => return ToolOutput::err(format!("knowledge library unavailable: {e}")),
        };
        let r = if let Some(t) = s("text") {
            let t = crate::redact::redact(t);
            lib.add_text(s("title").unwrap_or("note"), &t).await
        } else if let Some(p) = s("path") {
            let p = PathBuf::from(p);
            if super::readers::path_sensitive(&p) {
                return ToolOutput::err("refusing to index a sensitive path");
            }
            if p.is_dir() {
                return ToolOutput::err("`path` must be a file (folders are added by the user)");
            }
            lib.add_file(&p).await
        } else {
            lib.add_url(s("url").unwrap_or("")).await
        };
        match r {
            Ok(id) => ToolOutput::ok(format!("added to the knowledge library (source {id})")),
            Err(e) => ToolOutput::err(format!("could not add: {e}")),
        }
    }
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
    async fn add_document_tool_is_gated_and_alias_searches() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("k.db");
        let off = KnowledgeAddDocumentTool {
            db: Some(db.clone()),
            cfg: Some(KnowledgeConfig::default()),
        };
        assert!(off.call(json!({"text": "x", "title": "t"})).await.is_error);
        let on = KnowledgeAddDocumentTool {
            db: Some(db.clone()),
            cfg: Some(KnowledgeConfig {
                auto_add_documents: true,
                ..Default::default()
            }),
        };
        assert!(on.call(json!({})).await.is_error);
        assert!(on.call(json!({"text": "a", "path": "/x"})).await.is_error);
        let ok = on
            .call(json!({"title": "Runbook", "text": "restart the zebra service with systemctl"}))
            .await;
        assert!(!ok.is_error, "{}", ok.content);
        // a credential file is refused even when enabled
        let env = d.path().join(".env");
        std::fs::write(&env, "SECRET=1").unwrap();
        assert!(
            on.call(json!({"path": env.to_string_lossy()}))
                .await
                .is_error
        );
        // a URL off the allow-list is refused
        assert!(
            on.call(json!({"url": "https://example.com/x"}))
                .await
                .is_error
        );
        let alias = LocalKnowledgeSearchTool(KnowledgeSearchTool { db: Some(db) });
        assert_eq!(alias.spec().name, "local_knowledge_search");
        let out = alias.call(json!({"query": "zebra"})).await;
        assert!(out.content.contains("systemctl"), "{}", out.content);
    }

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
                ignore: vec![],
                ext: vec![],
                namespace: None,
                bedrock_kb: None,
                region: None,
                profile: None,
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
        run_with(&l, KnowledgeCmd::Stats { json: false })
            .await
            .unwrap();
        let agg = l.store.aggregate_stats().unwrap();
        assert!(agg.documents >= 1 && agg.items >= 1);
        assert_eq!(
            agg.documents,
            agg.per_source.iter().map(|p| p.documents).sum::<i64>()
        );
        assert_eq!(
            agg.items,
            agg.per_source.iter().map(|p| p.items).sum::<i64>()
        );
        let txt = render_stats(&agg, &l.store.stats().unwrap(), false, false).unwrap();
        assert!(
            txt.contains("SOURCE") && txt.contains("DOCS") && txt.contains("ITEMS"),
            "{txt}"
        );
        let j: serde_json::Value = serde_json::from_str(
            &render_stats(&agg, &l.store.stats().unwrap(), true, false).unwrap(),
        )
        .unwrap();
        assert!(j["per_source"].is_array() && j["documents"].as_i64().unwrap() >= 1);
        assert_eq!(display_width("a\u{ff4f}"), 3);
        run_with(&l, KnowledgeCmd::Reindex).await.unwrap();
        assert!(run_with(
            &l,
            KnowledgeCmd::Add {
                target: None,
                text: None,
                title: None,
                ignore: vec![],
                ext: vec![],
                namespace: None,
                bedrock_kb: None,
                region: None,
                profile: None,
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
