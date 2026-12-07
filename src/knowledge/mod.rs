//! Knowledge library: documents/folders/pages/artifacts chunked, indexed in SQLite (FTS5 + entity
//! graph + embeddings) and searched with reciprocal rank fusion. Degrades FULL -> KEYWORD+GRAPH ->
//! KEYWORD ONLY, saying so in results.
use anyhow::{anyhow, bail, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod bedrock_kb;
pub mod chunker;
pub mod cmd;
pub mod embed;
pub mod formats;
pub mod graph;
pub mod ignore;
pub mod readers;
pub mod store;
pub mod watcher;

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
    /// Model for LLM entity/relation extraction (unset = regex extraction only).
    pub extraction_model: Option<String>,
    /// Reasoning effort for the extraction model.
    pub extraction_effort: String,
    /// Concurrent extraction calls.
    pub extraction_pool_size: usize,
    /// Gateway folder re-sync interval (seconds).
    pub sync_interval_secs: u64,
    /// A duplicate sweep runs every N-th sync sweep.
    pub dedup_every_n_sweeps: u64,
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
            extraction_model: None,
            extraction_effort: "high".into(),
            extraction_pool_size: 3,
            sync_interval_secs: 300,
            dedup_every_n_sweeps: 12,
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
                    // A bad model must fail loudly (reindex errors, search notes it), never
                    // silently swap the vector space for local hash vectors.
                    Err(e) => Some(Arc::new(embed::BrokenEmbedder::new(
                        &self.embed_model,
                        format!("{e:#}"),
                    ))),
                }
            }
            _ => Some(Arc::new(HashEmbedder::default())),
        }
    }
}

/// Per-source folder properties stored as JSON in `sources.props`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FolderProps {
    pub ignore_patterns: Vec<String>,
    pub include_extensions: Option<Vec<String>>,
    pub namespace: Option<String>,
}

impl FolderProps {
    pub fn is_empty(&self) -> bool {
        self.ignore_patterns.is_empty()
            && self.include_extensions.is_none()
            && self.namespace.is_none()
    }
    pub fn to_json(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        if !self.ignore_patterns.is_empty() {
            m.insert(
                "ignore_patterns".into(),
                self.ignore_patterns.clone().into(),
            );
        }
        if let Some(e) = &self.include_extensions {
            m.insert("include_extensions".into(), e.clone().into());
        }
        if let Some(n) = &self.namespace {
            m.insert("namespace".into(), n.clone().into());
        }
        m.into()
    }
    /// Tolerant: anything malformed degrades to "no extra entries".
    pub fn from_json(v: &serde_json::Value) -> Self {
        let strs = |k: &str| -> Option<Vec<String>> {
            v.get(k).and_then(|x| x.as_array()).map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
        };
        Self {
            ignore_patterns: strs("ignore_patterns").unwrap_or_default(),
            include_extensions: strs("include_extensions").filter(|e| !e.is_empty()),
            namespace: v
                .get("namespace")
                .and_then(|n| n.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        }
    }
    pub fn walk_opts(&self) -> readers::WalkOpts {
        readers::WalkOpts {
            ignore_patterns: self.ignore_patterns.clone(),
            include_extensions: self.include_extensions.clone(),
        }
    }
}

pub struct Library {
    pub store: Store,
    embedder: Option<Arc<dyn Embedder>>,
    extractor: Arc<dyn Extractor>,
    llm: Option<Arc<graph::LlmExtractor>>,
    pub cfg: KnowledgeConfig,
    /// Endpoint/credential override for Bedrock Knowledge Base retrieval (tests).
    pub kb_remote: bedrock_kb::Remote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ingest {
    Added,
    Updated,
    Unchanged,
    /// Same whole-text hash already indexed in another source: nothing stored.
    Duplicate,
}

#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub deduped: usize,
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
    /// One line per Bedrock Knowledge Base that was unreachable and dropped.
    pub remote_notes: Vec<String>,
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
            llm: None,
            cfg,
            kb_remote: Default::default(),
        })
    }
    /// Override the Bedrock Knowledge Base endpoint and credentials.
    pub fn with_kb_remote(mut self, r: bedrock_kb::Remote) -> Self {
        self.kb_remote = r;
        self
    }
    /// Register a Bedrock Knowledge Base source (no local items; queried live at search time).
    pub fn add_bedrock_kb(&self, ids: &str, region: &str, profile: Option<&str>) -> Result<i64> {
        let ids = bedrock_kb::normalize_ids(ids)?;
        let region = region.trim();
        if region.is_empty()
            || !region
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            bail!("a region such as us-east-1 is required");
        }
        let uri = bedrock_kb::canonical_uri(region, &ids);
        let sid = self.store.add_source(
            bedrock_kb::KIND,
            &uri,
            &format!("Bedrock KB {}", ids.join(",")),
        )?;
        let mut props = serde_json::json!({"kb_ids": ids.join(","), "region": region});
        if let Some(p) = profile.filter(|p| !p.trim().is_empty()) {
            props["profile"] = serde_json::json!(p.trim());
        }
        self.store.set_source_props(sid, &props)?;
        self.store.touch_synced(sid)?;
        Ok(sid)
    }

    /// Live passages from every registered knowledge base, best score first, plus a note for each
    /// one that could not be reached.
    async fn remote_leg(&self, query: &str, n: usize) -> (Vec<bedrock_kb::Passage>, Vec<String>) {
        let mut out = vec![];
        let mut notes = vec![];
        let Ok(sources) = self.store.list_sources() else {
            return (out, notes);
        };
        for s in sources.into_iter().filter(|s| s.kind == bedrock_kb::KIND) {
            let Some((region, ids)) = bedrock_kb::parse_uri(&s.uri) else {
                continue;
            };
            let profile = self
                .store
                .source_props(s.id)
                .ok()
                .and_then(|p| p.get("profile").and_then(|x| x.as_str()).map(String::from));
            for id in ids {
                match self
                    .kb_remote
                    .retrieve(&region, profile.as_deref(), &id, query, n)
                    .await
                {
                    Ok(p) => out.extend(p),
                    Err(e) => notes.push(format!(
                        "knowledge base {id} skipped: {}",
                        format!("{e:#}").chars().take(160).collect::<String>()
                    )),
                }
            }
        }
        out.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        (out, notes)
    }
    /// Use an LLM for entity/relation extraction (pool size and model from the config). A failing
    /// chunk falls back to regex extraction and is queued for [`Library::backfill_extractions`].
    pub fn with_llm(mut self, completer: Arc<dyn crate::optimizer::Completer>) -> Self {
        self.llm = Some(Arc::new(graph::LlmExtractor::new(
            completer,
            self.cfg.extraction_model.clone(),
            self.cfg.extraction_pool_size,
        )));
        self
    }
    pub fn has_llm(&self) -> bool {
        self.llm.is_some()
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
        if prior.is_none() && self.store.duplicate_elsewhere(source_id, &hash)?.is_some() {
            return Ok(Ingest::Duplicate);
        }
        let pieces = chunker::chunks_for(text);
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
        // Extraction: LLM (pooled) when configured, regex fallback per failing chunk.
        let extracted: Vec<(graph::Extraction, bool)> = match &self.llm {
            Some(l) => {
                let l = l.clone();
                futures::future::join_all(pieces.iter().map(|t| {
                    let l = l.clone();
                    async move {
                        match l.extract(t).await {
                            Ok(x) => (x, false),
                            Err(_) => (graph::extract_local(t), true),
                        }
                    }
                }))
                .await
            }
            None => pieces
                .iter()
                .map(|t| (self.extractor.extract(t), false))
                .collect(),
        };
        let prepared: Vec<PreparedChunk> = pieces
            .into_iter()
            .zip(vectors)
            .zip(extracted)
            .map(|((t, v), (x, pending))| PreparedChunk {
                pending_extraction: pending,
                extraction: x,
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
        self.add_folder_with(path, FolderProps::default()).await
    }

    /// Add a folder with per-source properties (ignore patterns, extension filter, namespace).
    pub async fn add_folder_with(
        &self,
        path: &Path,
        props: FolderProps,
    ) -> Result<(i64, SyncReport)> {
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
        if !props.is_empty() {
            self.store.set_source_props(sid, &props.to_json())?;
        }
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
            Ok(Ingest::Duplicate) => rep.deduped += 1,
            Err(e) => rep.failed.push(format!("{label}: {e}")),
        };
        match info.kind.as_str() {
            "folder" => {
                let root = PathBuf::from(&info.uri);
                let props = FolderProps::from_json(&self.store.source_props(id)?);
                let w = readers::walk(&root, self.cfg.max_files, &props.walk_opts());
                let allowed: BTreeSet<PathBuf> = w
                    .files
                    .iter()
                    .filter_map(|f| std::fs::canonicalize(f).ok())
                    .collect();
                for f in &w.files {
                    let rel = f
                        .strip_prefix(&root)
                        .unwrap_or(f)
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().to_string())
                        .collect::<Vec<_>>()
                        .join("/");
                    let md = std::fs::metadata(f).ok();
                    let mtime_ns = md
                        .as_ref()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos() as i64)
                        .unwrap_or(0);
                    let size = md.as_ref().map(|m| m.len() as i64).unwrap_or(0);
                    let prior = self.store.file_state(id, &rel)?;
                    if let Some(p) = &prior {
                        let adoc = matches!(
                            f.extension().and_then(|e| e.to_str()),
                            Some("adoc" | "asciidoc")
                        );
                        if p.mtime_ns == mtime_ns && p.size == size && p.status != "failed" && !adoc
                        {
                            rep.unchanged += 1;
                            continue;
                        }
                    }
                    let mut st = store::FileState {
                        mtime_ns,
                        size,
                        sha: String::new(),
                        status: "failed".into(),
                        error: None,
                    };
                    match readers::read_document(f, Some(&allowed)) {
                        Ok(doc) => {
                            st.sha = sha(&doc.text);
                            if doc.meta["format"] == "error" {
                                st.error = Some(doc.text.clone());
                            }
                            let r = self.ingest_text(id, &rel, &rel, &doc.text).await;
                            st.status = match &r {
                                Ok(Ingest::Duplicate) => "deduped",
                                Ok(_) if doc.text.trim().is_empty() => "skipped",
                                Ok(_) => "done",
                                Err(_) => "failed",
                            }
                            .into();
                            if let Err(e) = &r {
                                st.error = Some(e.to_string());
                            }
                            tally(r, &rel, &mut rep);
                        }
                        Err(e) => {
                            st.error = Some(e.to_string());
                            tally(Err(e), &rel, &mut rep);
                        }
                    }
                    self.store.set_file_state(id, &rel, &st)?;
                }
                // Deletion uses the full pre-cap set; files the walk could not see, and files
                // only the per-source patterns exclude, are never treated as deleted.
                let protected = |label: &str| {
                    w.all.contains(label)
                        || w.pattern_ignored.contains(label)
                        || w.unlisted.iter().any(|u| {
                            label == u
                                || label.starts_with(&format!("{}/", u.trim_end_matches('/')))
                        })
                };
                for old in self.store.item_labels(id)? {
                    if !protected(&old) {
                        self.store.remove_item(id, &old)?;
                        self.store.drop_file_state(id, &old)?;
                        rep.removed += 1;
                    }
                }
                for old in self.store.file_state_rels(id)? {
                    if !protected(&old) {
                        self.store.drop_file_state(id, &old)?;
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

    /// Redo extraction with the LLM for chunks stored with fallback extraction. Returns how many
    /// were upgraded; chunks that fail again stay queued.
    pub async fn backfill_extractions(&self, max: usize) -> Result<usize> {
        let Some(l) = &self.llm else { return Ok(0) };
        let mut done = 0;
        let todo = self.store.chunks_pending_extraction(max)?;
        let results = futures::future::join_all(todo.iter().map(|(id, t)| {
            let l = l.clone();
            async move { (*id, l.extract(t).await) }
        }))
        .await;
        for (id, r) in results {
            if let Ok(x) = r {
                self.store.set_chunk_extraction(id, &x)?;
                done += 1;
            }
        }
        Ok(done)
    }

    /// Collapse exact (same whole-text hash) and near (Jaccard >= 0.9) duplicate items across
    /// sources into one stored copy that remembers every location. Returns items folded.
    pub fn dedup_sweep(&self) -> Result<usize> {
        let rows = self.store.items_for_dedup(2000)?;
        let mut kept: Vec<(i64, i64, String, BTreeSet<String>)> = Vec::new(); // id, source, hash, tokens
        let mut folded = 0;
        for (id, source, _label, hash, text) in rows {
            let toks: BTreeSet<String> = crate::store::tokens(&text).into_iter().collect();
            let target = kept.iter().find(|(_, ks, kh, kt)| {
                *ks != source && (*kh == hash || jaccard(kt, &toks) >= DEDUP_JACCARD)
            });
            match target {
                Some((kid, ..)) => {
                    self.store.merge_item(*kid, id)?;
                    folded += 1;
                }
                None => kept.push((id, source, hash, toks)),
            }
        }
        Ok(folded)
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
        // Remote leg: live Bedrock Knowledge Base passages get synthetic negative ids.
        let (passages, kb_notes) = self.remote_leg(query, limit).await;
        out.remote_notes = kb_notes;
        let mut remote_rows: HashMap<i64, ChunkRow> = HashMap::new();
        if !passages.is_empty() {
            let mut ids = vec![];
            for (i, p) in passages.iter().enumerate() {
                let id = -(i as i64) - 1;
                remote_rows.insert(
                    id,
                    ChunkRow {
                        id,
                        text: p.text.clone(),
                        item_label: p.location.clone().unwrap_or_default(),
                        item_title: p
                            .location
                            .clone()
                            .unwrap_or_else(|| format!("Bedrock KB {}", p.kb_id)),
                        source_kind: bedrock_kb::KIND.into(),
                        source_uri: p.location.clone().unwrap_or_default(),
                        source_id: 0,
                    },
                );
                ids.push(id);
            }
            legs.push(("bedrock_kb", ids));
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
        let mut rows = self.store.hydrate(&ids)?;
        rows.extend(remote_rows);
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
        "bedrock_kb" if !r.source_uri.is_empty() => format!("**Link:** {}", r.source_uri),
        "bedrock_kb" => format!("**Source:** {}", r.item_title),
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
    let kb_note: String = o
        .remote_notes
        .iter()
        .map(|n| format!("\nNote: {n}"))
        .collect();
    if o.hits.is_empty() {
        return if o.vector_used {
            format!("{NO_RESULTS}{kb_note}")
        } else {
            format!("{NO_RESULTS}{note}{kb_note}")
        };
    }
    let mut s = format!("Found {} result(s){note}{kb_note}\n", o.hits.len());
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

    fn w(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[tokio::test]
    async fn folder_rules_ignore_file_lockfiles_and_state() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        w(r, "keep.md", "keep alpha content");
        w(r, ".dotdir/x.md", "hidden dir");
        w(r, "package-lock.json", "{\"lock\": 1}");
        w(r, "Cargo.lock", "lock");
        w(r, "._junk.md", "junk");
        w(r, "gen/out.md", "generated content here");
        w(r, "notes.txt", "notes bravo content");
        w(r, ".kiroignore", "gen/\n*.txt\n");
        let l = lib();
        let (sid, rep) = l.add_folder(r).await.unwrap();
        assert_eq!(rep.added, 1, "{rep:?}");
        assert_eq!(l.store.item_labels(sid).unwrap(), vec!["keep.md"]);
        // .dtignore takes priority over .kiroignore
        w(r, ".dtignore", "keep.md\n");
        let rep = l.sync_source(sid).await.unwrap();
        assert_eq!(rep.removed, 1);
        // .kiroignore no longer applies once .dtignore exists, so the others come in.
        assert_eq!(rep.added, 2);
        assert!(!l
            .store
            .item_labels(sid)
            .unwrap()
            .contains(&"keep.md".to_string()));
        assert!(l.store.file_state(sid, "keep.md").unwrap().is_none());
    }

    #[tokio::test]
    async fn per_source_patterns_keep_rows_and_unchanged_skip_reads() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        w(r, "a.md", "alpha alpha");
        w(r, "b.txt", "bravo bravo");
        w(r, "sub/c.md", "charlie charlie");
        let l = lib();
        let (sid, rep) = l
            .add_folder_with(
                r,
                FolderProps {
                    include_extensions: Some(vec!["md".into()]),
                    namespace: Some("docs".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(rep.added, 2);
        assert_eq!(l.store.source_props(sid).unwrap()["namespace"], "docs");
        let st = l.store.file_state(sid, "a.md").unwrap().unwrap();
        assert_eq!(st.status, "done");
        // unchanged files are not re-read: the mtime/size match short-circuits
        assert_eq!(l.sync_source(sid).await.unwrap().unchanged, 2);
        // editing ignore_patterns never removes indexed content
        let mut props = FolderProps::from_json(&l.store.source_props(sid).unwrap());
        props.ignore_patterns = vec!["sub/*".into()];
        l.store.set_source_props(sid, &props.to_json()).unwrap();
        let rep = l.sync_source(sid).await.unwrap();
        assert_eq!(rep.removed, 0);
        assert_eq!(l.store.item_labels(sid).unwrap().len(), 2);
        // deleting the file does remove it
        std::fs::remove_file(r.join("sub/c.md")).unwrap();
        assert_eq!(l.sync_source(sid).await.unwrap().removed, 1);
    }

    #[tokio::test]
    async fn duplicate_gate_and_office_files() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        w(r, "one.md", "the same words in both places");
        let l = lib();
        let (s1, _) = l.add_folder(r).await.unwrap();
        let d2 = tempfile::tempdir().unwrap();
        w(d2.path(), "copy.md", "the same words in both places");
        let doc = formats::fixtures::zip_of(&[(
            "ppt/slides/slide1.xml",
            "<p:sld xmlns:p=\"p\" xmlns:a=\"a\"><a:p><a:r><a:t>quarterly roadmap</a:t></a:r></a:p></p:sld>",
        )]);
        std::fs::write(d2.path().join("deck.pptx"), doc).unwrap();
        std::fs::write(d2.path().join("broken.docx"), b"not a zip").unwrap();
        let (s2, rep) = l.add_folder(d2.path()).await.unwrap();
        assert_eq!(rep.deduped, 1, "{rep:?}");
        assert!(l
            .store
            .file_state(s2, "copy.md")
            .unwrap()
            .is_some_and(|s| s.status == "deduped"));
        assert_ne!(s1, s2);
        let o = l.search("quarterly roadmap", 3).await.unwrap();
        assert!(o.hits[0].row.text.contains("## Slide 1"));
        // an unreadable binary is indexed as a format:error note, not a failure or panic
        assert_eq!(rep.failed.len(), 0, "{rep:?}");
        assert_eq!(
            l.store
                .file_state(s2, "broken.docx")
                .unwrap()
                .unwrap()
                .status,
            "done"
        );
    }

    #[test]
    fn walk_reports_unreadable_and_sensitive() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        w(r, ".env", "SECRET=1");
        w(r, ".notes.md", "dotfile is selected like KiroCrew");
        w(r, "a.md", "a");
        let wk = readers::walk(r, 10, &readers::WalkOpts::default());
        assert!(
            wk.all.contains("a.md") && wk.all.contains(".notes.md") && !wk.all.contains(".env")
        );
        assert!(readers::default_ignored("THUMBS.DB") && readers::default_ignored("Yarn.lock"));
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

    #[tokio::test]
    async fn invalid_bedrock_embed_model_fails_loudly_not_to_local_hash() {
        let cfg = KnowledgeConfig {
            embedder: "bedrock".into(),
            embed_model: "nonexistent.model".into(),
            ..Default::default()
        };
        let e = cfg.build_embedder().unwrap();
        assert!(!e.sig().starts_with("local-hash"), "{}", e.sig());
        let err = e.embed(&["x".to_string()]).await.unwrap_err().to_string();
        assert!(err.contains("unsupported embedding model"), "{err}");
    }

    #[test]
    fn fts_query_is_injection_safe() {
        assert_eq!(
            store::fts_query("a\" OR NEAR(b) -x*"),
            Some("\"a\" OR \"or\" OR \"near\" OR \"b\" OR \"x\"".into())
        );
        assert_eq!(store::fts_query("  !! "), None);
    }

    #[tokio::test]
    async fn bedrock_kb_leg_fuses_with_local_hits_and_tolerates_failure() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            while let Ok((mut s, _)) = listener.accept() {
                let mut b = vec![0u8; 8192];
                let _ = s.read(&mut b);
                let body = r#"{"retrievalResults":[{"content":{"text":"remote runbook about kubernetes pods"},"location":{"s3Location":{"uri":"s3://kb/runbook.md"}},"score":0.8}]}"#;
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let l = lib().with_kb_remote(bedrock_kb::Remote {
            endpoint: Some(format!("http://127.0.0.1:{port}")),
            auth: Some(crate::backend::bedrock::creds::Auth::Bearer("t".into())),
        });
        l.add_text("local", "kubernetes pods restart policy notes")
            .await
            .unwrap();
        let sid = l.add_bedrock_kb("ABCDEFGHIJ", "us-east-1", None).unwrap();
        assert_eq!(l.store.source(sid).unwrap().unwrap().kind, "bedrock_kb");
        assert!(l.add_bedrock_kb("nope", "us-east-1", None).is_err());
        let o = l.search("kubernetes pods", 5).await.unwrap();
        assert!(
            o.hits.iter().any(|h| h.legs.contains(&"bedrock_kb")),
            "{o:?}"
        );
        assert!(o.hits.iter().any(|h| !h.legs.contains(&"bedrock_kb")));
        let t = format_results(&o);
        assert!(t.contains("**Link:** s3://kb/runbook.md"), "{t}");
        // sync is a no-op for a remote source; stats list it at zero
        l.sync_source(sid).await.unwrap();
        let agg = l.store.aggregate_stats().unwrap();
        assert!(agg
            .per_source
            .iter()
            .any(|p| p.id == Some(sid) && p.items == 0));
        // unreachable KB: local results survive, one note names the skipped KB
        let dead = lib().with_kb_remote(bedrock_kb::Remote {
            endpoint: Some("http://127.0.0.1:1".into()),
            auth: Some(crate::backend::bedrock::creds::Auth::Bearer("t".into())),
        });
        dead.add_text("local", "kubernetes pods restart policy notes")
            .await
            .unwrap();
        dead.add_bedrock_kb("ABCDEFGHIJ", "us-east-1", None)
            .unwrap();
        let o = dead.search("kubernetes pods", 5).await.unwrap();
        assert_eq!(o.hits.len(), 1);
        assert!(format_results(&o).contains("knowledge base ABCDEFGHIJ skipped"));
    }
}
