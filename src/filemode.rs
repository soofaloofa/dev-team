//! Data-home file modes: every file under the dev-team home is `0600`, every directory `0700`.
//!
//! Three independent layers:
//!   1. creation: `create_private` / `open_append_private` / `ensure_private_dir` create with the
//!      mode instead of `chmod`-ing after the write, so there is no window where the file is wider;
//!   2. the root: `ensure_home` makes the home itself `0700` on every start;
//!   3. what already exists: `sweep_home` narrows leftovers, bounded by time and entry count, never
//!      following symlinks, skipping hard-linked files, other owners and the roots that hold
//!      third-party trees (`skills/`, `scratch/`, `workspace/`, `app-sources/`).
//!
//! The process umask is deliberately left alone: children inherit it, and files the agent writes in
//! the user's own repositories must keep their normal modes. Non-unix platforms: no-ops.
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// Subtrees of the home the sweep never enters (their own tools / users own those modes).
pub const SWEEP_SKIP: &[&str] = &["skills", "scratch", "workspace", "app-sources"];
const MAX_ENTRIES: usize = 1_000_000;
const MAX_TIME: Duration = Duration::from_secs(30);

pub fn in_home(p: &Path) -> bool {
    p.starts_with(crate::paths::home())
}

/// Create (and fix) a directory and every missing parent as `0700`.
pub fn ensure_private_dir(p: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(p)?;
        set_mode(p, 0o700)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(p)
    }
}

/// `OpenOptions` that create files `0600`.
pub fn private_options() -> OpenOptions {
    let mut o = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}

/// Create/truncate for writing, `0600` (only newly created files get the mode; see `sweep_home`).
pub fn create_private(p: &Path) -> io::Result<File> {
    private_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(p)
}

/// Open for append, creating `0600`.
/// Write `data` to a private (0600) temp file next to `path`, then rename it into place so a
/// concurrent reader never sees a torn file. Parent dirs are created private.
pub fn write_private_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    if let Some(d) = path.parent() {
        ensure_private_dir(d)?;
    }
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tmp{}", uuid::Uuid::new_v4().simple()));
    let tmp = path.with_file_name(name);
    {
        let mut f = create_private(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

pub fn open_append_private(p: &Path) -> io::Result<File> {
    private_options().create(true).append(true).open(p)
}

/// Like `create_private` for paths inside the home, plain `File::create` elsewhere.
pub fn create_for(p: &Path) -> io::Result<File> {
    if in_home(p) {
        create_private(p)
    } else {
        File::create(p)
    }
}

/// Create the home `0700` (and tighten it if it exists). Call on every CLI start.
pub fn ensure_home() -> io::Result<()> {
    ensure_private_dir(&crate::paths::home())
}

#[cfg(unix)]
fn set_mode(p: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(mode))
}

/// Current permission bits (unix), `None` elsewhere.
pub fn mode_of(p: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(p)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = p;
        None
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub visited: usize,
    pub tightened: usize,
    pub skipped: usize,
    /// Stopped early (time or entry budget).
    pub truncated: bool,
}

/// Narrow group/other bits under `root` (files lose group/other bits, directories become `0700`).
pub fn tighten_tree(
    root: &Path,
    skip_top: &[&str],
    max_entries: usize,
    budget: Duration,
) -> Report {
    let mut rep = Report::default();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let start = Instant::now();
        let Ok(rm) = fs::symlink_metadata(root) else {
            return rep;
        };
        if !rm.is_dir() {
            return rep;
        }
        let owner = rm.uid();
        let dev = rm.dev();
        let fix = |p: &Path, md: &fs::Metadata, rep: &mut Report| {
            let want = if md.is_dir() {
                0o700
            } else {
                md.permissions().mode() & 0o700
            };
            let cur = md.permissions().mode() & 0o7777;
            if cur != want && (md.is_dir() || cur & 0o077 != 0) {
                if set_mode(p, want | if md.is_dir() { 0 } else { 0o600 & cur }).is_ok() {
                    rep.tightened += 1;
                } else {
                    rep.skipped += 1;
                }
            }
        };
        fix(root, &rm, &mut rep);
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                rep.visited += 1;
                if rep.visited > max_entries || start.elapsed() > budget {
                    rep.truncated = true;
                    return rep;
                }
                let p = e.path();
                let Ok(md) = fs::symlink_metadata(&p) else {
                    continue;
                };
                let ft = md.file_type();
                if ft.is_symlink() {
                    rep.skipped += 1;
                    continue;
                }
                if md.uid() != owner || md.dev() != dev {
                    rep.skipped += 1;
                    continue;
                }
                if ft.is_dir() {
                    let top = dir == root;
                    let name = e.file_name();
                    if top && skip_top.iter().any(|s| name == **s) {
                        rep.skipped += 1;
                        continue;
                    }
                    fix(&p, &md, &mut rep);
                    stack.push(p);
                } else if ft.is_file() {
                    if md.nlink() > 1 {
                        rep.skipped += 1;
                        continue;
                    }
                    fix(&p, &md, &mut rep);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (root, skip_top, max_entries, budget);
    }
    rep
}

/// Bash spill files (`scratch/out/<session>/`) are deleted after this long.
const SPILL_MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// Context-file directories are deleted after this long without a write.
const CTX_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// Delete spill files under `<home>/scratch/out` older than `max_age` (and emptied session
/// dirs). Never follows symlinks. Returns how many files went.
pub fn sweep_spill(home: &Path, max_age: Duration) -> usize {
    let mut removed = 0;
    let Ok(sessions) = fs::read_dir(home.join("scratch/out")) else {
        return 0;
    };
    for s in sessions.flatten() {
        let dir = s.path();
        if !s.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(files) = fs::read_dir(&dir) else {
            continue;
        };
        for f in files.flatten() {
            let old = f
                .metadata()
                .ok()
                .filter(|m| m.is_file())
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > max_age);
            if old && fs::remove_file(f.path()).is_ok() {
                removed += 1;
            }
        }
        // Fails while files remain, which is what we want.
        let _ = fs::remove_dir(&dir);
    }
    removed
}

/// Delete session context directories (`scratch/ctx/<session>/`) whose `context.json` was last
/// written over `max_age` ago. Never follows symlinks. Returns how many directories went.
pub fn sweep_ctx(home: &Path, max_age: Duration) -> usize {
    let Ok(sessions) = fs::read_dir(home.join("scratch/ctx")) else {
        return 0;
    };
    let mut removed = 0;
    for s in sessions.flatten() {
        let dir = s.path();
        if !s.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let old = fs::symlink_metadata(dir.join("context.json"))
            .or_else(|_| fs::symlink_metadata(&dir))
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if old && fs::remove_dir_all(&dir).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// One bounded pass over the data home. Safe to run on a background thread; never fails.
pub fn sweep_home() -> Report {
    let home = crate::paths::home();
    let rep = tighten_tree(&home, SWEEP_SKIP, MAX_ENTRIES, MAX_TIME);
    sweep_spill(&home, SPILL_MAX_AGE);
    sweep_ctx(&home, CTX_MAX_AGE);
    rep
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> u32 {
        mode_of(p).unwrap() & 0o777
    }

    #[test]
    fn private_creation_modes() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("a/b/c");
        ensure_private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        let f = dir.join("x.log");
        {
            use std::io::Write;
            let mut h = open_append_private(&f).unwrap();
            h.write_all(b"hi").unwrap();
        }
        assert_eq!(mode(&f), 0o600);
        let g = dir.join("y");
        drop(create_private(&g).unwrap());
        assert_eq!(mode(&g), 0o600);
    }

    #[test]
    fn sweep_narrows_but_skips_links_skiproots_and_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("home");
        fs::create_dir_all(root.join("sessions")).unwrap();
        fs::create_dir_all(root.join("skills/s")).unwrap();
        let f = root.join("sessions/a.jsonl");
        fs::write(&f, "x").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(root.join("sessions"), fs::Permissions::from_mode(0o755)).unwrap();
        let exe = root.join("sessions/run.sh");
        fs::write(&exe, "x").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let sk = root.join("skills/s/SKILL.md");
        fs::write(&sk, "x").unwrap();
        fs::set_permissions(&sk, fs::Permissions::from_mode(0o644)).unwrap();
        let outside = d.path().join("outside.txt");
        fs::write(&outside, "x").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let hard = root.join("hard");
        fs::hard_link(&outside, &hard).unwrap();

        let r = tighten_tree(&root, SWEEP_SKIP, 1000, Duration::from_secs(5));
        assert!(!r.truncated);
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join("sessions")), 0o700);
        assert_eq!(mode(&f), 0o600);
        assert_eq!(mode(&exe), 0o700, "exec bit kept for owner");
        assert_eq!(mode(&sk), 0o644, "skills/ untouched");
        assert_eq!(
            mode(&outside),
            0o644,
            "symlink target and hard links untouched"
        );
        // idempotent
        let r2 = tighten_tree(&root, SWEEP_SKIP, 1000, Duration::from_secs(5));
        assert_eq!(r2.tightened, 0);
    }

    #[test]
    fn spill_sweep_removes_only_old_spill_files() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("scratch/out");
        fs::create_dir_all(out.join("s1")).unwrap();
        fs::create_dir_all(out.join("s2")).unwrap();
        fs::write(out.join("s1/a.txt"), "x").unwrap();
        fs::write(out.join("s2/b.txt"), "x").unwrap();
        let other = d.path().join("scratch/keep.txt");
        fs::write(&other, "x").unwrap();
        // Nothing is a day old yet.
        assert_eq!(sweep_spill(d.path(), Duration::from_secs(3600)), 0);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(sweep_spill(d.path(), Duration::from_millis(10)), 2);
        assert!(!out.join("s1").exists(), "emptied session dir is removed");
        assert!(other.exists(), "the rest of scratch/ is exempt");
    }

    #[test]
    fn ctx_sweep_removes_old_session_dirs_only() {
        let d = tempfile::tempdir().unwrap();
        let ctx = d.path().join("scratch/ctx");
        fs::create_dir_all(ctx.join("s1/bodies")).unwrap();
        fs::write(ctx.join("s1/context.json"), "{}").unwrap();
        assert_eq!(sweep_ctx(d.path(), Duration::from_secs(3600)), 0);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(sweep_ctx(d.path(), Duration::from_millis(10)), 1);
        assert!(!ctx.join("s1").exists());
    }

    #[test]
    fn sweep_respects_entry_budget() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..20 {
            fs::write(d.path().join(format!("f{i}")), "x").unwrap();
        }
        let r = tighten_tree(d.path(), &[], 5, Duration::from_secs(5));
        assert!(r.truncated);
    }
}
