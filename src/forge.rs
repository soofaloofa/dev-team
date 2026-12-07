//! Pull/merge-request providers beyond GitHub for the `review_ready` watch: GitLab merge requests
//! (`glab`, self-managed hosts from the `monitoring.gitlab_hosts` allowlist), Azure DevOps Services
//! pull requests (PAT) and Bitbucket Cloud pull requests (REST, anonymous for public repositories).
//!
//! Each provider is read through a [`JsonSource`] (a fake in tests) and normalised into the same
//! [`PrObservation`] the GitHub probe produces, so the interrupt kernel's conditions, coalescing and
//! dedupe apply unchanged. No third-party prose enters a brief: only typed facts.
use crate::gh_pr::{
    body_digest, CheckRow, PrObservation, Remark, REMARK_HORIZON_SECS, STATUS_OK, STATUS_PARTIAL,
    STATUS_UNAVAILABLE,
};
use anyhow::{bail, Result};
use serde_json::Value;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forge {
    GitHub,
    GitLab,
    Azure,
    Bitbucket,
}

impl Forge {
    /// The monitor `kind` stored for this provider.
    pub fn kind(self) -> &'static str {
        match self {
            Forge::GitHub => "gh-pr",
            Forge::GitLab => "gl-mr",
            Forge::Azure => "az-pr",
            Forge::Bitbucket => "bb-pr",
        }
    }
    pub fn from_kind(k: &str) -> Forge {
        match k {
            "gl-mr" => Forge::GitLab,
            "az-pr" => Forge::Azure,
            "bb-pr" => Forge::Bitbucket,
            _ => Forge::GitHub,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Forge::GitHub => "github",
            Forge::GitLab => "gitlab",
            Forge::Azure => "azure",
            Forge::Bitbucket => "bitbucket",
        }
    }
    pub fn from_name(n: &str) -> Option<Forge> {
        Some(match n {
            "github" => Forge::GitHub,
            "gitlab" => Forge::GitLab,
            "azure" => Forge::Azure,
            "bitbucket" => Forge::Bitbucket,
            _ => return None,
        })
    }
}

/// A parsed pull/merge request reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrRef {
    pub forge: Forge,
    pub host: String,
    /// GitLab `group/sub/project`, Azure `org/project/repo`, Bitbucket `workspace/repo`.
    pub repo: String,
    pub pr: u64,
}

fn valid_path(p: &str, max_parts: usize) -> bool {
    let parts: Vec<&str> = p.split('/').collect();
    parts.len() >= 2
        && parts.len() <= max_parts
        && parts
            .iter()
            .all(|s| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || "._-".contains(c)))
}

/// Parse a non-GitHub pull/merge request URL. GitLab hosts other than gitlab.com must be in
/// `gitlab_hosts` (the allowlist): an arbitrary host is never contacted. `None` = not one of ours.
pub fn parse_url(url: &str, gitlab_hosts: &[String]) -> Option<PrRef> {
    let u = url.trim();
    let rest = u.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/')?;
    let host = host.to_ascii_lowercase();
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/');
    let seg: Vec<&str> = path.split('/').collect();
    // GitLab: <group>/<sub...>/<project>/-/merge_requests/<n>
    if let Some(i) = seg.iter().position(|s| *s == "-") {
        if seg.get(i + 1) == Some(&"merge_requests") {
            let n: u64 = seg.get(i + 2)?.parse().ok()?;
            let repo = seg[..i].join("/");
            let allowed = host == "gitlab.com"
                || gitlab_hosts
                    .iter()
                    .any(|h| h.trim().eq_ignore_ascii_case(&host));
            if !allowed || !valid_path(&repo, 8) || n == 0 {
                return None;
            }
            return Some(PrRef {
                forge: Forge::GitLab,
                host,
                repo,
                pr: n,
            });
        }
    }
    // Azure DevOps Services: dev.azure.com/<org>/<project>/_git/<repo>/pullrequest/<n>
    if host == "dev.azure.com" {
        if seg.len() == 6 && seg[2] == "_git" && seg[4] == "pullrequest" {
            let n: u64 = seg[5].parse().ok()?;
            let repo = format!("{}/{}/{}", seg[0], seg[1], seg[3]);
            if valid_path(&repo, 3) && n > 0 {
                return Some(PrRef {
                    forge: Forge::Azure,
                    host,
                    repo,
                    pr: n,
                });
            }
        }
        return None;
    }
    // Bitbucket Cloud: bitbucket.org/<workspace>/<repo>/pull-requests/<n>
    if host == "bitbucket.org" && seg.len() >= 4 && seg[2] == "pull-requests" {
        let n: u64 = seg[3].parse().ok()?;
        let repo = format!("{}/{}", seg[0], seg[1]);
        if valid_path(&repo, 2) && n > 0 {
            return Some(PrRef {
                forge: Forge::Bitbucket,
                host,
                repo,
                pr: n,
            });
        }
    }
    None
}

/// Where JSON comes from. `path` is provider-relative (GitLab: after `/api/v4/`; Azure and
/// Bitbucket: a full `https://` URL).
pub trait JsonSource: Send + Sync {
    fn get(&self, forge: Forge, host: &str, path: &str) -> Result<Value, String>;
}

/// Real transport: `glab api` for GitLab, `curl` for the REST providers. Output is bounded and the
/// child gets a minimal environment.
pub struct ProcessSource;

fn run_bounded(mut cmd: std::process::Command, timeout: Duration) -> Result<String, String> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start: {e}"))?;
    let mut out = child.stdout.take().ok_or("no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.by_ref().take(4_000_000).read_to_string(&mut s);
        s
    });
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                let body = reader.join().unwrap_or_default();
                return if st.success() {
                    Ok(body)
                } else {
                    Err(format!("exit {:?}", st.code()))
                };
            }
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                return Err("timed out".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e.to_string()),
        }
    }
}

impl JsonSource for ProcessSource {
    fn get(&self, forge: Forge, host: &str, path: &str) -> Result<Value, String> {
        let timeout = Duration::from_secs(25);
        let body = match forge {
            Forge::GitLab => {
                let bin = std::env::var("DEV_TEAM_GLAB").unwrap_or_else(|_| "glab".into());
                let mut c = std::process::Command::new(bin);
                c.args(["api", path]).env_clear();
                for k in [
                    "PATH",
                    "HOME",
                    "XDG_CONFIG_HOME",
                    "GITLAB_TOKEN",
                    "HTTPS_PROXY",
                    "SSL_CERT_FILE",
                ] {
                    if let Ok(v) = std::env::var(k) {
                        c.env(k, v);
                    }
                }
                c.env("GITLAB_HOST", host).env("NO_COLOR", "1");
                run_bounded(c, timeout)?
            }
            Forge::Azure | Forge::Bitbucket => {
                if !path.starts_with("https://") {
                    return Err("refusing a non-https url".into());
                }
                let mut c = std::process::Command::new("curl");
                c.args([
                    "-sS",
                    "-f",
                    "-m",
                    "20",
                    "--proto",
                    "=https",
                    "-H",
                    "Accept: application/json",
                ]);
                if forge == Forge::Azure {
                    let pat = std::env::var("AZURE_DEVOPS_EXT_PAT")
                        .ok()
                        .or_else(|| {
                            crate::secrets::Vault::default_vault()
                                .get("azure-devops-pat")
                                .ok()
                                .flatten()
                        })
                        .ok_or("no Azure DevOps PAT: set AZURE_DEVOPS_EXT_PAT or store the secret azure-devops-pat")?;
                    c.arg("-u").arg(format!(":{pat}"));
                } else if let (Ok(u), Ok(p)) = (
                    std::env::var("BITBUCKET_USERNAME"),
                    std::env::var("BITBUCKET_APP_PASSWORD"),
                ) {
                    c.arg("-u").arg(format!("{u}:{p}"));
                }
                c.arg(path)
                    .env_clear()
                    .env("PATH", std::env::var("PATH").unwrap_or_default());
                run_bounded(c, timeout)?
            }
            Forge::GitHub => return Err("github is read through gh".into()),
        };
        serde_json::from_str(&body).map_err(|e| format!("bad json: {e}"))
    }
}

fn enc(s: &str) -> String {
    s.replace('/', "%2F")
}

fn s<'a>(v: &'a Value, path: &[&str]) -> &'a str {
    let mut cur = v;
    for p in path {
        match cur.get(*p) {
            Some(n) => cur = n,
            None => return "",
        }
    }
    cur.as_str().unwrap_or("")
}

fn row(name: &str, bucket: &'static str) -> CheckRow {
    CheckRow {
        name: name.into(),
        bare: name.into(),
        bucket,
        started_at: String::new(),
    }
}

fn remark(author: &str, ident: &str, at: &str, body: &str, clock: f64) -> Option<Remark> {
    let t = chrono::DateTime::parse_from_rfc3339(at).ok()?;
    let age = (clock - t.timestamp() as f64).max(0.0);
    if age > REMARK_HORIZON_SECS {
        return None;
    }
    let (text, clipped, digest) = crate::gh_pr::sanitized_body_with_clip(body, 600);
    Some(Remark {
        kind: "comment".into(),
        ident: ident.into(),
        author: author.into(),
        at: at.into(),
        age_s: age,
        verdict: String::new(),
        body: text,
        clipped,
        whole_body_digest: if digest.is_empty() {
            body_digest(body)
        } else {
            digest
        },
    })
}

/// Read one request and normalise it. Never panics; an unreadable request is `unavailable` (blind).
pub fn observe(src: &dyn JsonSource, r: &PrRef) -> PrObservation {
    let clock = crate::irq::now_secs();
    let mut o = PrObservation {
        repo: r.repo.clone(),
        pr: r.pr,
        host: r.host.clone(),
        observed_at: clock,
        checks_complete: true,
        ..Default::default()
    };
    let res = match r.forge {
        Forge::GitLab => observe_gitlab(src, r, &mut o, clock),
        Forge::Azure => observe_azure(src, r, &mut o, clock),
        Forge::Bitbucket => observe_bitbucket(src, r, &mut o, clock),
        Forge::GitHub => Err("github is read through gh".to_string()),
    };
    if let Err(e) = res {
        o.status = STATUS_UNAVAILABLE.into();
        o.incomplete = vec![e];
    }
    o
}

fn finish(o: &mut PrObservation, incomplete: Vec<String>) {
    o.status = if incomplete.is_empty() {
        STATUS_OK
    } else {
        STATUS_PARTIAL
    }
    .into();
    o.incomplete = incomplete;
    o.checks_declared = o.checks.len();
    o.checks_read = o.checks.len();
}

fn observe_gitlab(
    src: &dyn JsonSource,
    r: &PrRef,
    o: &mut PrObservation,
    clock: f64,
) -> Result<(), String> {
    let base = format!("projects/{}/merge_requests/{}", enc(&r.repo), r.pr);
    let mr = src
        .get(Forge::GitLab, &r.host, &base)
        .map_err(|e| format!("merge request unread: {e}"))?;
    o.head = s(&mr, &["sha"]).into();
    o.state = match s(&mr, &["state"]) {
        "merged" => "MERGED",
        "closed" | "locked" => "CLOSED",
        _ => "OPEN",
    }
    .into();
    o.merged_at = s(&mr, &["merged_at"]).into();
    o.draft = mr
        .get("draft")
        .or_else(|| mr.get("work_in_progress"))
        .and_then(Value::as_bool);
    o.mergeability = if mr.get("has_conflicts").and_then(Value::as_bool) == Some(true) {
        "CONFLICTING"
    } else if s(&mr, &["detailed_merge_status"]) == "checking"
        || s(&mr, &["merge_status"]) == "checking"
    {
        "UNKNOWN"
    } else {
        "MERGEABLE"
    }
    .into();
    let author = s(&mr, &["author", "username"]).to_string();
    if o.state != "OPEN" {
        o.status = STATUS_OK.into();
        return Ok(());
    }
    let mut incomplete = vec![];
    // Pipeline jobs: allow_failure jobs are advisory and never count as failing.
    #[allow(clippy::single_match)]
    match mr
        .get("head_pipeline")
        .and_then(|p| p.get("id"))
        .and_then(Value::as_u64)
    {
        Some(pid) => {
            match src.get(
                Forge::GitLab,
                &r.host,
                &format!(
                    "projects/{}/pipelines/{pid}/jobs?per_page=100",
                    enc(&r.repo)
                ),
            ) {
                Ok(Value::Array(jobs)) => {
                    for j in jobs {
                        let name = s(&j, &["name"]);
                        let allow = j.get("allow_failure").and_then(Value::as_bool) == Some(true);
                        let bucket = match s(&j, &["status"]) {
                            "success" => "passing",
                            "failed" if allow => "noise",
                            "failed" => "failing",
                            "canceled" | "skipped" | "manual" => "noise",
                            "created"
                            | "pending"
                            | "running"
                            | "waiting_for_resource"
                            | "preparing"
                            | "scheduled" => "pending",
                            _ => "unknown",
                        };
                        o.checks.push(row(name, bucket));
                    }
                }
                _ => incomplete.push("pipeline jobs unread".into()),
            }
        }
        None => {} // no pipeline: nothing to wait for
    }
    match src.get(
        Forge::GitLab,
        &r.host,
        &format!("{base}/notes?sort=desc&order_by=created_at&per_page=30"),
    ) {
        Ok(Value::Array(notes)) => {
            for n in notes {
                if n.get("system").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let who = s(&n, &["author", "username"]);
                if who == author {
                    continue;
                }
                if let Some(rm) = remark(
                    who,
                    &n.get("id").map(|i| i.to_string()).unwrap_or_default(),
                    s(&n, &["created_at"]),
                    s(&n, &["body"]),
                    clock,
                ) {
                    o.remarks.push(rm);
                }
            }
            o.remarks_total = o.remarks.len();
        }
        _ => incomplete.push("notes unread".into()),
    }
    finish(o, incomplete);
    Ok(())
}

fn azure_base(r: &PrRef) -> Result<String, String> {
    let parts: Vec<&str> = r.repo.split('/').collect();
    if parts.len() != 3 {
        return Err("azure repo must be org/project/repo".into());
    }
    Ok(format!(
        "https://dev.azure.com/{}/{}/_apis/git/repositories/{}/pullrequests/{}",
        parts[0], parts[1], parts[2], r.pr
    ))
}

fn observe_azure(
    src: &dyn JsonSource,
    r: &PrRef,
    o: &mut PrObservation,
    clock: f64,
) -> Result<(), String> {
    let base = azure_base(r)?;
    let pr = src
        .get(Forge::Azure, &r.host, &format!("{base}?api-version=7.1"))
        .map_err(|e| format!("pull request unread: {e}"))?;
    o.head = s(&pr, &["lastMergeSourceCommit", "commitId"]).into();
    o.state = match s(&pr, &["status"]) {
        "completed" => "MERGED",
        "abandoned" => "CLOSED",
        _ => "OPEN",
    }
    .into();
    if o.state == "MERGED" {
        o.merged_at = s(&pr, &["closedDate"]).into();
    }
    o.draft = pr.get("isDraft").and_then(Value::as_bool);
    o.mergeability = match s(&pr, &["mergeStatus"]) {
        "conflicts" => "CONFLICTING",
        "succeeded" => "MERGEABLE",
        _ => "UNKNOWN",
    }
    .into();
    // Reviewer votes: -10 rejected, -5 waiting for the author.
    if let Some(rs) = pr.get("reviewers").and_then(Value::as_array) {
        if rs.iter().any(|v| {
            v.get("vote")
                .and_then(Value::as_i64)
                .is_some_and(|v| v <= -5)
        }) {
            o.review_decision = "CHANGES_REQUESTED".into();
        }
    }
    let author = s(&pr, &["createdBy", "uniqueName"]).to_string();
    if o.state != "OPEN" {
        o.status = STATUS_OK.into();
        return Ok(());
    }
    let mut incomplete = vec![];
    match src.get(
        Forge::Azure,
        &r.host,
        &format!("{base}/statuses?api-version=7.1"),
    ) {
        Ok(v) => {
            for st in v
                .get("value")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let name = format!(
                    "{}/{}",
                    s(&st, &["context", "genre"]),
                    s(&st, &["context", "name"])
                );
                let bucket = match s(&st, &["state"]) {
                    "succeeded" => "passing",
                    "failed" | "error" => "failing",
                    "pending" => "pending",
                    "notApplicable" | "notSet" => "noise",
                    _ => "unknown",
                };
                o.checks.push(row(name.trim_matches('/'), bucket));
            }
        }
        Err(_) => incomplete.push("statuses unread".into()),
    }
    match src.get(
        Forge::Azure,
        &r.host,
        &format!("{base}/threads?api-version=7.1"),
    ) {
        Ok(v) => {
            for th in v
                .get("value")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                for c in th
                    .get("comments")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                {
                    if s(&c, &["commentType"]) == "system"
                        || s(&c, &["author", "uniqueName"]) == author
                    {
                        continue;
                    }
                    let ident = format!(
                        "{}:{}",
                        th.get("id").map(|i| i.to_string()).unwrap_or_default(),
                        c.get("id").map(|i| i.to_string()).unwrap_or_default()
                    );
                    if let Some(rm) = remark(
                        s(&c, &["author", "displayName"]),
                        &ident,
                        s(&c, &["publishedDate"]),
                        s(&c, &["content"]),
                        clock,
                    ) {
                        o.remarks.push(rm);
                    }
                }
            }
            o.remarks_total = o.remarks.len();
        }
        Err(_) => incomplete.push("threads unread".into()),
    }
    finish(o, incomplete);
    Ok(())
}

fn observe_bitbucket(
    src: &dyn JsonSource,
    r: &PrRef,
    o: &mut PrObservation,
    clock: f64,
) -> Result<(), String> {
    let base = format!(
        "https://api.bitbucket.org/2.0/repositories/{}/pullrequests/{}",
        r.repo, r.pr
    );
    let pr = src
        .get(Forge::Bitbucket, &r.host, &base)
        .map_err(|e| format!("pull request unread: {e}"))?;
    o.head = s(&pr, &["source", "commit", "hash"]).into();
    o.state = match s(&pr, &["state"]) {
        "MERGED" => "MERGED",
        "DECLINED" | "SUPERSEDED" => "CLOSED",
        _ => "OPEN",
    }
    .into();
    if o.state == "MERGED" {
        o.merged_at = s(&pr, &["updated_on"]).into();
    }
    o.draft = pr.get("draft").and_then(Value::as_bool);
    let author = s(&pr, &["author", "display_name"]).to_string();
    if o.state != "OPEN" {
        o.status = STATUS_OK.into();
        return Ok(());
    }
    let mut incomplete = vec![];
    match src.get(
        Forge::Bitbucket,
        &r.host,
        &format!("{base}/statuses?pagelen=50"),
    ) {
        Ok(v) => {
            for st in v
                .get("values")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let name = if s(&st, &["name"]).is_empty() {
                    s(&st, &["key"])
                } else {
                    s(&st, &["name"])
                };
                let bucket = match s(&st, &["state"]) {
                    "SUCCESSFUL" => "passing",
                    "FAILED" => "failing",
                    "INPROGRESS" => "pending",
                    "STOPPED" => "noise",
                    _ => "unknown",
                };
                o.checks.push(row(name, bucket));
            }
        }
        Err(_) => incomplete.push("statuses unread".into()),
    }
    // A review that asks for changes is a participant flag on Bitbucket Cloud.
    if let Some(ps) = pr.get("participants").and_then(Value::as_array) {
        if ps
            .iter()
            .any(|p| p.get("state").and_then(Value::as_str) == Some("changes_requested"))
        {
            o.review_decision = "CHANGES_REQUESTED".into();
        }
    }
    match src.get(
        Forge::Bitbucket,
        &r.host,
        &format!("{base}/comments?pagelen=30&sort=-created_on"),
    ) {
        Ok(v) => {
            for c in v
                .get("values")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let who = s(&c, &["user", "display_name"]);
                if who == author || c.get("deleted").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let ident = c.get("id").map(|i| i.to_string()).unwrap_or_default();
                if let Some(rm) = remark(
                    who,
                    &ident,
                    s(&c, &["created_on"]),
                    s(&c, &["content", "raw"]),
                    clock,
                ) {
                    o.remarks.push(rm);
                }
            }
            o.remarks_total = o.remarks.len();
        }
        Err(_) => incomplete.push("comments unread".into()),
    }
    finish(o, incomplete);
    Ok(())
}

/// Reject a reference that cannot be read by this provider with a message naming what is accepted.
pub fn require_supported(input: &str) -> Result<()> {
    bail!("not a pull request reference: `{input}` (use a number, owner/name#N, or a github.com, gitlab merge request, dev.azure.com or bitbucket.org URL)")
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;
    use std::sync::Mutex;

    /// Answers by the first rule whose needle the path contains.
    pub struct FakeSource {
        pub rules: Mutex<Vec<(String, Result<Value, String>)>>,
        pub calls: Mutex<Vec<String>>,
    }
    impl FakeSource {
        pub fn new(rules: Vec<(&str, Result<Value, String>)>) -> Self {
            Self {
                rules: Mutex::new(rules.into_iter().map(|(n, v)| (n.to_string(), v)).collect()),
                calls: Mutex::new(vec![]),
            }
        }
    }
    impl JsonSource for FakeSource {
        fn get(&self, _f: Forge, _h: &str, path: &str) -> Result<Value, String> {
            self.calls.lock().unwrap().push(path.to_string());
            self.rules
                .lock()
                .unwrap()
                .iter()
                .find(|(n, _)| path.contains(n.as_str()))
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| Err("no such route".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::FakeSource;
    use super::*;
    use serde_json::json;

    fn now_iso() -> String {
        chrono::Utc::now().to_rfc3339()
    }

    #[test]
    fn urls_parse_and_unknown_hosts_are_refused() {
        let hosts = vec!["git.corp.example".to_string()];
        let r = parse_url(
            "https://gitlab.com/grp/sub/proj/-/merge_requests/12?x=1",
            &hosts,
        )
        .unwrap();
        assert_eq!(
            (r.forge, r.repo.as_str(), r.pr),
            (Forge::GitLab, "grp/sub/proj", 12)
        );
        let r = parse_url("https://GIT.corp.example/a/b/-/merge_requests/3", &hosts).unwrap();
        assert_eq!(r.host, "git.corp.example");
        assert!(parse_url("https://evil.example/a/b/-/merge_requests/3", &hosts).is_none());
        assert!(parse_url("https://evil.example/a/b/-/merge_requests/3", &[]).is_none());
        let r = parse_url(
            "https://dev.azure.com/org/proj/_git/repo/pullrequest/9",
            &[],
        )
        .unwrap();
        assert_eq!(
            (r.forge, r.repo.as_str(), r.pr),
            (Forge::Azure, "org/proj/repo", 9)
        );
        let r = parse_url(
            "https://bitbucket.org/ws/repo/pull-requests/4/overview",
            &[],
        )
        .unwrap();
        assert_eq!(
            (r.forge, r.repo.as_str(), r.pr),
            (Forge::Bitbucket, "ws/repo", 4)
        );
        assert!(parse_url("http://gitlab.com/a/b/-/merge_requests/1", &[]).is_none());
        assert!(parse_url("https://github.com/o/r/pull/1", &[]).is_none());
        assert!(parse_url("https://gitlab.com/a/b/-/merge_requests/0", &[]).is_none());
    }

    #[test]
    fn gitlab_mr_normalises_checks_conflicts_and_remarks() {
        let src = FakeSource::new(vec![
            (
                "/pipelines/77/jobs",
                Ok(json!([
                {"name":"lint","status":"success"},
                {"name":"unit","status":"failed"},
                {"name":"flaky","status":"failed","allow_failure":true},
                {"name":"deploy","status":"running"}])),
            ),
            (
                "/notes",
                Ok(json!([
                {"id":1,"system":true,"author":{"username":"bot"},"created_at":now_iso(),"body":"merged"},
                {"id":2,"author":{"username":"me"},"created_at":now_iso(),"body":"mine"},
                {"id":3,"author":{"username":"rev"},"created_at":now_iso(),"body":"please fix"}])),
            ),
            (
                "merge_requests/5",
                Ok(json!({"state":"opened","sha":"abc","draft":false,
                "has_conflicts":true,"author":{"username":"me"},"head_pipeline":{"id":77}})),
            ),
        ]);
        let r = PrRef {
            forge: Forge::GitLab,
            host: "gitlab.com".into(),
            repo: "g/p".into(),
            pr: 5,
        };
        let o = observe(&src, &r);
        assert!(o.reached(), "{:?}", o.incomplete);
        assert!(o.is_conflicting());
        assert_eq!(o.bucket("failing"), vec!["unit"]);
        assert_eq!(o.bucket("pending"), vec!["deploy"]);
        assert_eq!(
            o.bucket("noise"),
            vec!["flaky"],
            "allow_failure jobs are advisory"
        );
        assert_eq!(o.remarks.len(), 1);
        assert_eq!(o.remarks[0].author, "rev");
        let conds = crate::gh_pr::conditions(&o);
        assert!(conds.iter().any(|c| c.key == "conflict"));
        assert!(conds.iter().any(|c| c.key == "failing:unit"));
        // The project path is url-encoded.
        assert!(src.calls.lock().unwrap()[0].contains("projects/g%2Fp/merge_requests/5"));
    }

    #[test]
    fn merged_and_closed_end_the_watch_for_every_provider() {
        let gl = FakeSource::new(vec![(
            "merge_requests/1",
            Ok(json!({"state":"merged","sha":"d","merged_at":"2026-01-01T00:00:00Z"})),
        )]);
        let o = observe(
            &gl,
            &PrRef {
                forge: Forge::GitLab,
                host: "gitlab.com".into(),
                repo: "a/b".into(),
                pr: 1,
            },
        );
        assert!(o.is_terminal() && o.merged());
        let az = FakeSource::new(vec![(
            "pullrequests/2",
            Ok(json!({"status":"abandoned","lastMergeSourceCommit":{"commitId":"e"}})),
        )]);
        let o = observe(
            &az,
            &PrRef {
                forge: Forge::Azure,
                host: "dev.azure.com".into(),
                repo: "o/p/r".into(),
                pr: 2,
            },
        );
        assert!(o.is_terminal() && !o.merged());
        let bb = FakeSource::new(vec![(
            "pullrequests/3",
            Ok(
                json!({"state":"MERGED","source":{"commit":{"hash":"f"}},"updated_on":"2026-01-02T00:00:00Z"}),
            ),
        )]);
        let o = observe(
            &bb,
            &PrRef {
                forge: Forge::Bitbucket,
                host: "bitbucket.org".into(),
                repo: "w/r".into(),
                pr: 3,
            },
        );
        assert!(o.is_terminal() && o.merged());
    }

    #[test]
    fn azure_pr_maps_votes_statuses_and_threads() {
        let src = FakeSource::new(vec![
            (
                "/statuses",
                Ok(json!({"value":[
                {"state":"succeeded","context":{"genre":"ci","name":"build"}},
                {"state":"failed","context":{"genre":"ci","name":"tests"}}]})),
            ),
            (
                "/threads",
                Ok(json!({"value":[{"id":4,"comments":[
                {"id":1,"commentType":"text","author":{"uniqueName":"rev@x","displayName":"Rev"},"publishedDate":now_iso(),"content":"nit"},
                {"id":2,"commentType":"text","author":{"uniqueName":"me@x","displayName":"Me"},"publishedDate":now_iso(),"content":"ack"}]}]})),
            ),
            (
                "pullrequests/9?",
                Ok(
                    json!({"status":"active","isDraft":false,"mergeStatus":"succeeded",
                "lastMergeSourceCommit":{"commitId":"c0ffee"},"createdBy":{"uniqueName":"me@x"},
                "reviewers":[{"vote":-10}]}),
                ),
            ),
        ]);
        let o = observe(
            &src,
            &PrRef {
                forge: Forge::Azure,
                host: "dev.azure.com".into(),
                repo: "o/p/r".into(),
                pr: 9,
            },
        );
        assert!(o.reached(), "{:?}", o.incomplete);
        assert_eq!(o.review_decision, "CHANGES_REQUESTED");
        assert_eq!(o.bucket("failing"), vec!["ci/tests"]);
        assert_eq!(o.remarks.len(), 1);
        assert_eq!(o.remarks[0].author, "Rev");
    }

    #[test]
    fn bitbucket_pr_reads_statuses_and_comments_and_unreadable_is_blind() {
        let src = FakeSource::new(vec![
            (
                "/statuses",
                Ok(
                    json!({"values":[{"state":"SUCCESSFUL","key":"build"},{"state":"INPROGRESS","name":"deploy"}]}),
                ),
            ),
            (
                "/comments",
                Ok(
                    json!({"values":[{"id":8,"user":{"display_name":"Rev"},"created_on":now_iso(),"content":{"raw":"hm"}}]}),
                ),
            ),
            (
                "pullrequests/4",
                Ok(
                    json!({"state":"OPEN","source":{"commit":{"hash":"b1"}},"author":{"display_name":"Me"}}),
                ),
            ),
        ]);
        let r = PrRef {
            forge: Forge::Bitbucket,
            host: "bitbucket.org".into(),
            repo: "w/r".into(),
            pr: 4,
        };
        let o = observe(&src, &r);
        assert_eq!(o.bucket("pending"), vec!["deploy"]);
        assert_eq!(o.bucket("passing"), vec!["build"]);
        assert_eq!(o.remarks.len(), 1);
        let down = FakeSource::new(vec![]);
        let o = observe(&down, &r);
        assert!(!o.reached());
        assert!(o.summary().contains("unavailable"));
    }
}
