//! Unattended maintenance registered on the gateway heartbeat (see `heartbeat.md`):
//!
//! | job | schedule (ticks) |
//! |---|---|
//! | idle-session consolidation | every tick |
//! | lesson sweep | every 60, offset 7 |
//! | semantic index rebuild | every 15, offset 3 |
//! | retention prune (history + SEL) | every 1440, offset 10 |
//! | memory backup | first beat, then every 1440, offset 30 |
//!
//! Every job reads its `[memory]` settings when it runs and logs (never propagates) failures.
use crate::engine::Engine;
use crate::heartbeat::Heartbeat;
use crate::memcfg::MemorySettings;
use crate::store::sel::Sel;
use crate::store::sessions::SessionStore;
use anyhow::Result;
use std::path::Path;
use std::time::Duration;

pub const DAY_TICKS: u64 = 1440;

/// `(name, every_ticks, offset)` of each job, for docs and tests.
pub const SCHEDULE: &[(&str, u64, u64)] = &[
    ("consolidate", 1, 0),
    ("lesson-sweep", 60, 7),
    ("reindex", 15, 3),
    ("retention", DAY_TICKS, 10),
    ("memory-backup-first", u64::MAX, 1),
    ("memory-backup", DAY_TICKS, 30),
    ("crew-log-sweep", DAY_TICKS, 40),
];

/// Whether `name` fires on tick `n` (tick numbering starts at 1), mirroring `Heartbeat::tick`.
pub fn fires(name: &str, n: u64) -> bool {
    SCHEDULE
        .iter()
        .any(|(j, every, off)| *j == name && n % every == off % every)
}

/// Move sessions idle for more than `days` to the trash and prune the SEL. Returns
/// `(sessions trashed, SEL segments removed)`. `days <= 0` keeps history forever (SEL pruning
/// still runs: it has its own retention).
pub fn retention(
    sessions: &SessionStore,
    sel: &Sel,
    days: i64,
    is_live: &dyn Fn(&str) -> bool,
) -> Result<(usize, usize)> {
    let mut trashed = 0;
    if days > 0 {
        let ids: Vec<String> = sessions
            .prune_candidates(days, is_live)?
            .into_iter()
            .map(|m| m.id)
            .collect();
        if !ids.is_empty() {
            trashed = sessions.trash(&ids, is_live)?.moved.len();
        }
    }
    // Segment count/age prune, live-log age prune and stale temp cleanup (the daily `sel-prune`).
    let pruned = sel
        .prune_all()
        .map(|(s, l)| s + l)
        .or_else(|_| sel.prune())
        .unwrap_or(0);
    Ok((trashed, pruned))
}

/// Run the backup when enabled; no-op otherwise.
pub fn backup_if_enabled(home: &Path, s: &MemorySettings) -> Result<Option<std::path::PathBuf>> {
    if !s.backup_enabled {
        return Ok(None);
    }
    crate::membackup::backup(home, s.backup_keep, chrono::Utc::now())
}

fn is_live(id: &str) -> bool {
    crate::lifecycle::global().is_live(id)
}

/// Add the unattended jobs (the lesson sweep included) to `hb`.
pub fn register(hb: Heartbeat, eng: Engine) -> Heartbeat {
    let e1 = eng.clone();
    let e2 = eng.clone();
    let e3 = eng;
    hb.with_maintenance("consolidate", 1, 0, move || {
        let eng = e1.clone();
        async move {
            let idle = Duration::from_secs(crate::consolidate::idle_secs() as u64);
            let idle = chrono::Duration::from_std(idle)?;
            for (id, r) in crate::consolidate::run_pass(&eng, idle).await? {
                if let Err(e) = r {
                    tracing::warn!("heartbeat: consolidating session {id} failed: {e:#}");
                }
            }
            Ok(())
        }
    })
    .with_maintenance("lesson-sweep", 60, 7, || async {
        let store = crate::store::lessons::LessonStore::default_location();
        crate::lesson_sweep::sweep_all(&store, &crate::lesson_sweep::HeuristicJudge)
            .await
            .map(|_| ())
    })
    .with_maintenance("reindex", 15, 3, move || {
        let eng = e2.clone();
        async move {
            if let Some(emb) = crate::embeddings::default_embedder() {
                tokio::task::spawn_blocking(move || {
                    crate::vecmem::reindex(eng.memory(), eng.lessons(), emb.as_ref()).map(|_| ())
                })
                .await??;
            }
            Ok(())
        }
    })
    .with_maintenance("retention", DAY_TICKS, 10, move || {
        let eng = e3.clone();
        let eng3 = e3.clone();
        async move {
            let days = MemorySettings::load().history_max_days;
            let (t, p) = tokio::task::spawn_blocking(move || {
                retention(eng.sessions(), &Sel::default_location(), days, &is_live)
            })
            .await??;
            let swept = crate::ledger_tools::sweep_terminal(&crate::paths::sessions_dir(), 30);
            let arch_days = crate::memcfg::SessionStorageSettings::load().archive_retention_days;
            let archives = eng3.sessions().cleanup_old_archives(arch_days).unwrap_or(0);
            if t + p + swept + archives > 0 {
                tracing::info!(
                    "retention: {t} session(s) trashed, {p} SEL segment(s) pruned, {swept} finished ledger(s) removed, {archives} archive segment(s) removed"
                );
            }
            Ok(())
        }
    })
    // First beat, then once a day at offset 30.
    .with_maintenance("crew-log-sweep", DAY_TICKS, 40, || async {
        let days = crate::memcfg::CrewLogSettings::load().retention_days;
        let n = tokio::task::spawn_blocking(move || {
            crate::store::crewlog::sweep_expired(
                &crate::store::crewlog::default_root(),
                crate::store::crewlog::Kind::Session,
                days,
            )
        })
        .await?;
        if n > 0 {
            tracing::info!("crew-log sweep: removed {n} expired session log(s)");
        }
        Ok(())
    })
    .with_maintenance("memory-backup-first", u64::MAX, 1, backup_job)
    .with_maintenance("memory-backup", DAY_TICKS, 30, backup_job)
}

async fn backup_job() -> Result<()> {
    let s = MemorySettings::load();
    tokio::task::spawn_blocking(move || backup_if_enabled(&crate::paths::home(), &s).map(|_| ()))
        .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_matches_the_spec() {
        for n in 1..=3 {
            assert!(fires("consolidate", n));
        }
        assert!(fires("reindex", 3) && fires("reindex", 18) && !fires("reindex", 15));
        assert!(fires("lesson-sweep", 67) && !fires("lesson-sweep", 60));
        assert!(fires("memory-backup-first", 1) && !fires("memory-backup-first", 2));
        assert!(!fires("memory-backup-first", 1441));
        assert!(fires("memory-backup", 30) && fires("memory-backup", 1470));
        assert!(!fires("memory-backup", 1440));
        assert!(fires("retention", 10) && fires("retention", 1450));
    }

    #[test]
    fn backup_respects_enabled_flag() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("lessons.jsonl"), "{}\n").unwrap();
        let mut s = MemorySettings {
            backup_enabled: false,
            ..Default::default()
        };
        assert!(backup_if_enabled(d.path(), &s).unwrap().is_none());
        assert!(crate::membackup::list(d.path()).is_empty());
        s.backup_enabled = true;
        assert!(backup_if_enabled(d.path(), &s).unwrap().is_some());
        assert_eq!(crate::membackup::list(d.path()).len(), 1);
    }

    #[test]
    fn retention_trashes_old_sessions_only() {
        let d = tempfile::tempdir().unwrap();
        let s = SessionStore::new(d.path().join("sessions"));
        let old = s.create("a", "bedrock", d.path()).unwrap();
        let new = s.create("a", "bedrock", d.path()).unwrap();
        let mut m = s.meta(&old.id).unwrap();
        m.updated = chrono::Utc::now() - chrono::Duration::days(200);
        s.save_meta(&m).unwrap();
        let sel = Sel::at(d.path().join("sel"));
        let (t, _) = retention(&s, &sel, 90, &|_| false).unwrap();
        assert_eq!(t, 1);
        let ids: Vec<String> = s.list().unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![new.id.clone()]);
        // 0 = keep forever
        let mut m = s.meta(&new.id).unwrap();
        m.updated = chrono::Utc::now() - chrono::Duration::days(900);
        s.save_meta(&m).unwrap();
        assert_eq!(retention(&s, &sel, 0, &|_| false).unwrap().0, 0);
    }

    #[tokio::test]
    async fn heartbeat_ticks_fire_registered_jobs_on_schedule() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::{Arc, Mutex};
        let log: Arc<Mutex<Vec<(u64, &'static str)>>> = Default::default();
        let tick = Arc::new(AtomicU64::new(0));
        let d = tempfile::tempdir().unwrap();
        let mut cfg = crate::heartbeat::HeartbeatSettings::new(d.path());
        cfg.file = d.path().join("HEARTBEAT.md");
        struct Nop;
        #[async_trait::async_trait]
        impl crate::cron::AgentRunner for Nop {
            async fn run(&self, _: &str, _: &str, _: Option<String>) -> Result<String> {
                Ok(String::new())
            }
        }
        let mut hb = Heartbeat::new(
            Arc::new(Nop),
            Arc::new(crate::heartbeat::OutboxSink::new(d.path().join("o.jsonl"))),
            cfg,
        );
        for (name, every, off) in SCHEDULE {
            let (log, tick, name) = (log.clone(), tick.clone(), *name);
            hb = hb.with_maintenance(name, *every, *off, move || {
                let (log, tick) = (log.clone(), tick.clone());
                async move {
                    log.lock()
                        .unwrap()
                        .push((tick.load(Ordering::SeqCst), name));
                    Ok(())
                }
            });
        }
        let hb = Arc::new(hb);
        for n in 1..=1470u64 {
            tick.store(n, Ordering::SeqCst);
            // Jobs are spawned; let them record before the counter moves.
            if let Some(h) = hb.tick() {
                let _ = h.await;
            }
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
        }
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let l = log.lock().unwrap().clone();
        let at = |name: &str| -> Vec<u64> {
            l.iter()
                .filter(|(_, j)| *j == name)
                .map(|(n, _)| *n)
                .collect()
        };
        assert_eq!(at("memory-backup-first"), vec![1]);
        assert_eq!(at("memory-backup"), vec![30, 1470]);
        assert_eq!(at("retention"), vec![10, 1450]);
        assert_eq!(at("consolidate").len(), 1470);
    }
}
