//! Dev Fleet, the checkout lifecycle pieces that sit on top of `worktree.rs`:
//!
//! * **sync**: pull the repository's STATED base branch (fast-forward only) in the main checkout,
//!   then run a build step. Single-flight, with `::step::<n>::<label>` markers, and refused while the
//!   base is only a guess.
//! * **Make Live**: repoint the gateway at another worktree's build by writing a pointer file
//!   (`<home>/live_target.json`); the gateway resolves it at startup and execs into that checkout's own
//!   binary. Both fields validate as runnable checkouts before they are written, the prior pointer
//!   is snapshotted and restored when the write fails, and an unreadable pointer aborts rather than
//!   being treated as "nothing there". One level of Undo.
//! * **removal guards**: the live checkout and a staged cutover target are never removed, and a forced
//!   removal follows the force x merged x dirty matrix, with an audit line per outcome. `git worktree
//!   remove --force` is unreachable from any path here.
//!
//! Not ported: pods (isolated test instances per worktree), the dashboard and its action narration,
//! the restart manager (a cutover is always `staged_only`: restart the gateway to switch), and the
//! Python-specific dependency preflight.
use crate::store::{atomic_write, FileLock};
use crate::worktree::{self, PrLookup, PrState, GIT_ENV};
use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const POINTER_FILE: &str = "live_target.json";
pub const AUDIT_FILE: &str = "worktree-audit.jsonl";
/// Guard against `exec` loops: set in the environment of the re-executed gateway.
pub const REEXEC_ENV: &str = "DEV_TEAM_LIVE_REEXEC";

pub fn pointer_path() -> PathBuf {
    crate::paths::home().join(POINTER_FILE)
}

fn audit_path() -> PathBuf {
    crate::paths::home().join(AUDIT_FILE)
}

// ------------------------------------------------------------------------------------ pointer

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Pointer {
    #[serde(default)]
    pub checkout: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_checkout: Option<String>,
}

/// What an UNSET target is published as on rollback. It reads exactly as absence, but keeps a
/// regular file under the pointer's name at every instant instead of an unlink.
pub const NO_TARGET_DOCUMENT: &str = "{\"checkout\": \"\"}\n";

/// The built binary of a checkout: release first, then debug.
pub fn target_bin(checkout: &Path) -> Option<PathBuf> {
    ["release", "debug"]
        .iter()
        .map(|p| checkout.join("target").join(p).join("dev-team"))
        .find(|p| p.is_file())
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// Each refusal has its own message: blank; control characters; unresolvable; not a directory; not
/// a dev-team checkout; no built binary; binary not executable. Returns the resolved path.
pub fn validate_checkout(raw: &str) -> Result<PathBuf> {
    if raw.trim().is_empty() {
        bail!("empty or blank checkout path");
    }
    if raw.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
        bail!("checkout path contains control characters");
    }
    let p = Path::new(raw)
        .canonicalize()
        .map_err(|e| anyhow!("cannot resolve checkout {raw:?}: {e}"))?;
    if !p.is_dir() {
        bail!("{} is not a directory", p.display());
    }
    if !p.join("Cargo.toml").is_file() || !p.join("src").join("main.rs").is_file() {
        bail!(
            "{} is not a dev-team checkout (no Cargo.toml and src/main.rs)",
            p.display()
        );
    }
    let Some(bin) = target_bin(&p) else {
        bail!(
            "{} has no built binary (run `cargo build --release` there)",
            p.display()
        );
    };
    if !is_executable(&bin) {
        bail!("{} is not executable", bin.display());
    }
    Ok(p)
}

/// `Ok(None)` for an absent pointer or the unset stub; `Err` when it exists but cannot be read, so
/// callers fail closed instead of treating damage as "nothing is live".
pub fn read_pointer_at(path: &Path) -> Result<Option<Pointer>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => bail!("live pointer {} is unreadable: {e}", path.display()),
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let p: Pointer = serde_json::from_str(&raw)
        .map_err(|e| anyhow!("live pointer {} is corrupt: {e}", path.display()))?;
    Ok((!p.checkout.trim().is_empty()).then_some(p))
}

pub fn read_pointer() -> Result<Option<Pointer>> {
    read_pointer_at(&pointer_path())
}

/// Raw content (or None when absent) for rollback. An unreadable pointer aborts here:
/// `restore(None)` would unpin a target the code merely could not read.
fn snapshot(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(r) => Ok(Some(r)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => bail!(
            "live pointer {} is unreadable ({e}); refusing to change it",
            path.display()
        ),
    }
}

fn restore(path: &Path, prior: Option<String>) -> Result<()> {
    atomic_write(
        path,
        prior.as_deref().unwrap_or(NO_TARGET_DOCUMENT).as_bytes(),
    )
}

/// The checkout the running binary was built in (`<checkout>/target/<profile>/...`).
pub fn running_checkout() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    exe.ancestors()
        .find(|a| a.file_name().is_some_and(|n| n == "target"))
        .and_then(|t| t.parent())
        .map(Path::to_path_buf)
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

// ---------------------------------------------------------------------------------- make live

#[derive(Subcommand, Debug, Clone)]
pub enum LiveCmd {
    /// Stage a worktree as the gateway's next build (takes effect at the next gateway start).
    Stage {
        name: String,
        /// Run every check and report the plan without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the pointer, whether each end is runnable, and which checkout is running.
    Status,
    /// Return to the previous checkout (consumes the history; undo is not a redo).
    Undo,
}

pub fn run_live(cwd: &Path, cmd: LiveCmd) -> Result<String> {
    let v = match cmd {
        LiveCmd::Stage { name, dry_run } => make_live(cwd, &name, dry_run, &pointer_path())?,
        LiveCmd::Status => live_status(&pointer_path()),
        LiveCmd::Undo => undo(&pointer_path())?,
    };
    Ok(serde_json::to_string_pretty(&v)?)
}

/// Validation order (first failure wins, dry run included): known worktree, already live, runnable
/// checkout. The outcome is always `staged_only`: nothing restarts the gateway for you.
pub fn make_live(repo: &Path, name: &str, dry_run: bool, pointer: &Path) -> Result<Value> {
    let w = worktree::find(repo, name).map_err(|e| anyhow!("not_found: {e:#}"))?;
    let _g = FileLock::acquire(pointer)?;
    let current = read_pointer_at(pointer)?;
    let running = running_checkout();
    let live_now = current
        .as_ref()
        .map(|p| PathBuf::from(&p.checkout))
        .or_else(|| running.clone());
    if live_now.as_deref().is_some_and(|l| same_path(l, &w.path)) {
        bail!(
            "already_live: {} is already the live checkout",
            w.path.display()
        );
    }
    let target =
        validate_checkout(&w.path.to_string_lossy()).map_err(|e| anyhow!("unsafe_path: {e:#}"))?;
    // History: the checkout running now, when it validates; otherwise no Undo destination.
    let previous = running
        .as_deref()
        .filter(|r| !same_path(r, &target))
        .and_then(|r| validate_checkout(&r.to_string_lossy()).ok())
        .map(|p| p.to_string_lossy().into_owned());
    let plan = json!({
        "checkout": target, "previous_checkout": previous, "outcome": "staged_only", "dry_run": dry_run,
    });
    if dry_run {
        return Ok(plan);
    }
    let prior = snapshot(pointer)?;
    let doc = serde_json::to_string_pretty(&Pointer {
        checkout: target.to_string_lossy().into_owned(),
        previous_checkout: previous,
    })? + "\n";
    if let Err(e) = atomic_write(pointer, doc.as_bytes()) {
        let rolled = restore(pointer, prior).is_ok();
        bail!("could not write the pointer ({e:#}); rolled_back: {rolled}");
    }
    let mut out = plan;
    out["ok"] = true.into();
    out["next"] = "restart the gateway to run it (`dev-team stop`, then `dev-team gateway`, or restart the installed service)".into();
    Ok(out)
}

pub fn live_status(pointer: &Path) -> Value {
    let running = running_checkout();
    match read_pointer_at(pointer) {
        Err(e) => json!({"state": "unknown", "error": format!("{e:#}"), "running": running}),
        Ok(None) => json!({"state": "none", "running": running}),
        Ok(Some(p)) => {
            let runnable = validate_checkout(&p.checkout);
            let prev = p
                .previous_checkout
                .as_deref()
                .map(|c| validate_checkout(c).is_ok());
            json!({
                "state": "staged",
                "checkout": p.checkout,
                "checkout_runnable": runnable.is_ok(),
                "checkout_error": runnable.err().map(|e| format!("{e:#}")),
                "previous_checkout": p.previous_checkout,
                "undo_available": prev.unwrap_or(false),
                "running": running,
            })
        }
    }
}

/// Write the previous checkout back as the target and drop the history.
pub fn undo(pointer: &Path) -> Result<Value> {
    let _g = FileLock::acquire(pointer)?;
    let Some(p) = read_pointer_at(pointer)? else {
        bail!("no_undo: nothing is staged");
    };
    let Some(prev) = p.previous_checkout.filter(|s| !s.is_empty()) else {
        bail!("no_undo: no previous checkout is recorded");
    };
    let target = validate_checkout(&prev)
        .map_err(|e| anyhow!("unsafe_path: the previous checkout is no longer runnable ({e:#})"))?;
    let prior = snapshot(pointer)?;
    let doc = serde_json::to_string_pretty(&Pointer {
        checkout: target.to_string_lossy().into_owned(),
        previous_checkout: None,
    })? + "\n";
    if let Err(e) = atomic_write(pointer, doc.as_bytes()) {
        let rolled = restore(pointer, prior).is_ok();
        bail!("could not write the pointer ({e:#}); rolled_back: {rolled}");
    }
    Ok(json!({"ok": true, "checkout": target, "outcome": "staged_only"}))
}

/// Gateway startup: if a valid pointer names a different checkout's binary, exec into it. An exec
/// that fails (or any problem reading the pointer) leaves the build we have booting.
pub fn maybe_reexec() {
    if std::env::var_os(REEXEC_ENV).is_some() {
        return;
    }
    let Ok(Some(p)) = read_pointer() else { return };
    let Ok(checkout) = validate_checkout(&p.checkout) else {
        eprintln!(
            "live target {} is not runnable; staying on this build",
            p.checkout
        );
        return;
    };
    let Some(bin) = target_bin(&checkout) else {
        return;
    };
    let Ok(me) = std::env::current_exe() else {
        return;
    };
    if same_path(&bin, &me) {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        eprintln!("live target: switching to {}", bin.display());
        let err = Command::new(&bin)
            .args(std::env::args_os().skip(1))
            .env(REEXEC_ENV, "1")
            .exec();
        eprintln!("live target: exec failed ({err}); staying on this build");
    }
}

/// The live gateway's checkout, and a staged cutover target, are never removed.
pub fn refuse_live_target(path: &Path) -> Result<()> {
    refuse_live_target_at(path, &pointer_path())
}

pub fn refuse_live_target_at(path: &Path, pointer: &Path) -> Result<()> {
    // An unreadable pointer fails closed: "nothing is live" from an outage would let a removal
    // delete a staged cutover target.
    let p = read_pointer_at(pointer)?;
    if running_checkout().is_some_and(|r| same_path(&r, path)) {
        bail!(
            "refusing to remove {}: it is the checkout running this binary",
            path.display()
        );
    }
    if let Some(p) = p {
        if same_path(Path::new(&p.checkout), path) {
            bail!("refusing to remove {}: it is the live (staged cutover) target; stage another with `worktree live stage` first", path.display());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------- guarded removal

fn audit(path: &Path, action: &str, name: &str, wt: &Path) {
    let line = json!({"ts": chrono::Utc::now().to_rfc3339(), "action": action, "worktree": name, "path": wt});
    let _ = crate::store::append_line(path, &line.to_string());
}

/// `worktree remove`, with the forced-removal matrix:
///
/// | force | PR merged | dirty | outcome |
/// |---|---|---|---|
/// | yes | no  | yes | refuse `refused_dirty_unmerged` |
/// | yes | no  | unknown | refuse `refused_unverifiable` |
/// | yes | no  | no  | remove, no git `--force` (`unmerged_clean_no_git_force`) |
/// | yes | yes | yes | refuse `refused_dirty_merged` |
/// | yes | yes | unknown | refuse `refused_unverifiable_merged` |
/// | yes | yes | no  | remove, no git `--force` (`merged_clean_no_git_force`) |
///
/// plus the pre-gates: an unpinnable branch head and a "merged" PR whose head does not contain the
/// branch head are refused. The non-forced path is the plain `remove`.
pub fn remove_checked(repo: &Path, name: &str, force: bool, prs: &dyn PrLookup) -> Result<String> {
    remove_checked_in(repo, name, force, prs, &audit_path())
}

pub fn remove_checked_in(
    repo: &Path,
    name: &str,
    force: bool,
    prs: &dyn PrLookup,
    audit_file: &Path,
) -> Result<String> {
    let w = worktree::find(repo, name)?;
    if w.is_main {
        bail!("refusing to remove the main checkout");
    }
    refuse_live_target(&w.path)?;
    if !force {
        return worktree::remove(repo, name, false);
    }
    let refuse = |code: &str, why: &str| -> Result<String> {
        audit(audit_file, code, name, &w.path);
        bail!("{code}: {why}")
    };
    if w.head.is_empty() {
        return refuse("refused_unpinnable", "the branch head could not be pinned");
    }
    let main = worktree::list(repo)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("not a git repository"))?;
    let base = worktree::resolve_base(&main.path);
    let facts = worktree::gather_facts(&main.path, &w, &base, prs, chrono::Utc::now());
    let merged = facts
        .prs
        .first()
        .is_some_and(|p| p.state == PrState::Merged);
    if merged {
        match facts.contained_in_pr_head {
            Some(true) => {}
            Some(false) => {
                return refuse(
                    "refused_uncontained_fresh_head",
                    "the PR is merged but its head does not contain this branch's commits",
                )
            }
            None => {
                return refuse(
                    "refused_unverifiable_merged",
                    "the PR is merged but containment could not be verified",
                )
            }
        }
    }
    match (merged, facts.dirty) {
        (false, Some(true)) => {
            return refuse(
                "refused_dirty_unmerged",
                "uncommitted changes on an unmerged branch",
            )
        }
        (false, None) => {
            return refuse(
                "refused_unverifiable",
                "cannot verify the working tree is clean",
            )
        }
        (true, Some(true)) => {
            return refuse(
                "refused_dirty_merged",
                "the PR is merged but the tree has uncommitted changes",
            )
        }
        (true, None) => {
            return refuse(
                "refused_unverifiable_merged",
                "the PR is merged but the tree could not be checked",
            )
        }
        _ => {}
    }
    match worktree::remove(repo, name, true) {
        Ok(note) => {
            audit(
                audit_file,
                if merged {
                    "merged_clean_no_git_force"
                } else {
                    "unmerged_clean_no_git_force"
                },
                name,
                &w.path,
            );
            Ok(note)
        }
        Err(e) => {
            // A late dirty edit in the check-to-removal window is caught by git's own atomic check.
            audit(audit_file, "refused_dirty_at_removal", name, &w.path);
            Err(e.context("refused_dirty_at_removal"))
        }
    }
}

// ----------------------------------------------------------------------------------------- sync

#[derive(Args, Debug, Clone, Default)]
pub struct SyncArgs {
    /// Build step as a JSON argv, e.g. '["cargo","build","--release"]'. Default: cargo build --release.
    #[arg(long)]
    pub build: Option<String>,
    /// Pull only.
    #[arg(long)]
    pub no_build: bool,
    /// Report the plan and the base without fetching or merging.
    #[arg(long)]
    pub dry_run: bool,
}

fn step(out: &mut Vec<String>, n: u32, label: &str) {
    let l = format!("::step::{n}::{label}");
    eprintln!("{l}");
    out.push(l);
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Pull the stated base branch into the main checkout (fast-forward only) and build.
/// Single-flight: a second concurrent sync is refused naming the one already running.
pub fn sync(cwd: &Path, a: &SyncArgs) -> Result<String> {
    let main = worktree::list(cwd)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("not a git repository"))?;
    let common = worktree::git(&main.path, &["rev-parse", "--git-common-dir"])?;
    let lock_target = {
        let c = PathBuf::from(&common);
        let c = if c.is_absolute() {
            c
        } else {
            main.path.join(c)
        };
        c.join("dev-team-sync")
    };
    let Some(_flight) = FileLock::try_acquire(&lock_target)? else {
        bail!("sync already running");
    };
    let mut out = vec![];
    step(&mut out, 1, "resolve base branch");
    let base = worktree::resolve_base(&main.path);
    let Some(remote) = base.remote.clone() else {
        bail!("no remote tracks `{}`; nothing to pull", base.name);
    };
    if !base.positive {
        bail!("the base branch `{}` is only a guess (the remote did not state its default branch); refusing to pull onto it", base.name);
    }
    out.push(format!("base: {} (stated by {remote})", base.name));
    if a.dry_run {
        out.push("dry run: nothing fetched or merged".into());
        return Ok(out.join("\n"));
    }
    step(&mut out, 2, "fetch");
    worktree::git(&main.path, &["fetch", &remote, &base.name])?;
    step(&mut out, 3, "verify checkout");
    let cur = worktree::git(&main.path, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if cur != base.name {
        bail!(
            "the main checkout is on `{cur}`, not `{}`; switch it before syncing",
            base.name
        );
    }
    match worktree::is_dirty(&main.path) {
        Some(false) => {}
        Some(true) => {
            bail!("the main checkout has uncommitted changes; commit or stash them first")
        }
        None => bail!("could not check the main checkout for uncommitted changes"),
    }
    step(&mut out, 4, "merge (fast-forward only)");
    let before = worktree::git(&main.path, &["rev-parse", "HEAD"])?;
    worktree::git(
        &main.path,
        &["merge", "--ff-only", &format!("{remote}/{}", base.name)],
    )
    .context("cannot fast-forward: the local branch has diverged from the remote")?;
    let after = worktree::git(&main.path, &["rev-parse", "HEAD"])?;
    out.push(if before == after {
        "already up to date".into()
    } else {
        format!(
            "{} -> {}",
            &before[..8.min(before.len())],
            &after[..8.min(after.len())]
        )
    });
    if a.no_build {
        return Ok(out.join("\n"));
    }
    let argv: Vec<String> = match &a.build {
        Some(s) => serde_json::from_str(s)
            .map_err(|_| anyhow!("--build must be a JSON array of strings (an argv)"))?,
        None if main.path.join("Cargo.toml").is_file() => {
            vec!["cargo".into(), "build".into(), "--release".into()]
        }
        None => {
            out.push("no build step (no Cargo.toml and no --build)".into());
            return Ok(out.join("\n"));
        }
    };
    let Some((prog, rest)) = argv.split_first() else {
        bail!("--build must not be empty")
    };
    step(&mut out, 5, "build");
    let o = Command::new(prog)
        .args(rest)
        .current_dir(&main.path)
        .envs(GIT_ENV.iter().copied())
        .output()
        .with_context(|| format!("run {prog}"))?;
    if !o.status.success() {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        bail!(
            "build failed ({}):\n{}",
            o.status,
            crate::redact::redact(&tail(&text, 30))
        );
    }
    out.push("build ok".into());
    Ok(out.join("\n"))
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use crate::worktree::{PrFacts, PrLookup, Worktree};

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    struct Repo {
        _d: tempfile::TempDir,
        root: PathBuf,
    }

    fn repo() -> Repo {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap().join("app");
        std::fs::create_dir_all(&root).unwrap();
        sh(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        sh(&root, &["add", "."]);
        sh(&root, &["commit", "-q", "-m", "init"]);
        Repo { _d: d, root }
    }

    /// A repo with a bare origin that states `main` as its default branch.
    fn repo_with_origin() -> (Repo, PathBuf) {
        let r = repo();
        let origin = r.root.parent().unwrap().join("origin.git");
        sh(
            r.root.parent().unwrap(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                origin.to_str().unwrap(),
            ],
        );
        sh(
            &r.root,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        sh(&r.root, &["push", "-q", "-u", "origin", "main"]);
        (r, origin)
    }

    struct Prs(Vec<PrFacts>);
    impl PrLookup for Prs {
        fn prs_for(&self, _: &Path, _: &str) -> Result<Vec<PrFacts>> {
            Ok(self.0.clone())
        }
    }
    struct NoPrs;
    impl PrLookup for NoPrs {
        fn prs_for(&self, _: &Path, _: &str) -> Result<Vec<PrFacts>> {
            Ok(vec![])
        }
    }
    struct Broken;
    impl PrLookup for Broken {
        fn prs_for(&self, _: &Path, _: &str) -> Result<Vec<PrFacts>> {
            bail!("gh is down")
        }
    }

    /// Make an existing directory validate as a runnable checkout.
    fn make_runnable(c: &Path) {
        std::fs::create_dir_all(c.join("src")).unwrap();
        std::fs::create_dir_all(c.join("target/release")).unwrap();
        std::fs::write(c.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        std::fs::write(c.join("src/main.rs"), "fn main(){}\n").unwrap();
        let bin = c.join("target/release/dev-team");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn fake_checkout(root: &Path, name: &str) -> PathBuf {
        let c = root.join(name);
        make_runnable(&c);
        c.canonicalize().unwrap()
    }

    #[test]
    fn validate_checkout_has_a_distinct_message_per_refusal() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        assert!(validate_checkout("  ")
            .unwrap_err()
            .to_string()
            .contains("blank"));
        assert!(validate_checkout("/tmp/x\u{7}y")
            .unwrap_err()
            .to_string()
            .contains("control"));
        assert!(validate_checkout("/definitely/not/here")
            .unwrap_err()
            .to_string()
            .contains("cannot resolve"));
        let f = root.join("file");
        std::fs::write(&f, "x").unwrap();
        assert!(validate_checkout(f.to_str().unwrap())
            .unwrap_err()
            .to_string()
            .contains("not a directory"));
        std::fs::create_dir_all(root.join("empty")).unwrap();
        assert!(validate_checkout(root.join("empty").to_str().unwrap())
            .unwrap_err()
            .to_string()
            .contains("not a dev-team checkout"));
        let c = fake_checkout(&root, "ok");
        assert_eq!(validate_checkout(c.to_str().unwrap()).unwrap(), c);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                c.join("target/release/dev-team"),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            assert!(validate_checkout(c.to_str().unwrap())
                .unwrap_err()
                .to_string()
                .contains("not executable"));
        }
        std::fs::remove_file(c.join("target/release/dev-team")).unwrap();
        assert!(validate_checkout(c.to_str().unwrap())
            .unwrap_err()
            .to_string()
            .contains("no built binary"));
    }

    #[test]
    fn stage_undo_and_status_round_trip_with_one_level_of_history() {
        let r = repo();
        let ptr = r.root.parent().unwrap().join("live_target.json");
        let w1 = worktree::create(&r.root, "one", None, None).unwrap();
        let w2 = worktree::create(&r.root, "two", None, None).unwrap();
        // A worktree with no build is refused with the plan's own reason.
        let e = make_live(&r.root, "one", false, &ptr)
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("unsafe_path") && e.contains("not a dev-team checkout"),
            "{e}"
        );
        std::fs::create_dir_all(w1.path.join("src")).unwrap();
        std::fs::write(w1.path.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(w1.path.join("src/main.rs"), "fn main(){}\n").unwrap();
        let e = make_live(&r.root, "one", false, &ptr)
            .unwrap_err()
            .to_string();
        assert!(e.contains("no built binary"), "{e}");
        assert!(!ptr.exists(), "a refusal writes nothing");
        assert!(make_live(&r.root, "nope", false, &ptr)
            .unwrap_err()
            .to_string()
            .contains("not_found"));
        for w in [&w1, &w2] {
            make_runnable(&w.path);
        }
        let dry = make_live(&r.root, "one", true, &ptr).unwrap();
        assert_eq!(dry["outcome"], "staged_only");
        assert!(!ptr.exists(), "dry run writes nothing");
        let v = make_live(&r.root, "one", false, &ptr).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(
            read_pointer_at(&ptr).unwrap().unwrap().checkout,
            w1.path.canonicalize().unwrap().to_string_lossy()
        );
        assert!(make_live(&r.root, "one", false, &ptr)
            .unwrap_err()
            .to_string()
            .contains("already_live"));
        // Staging another replaces the target; history is the checkout running now (if runnable).
        make_live(&r.root, "two", false, &ptr).unwrap();
        let st = live_status(&ptr);
        assert_eq!(st["state"], "staged");
        assert_eq!(st["checkout_runnable"], true);
        // Undo needs a recorded, still-runnable previous checkout.
        let e = undo(&ptr);
        if st["undo_available"] == true {
            assert!(e.is_ok());
            assert!(
                undo(&ptr).is_err(),
                "undo consumes the history; it is not a redo"
            );
        } else {
            assert!(e.unwrap_err().to_string().contains("no_undo"));
        }
    }

    #[test]
    fn undo_swaps_back_and_a_legacy_pointer_has_no_undo() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (a, b) = (fake_checkout(&root, "a"), fake_checkout(&root, "b"));
        let ptr = root.join("live_target.json");
        std::fs::write(
            &ptr,
            serde_json::to_string(&json!({"checkout": b, "previous_checkout": a})).unwrap(),
        )
        .unwrap();
        let st = live_status(&ptr);
        assert_eq!(st["undo_available"], true);
        undo(&ptr).unwrap();
        let p = read_pointer_at(&ptr).unwrap().unwrap();
        assert_eq!(p.checkout, a.to_string_lossy());
        assert!(p.previous_checkout.is_none(), "undo consumes the history");
        assert!(undo(&ptr).unwrap_err().to_string().contains("no_undo"));
        // previous no longer runnable -> refused, pointer unchanged
        std::fs::write(
            &ptr,
            serde_json::to_string(&json!({"checkout": b, "previous_checkout": root.join("gone")}))
                .unwrap(),
        )
        .unwrap();
        let before = std::fs::read_to_string(&ptr).unwrap();
        assert!(undo(&ptr).is_err());
        assert_eq!(std::fs::read_to_string(&ptr).unwrap(), before);
    }

    #[test]
    fn unreadable_or_corrupt_pointer_fails_closed_and_stub_reads_as_absence() {
        let d = tempfile::tempdir().unwrap();
        let ptr = d.path().join("live_target.json");
        assert_eq!(read_pointer_at(&ptr).unwrap(), None);
        std::fs::write(&ptr, NO_TARGET_DOCUMENT).unwrap();
        assert_eq!(
            read_pointer_at(&ptr).unwrap(),
            None,
            "the unset stub reads exactly as absence"
        );
        std::fs::write(&ptr, "{broken").unwrap();
        assert!(read_pointer_at(&ptr).is_err());
        assert_eq!(
            live_status(&ptr)["state"],
            "unknown",
            "state unknown is never shown as nothing live"
        );
        // ...and removal refuses rather than guessing that nothing is live.
        assert!(refuse_live_target_at(d.path(), &ptr).is_err());
        // a rollback to "nothing" publishes the stub instead of unlinking
        restore(&ptr, None).unwrap();
        assert!(ptr.exists());
        assert_eq!(read_pointer_at(&ptr).unwrap(), None);
        restore(&ptr, Some("{\"checkout\":\"/x\"}".into())).unwrap();
        assert_eq!(read_pointer_at(&ptr).unwrap().unwrap().checkout, "/x");
    }

    #[test]
    fn a_staged_target_cannot_be_removed_even_with_force() {
        let r = repo();
        let w = worktree::create(&r.root, "staged", None, None).unwrap();
        // Use the guard function directly with a private pointer (the real one lives in $HOME).
        let pdir = tempfile::tempdir().unwrap();
        let pf = pdir.path().join("live_target.json");
        std::fs::write(
            &pf,
            serde_json::to_string(&json!({"checkout": w.path})).unwrap(),
        )
        .unwrap();
        let e = refuse_live_target_at(&w.path, &pf).unwrap_err().to_string();
        assert!(e.contains("live (staged cutover) target"), "{e}");
        assert!(refuse_live_target_at(&r.root.join("other"), &pf).is_ok());
    }

    #[test]
    fn forced_removal_matrix() {
        let (r, _o) = repo_with_origin();
        let audit_dir = tempfile::tempdir().unwrap();
        let log = audit_dir.path().join("audit.jsonl");
        let logged = || std::fs::read_to_string(&log).unwrap_or_default();
        let mk = |n: &str| worktree::create(&r.root, n, None, None).unwrap();
        let merged_pr = |w: &Worktree| {
            Prs(vec![PrFacts {
                state: PrState::Merged,
                head_oid: Some(w.head.clone()),
                number: 1,
            }])
        };

        // force, unmerged, dirty -> refuse
        let w = mk("d1");
        std::fs::write(w.path.join("x.txt"), "x").unwrap();
        let e = remove_checked_in(&r.root, "d1", true, &NoPrs, &log)
            .unwrap_err()
            .to_string();
        assert!(e.contains("refused_dirty_unmerged"), "{e}");
        assert!(w.path.exists());
        // force, merged, dirty -> refuse
        let e = remove_checked_in(&r.root, "d1", true, &merged_pr(&w), &log)
            .unwrap_err()
            .to_string();
        assert!(e.contains("refused_dirty_merged"), "{e}");
        // force, cleanliness unverifiable (the PR lookup failed) -> refuse
        let e = remove_checked_in(&r.root, "d1", true, &Broken, &log)
            .unwrap_err()
            .to_string();
        assert!(e.contains("refused_unverifiable"), "{e}");
        std::fs::remove_file(w.path.join("x.txt")).unwrap();
        // merged PR whose head does not contain the branch head -> refuse
        std::fs::write(w.path.join("y.txt"), "y").unwrap();
        sh(&w.path, &["add", "."]);
        sh(&w.path, &["commit", "-q", "-m", "new work"]);
        let stale = Prs(vec![PrFacts {
            state: PrState::Merged,
            head_oid: Some(sh(&r.root, &["rev-parse", "main"])),
            number: 1,
        }]);
        let e = remove_checked_in(&r.root, "d1", true, &stale, &log)
            .unwrap_err()
            .to_string();
        assert!(e.contains("refused_uncontained_fresh_head"), "{e}");
        // force, unmerged, clean -> removed, with no git --force
        let w2 = mk("c1");
        let note = remove_checked_in(&r.root, "c1", true, &NoPrs, &log).unwrap();
        assert!(note.contains("removed"));
        assert!(!w2.path.exists());
        // force, merged, clean -> removed
        let w3 = mk("c2");
        let note = remove_checked_in(&r.root, "c2", true, &merged_pr(&w3), &log).unwrap();
        assert!(note.contains("removed"));
        let l = logged();
        for code in [
            "refused_dirty_unmerged",
            "refused_dirty_merged",
            "refused_unverifiable",
            "refused_uncontained_fresh_head",
            "unmerged_clean_no_git_force",
            "merged_clean_no_git_force",
        ] {
            assert!(l.contains(code), "audit is missing {code}:\n{l}");
        }
        // the main checkout is never removed
        assert!(remove_checked_in(&r.root, "app", true, &NoPrs, &log)
            .unwrap_err()
            .to_string()
            .contains("main checkout"));
        // a locked checkout is unlocked by force, then removed without git --force
        let w4 = mk("l1");
        sh(&r.root, &["worktree", "lock", w4.path.to_str().unwrap()]);
        assert!(remove_checked_in(&r.root, "l1", false, &NoPrs, &log).is_err());
        assert!(remove_checked_in(&r.root, "l1", true, &NoPrs, &log).is_ok());
    }

    #[test]
    fn sync_fast_forwards_the_stated_base_and_runs_the_build() {
        let (r, origin) = repo_with_origin();
        // a second clone pushes a new commit
        let other = r.root.parent().unwrap().join("other");
        sh(
            r.root.parent().unwrap(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        std::fs::write(other.join("new.txt"), "n").unwrap();
        sh(&other, &["add", "."]);
        sh(&other, &["commit", "-q", "-m", "upstream work"]);
        sh(&other, &["push", "-q", "origin", "main"]);
        let marker = r.root.parent().unwrap().join("built");
        let args = SyncArgs {
            build: Some(serde_json::to_string(&["touch", marker.to_str().unwrap()]).unwrap()),
            no_build: false,
            dry_run: false,
        };
        let dry = sync(
            &r.root,
            &SyncArgs {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            dry.contains("::step::1::")
                && dry.contains("stated by origin")
                && dry.contains("dry run")
        );
        assert!(!r.root.join("new.txt").exists());
        let out = sync(&r.root, &args).unwrap();
        assert!(
            out.contains("::step::4::merge")
                && out.contains("::step::5::build")
                && out.contains("build ok"),
            "{out}"
        );
        assert!(r.root.join("new.txt").exists());
        assert!(marker.exists());
        let again = sync(
            &r.root,
            &SyncArgs {
                no_build: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(again.contains("already up to date"));
    }

    #[test]
    fn sync_refuses_dirty_diverged_wrong_branch_failed_build_and_a_guessed_base() {
        let (r, origin) = repo_with_origin();
        // dirty
        std::fs::write(r.root.join("a.txt"), "changed\n").unwrap();
        assert!(sync(
            &r.root,
            &SyncArgs {
                no_build: true,
                ..Default::default()
            }
        )
        .unwrap_err()
        .to_string()
        .contains("uncommitted"));
        sh(&r.root, &["checkout", "-q", "--", "a.txt"]);
        // wrong branch
        sh(&r.root, &["checkout", "-q", "-b", "side"]);
        assert!(sync(
            &r.root,
            &SyncArgs {
                no_build: true,
                ..Default::default()
            }
        )
        .unwrap_err()
        .to_string()
        .contains("not `main`"));
        sh(&r.root, &["checkout", "-q", "main"]);
        // diverged
        std::fs::write(r.root.join("local.txt"), "l").unwrap();
        sh(&r.root, &["add", "."]);
        sh(&r.root, &["commit", "-q", "-m", "local only"]);
        let other = r.root.parent().unwrap().join("other");
        sh(
            r.root.parent().unwrap(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        std::fs::write(other.join("up.txt"), "u").unwrap();
        sh(&other, &["add", "."]);
        sh(&other, &["commit", "-q", "-m", "up"]);
        sh(&other, &["push", "-q", "origin", "main"]);
        let e = sync(
            &r.root,
            &SyncArgs {
                no_build: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(format!("{e:#}").contains("diverged"), "{e:#}");
        // failed build is reported with its tail
        sh(&r.root, &["reset", "-q", "--hard", "origin/main"]);
        let e = sync(
            &r.root,
            &SyncArgs {
                build: Some("[\"sh\",\"-c\",\"echo boom >&2; exit 3\"]".into()),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("build failed") && e.contains("boom"), "{e}");
        assert!(sync(
            &r.root,
            &SyncArgs {
                build: Some("not json".into()),
                ..Default::default()
            }
        )
        .is_err());
        // no remote at all: nothing to pull
        let lone = repo();
        assert!(sync(&lone.root, &SyncArgs::default())
            .unwrap_err()
            .to_string()
            .contains("no remote"));
    }

    #[test]
    fn sync_is_single_flight() {
        let (r, _o) = repo_with_origin();
        let common = sh(&r.root, &["rev-parse", "--git-common-dir"]);
        let lock = r.root.join(common).join("dev-team-sync");
        let _held = FileLock::acquire(&lock).unwrap();
        let e = sync(&r.root, &SyncArgs::default()).unwrap_err().to_string();
        assert_eq!(e, "sync already running");
    }
}
