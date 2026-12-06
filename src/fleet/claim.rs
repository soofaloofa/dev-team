//! Claim preflight and the batch coverage filter: the conductor's deterministic "should this item
//! be dispatched?" answers, so a worker is never spent discovering that the work does not exist.
//!
//! The design rule: one question with an empty answer is not permission. Six checks (open PRs,
//! merged PRs, prose claims/closure requests, symbol on base, recency, forge claim) feed one pure
//! [`verdict`] (every branch unit-testable with no forge); an unanswerable check yields UNKNOWN,
//! never CLAIM. Exit codes the conductor branches on: CLAIM 0, UNKNOWN 3, SKIP 10, CLOSE 11, REVIEW 13.
use anyhow::{anyhow, Context, Result};
use regex::Regex;
use serde_json::Value;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    Claim,
    Unknown,
    Skip,
    Close,
    Review,
}

impl Code {
    pub fn exit_code(self) -> i32 {
        match self {
            Code::Claim => 0,
            Code::Unknown => 3,
            Code::Skip => 10,
            Code::Close => 11,
            Code::Review => 13,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Code::Claim => "CLAIM",
            Code::Unknown => "UNKNOWN",
            Code::Skip => "SKIP",
            Code::Close => "CLOSE",
            Code::Review => "REVIEW",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub code: Code,
    pub reason: String,
    pub high_risk: bool,
}

impl Verdict {
    fn new(code: Code, reason: &str, high_risk: bool) -> Self {
        Self {
            code,
            reason: reason.into(),
            high_risk,
        }
    }
    pub fn line(&self) -> String {
        let risk = if self.high_risk { " risk=high" } else { "" };
        format!("{} {}{risk}", self.code.name(), self.reason)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PrHit {
    pub number: u64,
    /// A closing keyword aimed at this item in the PR's own title or body.
    pub closes_item: bool,
    pub is_cross_repository: bool,
    pub author: String,
    /// A fork PR whose author has no standing: changes no verdict, makes the suppression loud.
    pub untrusted_fork: bool,
    /// Merged PRs: did the merge commit land on the default branch (`None` = could not tell).
    pub landed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Prose {
    pub claimed_by_other: bool,
    pub closure_requested: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SymbolCheck {
    pub missing: bool,
    /// The item's own metadata says it is a defect report (a feature names symbols it proposes to add).
    pub bug_class: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ForgeClaim {
    pub foreign: bool,
    pub label: Option<String>,
    pub assignees: Vec<String>,
}

type Check<T> = std::result::Result<T, String>;

#[derive(Debug, Clone)]
pub struct Checks {
    pub open_prs: Check<Vec<PrHit>>,
    pub merged_prs: Check<Vec<PrHit>>,
    pub prose: Check<Prose>,
    pub symbol: Check<SymbolCheck>,
    /// A fresh item from an active contributor: self-claim risk, never a veto on its own.
    pub recency_high: Check<bool>,
    pub forge_claim: Check<ForgeClaim>,
}

/// Verdict precedence, first match wins:
/// merged+landed+closes -> CLOSE; open PR that closes it -> SKIP; closure requested -> REVIEW;
/// foreign forge claim -> SKIP; prose claim by another -> SKIP; symbol absent on a bug -> SKIP;
/// any check errored -> UNKNOWN; else CLAIM (high risk when something suspicious was seen).
pub fn verdict(c: &Checks) -> Verdict {
    if let Ok(m) = &c.merged_prs {
        if m.iter().any(|p| p.closes_item && p.landed == Some(true)) {
            return Verdict::new(Code::Close, "already-fixed", false);
        }
    }
    let mut high = false;
    if let Ok(o) = &c.open_prs {
        if let Some(p) = o.iter().find(|p| p.closes_item) {
            return Verdict::new(Code::Skip, "open-pr", p.untrusted_fork);
        }
        if !o.is_empty() {
            high = true; // a bare mention does not suppress, but the item is contested
        }
    }
    if let Ok(p) = &c.prose {
        if p.closure_requested {
            return Verdict::new(Code::Review, "reporter-asked-close", true);
        }
    }
    if let Ok(f) = &c.forge_claim {
        if f.foreign {
            return Verdict::new(Code::Skip, "forge-claim", false);
        }
    }
    if let Ok(p) = &c.prose {
        if p.claimed_by_other {
            return Verdict::new(Code::Skip, "prose-claim", false);
        }
    }
    if let Ok(s) = &c.symbol {
        if s.missing && s.bug_class {
            return Verdict::new(Code::Skip, "symbol-absent", false);
        }
        if s.missing {
            high = true;
        }
    }
    let errored: Vec<&str> = [
        ("open_prs", c.open_prs.is_err()),
        ("merged_prs", c.merged_prs.is_err()),
        ("prose_claim", c.prose.is_err()),
        ("symbol_on_base", c.symbol.is_err()),
        ("recency", c.recency_high.is_err()),
        ("forge_claim", c.forge_claim.is_err()),
    ]
    .iter()
    .filter(|(_, e)| *e)
    .map(|(n, _)| *n)
    .collect();
    if !errored.is_empty() {
        return Verdict::new(
            Code::Unknown,
            &format!("unanswered: {}", errored.join(",")),
            false,
        );
    }
    if c.recency_high == Ok(true) {
        high = true;
    }
    Verdict::new(Code::Claim, "clear", high)
}

// ---------------------------------------------------------------------------------------------
// Evidence readers (pure functions over forge JSON)

fn item_ref(n: u64) -> Regex {
    Regex::new(&format!(r"(?i)(?:^|[^\w/])(?:[\w.-]+/[\w.-]+)?#{n}\b")).unwrap()
}

/// A closing keyword (`closes`, `fixes`, `resolves` and inflections, optional colon) aimed at `#n`.
pub fn closes(text: &str, n: u64) -> bool {
    Regex::new(&format!(
        r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\b:?\s+(?:[\w.-]+/[\w.-]+)?#{n}\b"
    ))
    .unwrap()
    .is_match(text)
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}
fn login(v: &Value) -> String {
    v.get("author")
        .map(|a| s(a, "login"))
        .unwrap_or("")
        .to_string()
}
const STANDING: &[&str] = &["OWNER", "MEMBER", "COLLABORATOR"];

/// Open or merged PRs (from a `gh pr list --json ...` array) that reference item `n`.
pub fn pr_hits(
    prs: &Value,
    n: u64,
    state: &str,
    repo_dir: Option<&Path>,
    default_branch: &str,
) -> Vec<PrHit> {
    let re = item_ref(n);
    prs.as_array()
        .into_iter()
        .flatten()
        .filter(|p| s(p, "state").eq_ignore_ascii_case(state))
        .filter_map(|p| {
            let text = format!("{}\n{}", s(p, "title"), s(p, "body"));
            if !re.is_match(&text) {
                return None;
            }
            let cross = p
                .get("isCrossRepository")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let standing = STANDING.contains(&s(p, "authorAssociation"));
            let landed = if state.eq_ignore_ascii_case("merged") {
                let oid = p.get("mergeCommit").map(|m| s(m, "oid")).unwrap_or("");
                match (repo_dir, oid.is_empty()) {
                    (Some(d), false) => {
                        git_ok(d, &["merge-base", "--is-ancestor", oid, default_branch])
                    }
                    _ => None,
                }
            } else {
                None
            };
            Some(PrHit {
                number: p.get("number").and_then(Value::as_u64).unwrap_or(0),
                closes_item: closes(&text, n),
                is_cross_repository: cross,
                author: login(p),
                untrusted_fork: cross && !standing,
                landed,
            })
        })
        .collect()
}

/// `Some(true/false)` from git's exit status; `None` when git could not run or the objects are unknown.
fn git_ok(dir: &Path, args: &[&str]) -> Option<bool> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    match out.status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None, // 128: unknown commit in a stale clone is UNKNOWN, never "did not land"
    }
}

/// Strip code fences, backtick spans, blockquotes and quoted spans: text inside them is cited,
/// not said.
pub fn strip_quoted(text: &str) -> String {
    let mut out = String::new();
    let mut fenced = false;
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || t.starts_with('>') {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    let ticks = Regex::new(r"`[^`]*`").unwrap();
    let quoted = Regex::new(r#""[^"\n]*"|“[^”\n]*”"#).unwrap();
    quoted
        .replace_all(&ticks.replace_all(&out, " "), " ")
        .into_owned()
}

/// Prose claims and closure requests, over what the author SAYS in the body and the newest human
/// comment. Both need standing (the reporter, or a repository insider): each suppresses a
/// dispatch, and a suppression any passer-by can cast is a denial-of-work channel.
pub fn prose(issue: &Value, me: &str) -> Prose {
    let reporter = login(issue);
    let claim = Regex::new(
        r"(?i)\b(?:i(?:'m| am| will|'ll)? (?:claiming|taking|working on|on it)|i(?:'ll| will) (?:take|fix|work on)|claimed by @?([\w-]+)|ownership claimed(?: by @?([\w-]+))?)\b",
    )
    .unwrap();
    let close = Regex::new(
        r"(?i)\b(?:feel free to close|happy (?:to have it|for this to be) closed|can be closed|please close|(?:this )?(?:is )?already (?:fixed|resolved)|no longer (?:an issue|needed|reproduc\w+))\b",
    )
    .unwrap();
    let mut voices: Vec<(String, String)> = vec![(reporter.clone(), s(issue, "body").to_string())];
    let newest_human = issue
        .get("comments")
        .and_then(Value::as_array)
        .and_then(|a| {
            a.iter().rev().find(|c| {
                !s(c.get("author").unwrap_or(&Value::Null), "type").eq_ignore_ascii_case("bot")
                    && !login(c).ends_with("[bot]")
            })
        });
    if let Some(c) = newest_human {
        voices.push((login(c), s(c, "body").to_string()));
        // Standing is read off the comment's own association.
        if let Some(last) = voices.last_mut() {
            if !STANDING.contains(&s(c, "authorAssociation")) && last.0 != reporter {
                last.1.clear();
            }
        }
    }
    let mut p = Prose::default();
    for (who, body) in voices {
        let text = strip_quoted(&body);
        if close.is_match(&text) {
            p.closure_requested = true;
        }
        if let Some(m) = claim.captures(&text) {
            let named = m
                .get(1)
                .or_else(|| m.get(2))
                .map(|g| g.as_str().to_string());
            let claimant = named.unwrap_or(who);
            if !me.is_empty() && claimant.eq_ignore_ascii_case(me) {
                continue;
            }
            p.claimed_by_other = true;
        }
    }
    p
}

/// The forge's own ownership fields: a `claimed`/`in-progress` label or any assignee is a claim,
/// foreign unless every assignee is the authenticated login (a bare label, or an unknown login,
/// reads as foreign).
pub fn forge_claim(issue: &Value, me: &str, skip_signals: &[String]) -> ForgeClaim {
    let label = issue
        .get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|l| s(l, "name").to_string())
        .find(|n| {
            skip_signals
                .iter()
                .any(|sig| n.to_lowercase().contains(&sig.to_lowercase()))
        });
    let assignees: Vec<String> = issue
        .get("assignees")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|a| s(a, "login").to_string())
        .collect();
    let claimed = label.is_some() || !assignees.is_empty();
    let own = !me.is_empty()
        && !assignees.is_empty()
        && assignees.iter().all(|a| a.eq_ignore_ascii_case(me));
    ForgeClaim {
        foreign: claimed && !own,
        label,
        assignees,
    }
}

/// Defect-class metadata: a `bug`/`defect`/`regression` label, or a title that says fix/bug.
pub fn bug_class(issue: &Value) -> bool {
    let label = issue
        .get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|l| {
            ["bug", "defect", "regression"]
                .iter()
                .any(|b| s(l, "name").to_lowercase().contains(b))
        });
    let t = s(issue, "title").to_lowercase();
    label
        || t.starts_with("fix")
        || t.starts_with("bug")
        || t.contains(" crash")
        || t.contains(" panic")
}

/// Backticked identifiers the item names.
pub fn symbols(issue: &Value) -> Vec<String> {
    let re = Regex::new(r"`([A-Za-z_][\w:.]*(?:\(\))?)`").unwrap();
    let text = format!("{}\n{}", s(issue, "title"), s(issue, "body"));
    let mut v: Vec<String> = re
        .captures_iter(&text)
        .map(|c| c[1].trim_end_matches("()").to_string())
        .filter(|x| x.len() >= 4)
        .collect();
    v.sort();
    v.dedup();
    v
}

pub fn symbol_check(
    issue: &Value,
    repo_dir: Option<&Path>,
    default_branch: &str,
) -> Check<SymbolCheck> {
    let syms = symbols(issue);
    let bug = bug_class(issue);
    if syms.is_empty() {
        return Ok(SymbolCheck {
            missing: false,
            bug_class: bug,
        });
    }
    let Some(dir) = repo_dir else {
        return Err("no clone to ask git for the named symbols".into());
    };
    let mut missing = false;
    for sym in &syms {
        match git_ok(dir, &["grep", "-q", "-F", "-e", sym, default_branch, "--"]) {
            Some(true) => {}
            Some(false) => missing = true,
            None => {
                return Err(format!(
                    "git could not search `{default_branch}` in the clone"
                ))
            }
        }
    }
    Ok(SymbolCheck {
        missing,
        bug_class: bug,
    })
}

/// A fresh item (under 24h) from a non-owner contributor is a self-claim risk.
pub fn recency_high(issue: &Value, now: chrono::DateTime<chrono::Utc>) -> Check<bool> {
    let created = chrono::DateTime::parse_from_rfc3339(s(issue, "createdAt"))
        .map_err(|_| "no createdAt".to_string())?;
    let fresh = now.signed_duration_since(created) < chrono::Duration::hours(24);
    let assoc = s(issue, "authorAssociation");
    Ok(fresh && ["MEMBER", "COLLABORATOR", "CONTRIBUTOR"].contains(&assoc))
}

// ---------------------------------------------------------------------------------------------
// Forge access

pub trait Forge {
    fn issue(&self, repo: &str, n: u64) -> Result<Value>;
    /// PRs (any state) that might reference item `n`.
    fn prs(&self, repo: &str, n: u64) -> Result<Value>;
    fn login(&self) -> Result<String>;
    /// Open PRs, for the batch coverage filter.
    fn open_prs(&self, repo: &str) -> Result<Value>;
}

/// The `gh` CLI.
pub struct GhForge;

fn gh(args: &[&str]) -> Result<Value> {
    let out = std::process::Command::new("gh")
        .args(args)
        .output()
        .context("run gh")?;
    if !out.status.success() {
        return Err(anyhow!(
            "gh {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    serde_json::from_slice(&out.stdout).context("parse gh output")
}

impl Forge for GhForge {
    fn issue(&self, repo: &str, n: u64) -> Result<Value> {
        gh(&[
            "issue",
            "view",
            &n.to_string(),
            "--repo",
            repo,
            "--json",
            "number,title,body,labels,assignees,author,authorAssociation,createdAt,comments",
        ])
    }
    fn prs(&self, repo: &str, n: u64) -> Result<Value> {
        gh(&[
            "pr",
            "list",
            "--repo",
            repo,
            "--state",
            "all",
            "--search",
            &format!("{n} in:title,body"),
            "-L",
            "100",
            "--json",
            "number,title,body,state,isCrossRepository,author,authorAssociation,mergeCommit",
        ])
    }
    fn login(&self) -> Result<String> {
        let out = std::process::Command::new("gh")
            .args(["api", "user", "--jq", ".login"])
            .output()?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
    fn open_prs(&self, repo: &str) -> Result<Value> {
        gh(&[
            "pr",
            "list",
            "--repo",
            repo,
            "--state",
            "open",
            "-L",
            "300",
            "--json",
            "number,title,body,isDraft,isCrossRepository",
        ])
    }
}

/// Run all six checks for one item.
pub fn preflight(
    forge: &dyn Forge,
    repo: &str,
    n: u64,
    default_branch: &str,
    repo_dir: Option<&Path>,
    skip_signals: &[String],
    now: chrono::DateTime<chrono::Utc>,
) -> Checks {
    let me = forge.login().unwrap_or_default();
    let issue = forge.issue(repo, n).map_err(|e| format!("{e:#}"));
    let prs = forge.prs(repo, n).map_err(|e| format!("{e:#}"));
    let merged_needs_clone = |p: &Vec<PrHit>| -> Check<Vec<PrHit>> {
        if p.iter().any(|h| h.closes_item && h.landed.is_none()) {
            Err("a merged PR closes the item but landing could not be checked (no clone, or stale clone)".into())
        } else {
            Ok(p.clone())
        }
    };
    Checks {
        open_prs: prs
            .as_ref()
            .map(|v| pr_hits(v, n, "open", None, default_branch))
            .map_err(Clone::clone),
        merged_prs: prs
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|v| merged_needs_clone(&pr_hits(v, n, "merged", repo_dir, default_branch))),
        prose: issue.as_ref().map(|i| prose(i, &me)).map_err(Clone::clone),
        symbol: issue
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|i| symbol_check(i, repo_dir, default_branch)),
        recency_high: issue
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|i| recency_high(i, now)),
        forge_claim: issue
            .as_ref()
            .map(|i| forge_claim(i, &me, skip_signals))
            .map_err(Clone::clone),
    }
}

// ---------------------------------------------------------------------------------------------
// Batch coverage filter

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// A closing keyword aimed at the item in an open PR's own title or body: removes the item.
    Covered,
    /// A reference with no closing keyword: the item STAYS in the queue.
    Mentioned,
    Uncovered,
}

/// Classify each candidate against the open PRs (drafts and forks included). Only ever subtracts:
/// `Uncovered` certifies nothing, and `Mentioned` never removes an item (`Refs #N` is the idiom for
/// referenced-but-deliberately-not-closed).
pub fn coverage(open_prs: &Value, items: &[u64]) -> Vec<(u64, Coverage, Vec<u64>)> {
    items
        .iter()
        .map(|&n| {
            let re = item_ref(n);
            let mut covering = vec![];
            let mut mentioning = vec![];
            for p in open_prs.as_array().into_iter().flatten() {
                let text = format!("{}\n{}", s(p, "title"), s(p, "body"));
                let num = p.get("number").and_then(Value::as_u64).unwrap_or(0);
                if closes(&text, n) {
                    covering.push(num);
                } else if re.is_match(&text) {
                    mentioning.push(num);
                }
            }
            if !covering.is_empty() {
                (n, Coverage::Covered, covering)
            } else if !mentioning.is_empty() {
                (n, Coverage::Mentioned, mentioning)
            } else {
                (n, Coverage::Uncovered, vec![])
            }
        })
        .collect()
}

pub fn render_coverage(rows: &[(u64, Coverage, Vec<u64>)]) -> String {
    let list = |c: Coverage| -> String {
        rows.iter()
            .filter(|r| r.1 == c)
            .map(|r| r.0.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut lines = vec![];
    for (n, c, prs) in rows {
        let by = prs
            .iter()
            .map(|p| format!("#{p}"))
            .collect::<Vec<_>>()
            .join(",");
        match c {
            Coverage::Covered => lines.push(format!("COVERED #{n} by {by}")),
            Coverage::Mentioned => {
                lines.push(format!("MENTIONED #{n} by {by} (stays in the queue)"))
            }
            Coverage::Uncovered => {}
        }
    }
    lines.push(format!("uncovered: {}", list(Coverage::Uncovered)));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok_checks() -> Checks {
        Checks {
            open_prs: Ok(vec![]),
            merged_prs: Ok(vec![]),
            prose: Ok(Prose::default()),
            symbol: Ok(SymbolCheck::default()),
            recency_high: Ok(false),
            forge_claim: Ok(ForgeClaim::default()),
        }
    }
    fn hit(closes: bool) -> PrHit {
        PrHit {
            number: 7,
            closes_item: closes,
            ..Default::default()
        }
    }

    #[test]
    fn verdict_lattice_precedence() {
        let v = |c: &Checks| verdict(c).line();
        assert_eq!(v(&ok_checks()), "CLAIM clear");
        let mut c = ok_checks();
        c.merged_prs = Ok(vec![PrHit {
            landed: Some(true),
            ..hit(true)
        }]);
        c.open_prs = Ok(vec![hit(true)]);
        assert_eq!(
            v(&c),
            "CLOSE already-fixed",
            "merged+landed outranks an open PR"
        );
        // A merged PR that did not land, or that merely mentions, is not coverage.
        let mut c = ok_checks();
        c.merged_prs = Ok(vec![
            PrHit {
                landed: Some(false),
                ..hit(true)
            },
            PrHit {
                landed: Some(true),
                ..hit(false)
            },
        ]);
        assert_eq!(v(&c), "CLAIM clear");
        let mut c = ok_checks();
        c.open_prs = Ok(vec![hit(true)]);
        c.prose = Ok(Prose {
            closure_requested: true,
            ..Default::default()
        });
        assert_eq!(v(&c), "SKIP open-pr");
        c.open_prs = Ok(vec![PrHit {
            untrusted_fork: true,
            ..hit(true)
        }]);
        assert_eq!(v(&c), "SKIP open-pr risk=high");
        // A bare mention does not suppress but forces risk=high.
        let mut c = ok_checks();
        c.open_prs = Ok(vec![hit(false)]);
        assert_eq!(v(&c), "CLAIM clear risk=high");
        let mut c = ok_checks();
        c.prose = Ok(Prose {
            closure_requested: true,
            claimed_by_other: true,
        });
        assert_eq!(v(&c), "REVIEW reporter-asked-close risk=high");
        let mut c = ok_checks();
        c.forge_claim = Ok(ForgeClaim {
            foreign: true,
            ..Default::default()
        });
        c.prose = Ok(Prose {
            claimed_by_other: true,
            ..Default::default()
        });
        assert_eq!(v(&c), "SKIP forge-claim");
        c.forge_claim = Ok(ForgeClaim::default());
        assert_eq!(v(&c), "SKIP prose-claim");
        let mut c = ok_checks();
        c.symbol = Ok(SymbolCheck {
            missing: true,
            bug_class: true,
        });
        assert_eq!(v(&c), "SKIP symbol-absent");
        c.symbol = Ok(SymbolCheck {
            missing: true,
            bug_class: false,
        });
        assert_eq!(v(&c), "CLAIM clear risk=high");
        let mut c = ok_checks();
        c.recency_high = Ok(true);
        assert_eq!(v(&c), "CLAIM clear risk=high");
    }

    #[test]
    fn an_unanswered_check_is_unknown_never_claim() {
        let mut c = ok_checks();
        c.symbol = Err("no clone".into());
        let ver = verdict(&c);
        assert_eq!(ver.code, Code::Unknown);
        assert!(ver.reason.contains("symbol_on_base"));
        assert_eq!(ver.code.exit_code(), 3);
        // But a definite SKIP/CLOSE still stands on a partial view.
        c.forge_claim = Ok(ForgeClaim {
            foreign: true,
            ..Default::default()
        });
        assert_eq!(verdict(&c).code, Code::Skip);
        let codes: Vec<i32> = [
            Code::Claim,
            Code::Skip,
            Code::Close,
            Code::Review,
            Code::Unknown,
        ]
        .iter()
        .map(|c| c.exit_code())
        .collect();
        assert_eq!(codes, [0, 10, 11, 13, 3]);
    }

    #[test]
    fn closing_keywords_aim_at_the_item_and_only_that_item() {
        assert!(closes("Fixes #12", 12));
        assert!(closes("this closes: acme/app#12 and more", 12));
        assert!(closes("RESOLVED #12", 12));
        assert!(!closes("Fixes #123", 12), "neighbouring number");
        assert!(!closes("Refs #12", 12));
        assert!(!closes("Related Issues: #12", 12));
        assert!(!closes("prefixes #12", 12), "keyword must be a word");
    }

    #[test]
    fn pr_hits_annotate_closes_fork_and_landing() {
        let prs = json!([
            {"number":1,"title":"Fix thing","body":"Fixes #12","state":"OPEN","isCrossRepository":true,"author":{"login":"rando"},"authorAssociation":"NONE"},
            {"number":2,"title":"Related","body":"Refs #12","state":"OPEN","author":{"login":"a"},"authorAssociation":"MEMBER"},
            {"number":3,"title":"Other","body":"Fixes #99","state":"OPEN"},
            {"number":4,"title":"merged","body":"Closes #12","state":"MERGED","mergeCommit":{"oid":"deadbeef"}},
        ]);
        let open = pr_hits(&prs, 12, "open", None, "main");
        assert_eq!(open.len(), 2);
        assert!(open[0].closes_item && open[0].untrusted_fork && open[0].is_cross_repository);
        assert!(!open[1].closes_item && !open[1].untrusted_fork);
        let merged = pr_hits(&prs, 12, "merged", None, "main");
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].landed, None,
            "no clone: unknown, not 'did not land'"
        );
    }

    #[test]
    fn landing_is_answered_by_git_in_a_real_clone() {
        let d = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let o = std::process::Command::new("git")
                .arg("-C")
                .arg(d.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(d.path().join("a.rs"), "fn parse_header() {}\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        let head = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "-b", "side"]);
        std::fs::write(d.path().join("b.rs"), "x\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "side"]);
        let side = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "main"]);
        let prs = json!([
            {"number":4,"title":"a","body":"Fixes #1","state":"MERGED","mergeCommit":{"oid":head}},
            {"number":5,"title":"b","body":"Fixes #1","state":"MERGED","mergeCommit":{"oid":side}},
            {"number":6,"title":"c","body":"Fixes #1","state":"MERGED","mergeCommit":{"oid":"0000000000000000000000000000000000000000"}},
        ]);
        let m = pr_hits(&prs, 1, "merged", Some(d.path()), "main");
        assert_eq!(m[0].landed, Some(true));
        assert_eq!(
            m[1].landed,
            Some(false),
            "merged somewhere other than the base branch"
        );
        assert_eq!(
            m[2].landed, None,
            "unknown commit in a stale clone is UNKNOWN"
        );
        // Symbol check via git grep on the base.
        let issue = json!({"title":"crash in `parse_header`","body":"also `render_page`","labels":[{"name":"bug"}]});
        let sc = symbol_check(&issue, Some(d.path()), "main").unwrap();
        assert_eq!(
            sc,
            SymbolCheck {
                missing: true,
                bug_class: true
            }
        );
        let present = json!({"title":"improve `parse_header`","body":""});
        assert!(
            !symbol_check(&present, Some(d.path()), "main")
                .unwrap()
                .missing
        );
        assert!(symbol_check(&issue, None, "main").is_err());
        assert!(
            !symbol_check(&json!({"title":"no symbols","body":""}), None, "main")
                .unwrap()
                .missing
        );
    }

    #[test]
    fn forge_claim_label_and_assignee_rules() {
        let sig = vec!["claimed".to_string(), "in-progress".to_string()];
        let c = |v: Value, me: &str| forge_claim(&v, me, &sig);
        assert!(!c(json!({"labels":[],"assignees":[]}), "me").foreign);
        assert!(
            c(json!({"labels":[{"name":"claimed"}],"assignees":[]}), "me").foreign,
            "label alone is foreign"
        );
        assert!(
            !c(
                json!({"labels":[{"name":"claimed"}],"assignees":[{"login":"Me"}]}),
                "me"
            )
            .foreign,
            "own claim is exempt"
        );
        assert!(
            c(
                json!({"labels":[],"assignees":[{"login":"me"},{"login":"other"}]}),
                "me"
            )
            .foreign
        );
        assert!(
            c(json!({"labels":[],"assignees":[{"login":"me"}]}), "").foreign,
            "unknown login: every claim foreign"
        );
    }

    #[test]
    fn prose_needs_standing_and_ignores_quotes() {
        let me = "me";
        let base = |body: &str, comments: Value| json!({"author":{"login":"rep"},"body":body,"comments":comments});
        assert!(prose(&base("I am claiming this issue.", json!([])), me).claimed_by_other);
        assert!(
            !prose(&base("I'm working on it", json!([])), "rep").claimed_by_other,
            "my own claim is exempt"
        );
        assert!(prose(&base("Ownership claimed by @alice", json!([])), "bob").claimed_by_other);
        assert!(prose(&base("Feel free to close this.", json!([])), me).closure_requested);
        // Quoted, fenced and backticked phrases are cited, not said.
        for cited in [
            "> feel free to close",
            "```\nplease close\n```",
            "the text `can be closed` appears",
            "they said \"please close\"",
        ] {
            assert!(
                !prose(&base(cited, json!([])), me).closure_requested,
                "{cited}"
            );
        }
        // A passer-by's comment carries no standing; an insider's does.
        let passerby =
            json!([{"author":{"login":"x"},"authorAssociation":"NONE","body":"please close"}]);
        assert!(!prose(&base("bug", passerby), me).closure_requested);
        let insider =
            json!([{"author":{"login":"x"},"authorAssociation":"MEMBER","body":"please close"}]);
        assert!(prose(&base("bug", insider), me).closure_requested);
    }

    #[test]
    fn recency_flags_fresh_contributor_items() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-02T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let i = |at: &str, a: &str| json!({"createdAt":at,"authorAssociation":a});
        assert_eq!(
            recency_high(&i("2026-01-01T12:00:00Z", "MEMBER"), now),
            Ok(true)
        );
        assert_eq!(
            recency_high(&i("2025-12-01T12:00:00Z", "MEMBER"), now),
            Ok(false)
        );
        assert_eq!(
            recency_high(&i("2026-01-01T12:00:00Z", "NONE"), now),
            Ok(false)
        );
        assert!(recency_high(&json!({}), now).is_err());
    }

    struct Fake {
        issue: Option<Value>,
        prs: Value,
    }
    impl Forge for Fake {
        fn issue(&self, _: &str, _: u64) -> Result<Value> {
            self.issue
                .clone()
                .ok_or_else(|| anyhow!("forge unreachable"))
        }
        fn prs(&self, _: &str, _: u64) -> Result<Value> {
            Ok(self.prs.clone())
        }
        fn login(&self) -> Result<String> {
            Ok("me".into())
        }
        fn open_prs(&self, _: &str) -> Result<Value> {
            Ok(self.prs.clone())
        }
    }

    #[test]
    fn preflight_end_to_end_over_a_fake_forge() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-02T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let sig = vec!["claimed".to_string()];
        let issue = json!({"number":5,"title":"slow startup","body":"it is slow","labels":[],"assignees":[],
            "author":{"login":"rep"},"authorAssociation":"NONE","createdAt":"2025-01-01T00:00:00Z","comments":[]});
        let f = Fake {
            issue: Some(issue.clone()),
            prs: json!([]),
        };
        let c = preflight(&f, "o/r", 5, "main", None, &sig, now);
        assert_eq!(verdict(&c).line(), "CLAIM clear");
        // A merged PR that closes the item but cannot be checked for landing is UNKNOWN.
        let f = Fake {
            issue: Some(issue.clone()),
            prs: json!([{"number":9,"title":"x","body":"Fixes #5","state":"MERGED","mergeCommit":{"oid":"abc"}}]),
        };
        assert_eq!(
            verdict(&preflight(&f, "o/r", 5, "main", None, &sig, now)).code,
            Code::Unknown
        );
        // Forge down: everything that needs the issue is unanswered.
        let f = Fake {
            issue: None,
            prs: json!([]),
        };
        assert_eq!(
            verdict(&preflight(&f, "o/r", 5, "main", None, &sig, now)).code,
            Code::Unknown
        );
    }

    #[test]
    fn coverage_only_subtracts_and_mentions_stay() {
        let prs = json!([
            {"number":10,"title":"Fix a","body":"Fixes #1","isDraft":true,"isCrossRepository":true},
            {"number":11,"title":"Related","body":"Refs #2","isDraft":false},
            {"number":12,"title":"x","body":"Fixes #30 and Refs #3","isDraft":false},
        ]);
        let rows = coverage(&prs, &[1, 2, 3, 30]);
        assert_eq!(rows[0], (1, Coverage::Covered, vec![10]));
        assert_eq!(rows[1], (2, Coverage::Mentioned, vec![11]));
        assert_eq!(rows[2], (3, Coverage::Mentioned, vec![12]));
        assert_eq!(rows[3], (30, Coverage::Covered, vec![12]));
        let out = render_coverage(&coverage(&prs, &[1, 2, 4]));
        assert!(out.contains("COVERED #1 by #10"));
        assert!(out.contains("MENTIONED #2 by #11 (stays in the queue)"));
        assert!(out.ends_with("uncovered: 4"));
        // #1 must not match #10-style neighbours.
        assert_eq!(
            coverage(&json!([{"number":1,"title":"Fixes #12","body":""}]), &[1])[0].1,
            Coverage::Uncovered
        );
    }
}
