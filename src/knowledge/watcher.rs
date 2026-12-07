//! Gateway knowledge watcher: re-syncs every folder source on `knowledge.sync_interval_secs`
//! (default 300), runs an LLM-extraction backfill, and every `knowledge.dedup_every_n_sweeps`-th
//! sweep (default 12) collapses duplicates across sources.
use super::Library;
use anyhow::Result;
use std::time::Duration;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct SweepReport {
    pub sources: usize,
    pub changed: usize,
    pub failed: usize,
    pub backfilled: usize,
    pub deduped: Option<usize>,
}

/// The default library, with LLM extraction attached when `knowledge.extraction_model` is set.
pub fn library_for(engine: &crate::engine::Engine) -> Result<Library> {
    let lib = Library::open_default()?;
    if lib.cfg.extraction_model.is_none() {
        return Ok(lib);
    }
    Ok(
        lib.with_llm(std::sync::Arc::new(crate::decide_hooks::OwnedCompleter {
            engine: engine.clone(),
            backend: engine.config().backend.clone(),
            cwd: std::env::current_dir().unwrap_or_else(|_| ".".into()),
        })),
    )
}

/// One sweep over every folder source. `sweep_no` is 1-based; the dedup pass runs when
/// `sweep_no % dedup_every_n_sweeps == 0`.
pub async fn sweep_once(lib: &Library, sweep_no: u64) -> Result<SweepReport> {
    let mut rep = SweepReport::default();
    for s in lib.store.list_sources()? {
        if s.kind != "folder" {
            continue;
        }
        rep.sources += 1;
        match lib.sync_source(s.id).await {
            Ok(r) => {
                rep.changed += r.added + r.updated + r.removed;
                rep.failed += r.failed.len();
            }
            Err(_) => rep.failed += 1,
        }
    }
    rep.backfilled = lib.backfill_extractions(64).await.unwrap_or(0);
    let n = lib.cfg.dedup_every_n_sweeps.max(1);
    if sweep_no.is_multiple_of(n) {
        rep.deduped = Some(lib.dedup_sweep()?);
    }
    Ok(rep)
}

/// Run until `stop` flips. The first sweep waits one interval so gateway start-up stays quiet.
pub async fn run_loop(
    open: impl Fn() -> Result<Library> + Send + 'static,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut n = 0u64;
    loop {
        let secs = super::KnowledgeConfig::load().sync_interval_secs.max(5);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
            _ = stop.changed() => { if *stop.borrow() { return; } }
        }
        if *stop.borrow() {
            return;
        }
        n += 1;
        match open() {
            Ok(lib) => {
                if let Err(e) = sweep_once(&lib, n).await {
                    tracing::warn!("knowledge sweep failed: {e:#}");
                }
            }
            Err(e) => tracing::warn!("knowledge library unavailable: {e:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::{embed::HashEmbedder, store::Store, KnowledgeConfig};
    use crate::optimizer::Completer;
    use async_trait::async_trait;
    use std::sync::Arc;

    fn lib(cfg: KnowledgeConfig) -> Library {
        Library::with_parts(
            Store::open_memory().unwrap(),
            Some(Arc::new(HashEmbedder::default())),
            cfg,
        )
        .unwrap()
    }

    struct Fake {
        fail_first: std::sync::atomic::AtomicBool,
    }
    #[async_trait]
    impl Completer for Fake {
        async fn complete(&self, _s: &str, p: &str, _m: Option<String>) -> Result<String> {
            if self
                .fail_first
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                anyhow::bail!("model unavailable");
            }
            let _ = p;
            Ok(r#"{"entities":[{"name":"Kubernetes","kind":"system"},{"name":"Rollout Service","kind":"service"}],
                   "relations":[{"src":"Rollout Service","dst":"Kubernetes","relation":"deploys to"}]}"#
                .into())
        }
    }

    #[tokio::test]
    async fn sweep_resyncs_folders_and_dedups_every_nth() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::write(a.path().join("x.md"), "shared document text about zebras").unwrap();
        let cfg = KnowledgeConfig {
            dedup_every_n_sweeps: 2,
            ..Default::default()
        };
        let l = lib(cfg);
        let (sa, _) = l.add_folder(a.path()).await.unwrap();
        // a near-duplicate arrives in another source through a path the exact gate misses
        std::fs::write(b.path().join("y.md"), "shared document text about zebras!").unwrap();
        let (sb, _) = l.add_folder(b.path()).await.unwrap();
        assert_eq!(l.store.item_labels(sb).unwrap().len(), 1);
        std::fs::write(a.path().join("new.md"), "a brand new file about giraffes").unwrap();
        let r1 = sweep_once(&l, 1).await.unwrap();
        assert_eq!((r1.sources, r1.changed, r1.deduped), (2, 1, None));
        let r2 = sweep_once(&l, 2).await.unwrap();
        assert_eq!(r2.deduped, Some(1));
        // one stored copy, both locations remembered
        assert_eq!(l.store.item_labels(sb).unwrap().len(), 0);
        let id = l.store.item_id(sa, "x.md").unwrap().unwrap();
        assert_eq!(l.store.locations(id).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn llm_extraction_falls_back_then_backfills() {
        let l = lib(KnowledgeConfig::default()).with_llm(Arc::new(Fake {
            fail_first: true.into(),
        }));
        l.add_text(
            "Deploys",
            "The rollout runs on kubernetes clusters every friday.",
        )
        .await
        .unwrap();
        // first call failed: regex extraction stored, chunk queued
        assert_eq!(l.store.pending_extraction_count().unwrap(), 1);
        assert_eq!(l.store.stats().unwrap().edges, 0);
        assert_eq!(l.backfill_extractions(10).await.unwrap(), 1);
        assert_eq!(l.store.pending_extraction_count().unwrap(), 0);
        let st = l.store.stats().unwrap();
        assert_eq!((st.entities, st.edges), (2, 1));
        // graph leg now finds it by entity
        let o = l.search("kubernetes", 3).await.unwrap();
        assert!(o.graph_used);
    }
}
