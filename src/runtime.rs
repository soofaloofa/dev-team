//! Process-group supervision for spawned children.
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
            #[cfg(not(test))]
            persist_in(&runtime_dir(), p, owner.unwrap_or(""), label);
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
            #[cfg(not(test))]
            forget_in(&runtime_dir(), p);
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

/// A process group as seen at one moment: its pgid plus the (pid, start time) of every member.
/// Once the leader is gone a pgid is only protected from reuse while a member lives, so a later
/// signal is sent only when one of the recorded members is still in the group.
#[derive(Debug, Clone)]
pub struct GroupId {
    pgid: u32,
    members: Vec<(u32, String)>,
}

impl GroupId {
    pub fn capture(pgid: u32) -> Self {
        Self {
            pgid,
            members: group_members(pgid),
        }
    }
    pub fn pgid(&self) -> u32 {
        self.pgid
    }
    /// True while a process seen at capture time is still in the group (same pid and start time).
    pub fn still_ours(&self) -> bool {
        let now = group_members(self.pgid);
        self.members.iter().any(|m| now.contains(m))
    }
    /// KILL the group, but only when it is still the one captured. True when signalled.
    pub fn kill(&self) -> bool {
        self.still_ours() && signal_group(self.pgid, "KILL")
    }
}

/// `(pid, start time)` of every live process whose group is `pgid` (empty when `ps` fails).
fn group_members(pgid: u32) -> Vec<(u32, String)> {
    let Ok(out) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,pgid=,lstart="])
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid: u32 = it.next()?.parse().ok()?;
            let g: u32 = it.next()?.parse().ok()?;
            let start = it.collect::<Vec<_>>().join(" ");
            (g == pgid && !start.is_empty()).then_some((pid, start))
        })
        .collect()
}

fn detached() -> &'static Mutex<HashMap<String, Vec<GroupId>>> {
    static T: OnceLock<Mutex<HashMap<String, Vec<GroupId>>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// Remember a group a finished shell left running (`cmd &`), so an unattended turn can end it.
pub fn note_detached(owner: &str, group: GroupId) {
    let mut t = detached().lock().unwrap();
    let v = t.entry(owner.to_string()).or_default();
    if v.len() >= 256 {
        v.remove(0);
    }
    v.push(group);
}

/// Kill the groups `owner`'s finished shells left running that are still the groups noted (a
/// pgid recycled by an unrelated process is left alone). Returns how many were signalled.
pub fn reap_detached(owner: &str) -> usize {
    let groups = detached().lock().unwrap().remove(owner).unwrap_or_default();
    groups.iter().filter(|g| g.kill()).count()
}

/// Kill every group `owner` registered (hard stop escalation). Returns how many were signalled.
pub fn kill_owner(owner: &str) -> usize {
    let groups: Vec<u32> = list_owner(owner).iter().map(|p| p.pgid).collect();
    groups
        .into_iter()
        .filter(|p| signal_group(*p, "KILL"))
        .count()
}

// ------------------------------------------------------------ persisted registry + reconciler
//
// Every registered group is also written to `<home>/runtime/<pgid>.json` together with the
// supervising process (pid + start token) and the leader's start token. If dev-team is killed
// hard (SIGKILL, OOM, power) its guards never run; the next start reconciles the files against
// the kernel and ends groups whose supervisor is gone. A group is only signalled when its
// identity still matches what was recorded, so a recycled pid is never hit.

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PersistedGroup {
    pub pgid: u32,
    pub owner: String,
    pub label: String,
    pub supervisor_pid: u32,
    pub supervisor_start: String,
    pub leader_start: String,
    pub started_unix: u64,
}

pub fn runtime_dir() -> std::path::PathBuf {
    crate::paths::home().join("runtime")
}

/// Process start token (`ps -o lstart=`), `None` when the pid does not exist.
fn proc_start(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

pub fn persist_in(dir: &std::path::Path, pgid: u32, owner: &str, label: &str) {
    let me = std::process::id();
    let g = PersistedGroup {
        pgid,
        owner: owner.to_string(),
        label: label.chars().take(120).collect(),
        supervisor_pid: me,
        supervisor_start: proc_start(me).unwrap_or_default(),
        leader_start: proc_start(pgid).unwrap_or_default(),
        started_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    if std::fs::create_dir_all(dir).is_ok() {
        if let Ok(b) = serde_json::to_vec(&g) {
            let _ = crate::filemode::write_private_atomic(&dir.join(format!("{pgid}.json")), &b);
        }
    }
}

pub fn forget_in(dir: &std::path::Path, pgid: u32) {
    let _ = std::fs::remove_file(dir.join(format!("{pgid}.json")));
}

pub fn read_persisted(dir: &std::path::Path) -> Vec<PersistedGroup> {
    let mut v: Vec<PersistedGroup> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
        .collect();
    v.sort_by_key(|g| g.started_unix);
    v
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReapAction {
    /// Supervisor still running: not ours to touch.
    Live,
    /// Orphaned group was ended.
    Killed,
    /// Record described a group that no longer exists (or whose pid was recycled): dropped.
    Stale,
}

#[derive(Debug, Clone)]
pub struct ReapReport {
    pub group: PersistedGroup,
    pub action: ReapAction,
}

/// Reconcile the persisted registry against the kernel. With `kill = false` orphans are only
/// reported (`Killed` is not used; they show as `Live`-free `Stale`/orphan via the pgid check).
pub fn reap_orphans_in(dir: &std::path::Path, kill: bool) -> Vec<ReapReport> {
    let mut out = vec![];
    for g in read_persisted(dir) {
        let sup_alive = g.supervisor_pid == std::process::id()
            || proc_start(g.supervisor_pid)
                .is_some_and(|s| g.supervisor_start.is_empty() || s == g.supervisor_start);
        if sup_alive {
            out.push(ReapReport {
                group: g,
                action: ReapAction::Live,
            });
            continue;
        }
        // Identity: a live leader must carry the recorded start token; a dead leader with
        // surviving members is still ours (the kernel keeps the pgid reserved while it exists).
        let leader = proc_start(g.pgid);
        let identity_ok = match &leader {
            Some(s) => !g.leader_start.is_empty() && *s == g.leader_start,
            None => true,
        };
        let alive = identity_ok && group_alive(g.pgid);
        if alive && kill {
            signal_group(g.pgid, "TERM");
            for _ in 0..25 {
                std::thread::sleep(Duration::from_millis(40));
                if !group_alive(g.pgid) {
                    break;
                }
            }
            if group_alive(g.pgid) {
                signal_group(g.pgid, "KILL");
            }
        }
        if alive && !kill {
            // Report only; keep the record so a later `reap` can act.
            out.push(ReapReport {
                group: g,
                action: ReapAction::Killed,
            });
            continue;
        }
        forget_in(dir, g.pgid);
        out.push(ReapReport {
            group: g,
            action: if alive {
                ReapAction::Killed
            } else {
                ReapAction::Stale
            },
        });
    }
    out
}

/// Reap orphaned groups under `<home>/runtime`. Best effort; returns how many were ended.
pub fn reap_orphans() -> usize {
    reap_orphans_in(&runtime_dir(), true)
        .iter()
        .filter(|r| r.action == ReapAction::Killed)
        .count()
}

#[derive(clap::Subcommand, Debug)]
pub enum RuntimeCmd {
    /// List supervised process groups (live and orphaned) recorded under the runtime dir.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// End process groups whose dev-team supervisor died without cleaning up.
    Reap,
}

pub fn run_cmd(cmd: RuntimeCmd) -> anyhow::Result<()> {
    let dir = runtime_dir();
    match cmd {
        RuntimeCmd::Ls { json } => {
            let rows = reap_orphans_in(&dir, false);
            // `reap_orphans_in(false)` also forgets stale records; that is harmless bookkeeping.
            let state = |a: &ReapAction| match a {
                ReapAction::Live => "live",
                ReapAction::Killed => "orphaned",
                ReapAction::Stale => "stale",
            };
            if json {
                let v: Vec<_> = rows
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "pgid": r.group.pgid, "owner": r.group.owner, "label": r.group.label,
                            "supervisor_pid": r.group.supervisor_pid, "state": state(&r.action),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else if rows.is_empty() {
                println!("no supervised process groups");
            } else {
                for r in &rows {
                    println!(
                        "{}\t{}\towner={}\tsupervisor={}\t{}",
                        r.group.pgid,
                        state(&r.action),
                        r.group.owner,
                        r.group.supervisor_pid,
                        r.group.label
                    );
                }
            }
        }
        RuntimeCmd::Reap => {
            let reports = reap_orphans_in(&dir, true);
            let n = reports
                .iter()
                .filter(|r| r.action == ReapAction::Killed)
                .count();
            println!("ended {n} orphaned group(s)");
        }
    }
    Ok(())
}

/// Context handed to tools so a spawned child is owned by a session and stops with its turn.
#[derive(Debug, Clone, Default)]
pub struct RunCtx {
    pub owner: Option<String>,
    pub cancel: Option<crate::ctl::CancelToken>,
    /// Extra environment for the shells this run spawns.
    pub env: Vec<(String, String)>,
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
            env: Vec::new(),
        };
        let cwd = d.path().to_path_buf();
        let spill = d.path().join("spill");
        let h = tokio::spawn(async move {
            crate::tools::builtin::run_shell_ctl(
                &cwd,
                &cmd,
                Duration::from_secs(60),
                Some(&ctx),
                &spill,
            )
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
        let spill = d.path().join("spill");
        let h = tokio::spawn(async move {
            crate::tools::builtin::run_shell_ctl(&cwd, &cmd, Duration::from_secs(60), None, &spill)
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

    fn spawn_sleeper() -> (tokio::process::Child, u32) {
        let mut c = tokio::process::Command::new("sleep");
        c.arg("30").process_group(0);
        let child = c.spawn().unwrap();
        let pid = child.id().unwrap();
        (child, pid)
    }

    #[tokio::test]
    async fn empty_supervisor_token_with_live_pid_is_not_reaped() {
        let d = tempfile::tempdir().unwrap();
        let (mut child, pid) = spawn_sleeper();
        persist_in(d.path(), pid, "o", "l");
        let mut g = read_persisted(d.path()).remove(0);
        // a live sibling supervisor: use the sleeper's pid as the "supervisor"
        g.supervisor_pid = pid;
        g.supervisor_start = String::new();
        g.leader_start = String::new();
        std::fs::write(
            d.path().join(format!("{pid}.json")),
            serde_json::to_vec(&g).unwrap(),
        )
        .unwrap();
        let rep = reap_orphans_in(d.path(), true);
        assert_eq!(rep[0].action, ReapAction::Live);
        assert!(group_alive(pid));
        let _ = child.kill().await;
    }

    #[tokio::test]
    async fn reaper_kills_orphan_but_spares_live_supervisor_and_recycled_pid() {
        let d = tempfile::tempdir().unwrap();
        // Live supervisor (this process): untouched.
        let (mut live, live_pid) = spawn_sleeper();
        persist_in(d.path(), live_pid, "own", "live");
        // Orphan: supervisor token does not match any running process.
        let (mut orphan, orphan_pid) = spawn_sleeper();
        persist_in(d.path(), orphan_pid, "dead", "orphan");
        let mut g = read_persisted(d.path())
            .into_iter()
            .find(|g| g.pgid == orphan_pid)
            .unwrap();
        g.supervisor_pid = 999_999;
        g.supervisor_start = "never".into();
        std::fs::write(
            d.path().join(format!("{orphan_pid}.json")),
            serde_json::to_vec(&g).unwrap(),
        )
        .unwrap();
        // Recycled pid: orphaned record whose leader token differs from the running process.
        let (mut other, other_pid) = spawn_sleeper();
        persist_in(d.path(), other_pid, "dead", "recycled");
        let mut g = read_persisted(d.path())
            .into_iter()
            .find(|g| g.pgid == other_pid)
            .unwrap();
        g.supervisor_pid = 999_999;
        g.supervisor_start = "never".into();
        g.leader_start = "some other process".into();
        std::fs::write(
            d.path().join(format!("{other_pid}.json")),
            serde_json::to_vec(&g).unwrap(),
        )
        .unwrap();

        // Report-only pass changes nothing.
        let rep = reap_orphans_in(d.path(), false);
        assert!(group_alive(orphan_pid));
        assert!(rep
            .iter()
            .any(|r| r.group.pgid == orphan_pid && r.action == ReapAction::Killed));
        assert!(rep
            .iter()
            .any(|r| r.group.pgid == other_pid && r.action == ReapAction::Stale));

        let rep = reap_orphans_in(d.path(), true);
        let act = |p: u32| {
            rep.iter()
                .find(|r| r.group.pgid == p)
                .unwrap()
                .action
                .clone()
        };
        assert_eq!(act(live_pid), ReapAction::Live);
        assert_eq!(act(orphan_pid), ReapAction::Killed);
        let _ = tokio::time::timeout(Duration::from_secs(3), orphan.wait()).await;
        assert!(!group_alive(orphan_pid));
        assert!(group_alive(live_pid), "live supervisor's group survived");
        assert!(group_alive(other_pid), "recycled pid was not signalled");
        assert!(!d.path().join(format!("{orphan_pid}.json")).exists());
        assert!(!d.path().join(format!("{other_pid}.json")).exists());
        assert!(d.path().join(format!("{live_pid}.json")).exists());
        for (p, c) in [(live_pid, &mut live), (other_pid, &mut other)] {
            terminate_group(p, Duration::from_millis(300)).await;
            let _ = c.wait().await;
        }
    }

    #[test]
    fn forget_removes_record() {
        let d = tempfile::tempdir().unwrap();
        persist_in(d.path(), 424_242, "o", "l");
        assert_eq!(read_persisted(d.path()).len(), 1);
        forget_in(d.path(), 424_242);
        assert!(read_persisted(d.path()).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_group_is_killed_only_while_a_noted_member_lives() {
        let mut c = tokio::process::Command::new("sleep");
        c.arg("30").process_group(0).kill_on_drop(true);
        let mut child = c.spawn().unwrap();
        let pgid = child.id().unwrap();
        let id = GroupId::capture(pgid);
        assert!(id.still_ours());
        // the same pgid with members that are not in it (a recycled group) is left alone
        let stranger = GroupId {
            pgid,
            members: vec![(u32::MAX, "never".into())],
        };
        assert!(!stranger.kill());
        assert!(group_alive(pgid));
        assert!(id.kill());
        let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        assert!(!group_alive(pgid));
        assert!(!id.kill(), "gone: nothing to signal");
    }

    #[test]
    fn refuses_dangerous_pgids() {
        assert!(!signal_group(0, "KILL"));
        assert!(!signal_group(1, "KILL"));
    }
}
