//! Auto-improvement: a measurement-first keep-or-revert loop. The agent PROPOSES (via the builtin
//! `auto-improvement` skill); every DECISION here is deterministic code: a calibrated "ruler"
//! (median + MAD noise band, proven against a known win), a mechanical edit fence, a gate command,
//! keep/revert, an append-only findings ledger with dedup, and a draft-only PR plan.
//! The agent never grades its own work.
use crate::store::{atomic_write, read_jsonl, write_jsonl, FileLock};
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const NO_PUSH: &str = "DISABLED_NO_PUSH";
const MARKER: &str = "dev-team-improve";

// ---------------------------------------------------------------- statistics / ruler

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    /// Smaller metric is better (latency, size).
    Lower,
    /// Larger metric is better (throughput, coverage).
    Higher,
}

impl std::str::FromStr for Direction {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "lower" => Ok(Self::Lower),
            "higher" => Ok(Self::Higher),
            o => bail!("unknown direction `{o}` (lower|higher)"),
        }
    }
}

pub fn median(v: &[f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = s.len();
    if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) / 2.0
    }
}

/// Median absolute deviation.
pub fn mad(v: &[f64]) -> f64 {
    let m = median(v);
    median(&v.iter().map(|x| (x - m).abs()).collect::<Vec<_>>())
}

/// Noise band = max(3 sigma-equivalents from MAD, floor). Never negative.
pub fn noise_band(samples: &[f64], floor: f64) -> f64 {
    (3.0 * 1.4826 * mad(samples)).max(floor.max(0.0))
}

/// Positive when `cand` is better than `base` in `dir`.
pub fn improvement(dir: Direction, base: f64, cand: f64) -> f64 {
    match dir {
        Direction::Lower => base - cand,
        Direction::Higher => cand - base,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Ruler {
    pub metric_cmd: String,
    #[serde(default)]
    pub canary_cmd: Option<String>,
    pub direction: Direction,
    pub baseline: Vec<f64>,
    pub median: f64,
    pub band: f64,
    #[serde(default)]
    pub canary_median: Option<f64>,
    /// The canary beat the baseline by more than the band in the right direction.
    pub canary_cleared: bool,
    /// Operator opt-in to run with an unproven ruler (PR bodies carry a caveat).
    #[serde(default)]
    pub advisory: bool,
    pub calibrated_at: DateTime<Utc>,
}

impl Ruler {
    pub fn trusted(&self) -> bool {
        self.canary_cleared || self.advisory
    }
}

/// Build a ruler from baseline and (optional) canary samples. Refuses on no samples.
pub fn calibrate_from(
    metric_cmd: &str,
    canary_cmd: Option<&str>,
    dir: Direction,
    baseline: Vec<f64>,
    canary: Option<Vec<f64>>,
    floor: f64,
    advisory: bool,
) -> Result<Ruler> {
    if baseline.is_empty() {
        bail!("calibration needs at least one baseline sample");
    }
    let med = median(&baseline);
    let band = noise_band(&baseline, floor);
    let cmed = canary.as_ref().filter(|c| !c.is_empty()).map(|c| median(c));
    let cleared = cmed.is_some_and(|c| improvement(dir, med, c) > band);
    Ok(Ruler {
        metric_cmd: metric_cmd.into(),
        canary_cmd: canary_cmd.map(String::from),
        direction: dir,
        baseline,
        median: med,
        band,
        canary_median: cmed,
        canary_cleared: cleared,
        advisory,
        calibrated_at: Utc::now(),
    })
}

// ---------------------------------------------------------------- decision

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Keep {
        delta: f64,
    },
    Revert(String),
    /// Halt: nothing was decided (the ruler cannot be trusted).
    Refuse(String),
}

pub struct Candidate<'a> {
    pub samples: &'a [f64],
    pub gate_ok: bool,
    pub fence_violations: &'a [String],
}

pub fn decide(r: &Ruler, c: &Candidate) -> Verdict {
    if !r.trusted() {
        return Verdict::Refuse(
            "ruler not proven: the canary did not clear the noise band (re-calibrate, or set --advisory)"
                .into(),
        );
    }
    if !c.fence_violations.is_empty() {
        return Verdict::Revert(format!("edit fence: {}", c.fence_violations.join(", ")));
    }
    if !c.gate_ok {
        return Verdict::Revert("gate failed".into());
    }
    if c.samples.is_empty() || c.samples.iter().any(|x| !x.is_finite()) {
        return Verdict::Revert("no usable measurement".into());
    }
    let delta = improvement(r.direction, r.median, median(c.samples));
    if delta > r.band {
        Verdict::Keep { delta }
    } else {
        Verdict::Revert(format!(
            "within noise (improvement {delta:.4} <= band {:.4})",
            r.band
        ))
    }
}

// ---------------------------------------------------------------- fence / branches / scans

/// Paths the agent may never edit (ruler harness, tests, CI, credentials).
pub const DEFAULT_DENY: &[&str] = &[
    "tests/**",
    "**/tests/**",
    "**/test_*",
    "**/*_test.*",
    "**/*.test.*",
    "**/*.spec.*",
    ".github/**",
    ".gitlab-ci.yml",
    "**/.env",
    "**/.env.*",
    "**/*.pem",
    "**/*.key",
    "**/credentials*",
    ".git/**",
];

fn norm_path(p: &str) -> Option<String> {
    let p = p.trim().replace('\\', "/");
    let p = p.trim_start_matches("./");
    if p.is_empty() || p.starts_with('/') || p.split('/').any(|s| s == "..") {
        return None;
    }
    Some(p.to_string())
}

/// Changed files violating the fence: denied globs, escaping paths, or outside `allow` when set.
pub fn check_fence(changed: &[String], extra_deny: &[String], allow: &[String]) -> Vec<String> {
    use globset::{Glob, GlobSetBuilder};
    let build = |pats: Vec<&str>| {
        let mut b = GlobSetBuilder::new();
        for p in pats {
            if let Ok(g) = Glob::new(p) {
                b.add(g);
            }
        }
        b.build()
            .unwrap_or_else(|_| GlobSetBuilder::new().build().unwrap())
    };
    let deny = build(
        DEFAULT_DENY
            .iter()
            .copied()
            .chain(extra_deny.iter().map(String::as_str))
            .collect(),
    );
    let allow_set = build(allow.iter().map(String::as_str).collect());
    let mut out = vec![];
    for f in changed {
        match norm_path(f) {
            None => out.push(f.clone()),
            Some(n) => {
                if deny.is_match(&n) || (!allow.is_empty() && !allow_set.is_match(&n)) {
                    out.push(f.clone());
                }
            }
        }
    }
    out
}

/// Non-overridable protected branch denylist; names are normalized first.
pub fn is_protected_branch(name: &str) -> bool {
    let mut n = name.trim().to_lowercase();
    for p in [
        "refs/heads/",
        "refs/remotes/",
        "remotes/",
        "origin/",
        "upstream/",
    ] {
        if let Some(r) = n.strip_prefix(p) {
            n = r.to_string();
        }
    }
    let n = n.trim_matches('/');
    matches!(
        n,
        "main"
            | "master"
            | "trunk"
            | "develop"
            | "development"
            | "dev"
            | "head"
            | "prod"
            | "production"
            | "stable"
            | "default"
            | ""
    ) || ["release/", "releases/", "hotfix/", "rel/"]
        .iter()
        .any(|p| n.starts_with(p))
}

pub fn branch_name(kind: &str, fp: &str) -> String {
    let k: String = kind
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_lowercase();
    format!(
        "auto-improvement/{}-{}",
        if k.is_empty() { "fix" } else { &k },
        fp
    )
}

/// Does `text` (a diff) look like it carries a credential? Fail-closed secret scan.
pub fn diff_has_secret(diff: &str) -> bool {
    let added: String = diff
        .lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .map(|l| &l[1..])
        .collect::<Vec<_>>()
        .join("\n");
    crate::redact::redact(&added) != added
}

// ---------------------------------------------------------------- ledger

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Finding {
    pub fp: String,
    pub target: String,
    pub hypothesis: String,
    pub kind: String,
    /// seen | kept | reverted | refused | queued | filed | purged
    pub status: String,
    #[serde(default)]
    pub delta: Option<f64>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub pr_url: Option<String>,
    pub ts: DateTime<Utc>,
}

pub fn fingerprint(target: &str, hypothesis: &str) -> String {
    let norm = |s: &str| {
        s.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let mut h = Sha256::new();
    h.update(norm(target));
    h.update([0]);
    h.update(norm(hypothesis));
    hex::encode(h.finalize())[..12].to_string()
}

/// Stable per-repository key: slug + digest of the canonical identity, so repositories that slug
/// alike get distinct workspaces.
pub fn repo_key(identity: &str) -> String {
    let slug: String = identity
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .rev()
        .take(40)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let d = hex::encode(Sha256::digest(identity.as_bytes()));
    format!("{slug}-{}", &d[..8])
}

pub struct Workspace {
    pub root: PathBuf,
    pub repo: PathBuf,
}

impl Workspace {
    pub fn for_repo(home_root: &Path, repo: &Path) -> Self {
        let canon = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
        Self {
            root: home_root.join(repo_key(&canon.to_string_lossy())),
            repo: canon,
        }
    }
    pub fn default_for(repo: &Path) -> Self {
        Self::for_repo(&crate::paths::home().join("improve"), repo)
    }
    fn ledger(&self) -> PathBuf {
        self.root.join("ledger.jsonl")
    }
    fn ruler_file(&self) -> PathBuf {
        self.root.join("ruler.json")
    }
    fn queue(&self) -> PathBuf {
        self.root.join("pr_queue")
    }
    pub fn findings(&self) -> Result<Vec<Finding>> {
        read_jsonl(&self.ledger())
    }
    pub fn find(&self, prefix: &str) -> Result<Finding> {
        let m: Vec<_> = self
            .findings()?
            .into_iter()
            .filter(|f| !prefix.is_empty() && f.fp.starts_with(prefix))
            .collect();
        match m.len() {
            1 => Ok(m.into_iter().next().unwrap()),
            0 => bail!("no finding `{prefix}`"),
            _ => bail!("ambiguous finding prefix `{prefix}`"),
        }
    }
    /// Upsert by fingerprint (append-only history is the SEL's job; the ledger keeps latest state).
    pub fn upsert(&self, f: Finding) -> Result<()> {
        let _g = FileLock::acquire(&self.ledger())?;
        let mut all = self.findings()?;
        match all.iter_mut().find(|x| x.fp == f.fp) {
            Some(x) => *x = f,
            None => all.push(f),
        }
        write_jsonl(&self.ledger(), &all)
    }
    /// A fingerprint already tried (any status but purged) is not retried.
    pub fn is_duplicate(&self, fp: &str) -> Result<bool> {
        Ok(self
            .findings()?
            .iter()
            .any(|f| f.fp == fp && f.status != "purged"))
    }
    pub fn load_ruler(&self) -> Result<Ruler> {
        let s = std::fs::read_to_string(self.ruler_file())
            .map_err(|_| anyhow!("no calibrated ruler; run `dev-team improve calibrate` first"))?;
        Ok(serde_json::from_str(&s)?)
    }
    pub fn save_ruler(&self, r: &Ruler) -> Result<()> {
        atomic_write(
            &self.ruler_file(),
            serde_json::to_string_pretty(r)?.as_bytes(),
        )
    }
    /// Cumulative-best staircase over kept findings in time order.
    pub fn progress(&self, dir: Direction) -> Result<Vec<(DateTime<Utc>, String, f64)>> {
        let mut kept: Vec<_> = self
            .findings()?
            .into_iter()
            .filter(|f| f.status == "kept" || f.status == "queued" || f.status == "filed")
            .filter_map(|f| f.delta.map(|d| (f.ts, f.fp, d)))
            .collect();
        kept.sort_by_key(|k| k.0);
        let _ = dir; // deltas are already signed "positive = better"
        let mut best = f64::MIN;
        Ok(kept
            .into_iter()
            .filter(|(_, _, d)| {
                if *d > best {
                    best = *d;
                    true
                } else {
                    false
                }
            })
            .collect())
    }
}

// ---------------------------------------------------------------- process helpers

pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn run_shell(cmd: &str, cwd: &Path, env: &[(&str, &str)], timeout: Duration) -> Result<Out> {
    let mut c = Command::new("sh");
    c.arg("-c").arg(cmd).current_dir(cwd);
    for (k, v) in env {
        c.env(k, v);
    }
    spawn_wait(c, timeout)
}

fn spawn_wait(mut c: Command, timeout: Duration) -> Result<Out> {
    c.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let mut child = c.spawn().context("spawn")?;
    let start = Instant::now();
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let t_out = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = out.as_mut() {
            use std::io::Read;
            let mut b = vec![];
            let _ = o.read_to_end(&mut b);
            s = String::from_utf8_lossy(&b).into_owned();
        }
        s
    });
    let t_err = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = err.as_mut() {
            use std::io::Read;
            let mut b = vec![];
            let _ = o.read_to_end(&mut b);
            s = String::from_utf8_lossy(&b).into_owned();
        }
        s
    });
    let code = loop {
        if let Some(st) = child.try_wait()? {
            break st.code().unwrap_or(-1);
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            break 124;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(Out {
        code,
        stdout: t_out.join().unwrap_or_default(),
        stderr: t_err.join().unwrap_or_default(),
    })
}

/// Parse a metric: a `METRIC: <num>` / `METRIC=<num>` line (last wins), else the last numeric token
/// of the last non-empty line.
pub fn parse_metric(stdout: &str) -> Option<f64> {
    let re =
        regex::Regex::new(r"(?i)^\s*metric\s*[:=]\s*(-?\d+(?:\.\d+)?(?:e-?\d+)?)\s*$").unwrap();
    if let Some(v) = stdout
        .lines()
        .filter_map(|l| re.captures(l).and_then(|c| c[1].parse::<f64>().ok()))
        .next_back()
    {
        return Some(v);
    }
    stdout
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .and_then(|l| l.split_whitespace().next_back())
        .and_then(|t| {
            t.trim_matches(|c: char| !c.is_ascii_digit() && c != '.' && c != '-')
                .parse()
                .ok()
        })
}

/// Run the metric command `warmups + reps` times, discarding warmups. Any failing rep aborts.
pub fn measure(
    cmd: &str,
    cwd: &Path,
    env: &[(&str, &str)],
    warmups: usize,
    reps: usize,
) -> Result<Vec<f64>> {
    let mut v = vec![];
    for i in 0..warmups + reps {
        let o = run_shell(cmd, cwd, env, Duration::from_secs(600))?;
        if o.code != 0 {
            bail!("metric command exited {}: {}", o.code, o.stderr.trim());
        }
        let m =
            parse_metric(&o.stdout).ok_or_else(|| anyhow!("metric command printed no number"))?;
        if i >= warmups {
            v.push(m);
        }
    }
    Ok(v)
}

fn git(repo: &Path, args: &[&str]) -> Result<Out> {
    let mut c = Command::new("git");
    c.args(args)
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0");
    spawn_wait(c, Duration::from_secs(120))
}

fn git_ok(repo: &Path, args: &[&str]) -> Result<String> {
    let o = git(repo, args)?;
    if o.code != 0 {
        bail!("git {} failed: {}", args.join(" "), o.stderr.trim());
    }
    Ok(o.stdout)
}

/// Mark a clone as an improvement sandbox: push URLs are disabled and a marker file is written.
/// Revert (`checkout`/`clean`) is only ever performed on a marked clone.
pub fn setup_clone(repo: &Path) -> Result<()> {
    git_ok(repo, &["rev-parse", "--git-dir"])?;
    let remotes = git_ok(repo, &["remote"])?;
    for r in remotes.lines().map(str::trim).filter(|r| !r.is_empty()) {
        git_ok(repo, &["remote", "set-url", "--push", r, NO_PUSH])?;
    }
    let gd = git_ok(repo, &["rev-parse", "--absolute-git-dir"])?;
    std::fs::write(Path::new(gd.trim()).join(MARKER), "1")?;
    Ok(())
}

fn is_marked(repo: &Path) -> bool {
    git_ok(repo, &["rev-parse", "--absolute-git-dir"])
        .map(|g| Path::new(g.trim()).join(MARKER).exists())
        .unwrap_or(false)
}

fn changed_files(repo: &Path) -> Result<Vec<String>> {
    let mut v: Vec<String> = git_ok(repo, &["diff", "--name-only", "HEAD"])?
        .lines()
        .map(String::from)
        .collect();
    v.extend(
        git_ok(repo, &["ls-files", "--others", "--exclude-standard"])?
            .lines()
            .map(String::from),
    );
    v.sort();
    v.dedup();
    Ok(v)
}

// ---------------------------------------------------------------- evaluate (one cycle)

pub struct EvalArgs {
    pub target: String,
    pub hypothesis: String,
    pub kind: String,
    pub gate: Option<String>,
    pub reps: usize,
    pub warmups: usize,
    pub deny: Vec<String>,
    pub allow: Vec<String>,
}

/// Evaluate the working-tree change in `ws.repo`: fence, gate, measure, decide, then keep (commit
/// on a generated branch) or revert (restore the tree). Returns the recorded finding.
pub fn evaluate(ws: &Workspace, a: &EvalArgs) -> Result<Finding> {
    if !is_marked(&ws.repo) {
        bail!(
            "{} is not an improvement clone; run `dev-team improve setup` first",
            ws.repo.display()
        );
    }
    let fp = fingerprint(&a.target, &a.hypothesis);
    if ws.is_duplicate(&fp)? {
        bail!("finding {fp} was already tried (use `improve forget {fp}` to retry)");
    }
    let ruler = ws.load_ruler()?;
    let files = changed_files(&ws.repo)?;
    if files.is_empty() {
        bail!("no changes in the working tree to evaluate");
    }
    let violations = check_fence(&files, &a.deny, &a.allow);
    let mut base = Finding {
        fp: fp.clone(),
        target: a.target.clone(),
        hypothesis: crate::redact::redact(&a.hypothesis),
        kind: a.kind.clone(),
        status: "reverted".into(),
        delta: None,
        reason: String::new(),
        files: files.clone(),
        branch: None,
        commit: None,
        pr_url: None,
        ts: Utc::now(),
    };
    let gate_ok = match (&a.gate, violations.is_empty()) {
        (Some(g), true) => run_shell(g, &ws.repo, &[], Duration::from_secs(1800))?.code == 0,
        (None, _) => true,
        (_, false) => false,
    };
    let samples = if gate_ok && violations.is_empty() && ruler.trusted() {
        measure(&ruler.metric_cmd, &ws.repo, &[], a.warmups, a.reps)?
    } else {
        vec![]
    };
    let v = decide(
        &ruler,
        &Candidate {
            samples: &samples,
            gate_ok,
            fence_violations: &violations,
        },
    );
    match v {
        Verdict::Keep { delta } => {
            let branch = branch_name(&a.kind, &fp);
            let cur = git_ok(&ws.repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
            if cur.trim() != branch {
                git_ok(&ws.repo, &["checkout", "-B", &branch])?;
            }
            git_ok(&ws.repo, &["add", "-A"])?;
            let msg = format!("auto-improvement: {} ({})", a.target, fp);
            git_ok(
                &ws.repo,
                &[
                    "-c",
                    "user.name=dev-team",
                    "-c",
                    "user.email=dev-team@localhost",
                    "commit",
                    "-m",
                    &msg,
                ],
            )?;
            let sha = git_ok(&ws.repo, &["rev-parse", "HEAD"])?;
            let diff = git_ok(&ws.repo, &["show", "--format=", "HEAD"])?;
            base.status = if diff_has_secret(&diff) {
                base.reason = "credential-shaped content in diff; not queued".into();
                "kept".into()
            } else {
                let q = ws.queue();
                std::fs::create_dir_all(&q)?;
                atomic_write(&q.join(format!("{fp}.diff")), diff.as_bytes())?;
                "queued".into()
            };
            base.delta = Some(delta);
            base.branch = Some(branch);
            base.commit = Some(sha.trim().into());
        }
        Verdict::Revert(r) => {
            base.reason = r;
            revert_tree(&ws.repo)?;
        }
        Verdict::Refuse(r) => {
            base.status = "refused".into();
            base.reason = r;
            revert_tree(&ws.repo)?;
        }
    }
    ws.upsert(base.clone())?;
    Ok(base)
}

fn revert_tree(repo: &Path) -> Result<()> {
    git_ok(repo, &["checkout", "--", "."])?;
    git_ok(repo, &["clean", "-fd"])?;
    Ok(())
}

// ---------------------------------------------------------------- draft PR plan

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forge {
    Github,
    Gitlab,
}

impl std::str::FromStr for Forge {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "github" | "gh" => Ok(Self::Github),
            "gitlab" | "glab" => Ok(Self::Gitlab),
            o => bail!("unknown forge `{o}` (github|gitlab)"),
        }
    }
}

/// argv lists (push then draft-PR create). Draft only; never --web, merge, ready or auto-merge.
/// Title/body are redacted. Refuses protected heads/bases-as-heads and secret-bearing diffs.
pub fn plan_draft_pr(
    forge: Forge,
    push_url: &str,
    base: &str,
    f: &Finding,
    diff: &str,
) -> Result<Vec<Vec<String>>> {
    let branch = f
        .branch
        .clone()
        .ok_or_else(|| anyhow!("finding {} has no branch (not kept)", f.fp))?;
    if is_protected_branch(&branch) {
        bail!("refusing to push protected branch `{branch}`");
    }
    if push_url == NO_PUSH || push_url.trim().is_empty() {
        bail!("a real --push-url is required (the clone's push URL is disabled)");
    }
    if diff_has_secret(diff) {
        bail!("refusing to push: credential-shaped content in the diff");
    }
    let title = crate::redact::redact(&format!("auto-improvement: {}", f.target));
    let body = crate::redact::redact(&format!(
        "{}\n\nFingerprint `{}`; measured improvement {:.4}.\nOpened as a draft for human review.",
        f.hypothesis,
        f.fp,
        f.delta.unwrap_or(0.0)
    ));
    let push = vec![
        "git".into(),
        "push".into(),
        push_url.into(),
        format!("{branch}:refs/heads/{branch}"),
    ];
    let pr = match forge {
        Forge::Github => vec![
            "gh", "pr", "create", "--draft", "--base", base, "--head", &branch, "--title", &title,
            "--body", &body,
        ],
        Forge::Gitlab => vec![
            "glab",
            "mr",
            "create",
            "--draft",
            "--target-branch",
            base,
            "--source-branch",
            &branch,
            "--title",
            &title,
            "--description",
            &body,
            "--yes",
        ],
    }
    .into_iter()
    .map(String::from)
    .collect();
    Ok(vec![push, pr])
}

// ---------------------------------------------------------------- CLI

#[derive(Subcommand, Debug, Clone)]
pub enum ImproveCmd {
    /// Mark a git clone as an improvement sandbox (disables push URLs; enables revert).
    Setup { repo: PathBuf },
    /// Calibrate the ruler: baseline noise band, proven against a canary (a known win).
    Calibrate {
        #[arg(long)]
        repo: PathBuf,
        /// Metric command; prints `METRIC: <number>` (or a number on its last line).
        #[arg(long)]
        metric: String,
        /// Command that forces a known win (e.g. the metric on a faster path).
        #[arg(long)]
        canary: Option<String>,
        #[arg(long, default_value = "lower")]
        direction: Direction,
        #[arg(long, default_value_t = 5)]
        reps: usize,
        #[arg(long, default_value_t = 1)]
        warmups: usize,
        /// Minimum absolute noise band.
        #[arg(long, default_value_t = 0.0)]
        floor: f64,
        /// Run with an unproven ruler (PRs carry a caveat).
        #[arg(long)]
        advisory: bool,
    },
    /// Show the calibrated ruler.
    Ruler {
        #[arg(long)]
        repo: PathBuf,
    },
    /// Evaluate the working-tree change: fence, gate, measure, then keep or revert.
    Evaluate {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        target: String,
        #[arg(long)]
        hypothesis: String,
        #[arg(long, default_value = "perf")]
        kind: String,
        /// Gate command (tests/lint); must exit 0.
        #[arg(long)]
        gate: Option<String>,
        #[arg(long, default_value_t = 5)]
        reps: usize,
        #[arg(long, default_value_t = 1)]
        warmups: usize,
        #[arg(long)]
        deny: Vec<String>,
        /// Restrict edits to these globs.
        #[arg(long)]
        allow: Vec<String>,
    },
    /// List findings, newest first.
    Findings {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Cumulative-best staircase of kept improvements.
    Progress {
        #[arg(long)]
        repo: PathBuf,
    },
    /// Allow a finding to be retried.
    Forget {
        #[arg(long)]
        repo: PathBuf,
        fp: String,
    },
    /// Plan (or with --execute, run) the push and draft PR for a kept finding.
    DraftPr {
        #[arg(long)]
        repo: PathBuf,
        fp: String,
        #[arg(long, default_value = "github")]
        forge: Forge,
        #[arg(long)]
        push_url: String,
        #[arg(long, default_value = "main")]
        base: String,
        #[arg(long)]
        execute: bool,
    },
}

pub fn run_cmd(cmd: ImproveCmd) -> Result<()> {
    println!("{}", run(cmd, &crate::paths::home().join("improve"))?);
    Ok(())
}

pub fn run(cmd: ImproveCmd, home_root: &Path) -> Result<String> {
    Ok(match cmd {
        ImproveCmd::Setup { repo } => {
            setup_clone(&repo)?;
            format!(
                "{} is now an improvement clone (push disabled).",
                repo.display()
            )
        }
        ImproveCmd::Calibrate {
            repo,
            metric,
            canary,
            direction,
            reps,
            warmups,
            floor,
            advisory,
        } => {
            let ws = Workspace::for_repo(home_root, &repo);
            let base = measure(&metric, &ws.repo, &[], warmups, reps)?;
            let can = match &canary {
                Some(c) => Some(measure(c, &ws.repo, &[], warmups, reps)?),
                None => None,
            };
            let r = calibrate_from(
                &metric,
                canary.as_deref(),
                direction,
                base,
                can,
                floor,
                advisory,
            )?;
            ws.save_ruler(&r)?;
            format!(
                "median {:.4}, band {:.4}, canary {}{}",
                r.median,
                r.band,
                if r.canary_cleared {
                    "cleared"
                } else {
                    "NOT cleared"
                },
                if r.trusted() {
                    ""
                } else {
                    " -> ruler UNPROVEN; improvement cycles will halt"
                }
            )
        }
        ImproveCmd::Ruler { repo } => {
            serde_json::to_string_pretty(&Workspace::for_repo(home_root, &repo).load_ruler()?)?
        }
        ImproveCmd::Evaluate {
            repo,
            target,
            hypothesis,
            kind,
            gate,
            reps,
            warmups,
            deny,
            allow,
        } => {
            let ws = Workspace::for_repo(home_root, &repo);
            let f = evaluate(
                &ws,
                &EvalArgs {
                    target,
                    hypothesis,
                    kind,
                    gate,
                    reps,
                    warmups,
                    deny,
                    allow,
                },
            )?;
            format!(
                "{} {} {}{}",
                f.fp,
                f.status,
                f.delta
                    .map(|d| format!("delta={d:.4} "))
                    .unwrap_or_default(),
                f.reason
            )
        }
        ImproveCmd::Findings { repo, json } => {
            let mut v = Workspace::for_repo(home_root, &repo).findings()?;
            v.reverse();
            if json {
                serde_json::to_string_pretty(&v)?
            } else {
                v.iter()
                    .map(|f| format!("{}  {:<9} {}  {}", f.fp, f.status, f.target, f.reason))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        ImproveCmd::Progress { repo } => {
            let ws = Workspace::for_repo(home_root, &repo);
            let dir = ws
                .load_ruler()
                .map(|r| r.direction)
                .unwrap_or(Direction::Lower);
            ws.progress(dir)?
                .iter()
                .map(|(t, fp, d)| format!("{} {fp} +{d:.4}", t.format("%Y-%m-%d %H:%M")))
                .collect::<Vec<_>>()
                .join("\n")
        }
        ImproveCmd::Forget { repo, fp } => {
            let ws = Workspace::for_repo(home_root, &repo);
            let mut f = ws.find(&fp)?;
            f.status = "purged".into();
            f.ts = Utc::now();
            ws.upsert(f.clone())?;
            format!("{} forgotten", f.fp)
        }
        ImproveCmd::DraftPr {
            repo,
            fp,
            forge,
            push_url,
            base,
            execute,
        } => {
            let ws = Workspace::for_repo(home_root, &repo);
            let f = ws.find(&fp)?;
            if f.status != "queued" && f.status != "kept" {
                bail!("finding {} is `{}`, not draftable", f.fp, f.status);
            }
            let diff = std::fs::read_to_string(ws.queue().join(format!("{}.diff", f.fp)))
                .unwrap_or_default();
            let plan = plan_draft_pr(forge, &push_url, &base, &f, &diff)?;
            if !execute {
                return Ok(plan
                    .iter()
                    .map(|a| a.join(" "))
                    .collect::<Vec<_>>()
                    .join("\n"));
            }
            let mut last = String::new();
            for a in &plan {
                let mut c = Command::new(&a[0]);
                c.args(&a[1..])
                    .current_dir(&ws.repo)
                    .env("GIT_TERMINAL_PROMPT", "0");
                let o = spawn_wait(c, Duration::from_secs(300))?;
                if o.code != 0 {
                    bail!(
                        "`{}` failed: {}",
                        a[0],
                        crate::redact::redact(o.stderr.trim())
                    );
                }
                last = o.stdout.trim().to_string();
            }
            let mut f = f;
            f.status = "filed".into();
            f.pr_url = Some(last.clone());
            ws.upsert(f)?;
            format!("draft PR opened: {last}")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_and_band() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), 2.5);
        assert_eq!(mad(&[1.0, 1.0, 1.0]), 0.0);
        assert_eq!(noise_band(&[1.0, 1.0, 1.0], 0.5), 0.5);
        assert_eq!(noise_band(&[1.0, 1.0], -3.0), 0.0);
        assert!(noise_band(&[1.0, 2.0, 3.0, 9.0, 1.5], 0.0) > 0.0);
        assert_eq!(improvement(Direction::Lower, 10.0, 8.0), 2.0);
        assert_eq!(improvement(Direction::Higher, 10.0, 8.0), -2.0);
    }

    #[test]
    fn metric_parsing() {
        assert_eq!(parse_metric("noise\nMETRIC: 1.5\nbye"), Some(1.5));
        assert_eq!(parse_metric("took 12.25"), Some(12.25));
        assert_eq!(parse_metric("metric=7"), Some(7.0));
        assert_eq!(parse_metric("nothing here"), None);
        assert_eq!(parse_metric(""), None);
    }

    fn ruler(canary_ok: bool, advisory: bool) -> Ruler {
        let base = vec![10.0, 10.1, 9.9, 10.0, 10.05];
        let canary = if canary_ok {
            vec![5.0; 5]
        } else {
            vec![10.0; 5]
        };
        calibrate_from(
            "m",
            Some("c"),
            Direction::Lower,
            base,
            Some(canary),
            0.0,
            advisory,
        )
        .unwrap()
    }

    #[test]
    fn unproven_ruler_halts() {
        let r = ruler(false, false);
        assert!(!r.canary_cleared && !r.trusted());
        let v = decide(
            &r,
            &Candidate {
                samples: &[1.0],
                gate_ok: true,
                fence_violations: &[],
            },
        );
        assert!(matches!(v, Verdict::Refuse(_)));
        assert!(ruler(false, true).trusted()); // advisory opt-in
        assert!(ruler(true, false).trusted());
        assert!(calibrate_from("m", None, Direction::Lower, vec![], None, 0.0, false).is_err());
    }

    #[test]
    fn keep_revert_decisions() {
        let r = ruler(true, false);
        let keep = decide(
            &r,
            &Candidate {
                samples: &[8.0, 8.1, 7.9],
                gate_ok: true,
                fence_violations: &[],
            },
        );
        assert!(matches!(keep, Verdict::Keep { delta } if delta > 1.5));
        let noise = decide(
            &r,
            &Candidate {
                samples: &[9.99, 10.0, 10.01],
                gate_ok: true,
                fence_violations: &[],
            },
        );
        assert!(matches!(noise, Verdict::Revert(ref s) if s.contains("noise")));
        let worse = decide(
            &r,
            &Candidate {
                samples: &[12.0],
                gate_ok: true,
                fence_violations: &[],
            },
        );
        assert!(matches!(worse, Verdict::Revert(_)));
        let gate = decide(
            &r,
            &Candidate {
                samples: &[5.0],
                gate_ok: false,
                fence_violations: &[],
            },
        );
        assert_eq!(gate, Verdict::Revert("gate failed".into()));
        let fence = decide(
            &r,
            &Candidate {
                samples: &[5.0],
                gate_ok: true,
                fence_violations: &["tests/a.py".into()],
            },
        );
        assert!(matches!(fence, Verdict::Revert(ref s) if s.contains("fence")));
        let nan = decide(
            &r,
            &Candidate {
                samples: &[f64::NAN],
                gate_ok: true,
                fence_violations: &[],
            },
        );
        assert!(matches!(nan, Verdict::Revert(_)));
        // higher-is-better flips the sign
        let mut h = r.clone();
        h.direction = Direction::Higher;
        let v = decide(
            &h,
            &Candidate {
                samples: &[8.0],
                gate_ok: true,
                fence_violations: &[],
            },
        );
        assert!(matches!(v, Verdict::Revert(_)));
    }

    #[test]
    fn fence() {
        let c = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let bad = check_fence(
            &c(&[
                "src/a.rs",
                "tests/x.rs",
                "./.github/ci.yml",
                "../etc/passwd",
                "/abs",
                "pkg/test_foo.py",
                "deploy/.env",
            ]),
            &[],
            &[],
        );
        assert_eq!(bad.len(), 6, "{bad:?}");
        assert!(!bad.contains(&"src/a.rs".to_string()));
        let narrowed = check_fence(&c(&["src/a.rs", "lib/b.rs"]), &[], &c(&["src/**"]));
        assert_eq!(narrowed, c(&["lib/b.rs"]));
        assert_eq!(
            check_fence(&c(&["bench/run.sh"]), &c(&["bench/**"]), &[]).len(),
            1
        );
    }

    #[test]
    fn protected_branches_normalized() {
        for b in [
            "main",
            "MAIN",
            "refs/heads/main",
            "origin/master",
            " release/1.2 ",
            "refs/remotes/origin/trunk",
            "HEAD",
            "",
        ] {
            assert!(is_protected_branch(b), "{b}");
        }
        assert!(!is_protected_branch("auto-improvement/perf-abc"));
        assert_eq!(
            branch_name("Perf!", "abc123"),
            "auto-improvement/perf-abc123"
        );
        assert_eq!(branch_name("", "x"), "auto-improvement/fix-x");
    }

    #[test]
    fn fingerprint_and_key() {
        assert_eq!(
            fingerprint("a.rs::f", "Cache  the thing"),
            fingerprint("A.rs::F", "cache the thing")
        );
        assert_ne!(fingerprint("a", "b"), fingerprint("a", "c"));
        assert_ne!(repo_key("owner/a-b"), repo_key("owner/a_b"));
        assert_eq!(repo_key("x/y"), repo_key("x/y"));
    }

    #[test]
    fn secret_scan_only_added_lines() {
        let tok = format!("ghp_{}", "a".repeat(36));
        assert!(diff_has_secret(&format!("+++ b/x\n+token = \"{tok}\"\n")));
        assert!(!diff_has_secret(&format!(
            "--- a/x\n-token = \"{tok}\"\n+ok = 1\n"
        )));
    }

    fn finding(branch: &str) -> Finding {
        Finding {
            fp: "abc".into(),
            target: "t".into(),
            hypothesis: "h".into(),
            kind: "perf".into(),
            status: "queued".into(),
            delta: Some(1.0),
            reason: String::new(),
            files: vec![],
            branch: Some(branch.into()),
            commit: None,
            pr_url: None,
            ts: Utc::now(),
        }
    }

    #[test]
    fn draft_pr_plan_is_draft_only_and_guarded() {
        let p = plan_draft_pr(
            Forge::Github,
            "https://x/y.git",
            "main",
            &finding("auto-improvement/perf-abc"),
            "+ok",
        )
        .unwrap();
        assert_eq!(p[0][..2], ["git", "push"]);
        assert!(p[1].contains(&"--draft".to_string()));
        assert!(!p[1]
            .iter()
            .any(|a| a == "--web" || a == "--auto" || a == "--merge"));
        let g = plan_draft_pr(
            Forge::Gitlab,
            "u",
            "main",
            &finding("auto-improvement/perf-abc"),
            "",
        )
        .unwrap();
        assert_eq!(g[1][..3], ["glab", "mr", "create"]);
        assert!(
            plan_draft_pr(Forge::Github, "u", "main", &finding("refs/heads/main"), "").is_err()
        );
        assert!(plan_draft_pr(
            Forge::Github,
            NO_PUSH,
            "main",
            &finding("auto-improvement/p"),
            ""
        )
        .is_err());
        let tok = format!("+k = \"ghp_{}\"", "b".repeat(36));
        assert!(plan_draft_pr(
            Forge::Github,
            "u",
            "main",
            &finding("auto-improvement/p"),
            &tok
        )
        .is_err());
    }

    #[test]
    fn ledger_dedup_progress_forget() {
        let d = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let ws = Workspace::for_repo(d.path(), repo.path());
        let mut a = finding("auto-improvement/perf-a");
        a.fp = "aaaaaaaaaaaa".into();
        a.status = "kept".into();
        a.delta = Some(1.0);
        ws.upsert(a.clone()).unwrap();
        let mut b = a.clone();
        b.fp = "bbbbbbbbbbbb".into();
        b.delta = Some(0.5); // not a new best
        b.ts = a.ts + chrono::Duration::seconds(1);
        ws.upsert(b).unwrap();
        let mut c = a.clone();
        c.fp = "cccccccccccc".into();
        c.delta = Some(3.0);
        c.ts = a.ts + chrono::Duration::seconds(2);
        ws.upsert(c).unwrap();
        assert!(ws.is_duplicate("aaaaaaaaaaaa").unwrap());
        assert_eq!(ws.progress(Direction::Lower).unwrap().len(), 2);
        assert!(ws.find("a").is_ok());
        assert!(ws.find("zz").is_err());
        let out = run(
            ImproveCmd::Forget {
                repo: repo.path().into(),
                fp: "aaaa".into(),
            },
            d.path(),
        )
        .unwrap();
        assert!(out.contains("forgotten"));
        assert!(!ws.is_duplicate("aaaaaaaaaaaa").unwrap());
        assert!(ws.load_ruler().is_err());
    }

    fn git_available() -> bool {
        Command::new("git").arg("--version").output().is_ok()
    }

    fn init_repo(p: &Path) {
        for a in [
            vec!["init", "-q", "-b", "trunk0"],
            vec!["config", "user.email", "t@t"],
            vec!["config", "user.name", "t"],
        ] {
            git_ok(p, &a).unwrap();
        }
        std::fs::write(p.join("val.txt"), "10\n").unwrap();
        git_ok(p, &["add", "-A"]).unwrap();
        git_ok(p, &["commit", "-qm", "init"]).unwrap();
    }

    #[test]
    fn end_to_end_keep_and_revert_in_real_git_clone() {
        if !git_available() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let ws = Workspace::for_repo(home.path(), repo.path());
        let ea = |t: &str, h: &str| EvalArgs {
            target: t.into(),
            hypothesis: h.into(),
            kind: "perf".into(),
            gate: Some("true".into()),
            reps: 3,
            warmups: 0,
            deny: vec![],
            allow: vec![],
        };
        // not set up -> refuse (never reverts an unmarked tree)
        std::fs::write(repo.path().join("val.txt"), "5\n").unwrap();
        assert!(evaluate(&ws, &ea("a", "b")).is_err());
        assert_eq!(
            std::fs::read_to_string(repo.path().join("val.txt")).unwrap(),
            "5\n"
        );
        git_ok(repo.path(), &["checkout", "--", "."]).unwrap();
        setup_clone(repo.path()).unwrap();
        // calibrate: metric = file contents; canary = a known win (value 2)
        let out = run(
            ImproveCmd::Calibrate {
                repo: repo.path().into(),
                metric: "cat val.txt".into(),
                canary: Some("echo 2".into()),
                direction: Direction::Lower,
                reps: 3,
                warmups: 0,
                floor: 0.1,
                advisory: false,
            },
            home.path(),
        )
        .unwrap();
        assert!(out.contains("cleared"), "{out}");
        // a win is kept on a generated branch and queued
        std::fs::write(repo.path().join("val.txt"), "6\n").unwrap();
        let f = evaluate(&ws, &ea("val", "make it smaller")).unwrap();
        assert_eq!(f.status, "queued", "{f:?}");
        assert!(f
            .branch
            .as_deref()
            .unwrap()
            .starts_with("auto-improvement/perf-"));
        assert!(ws.queue().join(format!("{}.diff", f.fp)).exists());
        // a regression is reverted
        std::fs::write(repo.path().join("val.txt"), "20\n").unwrap();
        std::fs::write(repo.path().join("new.txt"), "x").unwrap();
        let r = evaluate(&ws, &ea("val", "make it bigger")).unwrap();
        assert_eq!(r.status, "reverted");
        assert_eq!(
            std::fs::read_to_string(repo.path().join("val.txt")).unwrap(),
            "6\n"
        );
        assert!(!repo.path().join("new.txt").exists());
        // an edit to tests/ is fenced and reverted without measuring
        std::fs::create_dir_all(repo.path().join("tests")).unwrap();
        std::fs::write(repo.path().join("tests/t.txt"), "x").unwrap();
        let t = evaluate(&ws, &ea("fenced", "touch tests")).unwrap();
        assert_eq!(t.status, "reverted");
        assert!(t.reason.contains("fence"));
        assert!(!repo.path().join("tests/t.txt").exists());
        // dedup
        std::fs::write(repo.path().join("val.txt"), "3\n").unwrap();
        assert!(evaluate(&ws, &ea("val", "make it smaller")).is_err());
        // draft PR plan comes from the queue
        let plan = run(
            ImproveCmd::DraftPr {
                repo: repo.path().into(),
                fp: f.fp.clone(),
                forge: Forge::Github,
                push_url: "https://example.invalid/r.git".into(),
                base: "main".into(),
                execute: false,
            },
            home.path(),
        )
        .unwrap();
        assert!(plan.contains("gh pr create --draft"));
        // push URL disabled on remotes by setup
        git_ok(
            repo.path(),
            &["remote", "add", "origin", "https://example.invalid/r.git"],
        )
        .unwrap();
        setup_clone(repo.path()).unwrap();
        assert!(
            git_ok(repo.path(), &["remote", "get-url", "--push", "origin"])
                .unwrap()
                .contains(NO_PUSH)
        );
    }

    #[test]
    fn unproven_ruler_refuses_and_reverts_in_git() {
        if !git_available() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        setup_clone(repo.path()).unwrap();
        let ws = Workspace::for_repo(home.path(), repo.path());
        let r = calibrate_from(
            "cat val.txt",
            Some("cat val.txt"),
            Direction::Lower,
            vec![10.0; 3],
            Some(vec![10.0; 3]),
            0.0,
            false,
        )
        .unwrap();
        ws.save_ruler(&r).unwrap();
        std::fs::write(repo.path().join("val.txt"), "1\n").unwrap();
        let f = evaluate(
            &ws,
            &EvalArgs {
                target: "t".into(),
                hypothesis: "h".into(),
                kind: "perf".into(),
                gate: None,
                reps: 3,
                warmups: 0,
                deny: vec![],
                allow: vec![],
            },
        )
        .unwrap();
        assert_eq!(f.status, "refused");
        assert_eq!(
            std::fs::read_to_string(repo.path().join("val.txt")).unwrap(),
            "10\n"
        );
    }
}
