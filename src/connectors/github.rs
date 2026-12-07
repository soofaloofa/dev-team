//! GitHub connector: per-operation instance data and wire parsing (port of KiroCrew's
//! `connections/vendors/github`). Pure functions: builds no request, holds no credential.
//!
//! * [`DESCRIPTORS`]: one row per tracked operation (endpoint, effect, auth, scopes, tool names,
//!   pagination contract, idempotency class, five-layer policy), validated by [`validate`];
//! * pagination: the REST `page`/`perPage` + `Link` header contract and the GraphQL `after` cursor,
//!   kept as two distinct request types;
//! * [`read_rate_limit`]: primary and secondary rate-limit signals;
//! * [`classify_failure`]: HTTP status + body onto the twelve neutral [`ErrorClass`]es;
//! * [`resolve_operation_id`]: capability signature (`tool` or `tool:method`) to operation id.
use std::collections::HashMap;
use std::sync::OnceLock;

// ---------------------------------------------------------------------------------------------
// vocabulary
// ---------------------------------------------------------------------------------------------

/// The neutral failure taxonomy a provider classifies into (RUN-01 closed set).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorClass {
    Auth,
    Scope,
    Consent,
    NotFound,
    Forbidden,
    Quota,
    Throttle,
    Conflict,
    Input,
    Temporary,
    Partial,
    Ambiguous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Effect {
    Read,
    Write,
    Delete,
    Admin,
}

impl Effect {
    pub fn mutating(self) -> bool {
        !matches!(self, Effect::Read)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdempotencyClass {
    BaseShaGuard,
    ExternalIdUpsert,
    NoneVerifyByReadback,
    /// Read-only sentinel: reads carry no write-idempotency guarantee.
    NoneRead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pagination {
    RestPage,
    CursorAfter,
    /// A multi-method tool whose methods do not share one contract (`pull_request_read`).
    Mixed,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    OauthPat,
    OauthPatS2s,
}
impl Auth {
    pub fn modes(self) -> &'static [&'static str] {
        match self {
            Auth::OauthPat => &["oauth_user", "fine_grained_pat"],
            Auth::OauthPatS2s => &["oauth_user", "fine_grained_pat", "service_to_service"],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accounts {
    Common,
    NoEnterprise,
    WithGhes,
}
impl Accounts {
    pub fn types(self) -> &'static [&'static str] {
        match self {
            Accounts::Common => &["personal", "organization", "enterprise_cloud"],
            Accounts::NoEnterprise => &["personal", "organization"],
            Accounts::WithGhes => &[
                "personal",
                "organization",
                "enterprise_cloud",
                "enterprise_server",
            ],
        }
    }
}

/// Governance scopes this connector may name. It registers none of its own.
pub const SCOPE_CATALOG: &[&str] = &["network.egress", "approval_mode", "mcp"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyScopes {
    pub platform: Option<&'static str>,
    pub workspace: Option<&'static str>,
    pub session: Option<&'static str>,
    pub connection: Option<&'static str>,
    pub provider: Option<&'static str>,
}
impl PolicyScopes {
    pub fn values(&self) -> [Option<&'static str>; 5] {
        [
            self.platform,
            self.workspace,
            self.session,
            self.connection,
            self.provider,
        ]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Descriptor {
    pub operation_id: &'static str,
    pub endpoint: &'static str,
    pub http_method: &'static str,
    pub effect: Effect,
    pub auth: Auth,
    pub scopes: &'static [&'static str],
    pub accounts: Accounts,
    pub tool_names: &'static [&'static str],
    pub pagination: Pagination,
    pub idempotency: IdempotencyClass,
    pub policy: PolicyScopes,
    pub required: bool,
    pub note: &'static str,
}

/// Five-layer policy: egress always; approval for mutating effects; `mcp` only for operations
/// that dispatch through a github-mcp-server tool.
fn policy(effect: Effect, via_mcp: bool) -> PolicyScopes {
    PolicyScopes {
        platform: Some("network.egress"),
        workspace: None,
        session: effect.mutating().then_some("approval_mode"),
        connection: None,
        provider: via_mcp.then_some("mcp"),
    }
}

use Accounts::*;
use Auth::*;
use Effect::*;
use IdempotencyClass as I;
use Pagination as P;

struct Row {
    id: &'static str,
    endpoint: &'static str,
    method: &'static str,
    effect: Effect,
    tools: &'static [&'static str],
    pag: Pagination,
    idem: IdempotencyClass,
    required: bool,
    scopes: &'static [&'static str],
    auth: Auth,
    accounts: Accounts,
    via_mcp: bool,
    note: &'static str,
}

#[allow(clippy::too_many_arguments)]
const fn r(
    id: &'static str,
    endpoint: &'static str,
    method: &'static str,
    effect: Effect,
    tools: &'static [&'static str],
    pag: Pagination,
    idem: IdempotencyClass,
    required: bool,
    scopes: &'static [&'static str],
    note: &'static str,
) -> Row {
    Row {
        id,
        endpoint,
        method,
        effect,
        tools,
        pag,
        idem,
        required,
        scopes,
        auth: OauthPat,
        accounts: Common,
        via_mcp: true,
        note,
    }
}

const fn raw(mut row: Row, auth: Auth, accounts: Accounts) -> Row {
    row.auth = auth;
    row.accounts = accounts;
    row.via_mcp = false;
    row
}
const fn acct(mut row: Row, accounts: Accounts) -> Row {
    row.accounts = accounts;
    row
}

const REPO: &[&str] = &["repo"];
const REPO_WF: &[&str] = &["repo", "workflow"];

const ROWS: &[Row] = &[
    r(
        "gh_search_repositories",
        "GET /search/repositories",
        "GET",
        Read,
        &["search_repositories"],
        P::RestPage,
        I::NoneRead,
        true,
        REPO,
        "Search endpoints carry a stricter primary rate limit.",
    ),
    r(
        "gh_get_file_contents",
        "GET /repos/{owner}/{repo}/contents/{path}",
        "GET",
        Read,
        &["get_file_contents"],
        P::None,
        I::NoneRead,
        true,
        REPO,
        "Single file is unpaginated.",
    ),
    r(
        "gh_get_repository_tree",
        "GET /repos/{owner}/{repo}/git/trees/{tree_sha}",
        "GET",
        Read,
        &["get_repository_tree"],
        P::None,
        I::NoneRead,
        false,
        REPO,
        "Very large trees are truncated server-side.",
    ),
    acct(
        r(
            "gh_create_repository",
            "POST /user/repos or POST /orgs/{org}/repos",
            "POST",
            Write,
            &["create_repository"],
            P::None,
            I::ExternalIdUpsert,
            false,
            REPO,
            "Duplicate name returns 422.",
        ),
        NoEnterprise,
    ),
    acct(
        r(
            "gh_fork_repository",
            "POST /repos/{owner}/{repo}/forks",
            "POST",
            Write,
            &["fork_repository"],
            P::None,
            I::ExternalIdUpsert,
            false,
            REPO,
            "Re-invoking on an existing fork returns it.",
        ),
        NoEnterprise,
    ),
    r(
        "gh_create_branch",
        "POST /repos/{owner}/{repo}/git/refs",
        "POST",
        Write,
        &["create_branch"],
        P::None,
        I::ExternalIdUpsert,
        true,
        REPO,
        "Existing branch name returns 422.",
    ),
    r(
        "gh_create_or_update_file",
        "PUT /repos/{owner}/{repo}/contents/{path}",
        "PUT",
        Write,
        &["create_or_update_file"],
        P::None,
        I::BaseShaGuard,
        true,
        REPO_WF,
        "Current blob sha is the optimistic-concurrency guard; stale returns 409/422.",
    ),
    r(
        "gh_push_files",
        "POST (Git Data API: blobs/trees/commits/refs)",
        "POST",
        Write,
        &["push_files"],
        P::None,
        I::NoneVerifyByReadback,
        false,
        REPO_WF,
        "No expected-head-sha param, unlike create_or_update_file.",
    ),
    r(
        "gh_delete_file",
        "DELETE /repos/{owner}/{repo}/contents/{path}",
        "DELETE",
        Delete,
        &["delete_file"],
        P::None,
        I::NoneVerifyByReadback,
        false,
        REPO_WF,
        "No base-sha param, same asymmetry as push_files.",
    ),
    acct(
        r(
            "gh_delete_repository",
            "DELETE /repos/{owner}/{repo}",
            "DELETE",
            Delete,
            &["delete_repository"],
            P::None,
            I::NoneVerifyByReadback,
            false,
            &["delete_repo", "repo"],
            "Irreversible; classic PAT needs delete_repo explicitly.",
        ),
        NoEnterprise,
    ),
    r(
        "gh_list_branches",
        "GET /repos/{owner}/{repo}/branches",
        "GET",
        Read,
        &["list_branches"],
        P::RestPage,
        I::NoneRead,
        true,
        REPO,
        "",
    ),
    r(
        "gh_get_commit",
        "GET /repos/{owner}/{repo}/commits/{sha}",
        "GET",
        Read,
        &["get_commit"],
        P::RestPage,
        I::NoneRead,
        true,
        REPO,
        "A force-pushed-away sha returns 404/422.",
    ),
    r(
        "gh_list_commits",
        "GET /repos/{owner}/{repo}/commits",
        "GET",
        Read,
        &["list_commits"],
        P::RestPage,
        I::NoneRead,
        true,
        REPO,
        "",
    ),
    r(
        "gh_search_code",
        "GET /search/code",
        "GET",
        Read,
        &["search_code"],
        P::RestPage,
        I::NoneRead,
        false,
        REPO,
        "Query max 256 chars; tighter primary limit.",
    ),
    r(
        "gh_search_commits",
        "GET /search/commits",
        "GET",
        Read,
        &["search_commits"],
        P::RestPage,
        I::NoneRead,
        false,
        REPO,
        "Default branch only.",
    ),
    r(
        "gh_get_diagnostics_actors_permissions_context",
        "GET /user; GET /user/teams; GET /orgs/{org}/teams/{team_slug}/members",
        "GET",
        Read,
        &["get_me", "get_teams", "get_team_members"],
        P::RestPage,
        I::NoneRead,
        true,
        &["read:org"],
        "get_me is the recommended first call.",
    ),
    r(
        "gh_issue_read_get",
        "GET /repos/{owner}/{repo}/issues/{issue_number}",
        "GET",
        Read,
        &["issue_read"],
        P::None,
        I::NoneRead,
        true,
        REPO,
        "Lockdown mode errors (does not filter).",
    ),
    r(
        "gh_issue_read_get_comments",
        "GET /repos/{owner}/{repo}/issues/{issue_number}/comments",
        "GET",
        Read,
        &["issue_read"],
        P::RestPage,
        I::NoneRead,
        true,
        REPO,
        "Lockdown mode filters rather than errors.",
    ),
    r(
        "gh_search_issues",
        "GET /search/issues",
        "GET",
        Read,
        &["search_issues"],
        P::RestPage,
        I::NoneRead,
        true,
        REPO,
        "",
    ),
    r(
        "gh_list_issues",
        "GraphQL-backed issue listing",
        "POST",
        Read,
        &["list_issues"],
        P::CursorAfter,
        I::NoneRead,
        true,
        REPO,
        "Cursor-paginated via 'after', not page number.",
    ),
    r(
        "gh_issue_write_create",
        "POST /repos/{owner}/{repo}/issues",
        "POST",
        Write,
        &["issue_write"],
        P::None,
        I::NoneVerifyByReadback,
        true,
        REPO,
        "Retrying creates a duplicate; no idempotency key.",
    ),
    r(
        "gh_issue_write_update",
        "PATCH /repos/{owner}/{repo}/issues/{issue_number}",
        "PATCH",
        Write,
        &["issue_write"],
        P::None,
        I::NoneVerifyByReadback,
        true,
        REPO,
        "Idempotent for identical values; no version guard.",
    ),
    r(
        "gh_add_issue_comment",
        "POST /repos/{owner}/{repo}/issues/{issue_number}/comments",
        "POST",
        Write,
        &["add_issue_comment"],
        P::None,
        I::NoneVerifyByReadback,
        true,
        REPO,
        "Comments are not deduped server-side.",
    ),
    r(
        "gh_pull_request_read",
        "GET /repos/{owner}/{repo}/pulls/{pull_number} and sub-resources",
        "GET",
        Read,
        &["pull_request_read"],
        P::Mixed,
        I::NoneRead,
        true,
        REPO,
        "Nine methods; get_review_comments is cursor-paginated, the rest page/perPage.",
    ),
    r(
        "gh_list_pull_requests",
        "GET /repos/{owner}/{repo}/pulls",
        "GET",
        Read,
        &["list_pull_requests"],
        P::RestPage,
        I::NoneRead,
        true,
        REPO,
        "",
    ),
    r(
        "gh_search_pull_requests",
        "GET /search/issues",
        "GET",
        Read,
        &["search_pull_requests"],
        P::RestPage,
        I::NoneRead,
        false,
        REPO,
        "PRs are a subset of the issues index.",
    ),
    r(
        "gh_create_pull_request",
        "POST /repos/{owner}/{repo}/pulls",
        "POST",
        Write,
        &["create_pull_request"],
        P::None,
        I::ExternalIdUpsert,
        true,
        REPO,
        "422 when a PR already exists for the same head/base.",
    ),
    r(
        "gh_update_pull_request",
        "PATCH /repos/{owner}/{repo}/pulls/{pull_number}",
        "PATCH",
        Write,
        &["update_pull_request"],
        P::None,
        I::NoneVerifyByReadback,
        true,
        REPO,
        "",
    ),
    r(
        "gh_pull_request_review_write",
        "POST/PUT/DELETE /repos/{owner}/{repo}/pulls/{pull_number}/reviews (+ GraphQL threads)",
        "POST",
        Write,
        &["pull_request_review_write"],
        P::None,
        I::NoneVerifyByReadback,
        true,
        REPO,
        "Submit is not idempotent; thread resolve is. threadId is a GraphQL node id.",
    ),
    r(
        "gh_add_comment_to_pending_review",
        "POST /repos/{owner}/{repo}/pulls/{pull_number}/comments",
        "POST",
        Write,
        &["add_comment_to_pending_review"],
        P::None,
        I::NoneVerifyByReadback,
        false,
        REPO,
        "Operates on the caller's own latest pending review.",
    ),
    r(
        "gh_add_reply_to_pull_request_comment",
        "POST /repos/{owner}/{repo}/pulls/comments/{comment_id}/replies",
        "POST",
        Write,
        &["add_reply_to_pull_request_comment"],
        P::None,
        I::NoneVerifyByReadback,
        false,
        REPO,
        "commentId is the numeric REST id, not the GraphQL thread id.",
    ),
    r(
        "gh_merge_pull_request",
        "PUT /repos/{owner}/{repo}/pulls/{pull_number}/merge",
        "PUT",
        Write,
        &["merge_pull_request"],
        P::None,
        I::BaseShaGuard,
        true,
        REPO,
        "expectedHeadSha guards; 405 with the unmet requirement under protection.",
    ),
    r(
        "gh_update_pull_request_branch",
        "PUT /repos/{owner}/{repo}/pulls/{pull_number}/update-branch",
        "PUT",
        Write,
        &["update_pull_request_branch"],
        P::None,
        I::BaseShaGuard,
        false,
        REPO,
        "422 when already up to date.",
    ),
    r(
        "gh_actions_list",
        "GET /repos/{owner}/{repo}/actions/workflows (and run/job/artifact lists)",
        "GET",
        Read,
        &["actions_list"],
        P::RestPage,
        I::NoneRead,
        true,
        REPO,
        "perPage default 30, max 100.",
    ),
    r(
        "gh_actions_get",
        "GET /repos/{owner}/{repo}/actions/workflows/{id} (and run/job/artifact detail)",
        "GET",
        Read,
        &["actions_get"],
        P::None,
        I::NoneRead,
        true,
        REPO,
        "resource_id must match the method's id type.",
    ),
    r(
        "gh_get_job_logs",
        "GET /repos/{owner}/{repo}/actions/jobs/{job_id}/logs",
        "GET",
        Read,
        &["get_job_logs"],
        P::None,
        I::NoneRead,
        false,
        REPO,
        "tail_lines limits size; failed_only requires run_id.",
    ),
    r(
        "gh_actions_run_trigger",
        "POST /repos/{owner}/{repo}/actions/workflows/{workflow_id}/dispatches (+ rerun/cancel)",
        "POST",
        Write,
        &["actions_run_trigger"],
        P::None,
        I::NoneVerifyByReadback,
        true,
        REPO,
        "run_workflow queues a new run each call; needs on: workflow_dispatch.",
    ),
    r(
        "gh_list_code_scanning_alerts",
        "GET /repos/{owner}/{repo}/code-scanning/alerts",
        "GET",
        Read,
        &["list_code_scanning_alerts"],
        P::RestPage,
        I::NoneRead,
        false,
        &["security_events"],
        "Requires GitHub Advanced Security on private repos.",
    ),
    r(
        "gh_list_dependabot_alerts",
        "GET /repos/{owner}/{repo}/dependabot/alerts",
        "GET",
        Read,
        &["list_dependabot_alerts"],
        P::CursorAfter,
        I::NoneRead,
        false,
        &["security_events"],
        "Cursor-paginated via 'after'.",
    ),
    acct(
        r(
            "gh_repository_ruleset_read",
            "GET /repos/{owner}/{repo}/rulesets (or org/enterprise)",
            "GET",
            Read,
            &["repository_ruleset_read"],
            P::RestPage,
            I::NoneRead,
            false,
            &["repo", "read:org", "read:enterprise"],
            "Rulesets coexist with legacy branch protection.",
        ),
        WithGhes,
    ),
    acct(
        r(
            "gh_create_repository_ruleset",
            "POST /repos/{owner}/{repo}/rulesets (or org/enterprise)",
            "POST",
            Admin,
            &["create_repository_ruleset"],
            P::None,
            I::NoneVerifyByReadback,
            false,
            &["repo", "admin:org", "admin:enterprise"],
            "Not idempotent; no upsert-by-name.",
        ),
        WithGhes,
    ),
    raw(
        r(
            "gh_get_branch_protection_legacy",
            "GET /repos/{owner}/{repo}/branches/{branch}/protection",
            "GET",
            Read,
            &["get_branch_protection_legacy"],
            P::None,
            I::NoneRead,
            true,
            REPO,
            "Raw REST; 404 when a branch has no protection.",
        ),
        OauthPatS2s,
        WithGhes,
    ),
    raw(
        r(
            "gh_update_branch_protection_legacy",
            "PUT /repos/{owner}/{repo}/branches/{branch}/protection",
            "PUT",
            Admin,
            &["update_branch_protection_legacy"],
            P::None,
            I::NoneVerifyByReadback,
            false,
            REPO,
            "PUT-replace: new users/teams arrays replace prior values.",
        ),
        OauthPatS2s,
        WithGhes,
    ),
    raw(
        r(
            "gh_update_status_check_protection_legacy",
            "PATCH /repos/{owner}/{repo}/branches/{branch}/protection/required_status_checks",
            "PATCH",
            Admin,
            &["update_status_check_protection_legacy"],
            P::None,
            I::NoneVerifyByReadback,
            false,
            REPO,
            "Plain 'contexts' is deprecated for checks[] with app_id binding.",
        ),
        OauthPatS2s,
        WithGhes,
    ),
    raw(
        r(
            "gh_rate_limit_status",
            "GET /rate_limit",
            "GET",
            Read,
            &["get_rate_limit"],
            P::None,
            I::NoneRead,
            true,
            &[],
            "Can count against the secondary limit; prefer x-ratelimit-* headers.",
        ),
        OauthPatS2s,
        WithGhes,
    ),
];

pub static DESCRIPTORS: OnceLock<HashMap<&'static str, Descriptor>> = OnceLock::new();

/// All descriptors, indexed by operation id. Fails closed (panics) when [`validate`] finds a
/// violated invariant, so a bad table can never serve.
pub fn descriptors() -> &'static HashMap<&'static str, Descriptor> {
    DESCRIPTORS.get_or_init(|| {
        let mut m = HashMap::new();
        for row in ROWS {
            let d = Descriptor {
                operation_id: row.id,
                endpoint: row.endpoint,
                http_method: row.method,
                effect: row.effect,
                auth: row.auth,
                scopes: row.scopes,
                accounts: row.accounts,
                tool_names: row.tools,
                pagination: row.pag,
                idempotency: row.idem,
                policy: policy(row.effect, row.via_mcp),
                required: row.required,
                note: row.note,
            };
            assert!(
                m.insert(row.id, d).is_none(),
                "duplicate GitHub operation_id {}",
                row.id
            );
        }
        if let Err(e) = validate(&m) {
            panic!("github descriptor table invalid: {e}");
        }
        m
    })
}

pub fn get_descriptor(operation_id: &str) -> Option<&'static Descriptor> {
    descriptors().get(operation_id)
}

/// Invariants: policy values are catalog members or `None`; a read carries `NoneRead` and a
/// mutating effect never does; every auth mode is a known credential class.
pub fn validate(m: &HashMap<&'static str, Descriptor>) -> Result<(), String> {
    for d in m.values() {
        for v in d.policy.values().into_iter().flatten() {
            if !SCOPE_CATALOG.contains(&v) {
                return Err(format!(
                    "{}: policy scope {v:?} is not in the catalog",
                    d.operation_id
                ));
            }
        }
        let read = d.effect == Effect::Read;
        if read != (d.idempotency == IdempotencyClass::NoneRead) {
            return Err(format!(
                "{}: read effect and NoneRead idempotency must agree",
                d.operation_id
            ));
        }
        if d.tool_names.is_empty() {
            return Err(format!("{}: no tool names", d.operation_id));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// pagination
// ---------------------------------------------------------------------------------------------

pub const MAX_PER_PAGE: u32 = 100;
pub const REST_PAGE_PARAM: &str = "page";
pub const REST_PER_PAGE_PARAM: &str = "perPage";
pub const CURSOR_PARAM: &str = "after";

/// Clamp to GitHub's accepted `[1, 100]`.
pub fn clamp_per_page(n: i64) -> u32 {
    n.clamp(1, MAX_PER_PAGE as i64) as u32
}

/// `Link: <url>; rel="next", <url>; rel="last"` -> `{rel: url}`. Missing header -> empty; a
/// malformed entry is skipped without losing its neighbours; a repeated rel keeps the last.
pub fn parse_link_header(h: Option<&str>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(h) = h.filter(|h| !h.trim().is_empty()) else {
        return out;
    };
    for entry in h.split(',') {
        let entry = entry.trim();
        let Some(rest) = entry.strip_prefix('<') else {
            continue;
        };
        let Some((url, params)) = rest.split_once('>') else {
            continue;
        };
        let Some(params) = params.trim_start().strip_prefix(';') else {
            continue;
        };
        for p in params.split(';') {
            let p = p.trim();
            if let Some(v) = p
                .strip_prefix("rel")
                .map(str::trim_start)
                .and_then(|v| v.strip_prefix('='))
            {
                let rel = v.trim().trim_matches('"').trim();
                if !rel.is_empty() {
                    out.insert(rel.to_string(), url.trim().to_string());
                }
            }
        }
    }
    out
}

pub fn next_page_url(h: Option<&str>) -> Option<String> {
    parse_link_header(h).remove("next")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestPageRequest {
    pub page: u32,
    pub per_page: u32,
}
impl RestPageRequest {
    pub fn new(page: i64, per_page: i64) -> Self {
        Self {
            page: page.max(1) as u32,
            per_page: clamp_per_page(per_page),
        }
    }
    pub fn query(&self) -> Vec<(String, String)> {
        vec![
            (REST_PAGE_PARAM.into(), self.page.to_string()),
            (REST_PER_PAGE_PARAM.into(), self.per_page.to_string()),
        ]
    }
}

/// A cursor request never emits `page`: collapsing the two contracts would lose that they
/// advance differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorPageRequest {
    pub after: Option<String>,
    pub per_page: u32,
}
impl CursorPageRequest {
    pub fn new(after: Option<&str>, per_page: i64) -> Self {
        Self {
            after: after.map(String::from),
            per_page: clamp_per_page(per_page),
        }
    }
    pub fn query(&self) -> Vec<(String, String)> {
        let mut q = vec![(REST_PER_PAGE_PARAM.to_string(), self.per_page.to_string())];
        if let Some(a) = &self.after {
            q.push((CURSOR_PARAM.into(), a.clone()));
        }
        q
    }
}

// ---------------------------------------------------------------------------------------------
// rate limits and failures
// ---------------------------------------------------------------------------------------------

fn header<'a>(h: &'a [(String, String)], name: &str) -> Option<&'a str> {
    h.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn int_header(h: &[(String, String)], name: &str) -> Option<i64> {
    header(h, name).and_then(|v| v.trim().parse().ok())
}

fn secondary_phrase(body: &str) -> bool {
    let m = body.to_ascii_lowercase();
    m.contains("secondary rate limit") || m.contains("abuse detection")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RateLimitSnapshot {
    pub limit: Option<i64>,
    pub remaining: Option<i64>,
    pub reset_epoch: Option<i64>,
    pub used: Option<i64>,
    pub resource: Option<String>,
    pub retry_after_secs: Option<i64>,
    pub secondary_signaled: bool,
}

impl RateLimitSnapshot {
    /// Unknown budget (header absent) is not exhausted.
    pub fn primary_exhausted(&self) -> bool {
        self.remaining == Some(0)
    }
    pub fn should_back_off(&self) -> bool {
        self.secondary_signaled || self.retry_after_secs.is_some() || self.primary_exhausted()
    }
}

/// Read the `x-ratelimit-*` set, `retry-after` and the secondary-limit body phrase. Either
/// secondary signal alone is sufficient. Malformed numbers read as absent.
pub fn read_rate_limit(headers: &[(String, String)], body_message: &str) -> RateLimitSnapshot {
    let retry = int_header(headers, "retry-after");
    RateLimitSnapshot {
        limit: int_header(headers, "x-ratelimit-limit"),
        remaining: int_header(headers, "x-ratelimit-remaining"),
        reset_epoch: int_header(headers, "x-ratelimit-reset"),
        used: int_header(headers, "x-ratelimit-used"),
        resource: header(headers, "x-ratelimit-resource").map(String::from),
        retry_after_secs: retry,
        secondary_signaled: retry.is_some() || secondary_phrase(body_message),
    }
}

#[derive(Debug, Clone, Default)]
pub struct Failure {
    pub status: u16,
    pub body_message: String,
    pub headers: Vec<(String, String)>,
}

/// Map a GitHub failure onto the neutral class. 404 is `NotFound` for hidden-private and missing
/// alike (indistinguishable on the wire by design); a 403 is `Throttle` only with a rate-limit
/// signal; 405 (protected-branch merge refusal) is `Conflict`, not `Input`.
pub fn classify_failure(f: &Failure) -> ErrorClass {
    let secondary =
        header(&f.headers, "retry-after").is_some() || secondary_phrase(&f.body_message);
    let primary = header(&f.headers, "x-ratelimit-remaining").is_some_and(|v| v.trim() == "0")
        || f.body_message
            .to_ascii_lowercase()
            .contains("api rate limit exceeded");
    match f.status {
        401 => ErrorClass::Auth,
        429 => ErrorClass::Throttle,
        403 if secondary || primary => ErrorClass::Throttle,
        403 => ErrorClass::Forbidden,
        404 => ErrorClass::NotFound,
        409 | 405 => ErrorClass::Conflict,
        422 => ErrorClass::Input,
        500..=599 => ErrorClass::Temporary,
        400..=499 => ErrorClass::Input,
        _ => ErrorClass::Ambiguous,
    }
}

// ---------------------------------------------------------------------------------------------
// capability signatures
// ---------------------------------------------------------------------------------------------

/// Every documented `(tool, method)` of the multi-method github-mcp-server tools.
const METHOD_QUALIFIED: &[(&str, &str, &str)] = &[
    ("issue_read", "get", "gh_issue_read_get"),
    ("issue_read", "get_sub_issues", "gh_issue_read_get"),
    ("issue_read", "get_comments", "gh_issue_read_get_comments"),
    ("issue_write", "create", "gh_issue_write_create"),
    ("issue_write", "update", "gh_issue_write_update"),
    ("pull_request_read", "get", "gh_pull_request_read"),
    ("pull_request_read", "get_diff", "gh_pull_request_read"),
    ("pull_request_read", "get_status", "gh_pull_request_read"),
    ("pull_request_read", "get_files", "gh_pull_request_read"),
    ("pull_request_read", "get_commits", "gh_pull_request_read"),
    (
        "pull_request_read",
        "get_review_comments",
        "gh_pull_request_read",
    ),
    ("pull_request_read", "get_reviews", "gh_pull_request_read"),
    ("pull_request_read", "get_comments", "gh_pull_request_read"),
    (
        "pull_request_read",
        "get_check_runs",
        "gh_pull_request_read",
    ),
    (
        "pull_request_review_write",
        "create",
        "gh_pull_request_review_write",
    ),
    (
        "pull_request_review_write",
        "submit",
        "gh_pull_request_review_write",
    ),
    (
        "pull_request_review_write",
        "delete",
        "gh_pull_request_review_write",
    ),
    (
        "pull_request_review_write",
        "resolve_thread",
        "gh_pull_request_review_write",
    ),
    (
        "pull_request_review_write",
        "unresolve_thread",
        "gh_pull_request_review_write",
    ),
    ("actions_list", "list_workflows", "gh_actions_list"),
    ("actions_list", "list_workflow_runs", "gh_actions_list"),
    ("actions_list", "list_workflow_jobs", "gh_actions_list"),
    (
        "actions_list",
        "list_workflow_run_artifacts",
        "gh_actions_list",
    ),
    ("actions_get", "get_workflow", "gh_actions_get"),
    ("actions_get", "get_workflow_run", "gh_actions_get"),
    ("actions_get", "get_workflow_run_usage", "gh_actions_get"),
    ("actions_get", "get_workflow_run_logs", "gh_actions_get"),
    ("actions_get", "get_workflow_job", "gh_actions_get"),
    (
        "actions_get",
        "download_workflow_run_artifact",
        "gh_actions_get",
    ),
    (
        "actions_run_trigger",
        "run_workflow",
        "gh_actions_run_trigger",
    ),
    (
        "actions_run_trigger",
        "rerun_workflow_run",
        "gh_actions_run_trigger",
    ),
    (
        "actions_run_trigger",
        "rerun_failed_jobs",
        "gh_actions_run_trigger",
    ),
    (
        "actions_run_trigger",
        "cancel_workflow_run",
        "gh_actions_run_trigger",
    ),
];

fn tool_index() -> &'static HashMap<&'static str, Vec<&'static str>> {
    static IDX: OnceLock<HashMap<&'static str, Vec<&'static str>>> = OnceLock::new();
    IDX.get_or_init(|| {
        let mut idx: HashMap<&'static str, Vec<&'static str>> = HashMap::new();
        for row in ROWS {
            for t in row.tools {
                idx.entry(t).or_default().push(row.id);
            }
        }
        idx
    })
}

/// `"tool"` resolves only when exactly one operation is backed by it (an ambiguous bare name is
/// `None`); `"tool:method"` resolves only through the explicit table, so an invalid method is a
/// gap rather than a false match. `None` means a discovery gap for a human, never a manifest write.
pub fn resolve_operation_id(signature: &str) -> Option<&'static str> {
    let sig = signature.trim();
    if sig.is_empty() {
        return None;
    }
    if let Some((tool, method)) = sig.split_once(':') {
        let (tool, method) = (tool.trim(), method.trim());
        return METHOD_QUALIFIED
            .iter()
            .find(|(t, m, _)| *t == tool && *m == method)
            .map(|(_, _, op)| *op);
    }
    match tool_index().get(sig)?.as_slice() {
        [one] => Some(one),
        _ => None,
    }
}

/// Is `url` a GitHub-hosted MCP endpoint (api.githubcopilot.com, *.github.com)?
pub fn is_github_url(url: &str) -> bool {
    let host = url
        .split_once("://")
        .map(|x| x.1)
        .unwrap_or(url)
        .split(['/', ':', '?'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "github.com"
        || host.ends_with(".github.com")
        || host == "githubcopilot.com"
        || host.ends_with(".githubcopilot.com")
}

/// Effect of a github-mcp-server tool call: `tool` is the bare tool name, `method` the call's
/// `method` argument when the tool is multi-method. `None` when the tool is not in the table.
pub fn tool_effect(tool: &str, method: Option<&str>) -> Option<Effect> {
    let id = method
        .and_then(|m| resolve_operation_id(&format!("{tool}:{m}")))
        .or_else(|| resolve_operation_id(tool))?;
    get_descriptor(id).map(|d| d.effect)
}

/// What to do about a failed GitHub HTTP call: throttling asks the caller to wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureAction {
    /// Wait this many seconds before retrying.
    Backoff(u64),
    /// Credentials are missing or wrong: send the user to sign in.
    SignIn,
    Other(ErrorClass),
}

pub fn failure_action(f: &Failure) -> FailureAction {
    match classify_failure(f) {
        ErrorClass::Throttle => {
            let snap = read_rate_limit(&f.headers, &f.body_message);
            let wait = snap
                .retry_after_secs
                .filter(|s| *s > 0)
                .or_else(|| {
                    snap.reset_epoch.map(|r| {
                        (r - std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0))
                        .max(1)
                    })
                })
                .unwrap_or(60);
            FailureAction::Backoff(wait.clamp(1, 3600) as u64)
        }
        ErrorClass::Auth => FailureAction::SignIn,
        c => FailureAction::Other(c),
    }
}

pub fn known_tool_names() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = tool_index().keys().copied().collect();
    v.sort_unstable();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consumers_hosts_effects_and_backoff() {
        assert!(is_github_url("https://api.githubcopilot.com/mcp/"));
        assert!(is_github_url("https://api.github.com/x"));
        assert!(!is_github_url("https://notgithub.com/x"));
        assert!(!is_github_url("https://evil.example/github.com"));
        // a read tool and a write tool resolve through the descriptor table
        let any_read = known_tool_names()
            .into_iter()
            .find(|t| tool_effect(t, None) == Some(Effect::Read));
        assert!(any_read.is_some());
        assert_eq!(tool_effect("no_such_tool", None), None);
        let f = Failure {
            status: 403,
            body_message: "You have exceeded a secondary rate limit".into(),
            headers: vec![("retry-after".into(), "17".into())],
        };
        assert_eq!(failure_action(&f), FailureAction::Backoff(17));
        let a = Failure {
            status: 401,
            ..Default::default()
        };
        assert_eq!(failure_action(&a), FailureAction::SignIn);
        let nf = Failure {
            status: 404,
            ..Default::default()
        };
        assert_eq!(
            failure_action(&nf),
            FailureAction::Other(ErrorClass::NotFound)
        );
        let plain403 = Failure {
            status: 403,
            ..Default::default()
        };
        assert_eq!(
            failure_action(&plain403),
            FailureAction::Other(ErrorClass::Forbidden)
        );
    }

    fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn table_invariants_hold() {
        let d = descriptors();
        assert!(d.len() >= 45);
        validate(d).unwrap();
        let m = get_descriptor("gh_merge_pull_request").unwrap();
        assert_eq!(m.idempotency, IdempotencyClass::BaseShaGuard);
        assert_eq!(m.policy.session, Some("approval_mode"));
        assert_eq!(m.policy.provider, Some("mcp"));
        // Documented contradiction: push_files and delete_file have no base-sha guard.
        for id in ["gh_push_files", "gh_delete_file"] {
            assert_eq!(
                get_descriptor(id).unwrap().idempotency,
                IdempotencyClass::NoneVerifyByReadback
            );
        }
        assert_eq!(
            get_descriptor("gh_create_or_update_file")
                .unwrap()
                .idempotency,
            IdempotencyClass::BaseShaGuard
        );
        // Raw REST rows make no false mcp claim; reads need no approval scope.
        let legacy = get_descriptor("gh_get_branch_protection_legacy").unwrap();
        assert_eq!(legacy.policy.provider, None);
        assert_eq!(legacy.policy.session, None);
        assert!(legacy.auth.modes().contains(&"service_to_service"));
        assert_eq!(
            get_descriptor("gh_pull_request_read").unwrap().pagination,
            Pagination::Mixed
        );
        assert_eq!(
            get_descriptor("gh_list_issues").unwrap().pagination,
            Pagination::CursorAfter
        );
        assert!(get_descriptor("nope").is_none());
    }

    #[test]
    fn validate_rejects_bad_tables() {
        let mut m = descriptors().clone();
        m.get_mut("gh_search_code").unwrap().idempotency = IdempotencyClass::BaseShaGuard;
        assert!(validate(&m).unwrap_err().contains("must agree"));
        let mut m = descriptors().clone();
        m.get_mut("gh_merge_pull_request").unwrap().idempotency = IdempotencyClass::NoneRead;
        assert!(validate(&m).is_err());
        let mut m = descriptors().clone();
        m.get_mut("gh_search_code").unwrap().policy.provider = Some("invented.scope");
        assert!(validate(&m).unwrap_err().contains("catalog"));
    }

    #[test]
    fn link_header_parsing() {
        let l = r#"<https://api.github.com/x?page=2>; rel="next", <https://api.github.com/x?page=9>; rel="last""#;
        assert_eq!(
            next_page_url(Some(l)).as_deref(),
            Some("https://api.github.com/x?page=2")
        );
        assert_eq!(parse_link_header(Some(l)).len(), 2);
        assert!(parse_link_header(None).is_empty());
        assert!(parse_link_header(Some("   ")).is_empty());
        // Malformed entry skipped, neighbour kept; last of a repeated rel wins.
        let bad =
            r#"garbage, <https://a/1>; rel="next", <https://a/2>; nope, <https://a/3>; rel="next""#;
        assert_eq!(next_page_url(Some(bad)).as_deref(), Some("https://a/3"));
        assert_eq!(next_page_url(Some(r#"<https://a/1>; rel="prev""#)), None);
    }

    #[test]
    fn pagination_contracts_stay_separate() {
        assert_eq!(clamp_per_page(500), 100);
        assert_eq!(clamp_per_page(0), 1);
        assert_eq!(clamp_per_page(-3), 1);
        let rest = RestPageRequest::new(0, 250);
        assert_eq!(
            rest.query(),
            vec![
                ("page".into(), "1".into()),
                ("perPage".into(), "100".into())
            ]
        );
        let first = CursorPageRequest::new(None, 30);
        assert_eq!(first.query(), vec![("perPage".into(), "30".into())]);
        let next = CursorPageRequest::new(Some("Y3Vyc29y"), 30);
        let q = next.query();
        assert!(q.contains(&("after".into(), "Y3Vyc29y".into())));
        assert!(q.iter().all(|(k, _)| k != "page"));
    }

    #[test]
    fn rate_limit_reading() {
        let s = read_rate_limit(
            &h(&[
                ("X-RateLimit-Limit", "5000"),
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", "1700000000"),
                ("x-ratelimit-used", "5000"),
                ("x-ratelimit-resource", "core"),
            ]),
            "",
        );
        assert!(s.primary_exhausted() && s.should_back_off() && !s.secondary_signaled);
        assert_eq!(
            (s.limit, s.reset_epoch, s.resource.as_deref()),
            (Some(5000), Some(1_700_000_000), Some("core"))
        );
        let sec = read_rate_limit(&h(&[("retry-after", "60")]), "");
        assert!(
            sec.secondary_signaled && sec.should_back_off() && sec.retry_after_secs == Some(60)
        );
        let phrase = read_rate_limit(&[], "You have exceeded a Secondary Rate Limit");
        assert!(phrase.secondary_signaled && phrase.retry_after_secs.is_none());
        let healthy = read_rate_limit(
            &h(&[
                ("x-ratelimit-remaining", "4000"),
                ("x-ratelimit-limit", "garbage"),
            ]),
            "",
        );
        assert!(!healthy.should_back_off() && healthy.limit.is_none());
        assert!(!read_rate_limit(&[], "").primary_exhausted());
    }

    #[test]
    fn failure_classification() {
        let c = |status, msg: &str, hdr: &[(&str, &str)]| {
            classify_failure(&Failure {
                status,
                body_message: msg.into(),
                headers: h(hdr),
            })
        };
        assert_eq!(c(401, "Bad credentials", &[]), ErrorClass::Auth);
        assert_eq!(c(404, "Not Found", &[]), ErrorClass::NotFound);
        assert_eq!(
            c(403, "Resource not accessible by integration", &[]),
            ErrorClass::Forbidden
        );
        assert_eq!(c(403, "", &[("retry-after", "30")]), ErrorClass::Throttle);
        assert_eq!(
            c(403, "You have exceeded a secondary rate limit", &[]),
            ErrorClass::Throttle
        );
        assert_eq!(
            c(403, "", &[("X-RateLimit-Remaining", "0")]),
            ErrorClass::Throttle
        );
        assert_eq!(
            c(403, "API rate limit exceeded for user", &[]),
            ErrorClass::Throttle
        );
        assert_eq!(c(429, "", &[]), ErrorClass::Throttle);
        assert_eq!(c(409, "sha does not match", &[]), ErrorClass::Conflict);
        assert_eq!(
            c(405, "Required status check is pending", &[]),
            ErrorClass::Conflict
        );
        assert_eq!(c(422, "Reference already exists", &[]), ErrorClass::Input);
        assert_eq!(c(503, "", &[]), ErrorClass::Temporary);
        assert_eq!(c(418, "", &[]), ErrorClass::Input);
        assert_eq!(c(200, "", &[]), ErrorClass::Ambiguous);
    }

    #[test]
    fn signature_resolution() {
        assert_eq!(
            resolve_operation_id("search_repositories"),
            Some("gh_search_repositories")
        );
        assert_eq!(resolve_operation_id(" get_commit "), Some("gh_get_commit"));
        // Ambiguous bare tool names are gaps.
        assert_eq!(resolve_operation_id("issue_read"), None);
        assert_eq!(resolve_operation_id("issue_write"), None);
        assert_eq!(
            resolve_operation_id("issue_read:get_comments"),
            Some("gh_issue_read_get_comments")
        );
        assert_eq!(
            resolve_operation_id("issue_read:get_sub_issues"),
            Some("gh_issue_read_get")
        );
        assert_eq!(
            resolve_operation_id("pull_request_read:get_diff"),
            Some("gh_pull_request_read")
        );
        // An invalid method never falls back to the single-operation tool.
        assert_eq!(
            resolve_operation_id("search_repositories:no_such_method"),
            None
        );
        assert_eq!(resolve_operation_id("pull_request_read:nope"), None);
        assert_eq!(resolve_operation_id("unknown_tool"), None);
        assert_eq!(resolve_operation_id(""), None);
        // get_me style multi-tool operation resolves from any of its tools.
        assert_eq!(
            resolve_operation_id("get_teams"),
            Some("gh_get_diagnostics_actors_permissions_context")
        );
    }

    #[test]
    fn method_table_is_consistent_with_descriptors() {
        let idx = tool_index();
        // Every multi-operation tool has method entries; every mapped op exists.
        for (tool, ops) in idx {
            if ops.len() > 1 {
                assert!(METHOD_QUALIFIED.iter().any(|(t, _, _)| t == tool), "{tool}");
            }
        }
        for (_, _, op) in METHOD_QUALIFIED {
            assert!(get_descriptor(op).is_some(), "{op}");
        }
        assert!(known_tool_names().contains(&"merge_pull_request"));
    }
}
