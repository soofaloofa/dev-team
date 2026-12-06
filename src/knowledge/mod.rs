//! Knowledge library: documents/folders/pages/artifacts chunked, indexed in SQLite (FTS5 + entity
//! graph + embeddings) and searched with reciprocal rank fusion. Degrades FULL -> KEYWORD+GRAPH ->
//! KEYWORD ONLY, saying so in results.
use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod chunker;
pub mod cmd;
pub mod embed;
pub mod graph;
pub mod readers;
pub mod store;

use embed::{Embedder, HashEmbedder};
use graph::{Extractor, LocalExtractor};
use store::{ChunkRow, PreparedChunk, Store};

pub const RRF_K: f64 = 60.0;
pub const LEG_LIMIT: usize = 50;
pub const DEDUP_JACCARD: f64 = 0.9;
const EMBED_BATCH: usize = 32;

pub fn db_path() -> PathBuf {
    crate::paths::home().join("knowledge").join("knowledge.db")
}

/// `[knowledge]` table of config.toml (all optional).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct KnowledgeConfig {
    /// "local" (deterministic hashing, default), "bedrock", or "none" (keyword + graph only).
    pub embedder: String,
    pub embed_model: String,
    pub embed_region: Option<String>,
    pub embed_dimensions: Option<u32>,
    pub doc_ingest_hosts: Vec<String>,
    pub auto_ingest_artifacts: bool,
    pub auto_ingest_artifact_kinds: Vec<String>,
    pub auto_add_documents: bool,
    pub max_files: usize,
}

impl Default for KnowledgeConfig {
    fn default() -> Self {
        Self {
            embedder: "local".into(),
            embed_model: "amazon.titan-embed-text-v2:0".into(),
            embed_region: None,
            embed_dimensions: None,
            doc_ingest_hosts: vec![],
            auto_ingest_artifacts: false,
            auto_ingest_artifact_kinds: ["markdown", "text", "html", "json"]
                .map(String::from)
                .to_vec(),
            auto_add_documents: false,
            max_files: readers::DEFAULT_MAX_FILES,
        }
    }
}

impl KnowledgeConfig {
    pub fn from_toml(s: &str) -> Self {
        let Ok(v) = s.parse::<toml::Table>() else {
            return Self::default();
        };
        v.get("knowledge")
            .and_then(|k| k.clone().try_into::<KnowledgeConfig>().ok())
            .unwrap_or_default()
    }
    pub fn load() -> Self {
        let mut c = std::fs::read_to_string(crate::paths::config_file())
            .map(|s| Self::from_toml(&s))
            .unwrap_or_default();
        if let Ok(m) = std::env::var("DEV_TEAM_EMBED_MODEL") {
            if !m.trim().is_empty() {
                c.embedder = "bedrock".into();
                c.embed_model = m;
            }
        }
        c
    }
    pub fn build_embedder(&self) -> Option<Arc<dyn Embedder>> {
        match self.embedder.as_str() {
            "none" | "off" => None,
            "bedrock" => {
                let region = self
                    .embed_region
                    .clone()
                    .or_else(|| std::env::var("AWS_REGION").ok())
                    .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
                    .unwrap_or_else(|| "us-east-1".into());
                match embed::BedrockEmbedder::new(&self.embed_model, &region) {
                    Ok(e) => Some(Arc::new(e.with_dimensions(self.embed_dimensions))),
                    Err(_) => Some(Arc::new(HashEmbedder::default())),
                }
            }
            _ => Some(Arc::new(HashEmbedder::default())),
        }
    }
}

pub struct Library {
    pub store: Store,
    embedder: Option<Arc<dyn Embedder>>,
    extractor: Arc<dyn Extractor>,
    pub cfg: KnowledgeConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ingest {
    Added,
    Updated,
    Unchanged,
}

#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub row: ChunkRow,
    pub score: f64,
    pub legs: Vec<&'static str>,
}

#[derive(Debug, Clone, Default)]
pub struct SearchOutcome {
    pub hits: Vec<Hit>,
    pub vector_used: bool,
    pub graph_used: bool,
    pub vector_note: Option<String>,
}

fn sha(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

impl Library {
    pub fn open_default() -> Result<Self> {
        let cfg = KnowledgeConfig::load();
        Self::with_parts(Store::open(&db_path())?, cfg.build_embedder(), cfg)
    }
    pub fn open_at(db: &Path) -> Result<Self> {
        let cfg = KnowledgeConfig::load();
        Self::with_parts(Store::open(db)?, cfg.build_embedder(), cfg)
    }
    pub fn with_parts(
        store: Store,
        embedder: Option<Arc<dyn Embedder>>,
        cfg: KnowledgeConfig,
    ) -> Result<Self> {
        Ok(Self {
            store,
            embedder,
            extractor: Arc::new(LocalExtractor),
            cfg,
        })
    }
    pub fn with_extractor(mut self, e: Arc<dyn Extractor>) -> Self {
        self.extractor = e;
        self
    }
    pub fn embedder_sig(&self) -> Option<String> {
        self.embedder.as_ref().map(|e| e.sig())
    }

    /// Chunk, extract and (best effort) embed `text`, then replace the item. An embedding failure
    /// stores the chunks without vectors (`reindex` fills them in later).
    pub async fn ingest_text(
        &self,
        source_id: i64,
        label: &str,
        title: &str,
        text: &str,
    ) -> Result<Ingest> {
        let hash = sha(text);
        let prior = self.store.item_hash(source_id, label)?;
        if prior.as_deref() == Some(hash.as_str()) {
            return Ok(Ingest::Unchanged);
        }
        let pieces = chunker::default_chunks(text);
        let mut vectors: Vec<Option<Vec<f32>>> = vec![None; pieces.len()];
        if let Some(e) = &self.embedder {
            for (bi, batch) in pieces.chunks(EMBED_BATCH).enumerate() {
                match e.embed(batch).await {
                    Ok(vs) if vs.len() == batch.len() => {
                        for (i, v) in vs.into_iter().enumerate() {
                            vectors[bi * EMBED_BATCH + i] = Some(v);
                        }
                    }
                    _ => break,
                }
            }
        }
        let sig = self.embedder_sig();
        let prepared: Vec<PreparedChunk> = pieces
            .into_iter()
            .zip(vectors)
            .map(|(t, v)| PreparedChunk {
                extraction: self.extractor.extract(&t),
                embedding: v.zip(sig.clone()).map(|(v, s)| (s, v)),
                text: t,
            })
            .collect();
        self.store
            .replace_item(source_id, label, title, &hash, &prepared)?;
        Ok(if prior.is_some() {
            Ingest::Updated
        } else {
            Ingest::Added
        })
    }

    /// Add a literal text document (kind `doc`).
    pub async fn add_text(&self, title: &str, text: &str) -> Result<i64> {
        let uri = format!("text:{}", &sha(text)[..16]);
        let sid = self.store.add_source("doc", &uri, title)?;
        self.ingest_text(sid, title, title, text).await?;
        self.store.touch_synced(sid)?;
        Ok(sid)
    }

    /// Add one file as its own source (kind `doc`).
    pub async fn add_file(&self, path: &Path) -> Result<i64> {
        let abs = std::fs::canonicalize(path).map_err(|e| anyhow!("{}: {e}", path.display()))?;
        let text = readers::read_file(&abs)?;
        let title = abs
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let sid = self
            .store
            .add_source("doc", &abs.to_string_lossy(), &title)?;
        self.ingest_text(sid, &abs.to_string_lossy(), &title, &text)
            .await?;
        self.store.touch_synced(sid)?;
        Ok(sid)
    }

    /// Add a folder as a synced source (kind `folder`) and index it.
    pub async fn add_folder(&self, path: &Path) -> Result<(i64, SyncReport)> {
        let abs = std::fs::canonicalize(path).map_err(|e| anyhow!("{}: {e}", path.display()))?;
        if !abs.is_dir() {
            bail!("{} is not a directory", abs.display());
        }
        let title = abs
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let sid = self
            .store
            .add_source("folder", &abs.to_string_lossy(), &title)?;
        let rep = self.sync_source(sid).await?;
        Ok((sid, rep))
    }

    /// Add one web page (host must be allow-listed; fetched once, no agent involved).
    pub async fn add_url(&self, url: &str) -> Result<i64> {
        let text = readers::fetch_url(url, &self.cfg.doc_ingest_hosts).await?;
        let sid = self.store.add_source("url", url, url)?;
        self.ingest_text(sid, url, url, &text).await?;
        self.store.touch_synced(sid)?;
        Ok(sid)
    }

    /// Index (or refresh) a saved artifact as source kind `artifact`, uri = artifact id.
    pub async fn sync_artifact(&self, id: &str, title: &str, text: &str) -> Result<Ingest> {
        let sid = self.store.add_source("artifact", id, title)?;
        let r = self.ingest_text(sid, id, title, text).await?;
        self.store.touch_synced(sid)?;
        Ok(r)
    }
    pub fn remove_artifact(&self, id: &str) -> Result<bool> {
        match self.store.find_source("artifact", id)? {
            Some(sid) => Ok(self.store.remove_source(sid)?.is_some()),
            None => Ok(false),
        }
    }

    /// Re-read a source: new/changed items are reindexed, vanished files removed.
    pub async fn sync_source(&self, id: i64) -> Result<SyncReport> {
        let info = self
            .store
            .source(id)?
            .ok_or_else(|| anyhow!("no such source {id}"))?;
        let mut rep = SyncReport::default();
        let tally = |r: Result<Ingest>, label: &str, rep: &mut SyncReport| match r {
            Ok(Ingest::Added) => rep.added += 1,
            Ok(Ingest::Updated) => rep.updated += 1,
            Ok(Ingest::Unchanged) => rep.unchanged += 1,
            Err(e) => rep.failed.push(format!("{label}: {e}")),
        };
        match info.kind.as_str() {
            "folder" => {
                let root = PathBuf::from(&info.uri);
                let files = readers::discover(&root, self.cfg.max_files);
                let mut live: BTreeSet<String> = BTreeSet::new();
                for f in files {
                    let rel = f
                        .strip_prefix(&root)
                        .unwrap_or(&f)
                        .to_string_lossy()
                        .to_string();
                    live.insert(rel.clone());
                    let r = match readers::read_file(&f) {
                        Ok(t) => self.ingest_text(id, &rel, &rel, &t).await,
                        Err(e) => Err(e),
                    };
                    tally(r, &rel, &mut rep);
                }
                for old in self.store.item_labels(id)? {
                    if !live.contains(&old) {
                        self.store.remove_item(id, &old)?;
                        rep.removed += 1;
                    }
                }
            }
            "doc" if !info.uri.starts_with("text:") => {
                let r = match readers::read_file(Path::new(&info.uri)) {
                    Ok(t) => self.ingest_text(id, &info.uri, &info.title, &t).await,
                    Err(e) => Err(e),
                };
                tally(r, &info.uri, &mut rep);
            }
            "url" => {
                let r = match readers::fetch_url(&info.uri, &self.cfg.doc_ingest_hosts).await {
                    Ok(t) => self.ingest_text(id, &info.uri, &info.title, &t).await,
                    Err(e) => Err(e),
                };
                tally(r, &info.uri, &mut rep);
            }
            _ => {}
        }
        self.store.touch_synced(id)?;
        Ok(rep)
    }

    /// Embed every chunk lacking a vector in the current embedding space. Returns the count.
    pub async fn reindex(&self) -> Result<usize> {
        let Some(e) = &self.embedder else {
            bail!("no embedder configured (knowledge.embedder = \"none\")")
        };
        let sig = e.sig();
        let mut n = 0;
        loop {
            let todo = self.store.chunks_needing_embedding(&sig, EMBED_BATCH)?;
            if todo.is_empty() {
                break;
            }
            let texts: Vec<String> = todo.iter().map(|t| t.1.clone()).collect();
            let vs = e.embed(&texts).await?;
            if vs.len() != todo.len() {
                bail!(
                    "embedder returned {} vectors for {} chunks",
                    vs.len(),
                    todo.len()
                );
            }
            for ((id, _), v) in todo.iter().zip(vs) {
                self.store.set_embedding(*id, &sig, &v)?;
                n += 1;
            }
        }
        Ok(n)
    }

    /// Hybrid search: FTS5 + graph + vector legs fused with RRF, near-duplicates collapsed.
    pub async fn search(&self, query: &str, limit: usize) -> Result<SearchOutcome> {
        let limit = limit.clamp(1, 50);
        let mut legs: Vec<(&'static str, Vec<i64>)> = Vec::new();
        let mut out = SearchOutcome::default();
        legs.push(("keyword", self.store.fts_leg(query, LEG_LIMIT)?));
        let g = self.store.graph_leg(query, LEG_LIMIT)?;
        if !g.is_empty() {
            out.graph_used = true;
            legs.push(("graph", g));
        }
        match &self.embedder {
            None => out.vector_note = Some("embeddings disabled".into()),
            Some(e) => match embed::embed_query(e.as_ref(), query).await {
                Ok(q) => {
                    let v = self.store.vector_leg(&e.sig(), &q, LEG_LIMIT, 0.1)?;
                    out.vector_used = true;
                    if !v.is_empty() {
                        legs.push(("vector", v));
                    }
                }
                Err(err) => out.vector_note = Some(format!("embedding model unavailable: {err}")),
            },
        }
        let mut score: HashMap<i64, (f64, Vec<&'static str>)> = HashMap::new();
        for (name, ids) in &legs {
            for (rank, id) in ids.iter().enumerate() {
                let e = score.entry(*id).or_default();
                e.0 += 1.0 / (RRF_K + rank as f64 + 1.0);
                e.1.push(name);
            }
        }
        let mut ranked: Vec<(i64, f64, Vec<&'static str>)> =
            score.into_iter().map(|(k, v)| (k, v.0, v.1)).collect();
        ranked.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        let ids: Vec<i64> = ranked.iter().map(|r| r.0).collect();
        let rows = self.store.hydrate(&ids)?;
        let mut kept: Vec<(BTreeSet<String>, Hit)> = Vec::new();
        for (id, s, l) in ranked {
            let Some(row) = rows.get(&id) else { continue };
            let toks: BTreeSet<String> = crate::store::tokens(&row.text).into_iter().collect();
            if kept.iter().any(|(k, _)| jaccard(k, &toks) >= DEDUP_JACCARD) {
                continue;
            }
            kept.push((
                toks,
                Hit {
                    row: row.clone(),
                    score: s,
                    legs: l,
                },
            ));
            if kept.len() >= limit {
                break;
            }
        }
        out.hits = kept.into_iter().map(|k| k.1).collect();
        Ok(out)
    }
}

fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    a.intersection(b).count() as f64 / a.union(b).count() as f64
}

/// Citation line for a hit: `**Source:**` document, `**File:**` folder file, `**Artifact:**`, `**Link:**`.
pub fn citation(r: &ChunkRow) -> String {
    match r.source_kind.as_str() {
        "folder" => format!(
            "**File:** {}/{}",
            r.source_uri.trim_end_matches('/'),
            r.item_label
        ),
        "artifact" => format!("**Artifact:** {} ({})", r.item_title, r.item_label),
        "url" => format!("**Link:** {}", r.source_uri),
        _ => format!("**Source:** {}", r.item_title),
    }
}

pub const NO_RESULTS: &str = "No relevant knowledge found.";

/// Render results for the agent / CLI, noting degraded quality.
pub fn format_results(o: &SearchOutcome) -> String {
    let note = if o.vector_used {
        ""
    } else {
        " (only keyword and graph results were used: the embedding model is unavailable)"
    };
    if o.hits.is_empty() {
        return if o.vector_used {
            NO_RESULTS.to_string()
        } else {
            format!("{NO_RESULTS}{note}")
        };
    }
    let mut s = format!("Found {} result(s){note}\n", o.hits.len());
    for (i, h) in o.hits.iter().enumerate() {
        let text: String = h.row.text.trim().chars().take(1500).collect();
        s.push_str(&format!("\n[{}] {}\n{}\n", i + 1, citation(&h.row), text));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;

    fn lib() -> Library {
        Library::with_parts(
            Store::open_memory().unwrap(),
            Some(Arc::new(HashEmbedder::default())),
            KnowledgeConfig::default(),
        )
        .unwrap()
    }

    struct Failing;
    #[async_trait]
    impl Embedder for Failing {
        fn sig(&self) -> String {
            "fail".into()
        }
        async fn embed(&self, _: &[String]) -> Result<Vec<Vec<f32>>> {
            Err(anyhow!("boom"))
        }
    }

    #[tokio::test]
    async fn ingest_search_fusion_and_citation() {
        let l = lib();
        l.add_text("Deploy guide", "To deploy the service run the pipeline. The `DeployRunner` uses Kubernetes for rollout.").await.unwrap();
        l.add_text("Cooking", "Boil the pasta for ten minutes and add salt.")
            .await
            .unwrap();
        let o = l.search("how do I deploy to Kubernetes", 5).await.unwrap();
        assert!(o.vector_used);
        let top = &o.hits[0];
        assert_eq!(top.row.item_title, "Deploy guide");
        assert!(top.legs.contains(&"keyword"));
        let txt = format_results(&o);
        assert!(txt.contains("**Source:** Deploy guide"), "{txt}");
        assert!(!txt.contains("pasta") || txt.find("Deploy").unwrap() < txt.find("pasta").unwrap());
    }

    #[tokio::test]
    async fn graph_leg_finds_by_entity_even_without_keyword_overlap() {
        let l = lib();
        l.add_text(
            "a",
            "The `SessionStore` persists transcripts to disk safely.",
        )
        .await
        .unwrap();
        let o = l.search("sessionstore", 5).await.unwrap();
        assert!(o.graph_used);
        assert_eq!(o.hits.len(), 1);
        assert!(o.hits[0].legs.contains(&"graph"));
    }

    #[tokio::test]
    async fn degrades_to_keyword_when_embedder_fails_or_off() {
        let l = Library::with_parts(
            Store::open_memory().unwrap(),
            Some(Arc::new(Failing)),
            KnowledgeConfig::default(),
        )
        .unwrap();
        l.add_text("doc", "alpha beta gamma delta").await.unwrap();
        assert_eq!(l.store.stats().unwrap().embedded, 0);
        let o = l.search("gamma", 3).await.unwrap();
        assert!(!o.vector_used && o.vector_note.as_deref().unwrap().contains("unavailable"));
        let t = format_results(&o);
        assert!(t.contains("only keyword and graph results"), "{t}");
        let none = l.search("zzzzqq", 3).await.unwrap();
        assert!(format_results(&none).starts_with(NO_RESULTS));
        assert!(format_results(&none).contains("keyword"));

        let off = Library::with_parts(
            Store::open_memory().unwrap(),
            None,
            KnowledgeConfig::default(),
        )
        .unwrap();
        off.add_text("d", "hello world").await.unwrap();
        assert_eq!(off.search("hello", 3).await.unwrap().hits.len(), 1);
        assert!(off.reindex().await.is_err());
    }

    #[tokio::test]
    async fn reindex_fills_missing_and_stale_vectors() {
        let l = Library::with_parts(
            Store::open_memory().unwrap(),
            Some(Arc::new(Failing)),
            KnowledgeConfig::default(),
        )
        .unwrap();
        l.add_text("doc", "one two three").await.unwrap();
        // swap in a working embedder over the same store
        let l2 = Library::with_parts(
            l.store,
            Some(Arc::new(HashEmbedder::default())),
            KnowledgeConfig::default(),
        )
        .unwrap();
        assert_eq!(l2.reindex().await.unwrap(), 1);
        assert_eq!(l2.reindex().await.unwrap(), 0);
        assert_eq!(l2.store.stats().unwrap().embedded, 1);
    }

    #[tokio::test]
    async fn duplicates_collapse() {
        let l = lib();
        let t = "identical passage about indexing and retrieval of knowledge for agents";
        l.add_text("one", t).await.unwrap();
        // different title/source but same text
        let sid = l.store.add_source("doc", "other", "two").unwrap();
        l.ingest_text(sid, "other", "two", t).await.unwrap();
        let o = l.search("indexing retrieval", 10).await.unwrap();
        assert_eq!(o.hits.len(), 1);
    }

    #[tokio::test]
    async fn folder_sync_update_remove_and_cascade() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.md"), "alpha unique wordone content").unwrap();
        std::fs::write(
            d.path().join("b.md"),
            "bravo unique wordtwo content with `BravoThing` and Charlie Delta",
        )
        .unwrap();
        let l = lib();
        let (sid, rep) = l.add_folder(d.path()).await.unwrap();
        assert_eq!((rep.added, rep.failed.len()), (2, 0));
        let o = l.search("wordtwo", 5).await.unwrap();
        assert!(
            citation(&o.hits[0].row).starts_with("**File:**")
                && citation(&o.hits[0].row).ends_with("b.md")
        );

        std::fs::write(d.path().join("a.md"), "alpha changed wordthree").unwrap();
        std::fs::remove_file(d.path().join("b.md")).unwrap();
        let rep = l.sync_source(sid).await.unwrap();
        assert_eq!((rep.updated, rep.removed, rep.unchanged), (1, 1, 0));
        assert!(l
            .search("wordtwo", 5)
            .await
            .unwrap()
            .hits
            .iter()
            .all(|h| !h.row.text.contains("wordtwo")));
        assert_eq!(l.search("wordthree", 5).await.unwrap().hits.len(), 1);
        assert_eq!(l.sync_source(sid).await.unwrap().unchanged, 1);

        let before = l.store.stats().unwrap();
        assert!(before.chunks >= 1);
        let (items, chunks) = l.store.remove_source(sid).unwrap().unwrap();
        assert_eq!((items, chunks), (1, 1));
        let s = l.store.stats().unwrap();
        assert_eq!(
            (s.sources, s.items, s.chunks, s.entities, s.edges, s.embedded),
            (0, 0, 0, 0, 0, 0)
        );
        assert!(l.search("wordthree", 5).await.unwrap().hits.is_empty());
        assert!(l.store.remove_source(sid).unwrap().is_none());
    }

    #[tokio::test]
    async fn artifact_and_url_citations() {
        let l = lib();
        assert_eq!(
            l.sync_artifact("art-1", "My Page", "artifact body with zebra")
                .await
                .unwrap(),
            Ingest::Added
        );
        assert_eq!(
            l.sync_artifact("art-1", "My Page", "artifact body with zebra")
                .await
                .unwrap(),
            Ingest::Unchanged
        );
        assert_eq!(
            l.sync_artifact("art-1", "My Page", "artifact body with giraffe")
                .await
                .unwrap(),
            Ingest::Updated
        );
        let o = l.search("giraffe", 3).await.unwrap();
        assert_eq!(citation(&o.hits[0].row), "**Artifact:** My Page (art-1)");
        assert!(l.search("zebra", 3).await.unwrap().hits.is_empty());
        assert!(l.remove_artifact("art-1").unwrap());
        assert!(!l.remove_artifact("art-1").unwrap());
        // URL requires an allow-listed host
        assert!(l.add_url("https://example.com/x").await.is_err());
    }

    #[test]
    fn config_from_toml() {
        let c = KnowledgeConfig::from_toml("backend='x'\n[knowledge]\nembedder='bedrock'\ndoc_ingest_hosts=['example.com']\nauto_ingest_artifacts=true\n");
        assert_eq!(c.embedder, "bedrock");
        assert!(c.auto_ingest_artifacts && c.doc_ingest_hosts == vec!["example.com"]);
        assert_eq!(KnowledgeConfig::from_toml("garbage ===").embedder, "local");
        assert!(KnowledgeConfig {
            embedder: "none".into(),
            ..Default::default()
        }
        .build_embedder()
        .is_none());
    }

    #[test]
    fn fts_query_is_injection_safe() {
        assert_eq!(
            store::fts_query("a\" OR NEAR(b) -x*"),
            Some("\"a\" OR \"or\" OR \"near\" OR \"b\" OR \"x\"".into())
        );
        assert_eq!(store::fts_query("  !! "), None);
    }
}
