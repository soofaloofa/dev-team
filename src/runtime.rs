//! Process-group supervision for spawned children (local subset of KiroCrew `runtime-ownership.md`).
//!
//! Every shell the agent spawns leads its own process group. A [`ProcGuard`] registers the group
//! under an owner (a session id) and kills the whole group when dropped while still armed, so a
//! cancelled turn (the future is dropped) or a stopped session never leaves orphaned
//! grandchildren behind. Exactly one place decides a group may die: [`signal_group`] is only
//! called with a pgid this module registered or was handed by its owner.
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct ProcInfo {
    pub pgid: u32,
    pub owner: String,
    pub label: String,
    pub started: Instant,
}

fn table() -> &'static Mutex<HashMap<u32, ProcInfo>> {
    static T: OnceLock<Mutex<HashMap<u32, ProcInfo>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// Send `sig` (e.g. `TERM`, `KILL`, `0`) to every process in group `pgid`. Returns whether
/// the signal was delivered (group exists).
#[cfg(unix)]
pub fn signal_group(pgid: u32, sig: &str) -> bool {
    // pgid 0/1 would address our own group / init: never.
    if pgid <= 1 {
        return false;
    }
    std::process::Command::new("kill")
        .args([&format!("-{sig}"), "--", &format!("-{pgid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
#[cfg(not(unix))]
pub fn signal_group(_pgid: u32, _sig: &str) -> bool {
    false
}

pub fn group_alive(pgid: u32) -> bool {
    signal_group(pgid, "0")
}

/// TERM the group, wait up to `grace` for it to vanish, then KILL it.
pub async fn terminate_group(pgid: u32, grace: Duration) {
    if !signal_group(pgid, "TERM") {
        return;
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(40)).await;
        if !group_alive(pgid) {
            return;
        }
    }
    signal_group(pgid, "KILL");
}

/// Registration of one spawned process group. Dropping an armed guard kills the group.
#[derive(Debug)]
pub struct ProcGuard {
    pgid: Option<u32>,
    armed: bool,
}

impl ProcGuard {
    pub fn register(pgid: Option<u32>, owner: Option<&str>, label: &str) -> Self {
        if let Some(p) = pgid {
            table().lock().unwrap().insert(
                p,
                ProcInfo {
                    pgid: p,
                    owner: owner.unwrap_or("").to_string(),
                    label: label.chars().take(120).collect(),
                    started: Instant::now(),
                },
            );
        }
        Self { pgid, armed: true }
    }
    /// The process finished on its own: forget it without signalling anything.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProcGuard {
    fn drop(&mut self) {
        if let Some(p) = self.pgid {
            table().lock().unwrap().remove(&p);
            if self.armed {
                signal_group(p, "KILL");
            }
        }
    }
}

/// Live registered groups owned by `owner`.
pub fn list_owner(owner: &str) -> Vec<ProcInfo> {
    let mut v: Vec<ProcInfo> = table()
        .lock()
        .unwrap()
        .values()
        .filter(|p| p.owner == owner)
        .cloned()
        .collect();
    v.sort_by_key(|p| p.started);
    v
}

/// Kill every group `owner` registered (hard stop escalation). Returns how many were signalled.
pub fn kill_owner(owner: &str) -> usize {
    let groups: Vec<u32> = list_owner(owner).iter().map(|p| p.pgid).collect();
    groups
        .into_iter()
        .filter(|p| signal_group(*p, "KILL"))
        .count()
}

/// Context handed to tools so a spawned child is owned by a session and stops with its turn.
#[derive(Debug, Clone, Default)]
pub struct RunCtx {
    pub owner: Option<String>,
    pub cancel: Option<crate::ctl::CancelToken>,
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn guard_kills_group_on_drop_and_registry_tracks() {
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", "sleep 30 & sleep 30; true"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = c.spawn().unwrap();
        let pid = child.id().unwrap();
        let g = ProcGuard::register(Some(pid), Some("sess-rt"), "sleepers");
        assert_eq!(list_owner("sess-rt").len(), 1);
        assert!(group_alive(pid));
        drop(g);
        assert!(list_owner("sess-rt").is_empty());
        let _ = tokio::time::timeout(Duration::from_secs(3), child.wait())
            .await
            .expect("leader killed");
        assert!(!group_alive(pid));
    }

    #[tokio::test]
    async fn kill_owner_and_disarm() {
        let mut c = tokio::process::Command::new("sleep");
        c.arg("30").process_group(0);
        let mut child = c.spawn().unwrap();
        let pid = child.id().unwrap();
        let mut g = ProcGuard::register(Some(pid), Some("sess-ko"), "sleep");
        assert_eq!(kill_owner("sess-ko"), 1);
        let _ = child.wait().await;
        g.disarm();
        drop(g);
        assert!(list_owner("sess-ko").is_empty());

        // A disarmed guard leaves the group alone.
        let mut c = tokio::process::Command::new("sleep");
        c.arg("30").process_group(0);
        let mut child = c.spawn().unwrap();
        let pid = child.id().unwrap();
        let mut g = ProcGuard::register(Some(pid), None, "x");
        g.disarm();
        drop(g);
        assert!(group_alive(pid));
        terminate_group(pid, Duration::from_millis(500)).await;
        let _ = child.wait().await;
        assert!(!group_alive(pid));
    }

    #[tokio::test]
    async fn cancelled_shell_terminates_its_whole_group() {
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("gc.pid");
        let cmd = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let cancel = crate::ctl::CancelToken::new();
        let ctx = RunCtx {
            owner: Some("sess-cancel".into()),
            cancel: Some(cancel.clone()),
        };
        let cwd = d.path().to_path_buf();
        let h = tokio::spawn(async move {
            crate::tools::builtin::run_shell_ctl(&cwd, &cmd, Duration::from_secs(60), Some(&ctx))
                .await
        });
        let mut gc = 0u32;
        for _ in 0..100 {
            if let Ok(t) = std::fs::read_to_string(&pidfile) {
                if let Ok(p) = t.trim().parse() {
                    gc = p;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(gc > 1, "grandchild started");
        assert_eq!(list_owner("sess-cancel").len(), 1);
        cancel.cancel();
        let out = tokio::time::timeout(Duration::from_secs(8), h)
            .await
            .expect("returns promptly")
            .unwrap();
        assert!(
            out.is_error && out.content.contains("cancelled"),
            "{}",
            out.content
        );
        assert!(list_owner("sess-cancel").is_empty());
        // The grandchild (same group) is gone too.
        let mut alive = true;
        for _ in 0..50 {
            alive = std::process::Command::new("kill")
                .args(["-0", &gc.to_string()])
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(!alive, "grandchild survived cancel");
    }

    #[tokio::test]
    async fn dropped_shell_future_kills_group() {
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("gc.pid");
        let cmd = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let cwd = d.path().to_path_buf();
        let h = tokio::spawn(async move {
            crate::tools::builtin::run_shell_ctl(&cwd, &cmd, Duration::from_secs(60), None).await
        });
        let mut gc = 0u32;
        for _ in 0..100 {
            if let Ok(t) = std::fs::read_to_string(&pidfile) {
                if let Ok(p) = t.trim().parse() {
                    gc = p;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(gc > 1);
        h.abort();
        let _ = h.await;
        let mut alive = true;
        for _ in 0..50 {
            alive = std::process::Command::new("kill")
                .args(["-0", &gc.to_string()])
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(!alive, "grandchild survived drop");
    }

    #[test]
    fn refuses_dangerous_pgids() {
        assert!(!signal_group(0, "KILL"));
        assert!(!signal_group(1, "KILL"));
    }
}
