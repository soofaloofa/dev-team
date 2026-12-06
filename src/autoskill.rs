//! Automatic skill synthesis from repeated tool-use patterns.
//!
//! Opt-in (`[skills] auto_create_from_sessions = true`) and STAGED: candidates land in
//! `skills/auto/.pending/<slug>/` and go live (`skills/auto/<slug>/`) only on `skills auto
//! approve`, unless `approval_required = false`, which lets NEW prose-only candidates publish
//! directly. Nothing here ever writes a script.
//!
//! Pipeline: mine repeated step sequences across sessions ([`mine`]) -> generate prose (a model
//! call, or a deterministic template when the call fails) -> sanitize (slug, redaction, size cap)
//! -> similarity dedupe -> stage or publish -> SEL audit. Lifecycle: pending TTL, then
//! active -> stale -> archived by unused age, with a hard cap on live auto skills.
//!
//! Safety rails: sessions that touched credentials (aws/ssh/gpg/netrc/.env/IMDS) are skipped
//! entirely; step labels carry only a tool name and, for shell calls, the program (and
//! sub-command for well-known CLIs), never arguments; every text field is redacted; procedures
//! over 10 KiB are rejected; the whole tree lives under `auto/`, so hand-written skills are
//! never touched.
use crate::engine::Engine;
use crate::memcfg::SkillSettings;
use crate::store::sel::{SecurityEvent, Sel};
use crate::store::{atomic_write, FileLock};
use crate::types::{Block, Message, Role};
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

pub const MAX_PROCEDURE_CHARS: usize = 10_240;
const MAX_PER_PASS: usize = 2;
const MIN_NGRAM: usize = 3;
const MAX_NGRAM: usize = 6;
const MAX_SESSIONS_SCANNED: usize = 100;
const DETECT_THROTTLE_SECS: u64 = 600;

const SENSITIVE: &[&str] = &[
    ".aws",
    ".ssh",
    ".gnupg",
    ".netrc",
    ".env",
    "id_rsa",
    "id_ed25519",
    "169.254.169.254",
    "credentials",
    "secrets",
];

/// CLIs whose first sub-command is part of the step identity (`git commit`, `cargo test`).
const SUBCOMMAND_CLIS: &[&str] = &[
    "git",
    "cargo",
    "npm",
    "pnpm",
    "yarn",
    "docker",
    "kubectl",
    "gh",
    "make",
    "go",
    "pip",
    "uv",
    "terraform",
    "helm",
    "poetry",
    "bundle",
    "rake",
    "mvn",
    "gradle",
];

// ---------------------------------------------------------------------------------------------
// Mining

pub fn valid_slug(s: &str) -> bool {
    let b = s.as_bytes();
    (3..=64).contains(&b.len())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
}

/// Lowercase, hyphen-separated, at most 48 characters; `None` when too short to be a name.
pub fn slugify(s: &str) -> Option<String> {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let t: String = out.trim_matches('-').chars().take(48).collect();
    let t = t.trim_matches('-').to_string();
    valid_slug(&t).then_some(t)
}

/// Stable label of one tool call: the tool, plus the program (and sub-command) for shell calls.
pub fn step_label(name: &str, input: &Value) -> String {
    if name != "bash" {
        return name.to_string();
    }
    let cmd = input.get("command").and_then(|v| v.as_str()).unwrap_or("");
    let first_segment = cmd.split(['|', ';', '&']).next().unwrap_or("");
    let mut words = first_segment
        .split_whitespace()
        .filter(|w| !w.contains('='));
    let Some(prog) = words.next() else {
        return "bash".into();
    };
    let prog = prog.rsplit('/').next().unwrap_or(prog);
    if !prog
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    {
        return "bash".into();
    }
    if SUBCOMMAND_CLIS.contains(&prog) {
        if let Some(sub) = words.find(|w| !w.starts_with('-')) {
            if sub
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return format!("bash:{prog} {sub}");
            }
        }
    }
    format!("bash:{prog}")
}

pub fn session_steps(msgs: &[Message]) -> Vec<String> {
    msgs.iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            Block::ToolUse { name, input, .. } => Some(step_label(name, input)),
            _ => None,
        })
        .collect()
}

/// Did any tool call in the session touch credential material?
pub fn session_touched_sensitive(msgs: &[Message]) -> bool {
    msgs.iter().flat_map(|m| m.content.iter()).any(|b| match b {
        Block::ToolUse { name, input, .. } => {
            let hay = format!("{name} {input}").to_lowercase();
            SENSITIVE.iter().any(|s| hay.contains(s))
        }
        _ => false,
    })
}

fn first_request(msgs: &[Message]) -> String {
    msgs.iter()
        .find(|m| m.role == Role::User)
        .map(|m| m.text())
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionSteps {
    pub id: String,
    pub steps: Vec<String>,
    pub request: String,
}

impl SessionSteps {
    /// `None` when the session is too small or touched credentials.
    pub fn from_messages(id: &str, msgs: &[Message], min_calls: usize) -> Option<Self> {
        let steps = session_steps(msgs);
        if steps.len() < min_calls.max(1) || session_touched_sensitive(msgs) {
            return None;
        }
        Some(Self {
            id: id.into(),
            steps,
            request: first_request(msgs),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pattern {
    pub steps: Vec<String>,
    pub sessions: Vec<String>,
    pub requests: Vec<String>,
}

pub fn fingerprint(steps: &[String]) -> String {
    hex::encode(Sha256::digest(steps.join("\n").as_bytes()))[..16].to_string()
}

fn contains_subseq(long: &[String], short: &[String]) -> bool {
    long.len() > short.len() && long.windows(short.len()).any(|w| w == short)
}

/// Contiguous step sequences (3..=6 steps, at least two distinct) that recur in at least
/// `min_sessions` distinct sessions. A sequence wholly contained in a longer qualifying one that
/// occurs in the same sessions is dropped. Best first (sessions x length).
pub fn mine(sessions: &[SessionSteps], min_sessions: usize) -> Vec<Pattern> {
    let min_sessions = min_sessions.max(2);
    let mut seen: BTreeMap<Vec<String>, BTreeSet<usize>> = BTreeMap::new();
    for (si, s) in sessions.iter().enumerate() {
        for n in MIN_NGRAM..=MAX_NGRAM.min(s.steps.len()) {
            for w in s.steps.windows(n) {
                if w.iter().collect::<BTreeSet<_>>().len() < 2 {
                    continue;
                }
                seen.entry(w.to_vec()).or_default().insert(si);
            }
        }
    }
    let qualifying: Vec<(Vec<String>, BTreeSet<usize>)> = seen
        .into_iter()
        .filter(|(_, s)| s.len() >= min_sessions)
        .collect();
    let mut out: Vec<Pattern> = qualifying
        .iter()
        .filter(|(steps, set)| {
            !qualifying
                .iter()
                .any(|(l, ls)| contains_subseq(l, steps) && ls == set)
        })
        .map(|(steps, set)| Pattern {
            steps: steps.clone(),
            sessions: set.iter().map(|i| sessions[*i].id.clone()).collect(),
            requests: set
                .iter()
                .map(|i| sessions[*i].request.trim().to_string())
                .filter(|r| !r.is_empty())
                .take(3)
                .collect(),
        })
        .collect();
    out.sort_by(|a, b| {
        (b.sessions.len() * b.steps.len())
            .cmp(&(a.sessions.len() * a.steps.len()))
            .then(a.steps.cmp(&b.steps))
    });
    out
}

// ---------------------------------------------------------------------------------------------
// Candidates

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub slug: String,
    pub description: String,
    pub triggers: Vec<String>,
    pub procedure: String,
}

pub const GEN_SYSTEM: &str = "You write reusable agent skills from observed workflows. Output ONLY one JSON object, no prose, no code fences.";

pub fn build_prompt(p: &Pattern) -> String {
    let steps: String = p
        .steps
        .iter()
        .enumerate()
        .map(|(i, s)| format!("{}. {s}\n", i + 1))
        .collect();
    let reqs: String = p
        .requests
        .iter()
        .map(|r| {
            format!(
                "- {}\n",
                crate::redact::redact(&r.chars().take(200).collect::<String>())
            )
        })
        .collect();
    format!(
        "The same sequence of tool calls recurred in {} separate sessions:\n{steps}\n\
Requests that started those sessions:\n{reqs}\n\
Write a skill that tells a future agent when and how to run this workflow. Schema: \
{{\"name\":str (kebab-case slug, 3-60 chars),\"description\":str (one sentence, under 150 chars, says WHEN to use it),\
\"triggers\":[str] (2-5 short phrases),\"procedure_md\":str (markdown steps; no secrets, no absolute paths from the user's machine, no scripts)}}",
        p.sessions.len()
    )
}

pub fn parse_candidate(text: &str) -> Result<Candidate> {
    let (s, e) = (text.find('{'), text.rfind('}'));
    let (Some(s), Some(e)) = (s, e) else {
        bail!("generator reply contained no JSON object");
    };
    let v: Value = serde_json::from_str(&text[s..=e.max(s)])?;
    let get = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let name = get("name");
    let slug = slugify(&name).ok_or_else(|| anyhow!("invalid skill name {name:?}"))?;
    let triggers = v
        .get("triggers")
        .and_then(|t| t.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str())
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .take(5)
                .collect()
        })
        .unwrap_or_default();
    Ok(Candidate {
        slug,
        description: get("description").chars().take(150).collect(),
        triggers,
        procedure: get("procedure_md"),
    })
}

/// Deterministic prose when the model call is unavailable.
pub fn fallback_candidate(p: &Pattern) -> Candidate {
    let words: Vec<String> = p
        .steps
        .iter()
        .map(|s| s.trim_start_matches("bash:").replace(' ', "-"))
        .collect();
    let slug = slugify(&format!("workflow {}", words.join(" ")))
        .unwrap_or_else(|| format!("workflow-{}", fingerprint(&p.steps)));
    let list: String = p
        .steps
        .iter()
        .enumerate()
        .map(|(i, s)| format!("{}. {}\n", i + 1, s.trim_start_matches("bash:")))
        .collect();
    Candidate {
        slug,
        description: format!(
            "Repeated workflow ({} steps) seen in {} sessions: {}",
            p.steps.len(),
            p.sessions.len(),
            words.join(" -> ").chars().take(80).collect::<String>()
        ),
        triggers: vec![],
        procedure: format!("Steps observed in this order across sessions:\n\n{list}\nAdapt each step to the task at hand; skip steps that do not apply.\n"),
    }
}

/// Validate and scrub a candidate: slug shape, redaction of every text field, size cap.
pub fn sanitize(mut c: Candidate) -> Result<Candidate> {
    if !valid_slug(&c.slug) {
        bail!("invalid_slug");
    }
    c.description = crate::redact::redact(&c.description).replace('\n', " ");
    c.triggers = c
        .triggers
        .iter()
        .map(|t| {
            crate::redact::redact(t)
                .replace(['\n', ','], " ")
                .trim()
                .to_string()
        })
        .filter(|t| !t.is_empty())
        .collect();
    c.procedure = crate::redact::redact(&c.procedure);
    if c.description.trim().is_empty() {
        bail!("empty_description");
    }
    if c.procedure.trim().is_empty() {
        bail!("empty_procedure");
    }
    if c.procedure.chars().count() > MAX_PROCEDURE_CHARS {
        bail!("procedure_too_large");
    }
    Ok(c)
}

fn words(s: &str) -> BTreeSet<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 3)
        .map(String::from)
        .collect()
}

pub fn jaccard(a: &str, b: &str) -> f64 {
    let (x, y) = (words(a), words(b));
    if x.is_empty() || y.is_empty() {
        return 0.0;
    }
    x.intersection(&y).count() as f64 / x.union(&y).count() as f64
}

/// Name of the first existing skill whose description overlaps at or above `threshold`.
pub fn find_similar(
    existing: &[(String, String)],
    description: &str,
    threshold: f64,
) -> Option<String> {
    existing
        .iter()
        .find(|(_, d)| jaccard(d, description) >= threshold)
        .map(|(n, _)| n.clone())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Provenance {
    pub sessions: Vec<String>,
    pub fingerprint: String,
    pub steps: Vec<String>,
}

fn frontmatter_field(text: &str, key: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for l in lines {
        if l.trim() == "---" {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            if k.trim() == key {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

pub fn render_skill_md(c: &Candidate, prov: &Provenance, now: DateTime<Utc>, slug: &str) -> String {
    format!(
        "---\nname: auto/{slug}\ndescription: {}\ntriggers: {}\nsource: auto\nsession_key: {}\ncreated_at: {}\n---\n\n# {}\n\n{}\n",
        c.description,
        c.triggers.join(", "),
        prov.sessions.first().cloned().unwrap_or_default(),
        now.to_rfc3339(),
        slug.replace('-', " "),
        c.procedure.trim_end()
    )
}

fn sha(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

// ---------------------------------------------------------------------------------------------
// Store

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApproveError {
    InvalidSlug,
    NotFound,
    ContentChanged,
    LiveExists,
    RedactionFailed,
    PromotionFailed,
}

impl ApproveError {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidSlug => "invalid_slug",
            Self::NotFound => "not_found",
            Self::ContentChanged => "content_changed",
            Self::LiveExists => "live_exists",
            Self::RedactionFailed => "redaction_failed",
            Self::PromotionFailed => "promotion_failed",
        }
    }
}

impl std::fmt::Display for ApproveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
impl std::error::Error for ApproveError {}

#[derive(Debug, Clone, PartialEq)]
pub struct SkillInfo {
    pub slug: String,
    pub description: String,
    pub created_at: Option<DateTime<Utc>>,
    pub sessions: usize,
    pub pinned: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LifecycleReport {
    pub pending_expired: Vec<String>,
    pub stale: Vec<String>,
    pub archived: Vec<String>,
}

pub struct AutoSkills {
    /// The skills directory (`<home>/skills`); everything here lives under `<root>/auto`.
    root: PathBuf,
    sel: Option<Sel>,
}

impl AutoSkills {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            sel: None,
        }
    }
    pub fn with_sel(mut self, sel: Sel) -> Self {
        self.sel = Some(sel);
        self
    }
    pub fn default_location() -> Self {
        Self::new(crate::paths::skills_dir()).with_sel(Sel::default_location())
    }
    pub fn auto_dir(&self) -> PathBuf {
        self.root.join("auto")
    }
    pub fn pending_dir(&self) -> PathBuf {
        self.auto_dir().join(".pending")
    }
    pub fn archive_dir(&self) -> PathBuf {
        self.auto_dir().join(".archive")
    }
    fn seen_file(&self) -> PathBuf {
        self.auto_dir().join(".seen.json")
    }

    fn audit(&self, op: &str, outcome: &str, slug: &str, meta: Value) {
        if let Some(sel) = &self.sel {
            let ev = SecurityEvent::new("auto_skill", op, outcome)
                .with_resources(slug)
                .with_metadata(meta);
            if let Err(e) = sel.append(ev) {
                tracing::warn!("auto skill audit failed: {e:#}");
            }
        }
    }

    /// Names taken in any half of the slug space.
    fn slug_taken(&self, slug: &str) -> bool {
        self.auto_dir().join(slug).exists()
            || self.pending_dir().join(slug).exists()
            || self.archive_dir().join(slug).exists()
    }

    /// `slug`, else `slug-2`..`slug-50`, claimed under the slug lock; the closure writes.
    fn claim<T>(&self, base: &str, write: impl FnOnce(&str) -> Result<T>) -> Option<T> {
        if !valid_slug(base) {
            return None;
        }
        let _g = FileLock::acquire(&self.root.join(".auto-slug-claim")).ok()?;
        let mut pick = None;
        for n in 1..=50 {
            let cand = if n == 1 {
                base.to_string()
            } else {
                let suffix = format!("-{n}");
                let stem: String = base.chars().take(64 - suffix.len()).collect();
                format!("{}{suffix}", stem.trim_end_matches('-'))
            };
            if valid_slug(&cand) && !self.slug_taken(&cand) {
                pick = Some(cand);
                break;
            }
        }
        let slug = pick?;
        match write(&slug) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("auto skill write failed: {e:#}");
                for d in [self.auto_dir().join(&slug), self.pending_dir().join(&slug)] {
                    if d.join("SKILL.md").exists()
                        && !d.join(".meta.json").exists()
                        && d.starts_with(self.auto_dir())
                    {
                        let _ = std::fs::remove_dir_all(&d);
                    }
                }
                None
            }
        }
    }

    /// Queue a candidate for approval. `None` when nothing was written (invalid slug, no free name).
    pub fn stage(&self, c: &Candidate, prov: &Provenance, now: DateTime<Utc>) -> Option<String> {
        let slug = self.claim(&c.slug, |slug| {
            let dir = self.pending_dir().join(slug);
            let md = render_skill_md(c, prov, now, slug);
            atomic_write(&dir.join("SKILL.md"), md.as_bytes())?;
            let meta = json!({
                "kind": "new", "slug": slug, "created_at": now.to_rfc3339(),
                "sessions": prov.sessions, "fingerprint": prov.fingerprint, "steps": prov.steps,
                "content_sha256": sha(&md), "has_scripts": false,
            });
            atomic_write(
                &dir.join(".meta.json"),
                serde_json::to_vec_pretty(&meta)?.as_slice(),
            )?;
            Ok(slug.to_string())
        })?;
        self.audit(
            "auto_skill_create",
            "staged",
            &slug,
            json!({"sessions": prov.sessions}),
        );
        Some(slug)
    }

    /// Publish a NEW prose-only candidate directly (`approval_required = false`).
    pub fn create_live(
        &self,
        c: &Candidate,
        prov: &Provenance,
        now: DateTime<Utc>,
    ) -> Option<String> {
        let slug = self.claim(&c.slug, |slug| {
            let md = render_skill_md(c, prov, now, slug);
            atomic_write(&self.auto_dir().join(slug).join("SKILL.md"), md.as_bytes())?;
            let meta = json!({"kind": "new", "slug": slug, "created_at": now.to_rfc3339(),
                "approved_at": now.to_rfc3339(), "sessions": prov.sessions, "fingerprint": prov.fingerprint});
            atomic_write(&self.auto_dir().join(slug).join(".meta.json"), serde_json::to_vec_pretty(&meta)?.as_slice())?;
            Ok(slug.to_string())
        })?;
        self.audit(
            "auto_skill_create",
            "published",
            &slug,
            json!({"sessions": prov.sessions}),
        );
        Some(slug)
    }

    fn read_meta(dir: &Path) -> Value {
        std::fs::read_to_string(dir.join(".meta.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null)
    }

    fn info(dir: &Path, slug: &str) -> Option<SkillInfo> {
        let text = std::fs::read_to_string(dir.join("SKILL.md")).ok()?;
        let meta = Self::read_meta(dir);
        let created = meta
            .get("created_at")
            .and_then(|v| v.as_str().map(String::from))
            .or_else(|| frontmatter_field(&text, "created_at"))
            .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
            .map(|d| d.with_timezone(&Utc));
        Some(SkillInfo {
            slug: slug.into(),
            description: crate::agents::parse_frontmatter(&text)
                .1
                .unwrap_or_default(),
            created_at: created,
            sessions: meta
                .get("sessions")
                .and_then(|s| s.as_array())
                .map(|a| a.len())
                .unwrap_or(0),
            pinned: frontmatter_field(&text, "pinned").is_some_and(|v| v == "true"),
        })
    }

    fn list_in(dir: &Path) -> Vec<SkillInfo> {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return vec![];
        };
        let mut v: Vec<SkillInfo> = rd
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                (!name.starts_with('.')).then(|| Self::info(&e.path(), &name))?
            })
            .collect();
        v.sort_by(|a, b| a.slug.cmp(&b.slug));
        v
    }

    pub fn list_pending(&self) -> Vec<SkillInfo> {
        Self::list_in(&self.pending_dir())
    }
    pub fn list_live(&self) -> Vec<SkillInfo> {
        Self::list_in(&self.auto_dir())
    }
    pub fn list_archived(&self) -> Vec<SkillInfo> {
        Self::list_in(&self.archive_dir())
    }

    /// SKILL.md text of a pending candidate.
    pub fn read_pending(&self, slug: &str) -> Option<String> {
        valid_slug(slug)
            .then(|| std::fs::read_to_string(self.pending_dir().join(slug).join("SKILL.md")).ok())?
    }

    /// Promote a pending candidate. `expect_sha` (the digest the reviewer saw) must still match.
    pub fn approve(
        &self,
        slug: &str,
        expect_sha: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<PathBuf, ApproveError> {
        if !valid_slug(slug) {
            return Err(ApproveError::InvalidSlug);
        }
        let _g = FileLock::acquire(&self.root.join(".auto-slug-claim"))
            .map_err(|_| ApproveError::PromotionFailed)?;
        let src = self.pending_dir().join(slug);
        let text =
            std::fs::read_to_string(src.join("SKILL.md")).map_err(|_| ApproveError::NotFound)?;
        let meta = Self::read_meta(&src);
        let digest = sha(&text);
        if meta
            .get("content_sha256")
            .and_then(|v| v.as_str())
            .is_some_and(|m| m != digest)
            || expect_sha.is_some_and(|e| e != digest)
        {
            return Err(ApproveError::ContentChanged);
        }
        if crate::redact::redact(&text) != text {
            return Err(ApproveError::RedactionFailed);
        }
        let dest = self.auto_dir().join(slug);
        if dest.exists() {
            return Err(ApproveError::LiveExists);
        }
        std::fs::rename(&src, &dest).map_err(|_| ApproveError::PromotionFailed)?;
        let mut m = meta;
        if let Value::Object(o) = &mut m {
            o.insert("approved_at".into(), json!(now.to_rfc3339()));
            let _ = atomic_write(
                &dest.join(".meta.json"),
                serde_json::to_vec_pretty(&Value::Object(o.clone()))
                    .unwrap_or_default()
                    .as_slice(),
            );
        }
        self.audit("auto_skill_update_approve", "ok", slug, json!({}));
        Ok(dest)
    }

    pub fn dismiss(&self, slug: &str) -> bool {
        if !valid_slug(slug) {
            return false;
        }
        let ok = std::fs::remove_dir_all(self.pending_dir().join(slug)).is_ok();
        if ok {
            self.audit("auto_skill_dismiss", "ok", slug, json!({}));
        }
        ok
    }

    pub fn archive(&self, slug: &str) -> bool {
        if !valid_slug(slug) {
            return false;
        }
        let _ = std::fs::create_dir_all(self.archive_dir());
        let ok = !self.archive_dir().join(slug).exists()
            && std::fs::rename(self.auto_dir().join(slug), self.archive_dir().join(slug)).is_ok();
        if ok {
            self.audit("auto_skill_archive", "ok", slug, json!({}));
        }
        ok
    }

    /// Move an archived skill back live; `None` when the live name is now taken.
    pub fn restore(&self, slug: &str) -> Option<PathBuf> {
        if !valid_slug(slug) {
            return None;
        }
        let _g = FileLock::acquire(&self.root.join(".auto-slug-claim")).ok()?;
        let dest = self.auto_dir().join(slug);
        if dest.exists() || self.pending_dir().join(slug).exists() {
            return None;
        }
        std::fs::rename(self.archive_dir().join(slug), &dest).ok()?;
        Some(dest)
    }

    /// Pending TTL, then active -> stale -> archived by unused age, then the live-count cap.
    /// `used` maps slug -> when a session last read it. Pinned skills are exempt.
    pub fn lifecycle(
        &self,
        s: &SkillSettings,
        used: &HashMap<String, DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> LifecycleReport {
        let mut rep = LifecycleReport::default();
        for p in self.list_pending() {
            if p.created_at
                .is_some_and(|c| now - c > Duration::days(s.pending_ttl_days))
                && self.dismiss(&p.slug)
            {
                rep.pending_expired.push(p.slug);
            }
        }
        let mut live: Vec<(SkillInfo, DateTime<Utc>)> = self
            .list_live()
            .into_iter()
            .map(|i| {
                let anchor = [i.created_at, used.get(&i.slug).copied()]
                    .into_iter()
                    .flatten()
                    .max()
                    .unwrap_or(now);
                (i, anchor)
            })
            .collect();
        live.retain(|(i, anchor)| {
            if i.pinned {
                return true;
            }
            let idle = (now - *anchor).num_days();
            if idle >= s.archive_after_days && self.archive(&i.slug) {
                rep.archived.push(i.slug.clone());
                return false;
            }
            if idle >= s.stale_after_days {
                rep.stale.push(i.slug.clone());
            }
            true
        });
        if live.len() > s.max_auto_skills {
            live.sort_by_key(|(_, a)| *a);
            let over = live.len() - s.max_auto_skills;
            for (i, _) in live.iter().filter(|(i, _)| !i.pinned).take(over) {
                if self.archive(&i.slug) {
                    rep.archived.push(i.slug.clone());
                }
            }
        }
        rep
    }

    fn load_seen(&self) -> BTreeMap<String, Value> {
        std::fs::read_to_string(self.seen_file())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    fn mark_seen(&self, fp: &str, outcome: &str, now: DateTime<Utc>) {
        let mut m = self.load_seen();
        m.insert(
            fp.into(),
            json!({"at": now.to_rfc3339(), "outcome": outcome}),
        );
        if m.len() > 500 {
            let mut keys: Vec<_> = m
                .iter()
                .map(|(k, v)| (v["at"].as_str().unwrap_or("").to_string(), k.clone()))
                .collect();
            keys.sort();
            for (_, k) in keys.into_iter().take(m.len() - 500) {
                m.remove(&k);
            }
        }
        let _ = atomic_write(
            &self.seen_file(),
            serde_json::to_vec(&m).unwrap_or_default().as_slice(),
        );
    }

    /// (name, description) of everything that could collide: live, pending, archived.
    fn existing_descriptions(&self) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> =
            [self.list_live(), self.list_pending(), self.list_archived()]
                .into_iter()
                .flatten()
                .map(|i| (i.slug, i.description))
                .collect();
        v.extend(
            crate::agents::discover_skills_in(std::slice::from_ref(&self.root))
                .into_iter()
                .map(|s| (s.name, s.description)),
        );
        v
    }
}

/// slug -> last session update that read `skills/auto/<slug>/...`.
pub fn skill_usage(sessions: &[(DateTime<Utc>, Vec<Message>)]) -> HashMap<String, DateTime<Utc>> {
    let re = regex::Regex::new(r"skills/auto/([a-z0-9][a-z0-9-]*)/").unwrap();
    let mut out: HashMap<String, DateTime<Utc>> = HashMap::new();
    for (at, msgs) in sessions {
        for b in msgs.iter().flat_map(|m| m.content.iter()) {
            if let Block::ToolUse { input, .. } = b {
                for c in re.captures_iter(&input.to_string()) {
                    let e = out.entry(c[1].to_string()).or_insert(*at);
                    *e = (*e).max(*at);
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Orchestration

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DetectReport {
    pub patterns: usize,
    pub staged: Vec<String>,
    pub published: Vec<String>,
    pub rejected: Vec<(String, String)>,
    pub skipped: Option<String>,
}

/// Mine recent sessions and stage (or publish) up to [`MAX_PER_PASS`] new candidates.
/// `generate` produces the model's raw reply for a prompt; a failing or malformed reply falls back
/// to the deterministic template, so detection never depends on the model being reachable.
pub async fn detect_with<F, Fut>(
    store: &AutoSkills,
    sessions: &[SessionSteps],
    s: &SkillSettings,
    now: DateTime<Utc>,
    generate: F,
) -> DetectReport
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let mut rep = DetectReport::default();
    let patterns = mine(sessions, s.auto_min_sessions);
    rep.patterns = patterns.len();
    let seen = store.load_seen();
    let mut made = 0;
    for p in patterns {
        if made >= MAX_PER_PASS {
            break;
        }
        let fp = fingerprint(&p.steps);
        if seen.contains_key(&fp) {
            continue;
        }
        let cand = match generate(build_prompt(&p))
            .await
            .and_then(|r| parse_candidate(&r))
        {
            Ok(c) => c,
            Err(_) => fallback_candidate(&p),
        };
        let cand = match sanitize(cand) {
            Ok(c) => c,
            Err(e) => {
                store.mark_seen(&fp, &format!("rejected:{e}"), now);
                store.audit(
                    "auto_skill_create",
                    "rejected",
                    &fp,
                    json!({"reason": e.to_string()}),
                );
                rep.rejected.push((fp, e.to_string()));
                continue;
            }
        };
        if let Some(dup) = find_similar(
            &store.existing_descriptions(),
            &cand.description,
            s.auto_similarity_threshold,
        ) {
            store.mark_seen(&fp, "duplicate", now);
            store.audit(
                "auto_skill_create",
                "rejected",
                &cand.slug,
                json!({"reason": "duplicate", "of": dup}),
            );
            rep.rejected
                .push((cand.slug, format!("duplicate of {dup}")));
            continue;
        }
        let prov = Provenance {
            sessions: p.sessions.clone(),
            fingerprint: fp.clone(),
            steps: p.steps.clone(),
        };
        let res = if s.approval_required {
            store.stage(&cand, &prov, now).map(|x| (x, false))
        } else {
            store.create_live(&cand, &prov, now).map(|x| (x, true))
        };
        match res {
            Some((slug, live)) => {
                store.mark_seen(&fp, if live { "published" } else { "staged" }, now);
                made += 1;
                if live {
                    rep.published.push(slug)
                } else {
                    rep.staged.push(slug)
                }
            }
            None => rep.rejected.push((cand.slug, "no free slug".into())),
        }
    }
    rep
}

/// Engine-backed detection over the most recent sessions. Throttled (10 minutes) unless `force`.
pub async fn detect(
    eng: &Engine,
    store: &AutoSkills,
    s: &SkillSettings,
    force: bool,
) -> Result<DetectReport> {
    let stamp = store.auto_dir().join(".last-detect");
    if !force {
        let fresh = std::fs::metadata(&stamp)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|e| e.as_secs() < DETECT_THROTTLE_SECS);
        if fresh {
            return Ok(DetectReport {
                skipped: Some("ran recently".into()),
                ..Default::default()
            });
        }
    }
    let _ = atomic_write(&stamp, b"");
    let metas: Vec<_> = eng
        .sessions()
        .list()?
        .into_iter()
        .take(MAX_SESSIONS_SCANNED)
        .collect();
    let mut sessions = vec![];
    let (mut backend, mut cwd) = (String::new(), PathBuf::from("."));
    for m in &metas {
        if let Ok(msgs) = eng.sessions().load(&m.id) {
            if let Some(ss) = SessionSteps::from_messages(&m.id, &msgs, s.auto_min_tool_calls) {
                if backend.is_empty() {
                    backend = m.backend.clone();
                    cwd = m.cwd.clone();
                }
                sessions.push(ss);
            }
        }
    }
    let rep = detect_with(store, &sessions, s, Utc::now(), |prompt| {
        let (b, c) = (backend.clone(), cwd.clone());
        async move { eng.complete(&b, GEN_SYSTEM, &prompt, None, &c).await }
    })
    .await;
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, input: Value) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "t".into(),
                name: name.into(),
                input,
            }],
        }
    }
    fn bash(c: &str) -> Message {
        tool("bash", json!({"command": c}))
    }
    fn workflow(extra: &str) -> Vec<Message> {
        vec![
            Message::user_text(format!("fix the build {extra}")),
            tool("read_file", json!({"path": "src/a.rs"})),
            bash("cargo test --all"),
            tool("edit_file", json!({"path": "src/a.rs"})),
            bash("cargo test -q"),
            bash("git commit -m 'x'"),
        ]
    }
    fn ss(id: &str, msgs: &[Message]) -> SessionSteps {
        SessionSteps::from_messages(id, msgs, 5).unwrap()
    }

    #[test]
    fn labels_never_carry_arguments() {
        assert_eq!(
            step_label(
                "bash",
                &json!({"command":"cargo test --all -- --nocapture"})
            ),
            "bash:cargo test"
        );
        assert_eq!(
            step_label(
                "bash",
                &json!({"command":"FOO=1 /usr/bin/rg -n secret src"})
            ),
            "bash:rg"
        );
        assert_eq!(
            step_label("bash", &json!({"command":"git commit -m hi"})),
            "bash:git commit"
        );
        assert_eq!(
            step_label("bash", &json!({"command":"git -C /x commit -m hi"})),
            "bash:git"
        );
        assert_eq!(step_label("bash", &json!({"command":"$(evil)"})), "bash");
        assert_eq!(
            step_label("read_file", &json!({"path":"/etc/x"})),
            "read_file"
        );
    }

    #[test]
    fn mines_maximal_repeated_sequences_only() {
        let s: Vec<_> = (0..3)
            .map(|i| ss(&format!("s{i}"), &workflow(&i.to_string())))
            .collect();
        let p = mine(&s, 3);
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0].steps.len(), 5);
        assert_eq!(p[0].sessions.len(), 3);
        assert!(mine(&s, 4).is_empty());
        // a trivial single-tool run never qualifies
        let reads: Vec<Message> = (0..6).map(|_| tool("read_file", json!({}))).collect();
        let r: Vec<_> = (0..3).map(|i| ss(&format!("r{i}"), &reads)).collect();
        assert!(mine(&r, 3).is_empty());
    }

    #[test]
    fn sensitive_and_small_sessions_are_skipped() {
        let mut w = workflow("x");
        assert!(SessionSteps::from_messages("a", &w, 5).is_some());
        assert!(SessionSteps::from_messages("a", &w, 9).is_none());
        w.push(bash("cat ~/.aws/credentials"));
        assert!(SessionSteps::from_messages("a", &w, 5).is_none());
    }

    #[test]
    fn candidate_parse_sanitize_and_dedupe() {
        let c = parse_candidate(
            "```json\n{\"name\":\"Fix The Build\",\"description\":\"Use when tests fail\",\"triggers\":[\"build\",\"\"],\"procedure_md\":\"1. run tests key AKIAABCDEFGHIJKLMNOP\"}\n```",
        )
        .unwrap();
        assert_eq!(c.slug, "fix-the-build");
        assert_eq!(c.triggers, vec!["build"]);
        let c = sanitize(c).unwrap();
        assert!(!c.procedure.contains("AKIAABCDEFGHIJKLMNOP"));
        assert!(parse_candidate("{\"name\":\"!!\"}").is_err());
        let mut big = c.clone();
        big.procedure = "x".repeat(MAX_PROCEDURE_CHARS + 1);
        assert_eq!(
            sanitize(big).unwrap_err().to_string(),
            "procedure_too_large"
        );
        assert!(jaccard("run the unit tests", "run the unit tests") > 0.99);
        let ex = vec![(
            "auto/a".to_string(),
            "Use when tests fail in CI".to_string(),
        )];
        assert_eq!(
            find_similar(&ex, "use when tests fail in ci", 0.85).as_deref(),
            Some("auto/a")
        );
        assert!(find_similar(&ex, "deploy the stack", 0.85).is_none());
    }

    fn cand(slug: &str, desc: &str) -> Candidate {
        Candidate {
            slug: slug.into(),
            description: desc.into(),
            triggers: vec!["t".into()],
            procedure: "1. do it".into(),
        }
    }

    #[test]
    fn stage_approve_lifecycle_and_slug_space() {
        let d = tempfile::tempdir().unwrap();
        let a = AutoSkills::new(d.path().join("skills")).with_sel(Sel::at(d.path().join("sel")));
        let sel = Sel::at(d.path().join("sel"));
        let now = Utc::now();
        let prov = Provenance {
            sessions: vec!["s1".into(), "s2".into()],
            fingerprint: "fp".into(),
            steps: vec![],
        };
        let slug = a
            .stage(&cand("fix-build", "when tests fail"), &prov, now)
            .unwrap();
        assert_eq!(slug, "fix-build");
        // same name while pending takes the next free slug
        assert_eq!(
            a.stage(&cand("fix-build", "other"), &prov, now).unwrap(),
            "fix-build-2"
        );
        assert!(a.stage(&cand("Bad Slug", "x"), &prov, now).is_none());
        assert_eq!(a.list_pending().len(), 2);
        let text = a.read_pending("fix-build").unwrap();
        assert!(text.contains("name: auto/fix-build") && text.contains("source: auto"));
        // pending skills are not live
        assert!(crate::agents::discover_skills_in(&[a.auto_dir()]).is_empty());
        // approve with a stale digest is refused
        assert_eq!(
            a.approve("fix-build", Some("deadbeef"), now).unwrap_err(),
            ApproveError::ContentChanged
        );
        let live = a.approve("fix-build", Some(&sha(&text)), now).unwrap();
        assert!(live.join("SKILL.md").exists());
        assert_eq!(
            a.approve("fix-build", None, now).unwrap_err(),
            ApproveError::NotFound
        );
        assert_eq!(
            a.approve("../x", None, now).unwrap_err(),
            ApproveError::InvalidSlug
        );
        // discovered once live, with the auto/ name
        let found = crate::agents::discover_skills_in(&[a.auto_dir()]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "auto/fix-build");
        // tampering after staging is caught
        std::fs::write(a.pending_dir().join("fix-build-2/SKILL.md"), "tampered").unwrap();
        assert_eq!(
            a.approve("fix-build-2", None, now).unwrap_err(),
            ApproveError::ContentChanged
        );
        assert!(a.dismiss("fix-build-2"));
        // the audit trail saw it
        let evs = sel.recent(50).unwrap();
        assert!(evs
            .iter()
            .any(|e| e.operation == "auto_skill_create" && e.outcome == "staged"));
        assert!(evs
            .iter()
            .any(|e| e.operation == "auto_skill_update_approve"));

        // lifecycle: stale, then archived, pinned exempt, used resets the clock
        let s = SkillSettings::default();
        let old = now - Duration::days(100);
        a.create_live(&cand("old-one", "old thing"), &prov, old)
            .unwrap();
        a.create_live(&cand("used-one", "used thing here"), &prov, old)
            .unwrap();
        a.create_live(
            &cand("mid-one", "mid thing words"),
            &prov,
            now - Duration::days(40),
        )
        .unwrap();
        let used = HashMap::from([("used-one".to_string(), now - Duration::days(1))]);
        let r = a.lifecycle(&s, &used, now);
        assert_eq!(r.archived, vec!["old-one"]);
        assert_eq!(r.stale, vec!["mid-one"]);
        assert!(a.archive_dir().join("old-one/SKILL.md").exists());
        assert_eq!(
            a.restore("old-one").map(|p| p.ends_with("auto/old-one")),
            Some(true)
        );
        // pending TTL
        a.stage(&cand("stale-pending", "p"), &prov, now - Duration::days(45))
            .unwrap();
        assert_eq!(
            a.lifecycle(&s, &used, now).pending_expired,
            vec!["stale-pending"]
        );
        // cap
        let mut tight = s.clone();
        tight.max_auto_skills = 1;
        assert!(!a.lifecycle(&tight, &used, now).archived.is_empty());
        assert_eq!(a.list_live().len(), 1);
    }

    #[test]
    fn usage_scan_finds_reads() {
        let at = Utc::now();
        let m = vec![tool(
            "read_file",
            json!({"path": "/h/.dev-team/skills/auto/fix-build/SKILL.md"}),
        )];
        let u = skill_usage(&[(at, m)]);
        assert_eq!(u.get("fix-build"), Some(&at));
    }

    #[tokio::test]
    async fn detect_stages_once_falls_back_without_model_and_publishes_when_allowed() {
        let d = tempfile::tempdir().unwrap();
        let store = AutoSkills::new(d.path().join("skills"));
        let sessions: Vec<_> = (0..3)
            .map(|i| ss(&format!("s{i}"), &workflow(&i.to_string())))
            .collect();
        let s = SkillSettings {
            auto_create_from_sessions: true,
            ..Default::default()
        };
        let now = Utc::now();
        // model unavailable -> deterministic template
        let rep = detect_with(&store, &sessions, &s, now, |_| async {
            Err(anyhow!("no model"))
        })
        .await;
        assert_eq!(rep.staged.len(), 1, "{rep:?}");
        assert!(store
            .read_pending(&rep.staged[0])
            .unwrap()
            .contains("cargo test"));
        // same pattern is not regenerated
        let rep = detect_with(&store, &sessions, &s, now, |_| async {
            Err(anyhow!("no model"))
        })
        .await;
        assert!(rep.staged.is_empty() && rep.rejected.is_empty());
        // a model reply is used, and approval_required=false publishes
        let store2 = AutoSkills::new(d.path().join("skills2"));
        let mut s2 = s.clone();
        s2.approval_required = false;
        let reply = r#"{"name":"build-fixer","description":"Use when the build breaks","triggers":["build"],"procedure_md":"1. test"}"#;
        let rep = detect_with(&store2, &sessions, &s2, now, |_| async move {
            Ok(reply.to_string())
        })
        .await;
        assert_eq!(rep.published, vec!["build-fixer"]);
        assert!(store2.auto_dir().join("build-fixer/SKILL.md").exists());
        // a near-duplicate description is rejected
        let store3 = AutoSkills::new(d.path().join("skills3"));
        store3
            .create_live(
                &cand("existing", "Use when the build breaks"),
                &Provenance::default(),
                now,
            )
            .unwrap();
        let rep = detect_with(&store3, &sessions, &s2, now, |_| async move {
            Ok(reply.to_string())
        })
        .await;
        assert!(
            rep.published.is_empty() && rep.rejected[0].1.contains("duplicate"),
            "{rep:?}"
        );
    }

    #[tokio::test]
    async fn engine_detect_reads_sessions_and_throttles() {
        use crate::backend::Backend;
        use crate::config::Config;
        use crate::engine::BackendFactory;
        use crate::store::{lessons::LessonStore, memory::MemoryStore, sessions::SessionStore};
        use crate::tools::builtin::AutoDeny;
        use crate::tools::ToolHost;
        use crate::types::{EventTx, TurnRequest, TurnResult};
        use std::sync::Arc;

        struct Gen;
        #[async_trait::async_trait]
        impl Backend for Gen {
            fn name(&self) -> &'static str {
                "mock"
            }
            async fn run_turn(
                &self,
                _r: TurnRequest,
                _t: Arc<dyn ToolHost>,
                _e: EventTx,
            ) -> Result<TurnResult> {
                Ok(TurnResult {
                    text: r#"{"name":"test-and-commit","description":"Use when finishing a change","triggers":["commit"],"procedure_md":"1. cargo test\n2. git commit"}"#.into(),
                    ..Default::default()
                })
            }
        }
        let d = tempfile::tempdir().unwrap();
        let factory: BackendFactory = Arc::new(|_, _| Ok(Arc::new(Gen) as Arc<dyn Backend>));
        let eng = Engine::with_parts(
            Config::default(),
            SessionStore::new(d.path().join("s")),
            MemoryStore::new(d.path().join("m")),
            LessonStore::new(d.path().join("l.jsonl")),
            factory,
            Arc::new(AutoDeny),
        )
        .with_dirs(vec![], vec![]);
        for i in 0..3 {
            let m = eng.new_session(None, d.path()).unwrap();
            eng.sessions()
                .append(&m.id, &workflow(&i.to_string()))
                .unwrap();
        }
        let store = AutoSkills::new(d.path().join("skills"));
        let s = SkillSettings::default();
        let r = detect(&eng, &store, &s, false).await.unwrap();
        assert_eq!(r.staged, vec!["test-and-commit"], "{r:?}");
        assert!(store
            .read_pending("test-and-commit")
            .unwrap()
            .contains("git commit"));
        // second run inside the throttle window does nothing
        let r = detect(&eng, &store, &s, false).await.unwrap();
        assert_eq!(r.skipped.as_deref(), Some("ran recently"));
        // forced: pattern already seen, nothing new
        let r = detect(&eng, &store, &s, true).await.unwrap();
        assert!(r.staged.is_empty() && r.patterns >= 1);
    }
}
