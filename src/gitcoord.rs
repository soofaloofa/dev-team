//! Git coordination for task runs: an isolated worktree on a task branch, one commit per passed
//! step, revert of a step that fails review, and diff/summary text for prompts.
//!
//! A task rooted in a git repository runs in `git worktree add` so the user's checkout is never
//! touched. A non-git folder runs in place with no git coordination at all.
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Step diffs fed to the reviewer are capped at this many characters.
pub const DIFF_CAP: usize = 8000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct GitState {
    /// Original repository root (for worktree management and cleanup).
    pub repo_root: PathBuf,
    /// Isolated working directory the agent runs in.
    pub worktree: PathBuf,
    /// `dev-team/task/<id>`.
    pub branch: String,
    /// Branch (or detached sha) the task started from.
    pub base_branch: String,
    /// Per-step commit shas, oldest first.
    #[serde(default)]
    pub commits: Vec<String>,
}

async fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = tokio::process::Command::new("git")
        .arg("-c")
        .arg("user.name=dev-team")
        .arg("-c")
        .arg("user.email=dev-team@localhost")
        .arg("-c")
        .arg("commit.gpgsign=false")
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| anyhow!("git {}: {e}", args.first().unwrap_or(&"")))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// The repository root containing `dir`, if any.
pub async fn repo_root(dir: &Path) -> Option<PathBuf> {
    git(dir, &["rev-parse", "--show-toplevel"])
        .await
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

impl GitState {
    /// Create the task's worktree and branch. `Ok(None)` when `cwd` is not in a git repository
    /// (or has no commits): the task then runs in place.
    pub async fn init(cwd: &Path, task_id: &str, worktrees_dir: &Path) -> Result<Option<Self>> {
        let Some(root) = repo_root(cwd).await else {
            return Ok(None);
        };
        if git(&root, &["rev-parse", "--verify", "HEAD"])
            .await
            .is_err()
        {
            return Ok(None);
        }
        let base = git(&root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .await
            .unwrap_or_else(|_| "HEAD".into());
        let branch = format!("dev-team/task/{task_id}");
        let worktree = worktrees_dir.join(format!("{task_id}-wt"));
        std::fs::create_dir_all(worktrees_dir)?;
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                &branch,
                &worktree.to_string_lossy(),
                "HEAD",
            ],
        )
        .await?;
        Ok(Some(Self {
            repo_root: root,
            worktree,
            branch,
            base_branch: base,
            commits: vec![],
        }))
    }

    /// Where the agent should work for a task whose spec directory is `cwd`: the worktree,
    /// keeping the relative position when `cwd` is a subdirectory of the repository.
    pub fn exec_dir(&self, cwd: &Path) -> PathBuf {
        match cwd.strip_prefix(&self.repo_root) {
            Ok(rel) if !rel.as_os_str().is_empty() && self.worktree.join(rel).is_dir() => {
                self.worktree.join(rel)
            }
            _ => self.worktree.clone(),
        }
    }

    /// Before resuming: make sure the worktree still exists and is on the task branch. A lost
    /// worktree is recreated from the existing branch; a replaced directory fails closed.
    pub async fn ensure(&self) -> Result<()> {
        if self.worktree.join(".git").exists() {
            let head = git(&self.worktree, &["rev-parse", "--abbrev-ref", "HEAD"]).await?;
            if head != self.branch {
                bail!(
                    "worktree {} is on '{head}', expected '{}'",
                    self.worktree.display(),
                    self.branch
                );
            }
            return Ok(());
        }
        if self.worktree.exists() && self.worktree.read_dir()?.next().is_some() {
            bail!(
                "worktree {} was replaced by an unrelated directory; refusing to touch it",
                self.worktree.display()
            );
        }
        let _ = git(&self.repo_root, &["worktree", "prune"]).await;
        git(
            &self.repo_root,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/heads/{}", self.branch),
            ],
        )
        .await
        .map_err(|_| {
            anyhow!(
                "task branch '{}' is gone; cannot recover the run",
                self.branch
            )
        })?;
        if self.worktree.exists() {
            let _ = std::fs::remove_dir(&self.worktree);
        }
        git(
            &self.repo_root,
            &[
                "worktree",
                "add",
                &self.worktree.to_string_lossy(),
                &self.branch,
            ],
        )
        .await?;
        Ok(())
    }

    /// `git add -A && git commit` for a step. `Ok(None)` when the step changed nothing.
    pub async fn commit_step(&mut self, n: u32, title: &str) -> Result<Option<String>> {
        git(&self.worktree, &["add", "-A"]).await?;
        if git(&self.worktree, &["status", "--porcelain"])
            .await?
            .trim()
            .is_empty()
        {
            return Ok(None);
        }
        let msg = format!("step {n}: {}", title.lines().next().unwrap_or(""));
        git(&self.worktree, &["commit", "-m", &msg]).await?;
        let sha = git(&self.worktree, &["rev-parse", "HEAD"]).await?;
        self.commits.push(sha.clone());
        Ok(Some(sha))
    }

    /// Diff introduced by commit `sha`, capped at [`DIFF_CAP`] characters.
    pub async fn step_diff(&self, sha: &str) -> String {
        let d = git(
            &self.worktree,
            &["show", "--format=", "--stat", "--patch", sha],
        )
        .await
        .unwrap_or_default();
        if d.chars().count() <= DIFF_CAP {
            d
        } else {
            let head: String = d.chars().take(DIFF_CAP).collect();
            format!("{head}\n... (diff truncated)")
        }
    }

    /// Drop the most recent step commit (`reset --hard HEAD~1`) when it is the one given.
    pub async fn revert_step(&mut self, sha: &str) -> Result<()> {
        if self.commits.last().map(String::as_str) != Some(sha) {
            bail!("refusing to revert {sha}: not the latest step commit");
        }
        git(&self.worktree, &["reset", "--hard", "HEAD~1"]).await?;
        self.commits.pop();
        Ok(())
    }

    /// `git log --oneline` and `git diff --stat` against the base, for prompt context.
    pub async fn summary(&self) -> String {
        let log = git(
            &self.worktree,
            &[
                "log",
                "--oneline",
                "-n",
                "20",
                &format!("{}..HEAD", self.base_ref()),
            ],
        )
        .await
        .unwrap_or_default();
        let stat = git(&self.worktree, &["diff", "--stat", &self.base_ref()])
            .await
            .unwrap_or_default();
        format!(
            "Branch {} (from {}).\nCommits:\n{}\nChanges vs base:\n{}",
            self.branch,
            self.base_branch,
            if log.is_empty() { "(none)" } else { &log },
            if stat.is_empty() { "(none)" } else { &stat }
        )
    }

    fn base_ref(&self) -> String {
        self.base_branch.clone()
    }

    /// Remove the worktree (the branch with its step commits stays for review/merge).
    pub async fn cleanup(&self) -> Result<()> {
        git(
            &self.repo_root,
            &[
                "worktree",
                "remove",
                "--force",
                &self.worktree.to_string_lossy(),
            ],
        )
        .await
        .map(|_| ())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub async fn init_repo(dir: &Path) {
        git(dir, &["init", "-q", "-b", "main"]).await.unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(dir, &["add", "-A"]).await.unwrap();
        git(dir, &["commit", "-q", "-m", "init"]).await.unwrap();
    }

    #[tokio::test]
    async fn worktree_commit_diff_revert_cleanup() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        init_repo(&repo).await;
        let wts = d.path().join("wts");
        let mut g = GitState::init(&repo, "task-1", &wts)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(g.branch, "dev-team/task/task-1");
        assert_eq!(g.base_branch, "main");
        assert!(g.worktree.join("a.txt").exists());
        // Nothing changed -> no commit.
        assert_eq!(g.commit_step(1, "noop").await.unwrap(), None);
        std::fs::write(g.worktree.join("b.txt"), "two\n").unwrap();
        let sha = g.commit_step(1, "add b").await.unwrap().unwrap();
        assert!(g.step_diff(&sha).await.contains("+two"));
        let s = g.summary().await;
        assert!(s.contains("step 1: add b") && s.contains("b.txt"), "{s}");
        // The user's checkout never sees the change.
        assert!(!repo.join("b.txt").exists());
        std::fs::write(g.worktree.join("c.txt"), "bad\n").unwrap();
        let bad = g.commit_step(2, "add c").await.unwrap().unwrap();
        assert!(g.revert_step("deadbeef").await.is_err());
        g.revert_step(&bad).await.unwrap();
        assert!(!g.worktree.join("c.txt").exists() && g.worktree.join("b.txt").exists());
        assert_eq!(g.commits, vec![sha]);
        g.cleanup().await.unwrap();
        assert!(!g.worktree.exists());
        // Branch (with the step commit) survives; ensure() recreates the worktree.
        g.ensure().await.unwrap();
        assert!(g.worktree.join("b.txt").exists());
        // An unrelated directory in place of a lost worktree fails closed.
        g.cleanup().await.unwrap();
        std::fs::create_dir_all(&g.worktree).unwrap();
        std::fs::write(g.worktree.join("x"), "x").unwrap();
        assert!(g.ensure().await.is_err());
    }

    #[tokio::test]
    async fn non_git_dir_runs_in_place() {
        let d = tempfile::tempdir().unwrap();
        assert!(GitState::init(d.path(), "t", &d.path().join("w"))
            .await
            .unwrap()
            .is_none());
        assert!(repo_root(d.path()).await.is_none());
    }

    #[tokio::test]
    async fn exec_dir_keeps_subdirectory() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/f"), "x").unwrap();
        init_repo(&repo).await;
        let root = repo_root(&repo).await.unwrap();
        let g = GitState::init(&repo.join("sub"), "t2", &d.path().join("w"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(g.exec_dir(&root.join("sub")), g.worktree.join("sub"));
        assert_eq!(g.exec_dir(&root), g.worktree);
    }
}
