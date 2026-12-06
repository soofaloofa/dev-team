//! Worktree helpers (the dev-fleet checkout lifecycle): list, create, prune, rebase, remove.
//!
//! Ported from the Dev Fleet app's repository layer without the app: discovery drops records git
//! flags `prunable` (and locked records whose `.git` is gone) but never the main checkout; the base
//! branch is *stated* by the remote's live `HEAD` or *guessed* locally, and a rebase refuses to
//! rewrite commits onto a guess; prune removes only worktrees whose PR merged with the branch head
//! contained in the PR head (never `git cherry`, which cannot see squash merges), with the closed and
//! empty classes manual; the main checkout is never removed.
//!
//! Every git call carries the environment hardening that neutralises config-driven execution (a repo
//! can name programs git would spawn: fsmonitor, hooks path, ssh command, signature display) and pins
//! the real object graph and no optional locks on reads.
use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Empty and fresh worktrees younger than this are kept.
pub const EMPTY_STALE_HOURS: i64 = 48;
const LOCAL_BASE_CANDIDATES: &[&str] = &["main", "master"];

// ---------------------------------------------------------------------------------------------
// git plumbing

/// Environment injected into every git call (precedence of `git -c`, over every config file,
/// including an agent-writable repo-local one).
pub const GIT_ENV: &[(&str, &str)] = &[
    ("GIT_ALLOW_PROTOCOL", "file:git:http:https:ssh"),
    ("GIT_PROTOCOL_FROM_USER", "0"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_NO_REPLACE_OBJECTS", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_CONFIG_COUNT", "4"),
    ("GIT_CONFIG_KEY_0", "core.fsmonitor"),
    ("GIT_CONFIG_VALUE_0", "false"),
    ("GIT_CONFIG_KEY_1", "core.hooksPath"),
    ("GIT_CONFIG_VALUE_1", "/dev/null"),
    ("GIT_CONFIG_KEY_2", "core.sshCommand"),
    ("GIT_CONFIG_VALUE_2", "ssh"),
    ("GIT_CONFIG_KEY_3", "log.showSignature"),
    ("GIT_CONFIG_VALUE_3", "false"),
];

pub(crate) fn git_raw(dir: &Path, args: &[&str]) -> Result<Output> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .envs(GIT_ENV.iter().copied())
        .output()
        .context("run git")
}

/// stdout (trimmed) of a git command that must succeed.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let o = git_raw(dir, args)?;
    if !o.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Exit status as a tri-state: `Some(true)` 0, `Some(false)` 1, `None` anything else.
pub(crate) fn git_bool(dir: &Path, args: &[&str]) -> Option<bool> {
    match git_raw(dir, args).ok()?.status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

/// Reject names that would be read as options or range separators.
pub fn plausible_branch_name(n: &str) -> bool {
    !n.is_empty()
        && !n.starts_with('-')
        && !n.starts_with('/')
        && !n.ends_with('/')
        && !n.ends_with(".lock")
        && !n.contains("..")
        && !n.contains("//")
        && !n.contains("@{")
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c))
}

// ---------------------------------------------------------------------------------------------
// Discovery

#[derive(Debug, Clone, PartialEq)]
pub struct Worktree {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub bare: bool,
    pub locked: Option<String>,
    pub prunable: Option<String>,
    pub is_main: bool,
}

impl Worktree {
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// Parse `git worktree list --porcelain` (the first record is the primary checkout).
pub fn parse_porcelain(text: &str) -> Vec<Worktree> {
    let mut out: Vec<Worktree> = vec![];
    let mut cur: Option<Worktree> = None;
    for line in text.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if let Some(w) = cur.take() {
                out.push(w);
            }
            continue;
        }
        let (k, v) = line.split_once(' ').unwrap_or((line, ""));
        match k {
            "worktree" => {
                cur = Some(Worktree {
                    path: PathBuf::from(v),
                    head: String::new(),
                    branch: None,
                    bare: false,
                    locked: None,
                    prunable: None,
                    is_main: out.is_empty(),
                })
            }
            "HEAD" => {
                if let Some(c) = cur.as_mut() {
                    c.head = v.to_string()
                }
            }
            "branch" => {
                if let Some(c) = cur.as_mut() {
                    c.branch = Some(v.strip_prefix("refs/heads/").unwrap_or(v).to_string())
                }
            }
            "bare" => {
                if let Some(c) = cur.as_mut() {
                    c.bare = true
                }
            }
            "locked" => {
                if let Some(c) = cur.as_mut() {
                    c.locked = Some(v.to_string())
                }
            }
            "prunable" => {
                if let Some(c) = cur.as_mut() {
                    c.prunable = Some(v.to_string())
                }
            }
            _ => {}
        }
    }
    out
}

/// Worktrees of the repository containing `repo`. Records git flags `prunable` are dropped; git never
/// flags a LOCKED record prunable, so a locked record whose checkout is gone is dropped too, or it
/// stays a ghost row whose every git read fails. The primary checkout is never dropped.
pub fn list(repo: &Path) -> Result<Vec<Worktree>> {
    let text = git(repo, &["worktree", "list", "--porcelain"])?;
    Ok(parse_porcelain(&text)
        .into_iter()
        .filter(|w| {
            w.is_main
                || (w.prunable.is_none() && !(w.locked.is_some() && !w.path.join(".git").exists()))
        })
        .collect())
}

/// The named worktree. A name shared by several checkouts is ambiguous and refused.
pub fn find(repo: &Path, name: &str) -> Result<Worktree> {
    let all = list(repo)?;
    let hits: Vec<&Worktree> = all
        .iter()
        .filter(|w| w.name() == name || w.branch.as_deref() == Some(name))
        .collect();
    match hits.len() {
        0 => bail!("worktree not found: {name}"),
        1 => Ok(hits[0].clone()),
        _ => bail!(
            "ambiguous worktree name `{name}` ({} checkouts share it)",
            hits.len()
        ),
    }
}

pub fn is_dirty(path: &Path) -> Option<bool> {
    git(path, &["status", "--porcelain"])
        .ok()
        .map(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------------------------
// Base branch

#[derive(Debug, Clone, PartialEq)]
pub struct Base {
    pub name: String,
    /// The repository STATED this (the remote's live HEAD); false = guessed locally.
    pub positive: bool,
    pub remote: Option<String>,
}

fn remotes(repo: &Path) -> Vec<String> {
    git(repo, &["remote"])
        .map(|s| s.lines().map(String::from).collect())
        .unwrap_or_default()
}

/// The remote's live advertised HEAD branch (not the local tracking ref, which is recorded once and
/// never refreshed by fetch).
fn remote_head(repo: &Path, remote: &str) -> Option<String> {
    let out = git(repo, &["ls-remote", "--symref", remote, "HEAD"]).ok()?;
    out.lines()
        .find_map(|l| l.strip_prefix("ref: refs/heads/"))
        .and_then(|l| l.split_whitespace().next())
        .map(String::from)
        .filter(|n| plausible_branch_name(n))
}

/// Resolve the base branch in two passes: the remote the checkout tracks gives a provisional base;
/// the base's OWN configured remote then re-verifies it.
pub fn resolve_base(repo: &Path) -> Base {
    let current = git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|b| b != "HEAD");
    let remotes = remotes(repo);
    let tracked = current
        .as_deref()
        .and_then(|b| git(repo, &["config", &format!("branch.{b}.remote")]).ok())
        .filter(|r| remotes.contains(r) || r == ".")
        .or_else(|| remotes.iter().find(|r| *r == "origin").cloned())
        .or_else(|| (remotes.len() == 1).then(|| remotes[0].clone()));
    if let Some(r1) = tracked.as_deref().filter(|r| *r != ".") {
        if let Some(base) = remote_head(repo, r1) {
            let own = git(repo, &["config", &format!("branch.{base}.remote")])
                .ok()
                .filter(|r| remotes.contains(r));
            return match own {
                Some(r2) if r2 != r1 => match remote_head(repo, &r2) {
                    Some(b2) if b2 == base => Base {
                        name: base,
                        positive: true,
                        remote: Some(r2),
                    },
                    _ => Base {
                        name: base,
                        positive: false,
                        remote: Some(r2),
                    },
                },
                _ => Base {
                    name: base,
                    positive: true,
                    remote: Some(r1.to_string()),
                },
            };
        }
    }
    for c in LOCAL_BASE_CANDIDATES {
        if git_bool(
            repo,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{c}"),
            ],
        ) == Some(true)
        {
            return Base {
                name: (*c).into(),
                positive: false,
                remote: tracked,
            };
        }
    }
    Base {
        name: current.unwrap_or_else(|| "main".into()),
        positive: false,
        remote: tracked,
    }
}

// ---------------------------------------------------------------------------------------------
// Create

/// Create a worktree for `name` (branch `name`, started from the base) under `<repo>/.worktrees/`
/// unless `dir` says otherwise. The directory is kept out of `git status` via `.git/info/exclude`.
pub fn create(repo: &Path, name: &str, base: Option<&str>, dir: Option<&Path>) -> Result<Worktree> {
    if !plausible_branch_name(name) || name.contains('/') {
        bail!("invalid worktree name `{name}` (letters, digits, `.`, `_`, `-`)");
    }
    let main = list(repo)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("not a git repository"))?;
    let path = match dir {
        Some(d) => d.to_path_buf(),
        None => main.path.join(".worktrees").join(name),
    };
    if path.exists() {
        bail!("{} already exists", path.display());
    }
    let start = match base {
        Some(b) => {
            if !plausible_branch_name(b) {
                bail!("invalid base `{b}`");
            }
            b.to_string()
        }
        None => {
            let b = resolve_base(&main.path);
            match &b.remote {
                Some(r)
                    if git_bool(
                        &main.path,
                        &[
                            "show-ref",
                            "--verify",
                            "--quiet",
                            &format!("refs/remotes/{r}/{}", b.name),
                        ],
                    ) == Some(true) =>
                {
                    format!("{r}/{}", b.name)
                }
                _ => b.name,
            }
        }
    };
    let exists = git_bool(
        &main.path,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    ) == Some(true);
    let p = path.to_string_lossy().into_owned();
    if exists {
        git(&main.path, &["worktree", "add", &p, name])?;
    } else {
        git(&main.path, &["worktree", "add", "-b", name, &p, &start])?;
    }
    if dir.is_none() {
        if let Ok(gd) = git(&main.path, &["rev-parse", "--git-common-dir"]) {
            let gd = if Path::new(&gd).is_absolute() {
                PathBuf::from(gd)
            } else {
                main.path.join(gd)
            };
            let ex = gd.join("info").join("exclude");
            let cur = std::fs::read_to_string(&ex).unwrap_or_default();
            if !cur.lines().any(|l| l.trim() == "/.worktrees/") {
                let _ = std::fs::create_dir_all(gd.join("info"));
                let _ = std::fs::write(
                    &ex,
                    format!(
                        "{cur}{}/.worktrees/\n",
                        if cur.is_empty() || cur.ends_with('\n') {
                            ""
                        } else {
                            "\n"
                        }
                    ),
                );
            }
        }
    }
    find(&main.path, name)
}

// ---------------------------------------------------------------------------------------------
// Remove

/// Remove a worktree and delete its branch with `-d` (never `-D`). The main checkout is always
/// refused, with or without `force`; git itself refuses a dirty or locked checkout unless forced.
pub fn remove(repo: &Path, name: &str, force: bool) -> Result<String> {
    let w = find(repo, name)?;
    if w.is_main {
        bail!("refusing to remove the main checkout");
    }
    if w.locked.is_some() && !force {
        bail!(
            "{} is locked (use --force to unlock and remove)",
            w.path.display()
        );
    }
    // The live gateway's checkout and a staged cutover target are never removed, forced or not.
    crate::devfleet::refuse_live_target(&w.path)?;
    let main = list(repo)?.into_iter().next().unwrap();
    let p = w.path.to_string_lossy().into_owned();
    // `git worktree remove --force` is unreachable: `force` only unlocks a locked checkout. A dirty
    // tree is always refused by git's own atomic check, even if edited a moment after our checks.
    if force && w.locked.is_some() {
        git(&main.path, &["worktree", "unlock", &p])?;
    }
    git(&main.path, &["worktree", "remove", &p])?;
    let mut note = format!("removed {}", w.path.display());
    if let Some(b) = &w.branch {
        // Safe delete only: refuses a branch with unmerged work rather than losing it.
        match git(&main.path, &["branch", "-d", b]) {
            Ok(_) => note.push_str(&format!("; deleted branch {b}")),
            Err(e) => note.push_str(&format!("; kept branch {b} ({e})")),
        }
    }
    Ok(note)
}

// ---------------------------------------------------------------------------------------------
// Rebase

#[derive(Debug, Clone, PartialEq)]
pub enum RebaseOutcome {
    UpToDate,
    Rebased {
        onto: String,
    },
    /// The replay conflicted and was aborted; the worktree is as it was.
    Conflict {
        files: Vec<String>,
    },
}

/// Rebase a worktree's branch onto `{remote}/{base}`. Refused while the base is a guess: a rebase
/// rewrites commits and returns ok with no rollback once the replay is clean. The base is
/// re-resolved immediately before the gate (a long-lived process would otherwise hold a stale one).
pub fn rebase(repo: &Path, name: &str) -> Result<RebaseOutcome> {
    let w = find(repo, name)?;
    if w.is_main {
        bail!("refusing to rebase the main checkout");
    }
    if w.branch.is_none() {
        bail!("{} has a detached HEAD", w.path.display());
    }
    if is_dirty(&w.path) != Some(false) {
        bail!(
            "{} has uncommitted changes (or its state could not be read)",
            w.path.display()
        );
    }
    let main = list(repo)?.into_iter().next().unwrap();
    let base = resolve_base(&main.path);
    if !base.positive {
        bail!(
            "refused: the default branch `{}` is a guess (no remote stated it); rebasing would rewrite \
             commits onto a base that was never verified",
            base.name
        );
    }
    let remote = base
        .remote
        .clone()
        .ok_or_else(|| anyhow!("no remote for the base branch"))?;
    git(&w.path, &["fetch", "--quiet", &remote, &base.name])?;
    let onto = format!("{remote}/{}", base.name);
    if git_bool(&w.path, &["merge-base", "--is-ancestor", &onto, "HEAD"]) == Some(true) {
        return Ok(RebaseOutcome::UpToDate);
    }
    let o = git_raw(&w.path, &["rebase", &onto])?;
    if o.status.success() {
        return Ok(RebaseOutcome::Rebased { onto });
    }
    let files: Vec<String> = git(&w.path, &["diff", "--name-only", "--diff-filter=U"])
        .map(|s| s.lines().map(String::from).collect())
        .unwrap_or_default();
    let _ = git_raw(&w.path, &["rebase", "--abort"]);
    if files.is_empty() {
        bail!(
            "rebase failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(RebaseOutcome::Conflict { files })
}

// ---------------------------------------------------------------------------------------------
// Prune

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Merged,
    Closed,
    Open,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PrFacts {
    pub state: PrState,
    pub head_oid: Option<String>,
    pub number: u64,
}

/// Everything the verdict reads, gathered up front so the verdict is a pure function.
#[derive(Debug, Clone)]
pub struct Facts {
    pub is_main: bool,
    pub dirty: Option<bool>,
    pub head: String,
    /// PRs for the branch head, newest first (more than one means a reused branch name).
    pub prs: Vec<PrFacts>,
    /// Is the branch head an ancestor of the PR head (`None` = could not tell)?
    pub contained_in_pr_head: Option<bool>,
    pub own_commits: u32,
    pub age_hours: i64,
    pub locked: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PruneVerdict {
    pub code: &'static str,
    /// Eligible at all (otherwise kept, with `code` as the reason).
    pub eligible: bool,
    /// Eligible only through the manual path (`closed`, `empty`); the auto reaper takes `merged` only.
    pub manual_only: bool,
    pub unmerged_commits: Option<u32>,
}

fn kept(code: &'static str) -> PruneVerdict {
    PruneVerdict {
        code,
        eligible: false,
        manual_only: false,
        unmerged_commits: None,
    }
}

/// One verdict code per worktree. Classes: PR merged (head contained in the PR head, not dirty),
/// PR closed unmerged (same check; nothing guarantees the content reached the base, so manual
/// only), empty and stale (no own commits, clean, older than 48h; manual only).
pub fn prunable(f: &Facts) -> PruneVerdict {
    if f.is_main {
        return kept("main");
    }
    if f.locked {
        return kept("locked");
    }
    let Some(dirty) = f.dirty else {
        return kept("dirty_check_failed");
    };
    // A reused branch name could authorise removing new work: any OPEN PR vetoes.
    if f.prs.iter().any(|p| p.state == PrState::Open) {
        return kept("open_pr");
    }
    if let Some(pr) = f.prs.first() {
        let (ok_code, dirty_code, unverified, new_commits) = match pr.state {
            PrState::Merged => (
                "merged",
                "merged_dirty",
                "merged_unverified",
                "merged_new_commits",
            ),
            _ => (
                "closed",
                "closed_dirty",
                "closed_unverified",
                "closed_new_commits",
            ),
        };
        if dirty {
            return kept(dirty_code);
        }
        if pr.head_oid.is_none() || f.head.is_empty() || f.contained_in_pr_head.is_none() {
            return kept(unverified);
        }
        if f.contained_in_pr_head == Some(false) {
            return kept(new_commits);
        }
        return PruneVerdict {
            code: ok_code,
            eligible: true,
            manual_only: pr.state == PrState::Closed,
            unmerged_commits: (pr.state == PrState::Closed && f.own_commits > 0)
                .then_some(f.own_commits),
        };
    }
    if f.own_commits == 0 && !dirty {
        return if f.age_hours >= EMPTY_STALE_HOURS {
            PruneVerdict {
                code: "empty",
                eligible: true,
                manual_only: true,
                unmerged_commits: None,
            }
        } else {
            kept("fresh")
        };
    }
    kept("active")
}

pub trait PrLookup {
    /// Every PR (any state) whose head branch is `branch`, newest first.
    fn prs_for(&self, repo: &Path, branch: &str) -> Result<Vec<PrFacts>>;
}

/// `gh pr list --head <branch> --state all`: resolves a merged PR whose head branch was deleted on
/// merge (which `gh pr view <branch>` would not), and reads the whole set so an OPEN PR is seen.
pub struct GhPrLookup;

impl PrLookup for GhPrLookup {
    fn prs_for(&self, repo: &Path, branch: &str) -> Result<Vec<PrFacts>> {
        let o = Command::new("gh")
            .current_dir(repo)
            .args([
                "pr",
                "list",
                "--head",
                branch,
                "--state",
                "all",
                "-L",
                "50",
                "--json",
                "number,state,headRefOid",
            ])
            .output()
            .context("run gh")?;
        if !o.status.success() {
            bail!("gh pr list: {}", String::from_utf8_lossy(&o.stderr).trim());
        }
        let v: Value = serde_json::from_slice(&o.stdout)?;
        let rows = v.as_array().cloned().unwrap_or_default();
        // The head is requested one row past a ceiling in spirit: a head with more PRs than we
        // read fails closed rather than authorising removal.
        if rows.len() >= 50 {
            bail!("branch `{branch}` has 50 or more PRs; refusing to decide");
        }
        Ok(rows
            .iter()
            .map(|r| PrFacts {
                number: r["number"].as_u64().unwrap_or(0),
                state: match r["state"].as_str().unwrap_or("") {
                    "MERGED" => PrState::Merged,
                    "OPEN" => PrState::Open,
                    _ => PrState::Closed,
                },
                head_oid: r["headRefOid"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(String::from),
            })
            .collect())
    }
}

pub fn gather_facts(
    repo: &Path,
    w: &Worktree,
    base: &Base,
    prs: &dyn PrLookup,
    now: chrono::DateTime<chrono::Utc>,
) -> Facts {
    let own = |from: &str| -> u32 {
        git(&w.path, &["rev-list", "--count", &format!("{from}..HEAD")])
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let base_ref = match &base.remote {
        Some(r)
            if git_bool(
                repo,
                &[
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/remotes/{r}/{}", base.name),
                ],
            ) == Some(true) =>
        {
            format!("{r}/{}", base.name)
        }
        _ => base.name.clone(),
    };
    let found = w.branch.as_deref().map(|b| prs.prs_for(repo, b));
    let (pr_list, pr_err) = match found {
        Some(Ok(v)) => (v, false),
        Some(Err(_)) => (vec![], true),
        None => (vec![], false),
    };
    let contained = pr_list
        .first()
        .and_then(|p| p.head_oid.clone())
        .and_then(|oid| git_bool(&w.path, &["merge-base", "--is-ancestor", "HEAD", &oid]));
    let age_hours = git(&w.path, &["log", "-1", "--format=%ct"])
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .map(|t| (now.timestamp() - t) / 3600)
        .unwrap_or(0);
    Facts {
        is_main: w.is_main,
        // A failed PR lookup must not read as "no PR": it would make a merged worktree look
        // `active` at best and `empty` at worst. Fail closed through the dirty-check code path.
        dirty: if pr_err { None } else { is_dirty(&w.path) },
        head: w.head.clone(),
        prs: pr_list,
        contained_in_pr_head: contained,
        own_commits: own(&base_ref),
        age_hours,
        locked: w.locked.is_some(),
    }
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub name: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub verdict: PruneVerdict,
}

/// Verdicts for every non-main worktree, in discovery order.
pub fn prune_candidates(
    repo: &Path,
    prs: &dyn PrLookup,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<Candidate>> {
    let all = list(repo)?;
    let main = all
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("not a git repository"))?;
    let base = resolve_base(&main.path);
    Ok(all
        .iter()
        .filter(|w| !w.is_main)
        .map(|w| Candidate {
            name: w.name(),
            path: w.path.clone(),
            branch: w.branch.clone(),
            verdict: prunable(&gather_facts(&main.path, w, &base, prs, now)),
        })
        .collect())
}

/// Remove the chosen candidates, one at a time (git mutations on the shared `.git` are serialised).
/// A candidate is re-verified immediately before removal; one failure never aborts the rest.
/// `manual` lets the manual-only classes (`closed`, `empty`) through.
pub fn prune(
    repo: &Path,
    prs: &dyn PrLookup,
    names: Option<&[String]>,
    manual: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<(String, std::result::Result<String, String>)>> {
    let mut out = vec![];
    for c in prune_candidates(repo, prs, now)? {
        if names.is_some_and(|n| !n.contains(&c.name)) {
            continue;
        }
        if !c.verdict.eligible || (c.verdict.manual_only && !manual) {
            if names.is_some() {
                out.push((c.name, Err(format!("kept: {}", c.verdict.code))));
            }
            continue;
        }
        // Fresh re-verdict: removal must not act on a stale scan.
        let again = prune_candidates(repo, prs, now)?
            .into_iter()
            .find(|x| x.name == c.name);
        match again {
            Some(a) if a.verdict.eligible && (!a.verdict.manual_only || manual) => {
                out.push((
                    c.name.clone(),
                    remove(repo, &c.name, false).map_err(|e| format!("{e:#}")),
                ));
            }
            _ => out.push((c.name, Err("kept: changed since the scan".into()))),
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// CLI

#[derive(Subcommand, Debug, Clone)]
pub enum WorktreeCmd {
    /// List the repository's worktrees (prunable and ghost records dropped).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Create a worktree and branch NAME under .worktrees/, from the resolved base branch.
    New {
        name: String,
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Show prune verdicts; with --apply remove the eligible ones (merged by default).
    Prune {
        /// Remove eligible worktrees (otherwise a dry run).
        #[arg(long)]
        apply: bool,
        /// Also take the manual-only classes (closed-unmerged PRs, stale empty worktrees).
        #[arg(long)]
        manual: bool,
        /// Limit to these worktree names.
        names: Vec<String>,
    },
    /// Rebase a worktree's branch onto the remote's stated default branch (aborts on conflict).
    Rebase { name: String },
    /// Remove a worktree and delete its branch with -d. The main checkout is always refused.
    Remove {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// Show the resolved base branch and whether the repository stated it or this guessed.
    Base,
    /// Pull the stated base branch (fast-forward only) in the main checkout, then run a build step.
    Sync(crate::devfleet::SyncArgs),
    /// Make Live: point the gateway at another worktree's build (stage, status, undo).
    Live {
        #[command(subcommand)]
        cmd: crate::devfleet::LiveCmd,
    },
}

pub fn run_cmd(cmd: WorktreeCmd, cwd: &Path) -> Result<()> {
    match cmd {
        WorktreeCmd::List { json } => {
            let all = list(cwd)?;
            if json {
                let rows: Vec<Value> = all
                    .iter()
                    .map(|w| json!({"name": w.name(), "path": w.path, "branch": w.branch, "head": w.head, "main": w.is_main, "locked": w.locked.is_some(), "dirty": is_dirty(&w.path)}))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for w in all {
                    let dirty = match is_dirty(&w.path) {
                        Some(true) => " dirty",
                        Some(false) => "",
                        None => " ?",
                    };
                    println!(
                        "{}{:<24} {:<28} {}{}{}",
                        if w.is_main { "*" } else { " " },
                        w.name(),
                        w.branch.clone().unwrap_or_else(|| "(detached)".into()),
                        w.head.chars().take(8).collect::<String>(),
                        if w.locked.is_some() { " locked" } else { "" },
                        dirty
                    );
                }
            }
        }
        WorktreeCmd::New { name, base, dir } => {
            let w = create(cwd, &name, base.as_deref(), dir.as_deref())?;
            println!("{}", w.path.display());
        }
        WorktreeCmd::Prune {
            apply,
            manual,
            names,
        } => {
            let now = chrono::Utc::now();
            let sel = (!names.is_empty()).then_some(names.as_slice());
            if apply {
                for (n, r) in prune(cwd, &GhPrLookup, sel, manual, now)? {
                    match r {
                        Ok(m) => println!("{n}: {m}"),
                        Err(e) => println!("{n}: {e}"),
                    }
                }
            } else {
                for c in prune_candidates(cwd, &GhPrLookup, now)? {
                    if sel.is_some_and(|s| !s.contains(&c.name)) {
                        continue;
                    }
                    let tag = match (c.verdict.eligible, c.verdict.manual_only) {
                        (true, false) => "prune",
                        (true, true) => "prune (manual)",
                        _ => "keep",
                    };
                    println!("{:<24} {:<15} {}", c.name, tag, c.verdict.code);
                }
            }
        }
        WorktreeCmd::Rebase { name } => match rebase(cwd, &name)? {
            RebaseOutcome::UpToDate => println!("{name}: already up to date"),
            RebaseOutcome::Rebased { onto } => println!("{name}: rebased onto {onto}"),
            RebaseOutcome::Conflict { files } => {
                bail!(
                    "{name}: rebase conflicted and was aborted ({}); the worktree is unchanged",
                    files.join(", ")
                )
            }
        },
        WorktreeCmd::Remove { name, force } => {
            println!(
                "{}",
                crate::devfleet::remove_checked(cwd, &name, force, &GhPrLookup)?
            )
        }
        WorktreeCmd::Sync(a) => println!("{}", crate::devfleet::sync(cwd, &a)?),
        WorktreeCmd::Live { cmd } => println!("{}", crate::devfleet::run_live(cwd, cmd)?),
        WorktreeCmd::Base => {
            let main = list(cwd)?
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("not a git repository"))?;
            let b = resolve_base(&main.path);
            println!(
                "{} ({}{})",
                b.name,
                if b.positive {
                    "stated by the remote"
                } else {
                    "guessed"
                },
                b.remote
                    .map(|r| format!(", remote {r}"))
                    .unwrap_or_default()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }
    fn commit(dir: &Path, file: &str, body: &str, msg: &str) {
        std::fs::write(dir.join(file), body).unwrap();
        sh(dir, &["add", "."]);
        sh(dir, &["commit", "-q", "-m", msg]);
    }

    /// A repo with a bare "origin" that states `main` as its HEAD.
    struct Repo {
        _d: tempfile::TempDir,
        root: PathBuf,
        origin: PathBuf,
    }
    fn repo() -> Repo {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().canonicalize().unwrap();
        let origin = base.join("origin.git");
        let root = base.join("app");
        std::fs::create_dir_all(&root).unwrap();
        sh(
            &base,
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                origin.to_str().unwrap(),
            ],
        );
        sh(&root, &["init", "-q", "-b", "main"]);
        commit(&root, "a.txt", "one\n", "init");
        sh(
            &root,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        sh(&root, &["push", "-q", "-u", "origin", "main"]);
        Repo {
            _d: d,
            root,
            origin,
        }
    }

    struct Prs(BTreeMap<String, Vec<PrFacts>>);
    impl PrLookup for Prs {
        fn prs_for(&self, _: &Path, b: &str) -> Result<Vec<PrFacts>> {
            Ok(self.0.get(b).cloned().unwrap_or_default())
        }
    }
    struct Down;
    impl PrLookup for Down {
        fn prs_for(&self, _: &Path, _: &str) -> Result<Vec<PrFacts>> {
            bail!("gh unreachable")
        }
    }
    fn far_future() -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now() + chrono::Duration::hours(100)
    }

    #[test]
    fn porcelain_parsing() {
        let t = "worktree /r\nHEAD aaa\nbranch refs/heads/main\n\nworktree /r/.worktrees/x\nHEAD bbb\nbranch refs/heads/feat/x\nlocked reason here\n\nworktree /gone\nHEAD ccc\ndetached\nprunable gitdir file points to non-existent location\n";
        let w = parse_porcelain(t);
        assert_eq!(w.len(), 3);
        assert!(w[0].is_main && !w[1].is_main);
        assert_eq!(w[1].branch.as_deref(), Some("feat/x"));
        assert_eq!(w[1].locked.as_deref(), Some("reason here"));
        assert!(w[2].prunable.is_some() && w[2].branch.is_none());
        assert_eq!(w[1].name(), "x");
    }

    #[test]
    fn branch_name_plausibility() {
        for ok in ["feat-1", "fix/a.b", "v1_2"] {
            assert!(plausible_branch_name(ok), "{ok}");
        }
        for bad in [
            "", "-rf", "a..b", "a b", "x.lock", "/abs", "a//b", "a@{u}", "a;b",
        ] {
            assert!(!plausible_branch_name(bad), "{bad}");
        }
    }

    #[test]
    fn base_is_stated_by_the_remote_and_guessed_without_one() {
        let r = repo();
        let b = resolve_base(&r.root);
        assert_eq!(
            b,
            Base {
                name: "main".into(),
                positive: true,
                remote: Some("origin".into())
            }
        );
        // No remote: a conventional local name is only a guess.
        let d = tempfile::tempdir().unwrap();
        sh(d.path(), &["init", "-q", "-b", "master"]);
        commit(d.path(), "a", "x", "i");
        let b = resolve_base(d.path());
        assert_eq!((b.name.as_str(), b.positive), ("master", false));
        // A stale local `main` after the remote moved to trunk is NOT stated: the live HEAD wins.
        sh(&r.origin, &["symbolic-ref", "HEAD", "refs/heads/trunk"]);
        sh(&r.root, &["push", "-q", "origin", "main:trunk"]);
        let b = resolve_base(&r.root);
        assert_eq!((b.name.as_str(), b.positive), ("trunk", true));
    }

    #[test]
    fn create_list_and_remove_with_main_protection() {
        let r = repo();
        let w = create(&r.root, "feat1", None, None).unwrap();
        assert_eq!(w.branch.as_deref(), Some("feat1"));
        assert!(w.path.ends_with(".worktrees/feat1"));
        // Kept out of `git status` in the main checkout.
        assert_eq!(sh(&r.root, &["status", "--porcelain"]), "");
        let names: Vec<String> = list(&r.root).unwrap().iter().map(Worktree::name).collect();
        assert_eq!(names, ["app", "feat1"]);
        assert!(
            create(&r.root, "feat1", None, None).is_err(),
            "already exists"
        );
        assert!(create(&r.root, "-bad", None, None).is_err());
        assert!(create(&r.root, "a/b", None, None).is_err());
        // The main checkout is never removed, forced or not.
        assert!(remove(&r.root, "app", true)
            .unwrap_err()
            .to_string()
            .contains("main checkout"));
        // Dirty: git refuses, and `force` never reaches `git worktree remove --force`.
        std::fs::write(w.path.join("dirty.txt"), "x").unwrap();
        assert!(remove(&r.root, "feat1", false).is_err());
        assert!(remove(&r.root, "feat1", true).is_err());
        std::fs::remove_file(w.path.join("dirty.txt")).unwrap();
        let note = remove(&r.root, "feat1", true).unwrap();
        assert!(note.contains("removed"));
        assert!(list(&r.root).unwrap().len() == 1);
        assert!(find(&r.root, "feat1").is_err());
    }

    #[test]
    fn branch_delete_is_safe_not_forced() {
        let r = repo();
        let w = create(&r.root, "work", None, None).unwrap();
        commit(&w.path, "b.txt", "new\n", "work commit");
        let note = remove(&r.root, "work", false).unwrap();
        assert!(
            note.contains("kept branch work"),
            "unmerged branch survives: {note}"
        );
        assert_eq!(
            git_bool(
                &r.root,
                &["show-ref", "--verify", "--quiet", "refs/heads/work"]
            ),
            Some(true)
        );
        let w2 = create(&r.root, "clean", None, None).unwrap();
        let note = remove(&r.root, w2.name().as_str(), false).unwrap();
        assert!(note.contains("deleted branch clean"));
    }

    #[test]
    fn discovery_drops_prunable_records_but_never_the_main_checkout() {
        let r = repo();
        let w = create(&r.root, "gone", None, None).unwrap();
        std::fs::remove_dir_all(&w.path).unwrap();
        let names: Vec<String> = list(&r.root).unwrap().iter().map(Worktree::name).collect();
        assert_eq!(
            names,
            ["app"],
            "checkout deleted without `git worktree prune`"
        );
    }

    #[test]
    fn rebase_replays_cleanly_aborts_on_conflict_and_refuses_a_guess() {
        let r = repo();
        let w = create(&r.root, "feat", None, None).unwrap();
        commit(&w.path, "mine.txt", "mine\n", "mine");
        assert_eq!(rebase(&r.root, "feat").unwrap(), RebaseOutcome::UpToDate);
        // Upstream moves: clean replay.
        commit(&r.root, "up.txt", "u\n", "upstream 1");
        sh(&r.root, &["push", "-q", "origin", "main"]);
        match rebase(&r.root, "feat").unwrap() {
            RebaseOutcome::Rebased { onto } => assert_eq!(onto, "origin/main"),
            o => panic!("{o:?}"),
        }
        assert!(w.path.join("up.txt").exists());
        // Upstream conflicts with the worktree's change: aborted, tree unchanged.
        commit(&w.path, "a.txt", "feature edit\n", "edit a");
        let before = sh(&w.path, &["rev-parse", "HEAD"]);
        commit(&r.root, "a.txt", "upstream edit\n", "upstream 2");
        sh(&r.root, &["push", "-q", "origin", "main"]);
        match rebase(&r.root, "feat").unwrap() {
            RebaseOutcome::Conflict { files } => assert_eq!(files, ["a.txt"]),
            o => panic!("{o:?}"),
        }
        assert_eq!(sh(&w.path, &["rev-parse", "HEAD"]), before);
        assert_eq!(
            sh(&w.path, &["status", "--porcelain"]),
            "",
            "no half-applied rebase"
        );
        // Dirty worktrees and the main checkout are refused.
        std::fs::write(w.path.join("scratch"), "x").unwrap();
        assert!(rebase(&r.root, "feat")
            .unwrap_err()
            .to_string()
            .contains("uncommitted"));
        assert!(rebase(&r.root, "app").is_err());
    }

    #[test]
    fn rebase_refuses_when_the_base_is_only_a_guess() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        sh(&root, &["init", "-q", "-b", "main"]);
        commit(&root, "a", "x", "i");
        let w = create(&root, "f", None, None).unwrap();
        let e = rebase(&root, &w.name()).unwrap_err().to_string();
        assert!(e.contains("is a guess"), "{e}");
    }

    fn facts() -> Facts {
        Facts {
            is_main: false,
            dirty: Some(false),
            head: "h".into(),
            prs: vec![],
            contained_in_pr_head: None,
            own_commits: 0,
            age_hours: 100,
            locked: false,
        }
    }
    fn pr(state: PrState, head: Option<&str>) -> PrFacts {
        PrFacts {
            state,
            head_oid: head.map(String::from),
            number: 1,
        }
    }

    #[test]
    fn prune_verdict_codes() {
        let v = |f: Facts| prunable(&f);
        let code = |f: Facts| prunable(&f).code;
        assert_eq!(
            code(Facts {
                is_main: true,
                ..facts()
            }),
            "main"
        );
        assert_eq!(
            code(Facts {
                locked: true,
                ..facts()
            }),
            "locked"
        );
        assert_eq!(
            code(Facts {
                dirty: None,
                ..facts()
            }),
            "dirty_check_failed"
        );
        // Merged: head contained in the PR head and clean.
        let merged = Facts {
            prs: vec![pr(PrState::Merged, Some("p"))],
            contained_in_pr_head: Some(true),
            own_commits: 3,
            ..facts()
        };
        assert_eq!(
            v(merged.clone()),
            PruneVerdict {
                code: "merged",
                eligible: true,
                manual_only: false,
                unmerged_commits: None
            }
        );
        assert_eq!(
            code(Facts {
                dirty: Some(true),
                ..merged.clone()
            }),
            "merged_dirty"
        );
        assert_eq!(
            code(Facts {
                contained_in_pr_head: Some(false),
                ..merged.clone()
            }),
            "merged_new_commits"
        );
        assert_eq!(
            code(Facts {
                contained_in_pr_head: None,
                ..merged.clone()
            }),
            "merged_unverified"
        );
        assert_eq!(
            code(Facts {
                prs: vec![pr(PrState::Merged, None)],
                ..merged.clone()
            }),
            "merged_unverified"
        );
        // Any OPEN PR vetoes (a reused branch name must not authorise removing new work).
        assert_eq!(
            code(Facts {
                prs: vec![pr(PrState::Open, Some("p")), pr(PrState::Merged, Some("p"))],
                ..merged.clone()
            }),
            "open_pr"
        );
        // Closed unmerged: manual only, carrying the unmerged commit count.
        let closed = Facts {
            prs: vec![pr(PrState::Closed, Some("p"))],
            ..merged.clone()
        };
        assert_eq!(
            v(closed.clone()),
            PruneVerdict {
                code: "closed",
                eligible: true,
                manual_only: true,
                unmerged_commits: Some(3)
            }
        );
        assert_eq!(
            code(Facts {
                dirty: Some(true),
                ..closed
            }),
            "closed_dirty"
        );
        // Empty + stale.
        assert_eq!(
            v(facts()),
            PruneVerdict {
                code: "empty",
                eligible: true,
                manual_only: true,
                unmerged_commits: None
            }
        );
        assert_eq!(
            code(Facts {
                age_hours: 1,
                ..facts()
            }),
            "fresh"
        );
        assert_eq!(
            code(Facts {
                own_commits: 2,
                ..facts()
            }),
            "active"
        );
        assert_eq!(
            code(Facts {
                dirty: Some(true),
                ..facts()
            }),
            "active"
        );
    }

    #[test]
    fn prune_end_to_end_merged_auto_and_closed_manual_and_active_kept() {
        let r = repo();
        // merged-branch: has commits, PR merged with head == branch head.
        let m = create(&r.root, "merged-branch", None, None).unwrap();
        commit(&m.path, "m.txt", "m\n", "m");
        let m_head = sh(&m.path, &["rev-parse", "HEAD"]);
        // closed-branch: same shape but PR closed unmerged.
        let c = create(&r.root, "closed-branch", None, None).unwrap();
        commit(&c.path, "c.txt", "c\n", "c");
        let c_head = sh(&c.path, &["rev-parse", "HEAD"]);
        // active-branch: own commits, no PR.
        let a = create(&r.root, "active-branch", None, None).unwrap();
        commit(&a.path, "a2.txt", "a\n", "a");
        // empty-branch: nothing on it.
        create(&r.root, "empty-branch", None, None).unwrap();
        // newwork-branch: PR merged but a commit landed after the PR head.
        let n = create(&r.root, "newwork-branch", None, None).unwrap();
        commit(&n.path, "n1.txt", "n\n", "n1");
        let n_pr_head = sh(&n.path, &["rev-parse", "HEAD"]);
        commit(&n.path, "n2.txt", "n\n", "n2");
        let prs = Prs(BTreeMap::from([
            (
                "merged-branch".to_string(),
                vec![PrFacts {
                    number: 1,
                    state: PrState::Merged,
                    head_oid: Some(m_head),
                }],
            ),
            (
                "closed-branch".to_string(),
                vec![PrFacts {
                    number: 2,
                    state: PrState::Closed,
                    head_oid: Some(c_head),
                }],
            ),
            (
                "newwork-branch".to_string(),
                vec![PrFacts {
                    number: 3,
                    state: PrState::Merged,
                    head_oid: Some(n_pr_head),
                }],
            ),
        ]));
        let now = far_future();
        let cands = prune_candidates(&r.root, &prs, now).unwrap();
        let by: BTreeMap<String, &Candidate> = cands.iter().map(|c| (c.name.clone(), c)).collect();
        assert_eq!(by["merged-branch"].verdict.code, "merged");
        assert_eq!(by["closed-branch"].verdict.code, "closed");
        assert_eq!(by["closed-branch"].verdict.unmerged_commits, Some(1));
        assert_eq!(by["active-branch"].verdict.code, "active");
        assert_eq!(by["empty-branch"].verdict.code, "empty");
        assert_eq!(by["newwork-branch"].verdict.code, "merged_new_commits");
        // Auto prune takes only `merged`.
        let res = prune(&r.root, &prs, None, false, now).unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].0, "merged-branch");
        assert!(res[0].1.is_ok(), "{:?}", res[0].1);
        // Manual takes the closed and empty classes too; active and new-work stay.
        let res = prune(&r.root, &prs, None, true, now).unwrap();
        let removed: Vec<&str> = res
            .iter()
            .filter(|r| r.1.is_ok())
            .map(|r| r.0.as_str())
            .collect();
        assert_eq!(removed, ["closed-branch", "empty-branch"]);
        let left: Vec<String> = list(&r.root).unwrap().iter().map(Worktree::name).collect();
        assert_eq!(left, ["app", "active-branch", "newwork-branch"]);
        // Naming a kept worktree reports why instead of silently skipping.
        let res = prune(
            &r.root,
            &prs,
            Some(&["active-branch".to_string()]),
            true,
            now,
        )
        .unwrap();
        assert_eq!(res[0].1, Err("kept: active".to_string()));
        // The main checkout is never a candidate.
        assert!(prune_candidates(&r.root, &prs, now)
            .unwrap()
            .iter()
            .all(|c| c.name != "app"));
    }

    #[test]
    fn a_failed_pr_lookup_keeps_everything() {
        let r = repo();
        create(&r.root, "e1", None, None).unwrap();
        let c = prune_candidates(&r.root, &Down, far_future()).unwrap();
        assert_eq!(c[0].verdict.code, "dirty_check_failed");
        assert!(prune(&r.root, &Down, None, true, far_future())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn git_env_neutralises_config_driven_execution() {
        let keys: Vec<&str> = GIT_ENV.iter().map(|(k, _)| *k).collect();
        for k in [
            "GIT_OPTIONAL_LOCKS",
            "GIT_NO_REPLACE_OBJECTS",
            "GIT_ALLOW_PROTOCOL",
            "GIT_PROTOCOL_FROM_USER",
            "GIT_TERMINAL_PROMPT",
        ] {
            assert!(keys.contains(&k), "{k}");
        }
        let n: usize = GIT_ENV
            .iter()
            .find(|(k, _)| *k == "GIT_CONFIG_COUNT")
            .unwrap()
            .1
            .parse()
            .unwrap();
        for i in 0..n {
            assert!(
                keys.contains(&format!("GIT_CONFIG_KEY_{i}").as_str())
                    && keys.contains(&format!("GIT_CONFIG_VALUE_{i}").as_str())
            );
        }
        // A repo-local hook must not run through the helper's git calls.
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        sh(&root, &["init", "-q", "-b", "main"]);
        commit(&root, "a", "x", "i");
        let marker = root.join("HOOK_RAN");
        let hook = root.join(".git/hooks/post-checkout");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        create(&root, "h", None, None).unwrap();
        assert!(!marker.exists(), "hooks are disabled for helper git calls");
    }
}
