//! Semantic recall over memory and lessons: a sidecar vector index (`<store>.vec.jsonl`) plus
//! reciprocal-rank fusion with the keyword ranking. Vectors never replace the keyword path; when
//! no embedder is configured, the provider errors, or the query is empty, recall is exactly the
//! keyword result.
use crate::embeddings::{cosine, decode_vec, encode_vec, Embedder};
use crate::store::lessons::{Lesson, LessonStore};
use crate::store::memory::{MemoryEntry, MemoryStore};
use crate::store::{atomic_write, read_jsonl, scope_applies, FileLock};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Reciprocal-rank-fusion constant.
pub const RRF_K: f32 = 60.0;
/// Most documents embedded by one recall (the rest wait for `memory reindex`).
const MAX_EMBED_PER_SYNC: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Row {
    id: String,
    provider: String,
    hash: String,
    v: String,
}

pub fn text_hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))[..16].to_string()
}

/// Sidecar path for a store file: `memory.jsonl` -> `memory.vec.jsonl`.
pub fn sidecar(store_file: &Path) -> PathBuf {
    let stem = store_file
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "store".into());
    store_file.with_file_name(format!("{stem}.vec.jsonl"))
}

#[derive(Debug, Clone)]
pub struct VecIndex {
    file: PathBuf,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct SyncReport {
    pub total: usize,
    pub reused: usize,
    pub embedded: usize,
    /// Items left without a vector (cap reached or the provider failed).
    pub pending: usize,
    pub error: Option<String>,
}

impl VecIndex {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }
    pub fn for_store(store_file: &Path) -> Self {
        Self::new(sidecar(store_file))
    }

    /// Bring the index in line with `items` (id, text): reuse current vectors, embed missing or
    /// stale ones (at most `max_embed`), drop vectors of ids no longer present. Returns vectors
    /// for every item that has one.
    pub fn sync(
        &self,
        items: &[(String, String)],
        emb: &dyn Embedder,
        max_embed: usize,
    ) -> (HashMap<String, Vec<f32>>, SyncReport) {
        let provider = emb.id();
        let rows: Vec<Row> = read_jsonl(&self.file).unwrap_or_default();
        let by_id: HashMap<&str, &Row> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
        let mut out: HashMap<String, Vec<f32>> = HashMap::new();
        let mut keep: Vec<Row> = vec![];
        let mut missing: Vec<(&String, &String, String)> = vec![];
        let mut rep = SyncReport {
            total: items.len(),
            ..Default::default()
        };
        for (id, text) in items {
            let h = text_hash(text);
            match by_id.get(id.as_str()) {
                Some(r) if r.provider == provider && r.hash == h => {
                    if let Some(v) = decode_vec(&r.v) {
                        out.insert(id.clone(), v);
                        keep.push((*r).clone());
                        rep.reused += 1;
                        continue;
                    }
                    missing.push((id, text, h));
                }
                _ => missing.push((id, text, h)),
            }
        }
        let todo = missing.len().min(max_embed);
        if todo > 0 {
            let texts: Vec<String> = missing[..todo].iter().map(|m| m.1.clone()).collect();
            match emb.embed_documents(&texts) {
                Ok(vs) if vs.len() == todo => {
                    for ((id, _, h), v) in missing[..todo].iter().zip(vs) {
                        keep.push(Row {
                            id: (*id).clone(),
                            provider: provider.clone(),
                            hash: h.clone(),
                            v: encode_vec(&v),
                        });
                        out.insert((*id).clone(), v);
                        rep.embedded += 1;
                    }
                }
                Ok(vs) => {
                    rep.error = Some(format!("expected {todo} vectors, got {}", vs.len()));
                }
                Err(e) => rep.error = Some(format!("{e:#}")),
            }
        }
        rep.pending = items.len() - out.len();
        // Persist only when something changed (new vectors or pruned ids).
        if rep.embedded > 0 || keep.len() != rows.len() {
            let _g = FileLock::acquire(&self.file);
            let mut text = String::new();
            for r in &keep {
                if let Ok(l) = serde_json::to_string(r) {
                    text.push_str(&l);
                    text.push('\n');
                }
            }
            if keep.is_empty() {
                let _ = std::fs::remove_file(&self.file);
            } else if let Err(e) = atomic_write(&self.file, text.as_bytes()) {
                tracing::warn!("vector index write failed: {e:#}");
            }
        }
        (out, rep)
    }
}

/// Document ids ranked by cosine similarity to `query` (above `min_score`).
pub fn rank_semantic(
    index: &VecIndex,
    emb: &dyn Embedder,
    query: &str,
    items: &[(String, String)],
    min_score: f32,
) -> Result<Vec<(String, f32)>> {
    let (vecs, rep) = index.sync(items, emb, MAX_EMBED_PER_SYNC);
    if vecs.is_empty() {
        if let Some(e) = rep.error {
            anyhow::bail!(e);
        }
        return Ok(vec![]);
    }
    let q = emb.embed_query(query)?;
    let mut scored: Vec<(String, f32)> = vecs
        .iter()
        .map(|(id, v)| (id.clone(), cosine(&q, v)))
        .filter(|(_, s)| *s >= min_score)
        .collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    Ok(scored)
}

/// Reciprocal-rank fusion of ranked id lists; ties keep the earlier list's order.
pub fn rrf(lists: &[Vec<String>]) -> Vec<String> {
    let mut score: HashMap<&str, f32> = HashMap::new();
    let mut order: Vec<&str> = vec![];
    for l in lists {
        for (rank, id) in l.iter().enumerate() {
            let e = score.entry(id.as_str()).or_insert_with(|| {
                order.push(id.as_str());
                0.0
            });
            *e += 1.0 / (RRF_K + rank as f32 + 1.0);
        }
    }
    let mut ids: Vec<(usize, &str)> = order.iter().cloned().enumerate().collect();
    ids.sort_by(|a, b| {
        score[b.1]
            .partial_cmp(&score[a.1])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    ids.into_iter().map(|x| x.1.to_string()).collect()
}

fn memory_text(e: &MemoryEntry) -> String {
    if e.tags.is_empty() {
        format!("{} {}", e.kind, e.text)
    } else {
        format!("{} {} {}", e.kind, e.text, e.tags.join(" "))
    }
}

/// Hybrid (keyword + vector, RRF-fused) memory recall for `cwd`.
pub fn recall_memory(
    store: &MemoryStore,
    emb: Option<&dyn Embedder>,
    query: &str,
    cwd: Option<&Path>,
    limit: usize,
    min_score: f32,
) -> Result<Vec<MemoryEntry>> {
    let kw = store.search(query, cwd, 200)?;
    let Some(emb) = emb.filter(|_| !query.trim().is_empty()) else {
        return Ok(kw.into_iter().take(limit).collect());
    };
    let all: Vec<MemoryEntry> = store
        .list()?
        .into_iter()
        .filter(|e| e.live_at(chrono::Utc::now()))
        .filter(|e| scope_applies(&e.repo_scope, cwd))
        .collect();
    let items: Vec<(String, String)> = all.iter().map(|e| (e.id.clone(), memory_text(e))).collect();
    let index = VecIndex::for_store(store.path());
    let sem = match rank_semantic(&index, emb, query, &items, min_score) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("semantic memory recall unavailable: {e:#}");
            return Ok(kw.into_iter().take(limit).collect());
        }
    };
    let by_id: HashMap<String, MemoryEntry> = all
        .into_iter()
        .chain(kw.iter().cloned())
        .map(|e| (e.id.clone(), e))
        .collect();
    let fused = rrf(&[
        kw.iter().map(|e| e.id.clone()).collect(),
        sem.into_iter().map(|x| x.0).collect(),
    ]);
    Ok(fused
        .into_iter()
        .filter_map(|id| by_id.get(&id).cloned())
        .take(limit)
        .collect())
}

/// Hybrid lesson recall: the keyword/repo ranking fused with semantic similarity.
pub fn recall_lessons(
    store: &LessonStore,
    emb: Option<&dyn Embedder>,
    cwd: &Path,
    query: &str,
    limit: usize,
    min_score: f32,
) -> Result<Vec<Lesson>> {
    let base = store.relevant(cwd, query, usize::MAX)?;
    let Some(emb) = emb.filter(|_| !query.trim().is_empty()) else {
        return Ok(base.into_iter().take(limit).collect());
    };
    let items: Vec<(String, String)> = base
        .iter()
        .map(|l| (l.id.clone(), l.text.clone()))
        .collect();
    let index = VecIndex::for_store(store.path());
    let sem = match rank_semantic(&index, emb, query, &items, min_score) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("semantic lesson recall unavailable: {e:#}");
            return Ok(base.into_iter().take(limit).collect());
        }
    };
    let fused = rrf(&[
        base.iter().map(|l| l.id.clone()).collect(),
        sem.into_iter().map(|x| x.0).collect(),
    ]);
    let by_id: HashMap<String, Lesson> = base.into_iter().map(|l| (l.id.clone(), l)).collect();
    Ok(fused
        .into_iter()
        .filter_map(|id| by_id.get(&id).cloned())
        .take(limit)
        .collect())
}

/// Semantic-only listing with scores (the `memory semantic` command), no keyword fusion.
pub fn semantic_memory(
    store: &MemoryStore,
    emb: &dyn Embedder,
    query: &str,
    cwd: Option<&Path>,
    limit: usize,
    min_score: f32,
) -> Result<Vec<(MemoryEntry, f32)>> {
    let all: Vec<MemoryEntry> = store
        .list()?
        .into_iter()
        .filter(|e| e.live_at(chrono::Utc::now()))
        .filter(|e| scope_applies(&e.repo_scope, cwd))
        .collect();
    let items: Vec<(String, String)> = all.iter().map(|e| (e.id.clone(), memory_text(e))).collect();
    let r = rank_semantic(
        &VecIndex::for_store(store.path()),
        emb,
        query,
        &items,
        min_score,
    )?;
    let by_id: HashMap<String, MemoryEntry> = all.into_iter().map(|e| (e.id.clone(), e)).collect();
    Ok(r.into_iter()
        .filter_map(|(id, s)| by_id.get(&id).cloned().map(|e| (e, s)))
        .take(limit)
        .collect())
}

/// Re-embed every memory entry and lesson (no per-call cap). Returns the two reports.
pub fn reindex(
    mem: &MemoryStore,
    les: &LessonStore,
    emb: &dyn Embedder,
) -> Result<(SyncReport, SyncReport)> {
    let m: Vec<(String, String)> = mem
        .list()?
        .iter()
        .map(|e| (e.id.clone(), memory_text(e)))
        .collect();
    let l: Vec<(String, String)> = les
        .list()?
        .iter()
        .map(|x| (x.id.clone(), x.text.clone()))
        .collect();
    let (_, mr) = VecIndex::for_store(mem.path()).sync(&m, emb, usize::MAX);
    let (_, lr) = VecIndex::for_store(les.path()).sync(&l, emb, usize::MAX);
    Ok((mr, lr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embeddings::HashEmbedder;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting(HashEmbedder, AtomicUsize);
    impl Embedder for Counting {
        fn id(&self) -> String {
            self.0.id()
        }
        fn embed_documents(&self, t: &[String]) -> Result<Vec<Vec<f32>>> {
            self.1.fetch_add(t.len(), Ordering::SeqCst);
            self.0.embed_documents(t)
        }
    }
    struct Failing;
    impl Embedder for Failing {
        fn id(&self) -> String {
            "fail".into()
        }
        fn embed_documents(&self, _: &[String]) -> Result<Vec<Vec<f32>>> {
            anyhow::bail!("boom")
        }
    }

    #[test]
    fn rrf_orders_by_combined_rank() {
        let r = rrf(&[
            vec!["a".into(), "b".into(), "c".into()],
            vec!["c".into(), "b".into()],
        ]);
        assert_eq!(r, vec!["c", "b", "a"]);
    }

    #[test]
    fn semantic_finds_morphological_neighbour_keyword_misses() {
        let d = tempfile::tempdir().unwrap();
        let m = MemoryStore::new(d.path());
        m.add(
            "fact",
            "Deployment pipelines use terraform modules",
            vec![],
            None,
        )
        .unwrap();
        m.add("fact", "unrelated banana bread", vec![], None)
            .unwrap();
        let e = HashEmbedder::new(256);
        let r = recall_memory(&m, Some(&e), "deploying pipeline", None, 5, 0.2).unwrap();
        assert!(r.iter().any(|e| e.text.contains("terraform")), "{r:?}");
        assert!(r.iter().all(|e| !e.text.contains("banana")), "{r:?}");
        let s = semantic_memory(&m, &e, "deploying pipeline", None, 5, 0.2).unwrap();
        assert_eq!(s.len(), 1);
        assert!(s[0].1 > 0.2);
    }

    #[test]
    fn index_reuses_prunes_and_reembeds_on_change() {
        let d = tempfile::tempdir().unwrap();
        let m = MemoryStore::new(d.path());
        let a = m.add("fact", "alpha one", vec![], None).unwrap();
        m.add("fact", "beta two", vec![], None).unwrap();
        let c = Counting(HashEmbedder::new(64), AtomicUsize::new(0));
        let idx = VecIndex::for_store(m.path());
        let items = |m: &MemoryStore| -> Vec<(String, String)> {
            m.list()
                .unwrap()
                .iter()
                .map(|e| (e.id.clone(), e.text.clone()))
                .collect()
        };
        let (_, r) = idx.sync(&items(&m), &c, 100);
        assert_eq!((r.embedded, r.reused), (2, 0));
        let (_, r) = idx.sync(&items(&m), &c, 100);
        assert_eq!((r.embedded, r.reused), (0, 2));
        assert_eq!(c.1.load(Ordering::SeqCst), 2);
        m.remove(&a.id).unwrap();
        let (v, _) = idx.sync(&items(&m), &c, 100);
        assert_eq!(v.len(), 1);
        assert_eq!(read_jsonl::<serde_json::Value>(&idx.file).unwrap().len(), 1);
        // a different provider id invalidates stored vectors
        let other = Counting(HashEmbedder::new(32), AtomicUsize::new(0));
        let (_, r) = idx.sync(&items(&m), &other, 100);
        assert_eq!(r.embedded, 1);
        // the per-call cap leaves the rest pending
        m.add("fact", "gamma", vec![], None).unwrap();
        m.add("fact", "delta", vec![], None).unwrap();
        let (_, r) = idx.sync(&items(&m), &other, 1);
        assert_eq!((r.embedded, r.pending), (1, 1));
    }

    #[test]
    fn falls_back_to_keyword_on_provider_failure_or_empty_query() {
        let d = tempfile::tempdir().unwrap();
        let m = MemoryStore::new(d.path());
        m.add("fact", "uses terraform", vec![], None).unwrap();
        let r = recall_memory(&m, Some(&Failing), "terraform", None, 5, 0.2).unwrap();
        assert_eq!(r.len(), 1);
        let e = HashEmbedder::new(64);
        assert_eq!(
            recall_memory(&m, Some(&e), "", None, 5, 0.2).unwrap().len(),
            1
        );
        assert_eq!(
            recall_memory(&m, None, "terraform", None, 5, 0.2)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn lessons_semantic_boost_and_reindex() {
        let d = tempfile::tempdir().unwrap();
        let l = LessonStore::new(d.path().join("l.jsonl"));
        l.add("Always run formatter before committing", None)
            .unwrap();
        l.add("Prefer small pull requests", None).unwrap();
        let e = HashEmbedder::new(256);
        let r =
            recall_lessons(&l, Some(&e), Path::new("/x"), "formatting commits", 1, 0.2).unwrap();
        assert!(r[0].text.contains("formatter"), "{r:?}");
        let mem = MemoryStore::new(d.path().join("mem"));
        mem.add("fact", "x y z", vec![], None).unwrap();
        let (mr, lr) = reindex(&mem, &l, &e).unwrap();
        assert_eq!((mr.total, lr.total), (1, 2));
        assert!(sidecar(l.path()).ends_with("l.vec.jsonl"));
    }
}
