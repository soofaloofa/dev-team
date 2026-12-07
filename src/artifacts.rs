//! Versioned artifact store: things the agent generated that the user wants to keep.
//!
//! Layout under `<root>` (default `$DEV_TEAM_HOME/artifacts`):
//! `<slug>/meta.json`, `<slug>/content`, `<slug>/versions/v<N>`, `<slug>/comments.json`, and a
//! shared `_folders.json`. Every content edit with `snapshot` makes a new version; a revert is
//! itself a new version tagged `reverted`. Comments can be posted, replied to and sent for review
//! by the agent, but only a person resolves them.
use crate::store::{atomic_write, FileLock};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const MAX_VERSIONS: usize = 50;
pub const MAX_CONTENT_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_NAME: usize = 200;
pub const MAX_DESCRIPTION: usize = 2000;
pub const MAX_TAGS: usize = 16;
pub const MAX_TAG_LEN: usize = 64;
pub const MAX_SLUG: usize = 80;
pub const MAX_COMMENT: usize = 8000;

pub const KINDS: &[&str] = &[
    "widget",
    "html",
    "markdown",
    "svg",
    "json",
    "text",
    "canvas",
    "dashboard",
    "image",
    "webapp",
];
/// Most auto-generated widget artifacts kept; older unpinned ones are pruned on create.
pub const MAX_AUTO_WIDGET_ARTIFACTS: usize = 200;
pub const SOURCES: &[&str] = &[
    "chat",
    "cron",
    "subagent",
    "manual",
    "import",
    "dashboard",
    "slack",
    "cli",
    "task-runner",
    "unknown",
];

pub fn default_root() -> PathBuf {
    crate::paths::home().join("artifacts")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VersionInfo {
    pub n: u32,
    pub at: String,
    pub bytes: usize,
    /// e.g. `reverted` with the version it restored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Meta {
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub kind: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub version: u32,
    #[serde(default)]
    pub pinned: bool,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    pub created: String,
    pub updated: String,
    #[serde(default)]
    pub versions: Vec<VersionInfo>,
}

#[derive(Debug, Clone)]
pub struct Artifact {
    pub meta: Meta,
    pub content: String,
}

#[derive(Debug, Clone, Default)]
pub struct NewArtifact {
    pub name: String,
    pub slug: Option<String>,
    pub content: String,
    pub kind: Option<String>,
    pub source_path: Option<String>,
    pub tags: Vec<String>,
    pub description: String,
    pub source: Option<String>,
    /// Folder id or `/`-separated path (created as needed).
    pub folder: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Update {
    pub content: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub tags: Option<Vec<String>>,
    pub clear_tags: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub tag: Option<String>,
    pub kind: Option<String>,
    pub q: Option<String>,
    pub folder: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Folder {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub parent: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CStatus {
    Open,
    Review,
    Resolved,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Comment {
    pub id: String,
    #[serde(default)]
    pub parent: Option<String>,
    pub body: String,
    pub is_agent: bool,
    /// Passage the comment is anchored to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
    pub status: CStatus,
    /// "local" or a provider name; provider comments cannot be deleted by the agent.
    pub origin: String,
    pub created: String,
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

// ---------- validation ----------

pub fn slugify(name: &str) -> String {
    let mut s = String::new();
    let mut dash = false;
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c);
            dash = false;
        } else if !dash && !s.is_empty() {
            s.push('-');
            dash = true;
        }
    }
    let s = s.trim_matches('-');
    let s: String = s.chars().take(MAX_SLUG).collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() {
        "artifact".into()
    } else {
        s
    }
}

pub fn valid_slug(s: &str) -> bool {
    let b = s.as_bytes();
    !s.is_empty()
        && s.len() <= MAX_SLUG
        && b[0].is_ascii_alphanumeric()
        && b[b.len() - 1].is_ascii_alphanumeric()
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Default-ignorable code points and NFKC-compatibility forms (full-width Latin, superscripts,
/// circled/enclosed letters, math alphanumerics, ligatures) that would let two tags look alike.
fn is_ignorable_or_compat(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x034F | 0x061C | 0x115F | 0x1160 | 0x17B4 | 0x17B5 | 0x180B..=0x180F
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0x3164 | 0xFE00..=0xFE0F
        | 0xFEFF | 0xFFA0 | 0xE0000..=0xE0FFF
        // compatibility forms
        | 0x00B2 | 0x00B3 | 0x00B9 | 0x2070..=0x209F | 0x2100..=0x218F | 0x2460..=0x24FF
        | 0xFB00..=0xFB06 | 0xFF00..=0xFFEF | 0x1D400..=0x1D7FF | 0x3200..=0x33FF)
}

/// Kind-specific content checks.
fn validate_kind_content(kind: &str, content: &str) -> Result<()> {
    match kind {
        "canvas" | "dashboard" => {
            let v: serde_json::Value = serde_json::from_str(content)
                .map_err(|e| anyhow::anyhow!("{kind} content must be a JSON document: {e}"))?;
            if !v.is_object() {
                bail!("{kind} content must be a JSON object");
            }
        }
        "webapp" => {
            if !content.contains('<') {
                bail!("webapp content must be HTML");
            }
        }
        "image" => {
            use base64::Engine as _;
            let raw = content.trim();
            let b64 = match raw.strip_prefix("data:") {
                Some(rest) => {
                    let (head, data) = rest
                        .split_once(',')
                        .ok_or_else(|| anyhow::anyhow!("image data URI has no payload"))?;
                    if !head.starts_with("image/") || !head.ends_with(";base64") {
                        bail!("image data URI must be `data:image/<type>;base64,...`");
                    }
                    data
                }
                None => raw,
            };
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64.as_bytes())
                .map_err(|_| anyhow::anyhow!("image content must be base64 image bytes"))?;
            let ok = bytes.starts_with(&[0x89, b'P', b'N', b'G'])
                || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
                || bytes.starts_with(b"GIF8")
                || (bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP");
            if !ok {
                bail!("image content is not PNG, JPEG, GIF or WebP data");
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn normalize_tag(t: &str) -> Result<String> {
    let t = t.trim();
    if t.is_empty() || t.chars().count() > MAX_TAG_LEN {
        bail!("tag must be 1-{MAX_TAG_LEN} characters");
    }
    if let Some(bad) = t.chars().find(|c| is_ignorable_or_compat(*c)) {
        bail!(
            "tag `{t}` holds U+{:04X}, an invisible or compatibility form; use its plain spelling",
            bad as u32
        );
    }
    let mut chars = t.chars();
    if !chars.next().is_some_and(|c| c.is_alphanumeric()) {
        bail!("tag `{t}` must open with a letter or digit");
    }
    if !t
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '.' | '-'))
    {
        bail!("tag `{t}` may contain only letters, digits and _ : . -");
    }
    Ok(t.to_string())
}

fn normalize_tags(tags: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let n = normalize_tag(t)?;
        if !out.contains(&n) {
            out.push(n);
        }
    }
    if out.len() > MAX_TAGS {
        bail!("at most {MAX_TAGS} tags");
    }
    Ok(out)
}

/// Kind inference: explicit wins; then file extension; then a content sniff.
pub fn infer_kind(content: &str, source_path: Option<&str>, explicit: Option<&str>) -> String {
    if let Some(k) = explicit.filter(|k| !k.trim().is_empty()) {
        return k.trim().to_string();
    }
    if let Some(p) = source_path {
        let ext = Path::new(p)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        return match ext.as_str() {
            "md" | "markdown" => "markdown",
            "html" | "htm" => "html",
            "svg" => "svg",
            "json" => "json",
            _ => "text",
        }
        .into();
    }
    let lower = content.trim_start().to_lowercase();
    if content.trim().is_empty() {
        return "widget".into();
    }
    let htmlish = [
        "<div",
        "<span",
        "<style",
        "<table",
        "<mcwidget",
        "<html",
        "<!doctype html",
    ];
    if htmlish.iter().any(|t| lower.contains(t)) {
        return "widget".into();
    }
    let heading = lower.starts_with('#') && lower.trim_start_matches('#').starts_with(' ');
    if heading || !content.contains('<') {
        return "markdown".into();
    }
    "widget".into()
}

fn validate_content(c: &str) -> Result<()> {
    if c.len() > MAX_CONTENT_BYTES {
        bail!("content exceeds {} MiB", MAX_CONTENT_BYTES / (1024 * 1024));
    }
    Ok(())
}

// ---------- store ----------

pub struct ArtifactStore {
    root: PathBuf,
}

impl ArtifactStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn default_location() -> Self {
        Self::new(default_root())
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    fn dir(&self, slug: &str) -> Result<PathBuf> {
        if !valid_slug(slug) {
            bail!("invalid slug `{slug}`");
        }
        Ok(self.root.join(slug))
    }
    fn lock(&self) -> Result<FileLock> {
        FileLock::acquire(&self.root.join(".store"))
    }
    fn meta(&self, slug: &str) -> Result<Meta> {
        let p = self.dir(slug)?.join("meta.json");
        let s = std::fs::read_to_string(&p).map_err(|_| anyhow!("no such artifact `{slug}`"))?;
        serde_json::from_str(&s).with_context(|| format!("corrupt {}", p.display()))
    }
    fn write_meta(&self, m: &Meta) -> Result<()> {
        atomic_write(
            &self.dir(&m.slug)?.join("meta.json"),
            serde_json::to_string_pretty(m)?.as_bytes(),
        )
    }

    pub fn create(&self, n: NewArtifact) -> Result<Meta> {
        let name = n.name.trim().to_string();
        if name.is_empty() || name.chars().count() > MAX_NAME {
            bail!("name must be 1-{MAX_NAME} characters");
        }
        if n.description.chars().count() > MAX_DESCRIPTION {
            bail!("description exceeds {MAX_DESCRIPTION} characters");
        }
        validate_content(&n.content)?;
        let kind = infer_kind(&n.content, n.source_path.as_deref(), n.kind.as_deref());
        if !KINDS.contains(&kind.as_str()) {
            bail!(
                "unknown kind `{kind}` (expected one of {})",
                KINDS.join(", ")
            );
        }
        validate_kind_content(&kind, &n.content)?;
        let source = n.source.clone().unwrap_or_else(|| "unknown".into());
        if !SOURCES.contains(&source.as_str()) {
            bail!("unknown source `{source}`");
        }
        let tags = normalize_tags(&n.tags)?;
        let _g = self.lock()?;
        let slug = match &n.slug {
            Some(s) => {
                if !valid_slug(s) {
                    bail!("invalid slug `{s}`");
                }
                if self.dir(s)?.exists() {
                    bail!("artifact `{s}` already exists");
                }
                s.clone()
            }
            None => {
                let base = slugify(&name);
                let mut cand = base.clone();
                let mut i = 2;
                while self.dir(&cand)?.exists() {
                    let suffix = format!("-{i}");
                    cand = format!(
                        "{}{suffix}",
                        &base[..base.len().min(MAX_SLUG - suffix.len())]
                    );
                    cand = cand.trim_matches('-').to_string();
                    i += 1;
                }
                cand
            }
        };
        let folder = match &n.folder {
            Some(f) => Some(self.resolve_folder_locked(f, true)?),
            None => None,
        };
        let t = now();
        let meta = Meta {
            slug: slug.clone(),
            name,
            description: n.description,
            kind,
            tags,
            version: 1,
            pinned: false,
            source,
            folder,
            created: t.clone(),
            updated: t.clone(),
            versions: vec![VersionInfo {
                n: 1,
                at: t,
                bytes: n.content.len(),
                note: None,
            }],
        };
        let d = self.dir(&slug)?;
        atomic_write(&d.join("content"), n.content.as_bytes())?;
        atomic_write(&d.join("versions").join("v1"), n.content.as_bytes())?;
        self.write_meta(&meta)?;
        Ok(meta)
    }

    pub fn get(&self, slug: &str, version: Option<u32>) -> Result<Artifact> {
        let meta = self.meta(slug)?;
        let d = self.dir(slug)?;
        let content = match version {
            None => std::fs::read_to_string(d.join("content"))?,
            Some(v) => {
                if !meta.versions.iter().any(|x| x.n == v) {
                    bail!(
                        "`{slug}` has no version {v} (available: {})",
                        self.versions_of(&meta)
                    );
                }
                std::fs::read_to_string(d.join("versions").join(format!("v{v}")))?
            }
        };
        Ok(Artifact { meta, content })
    }

    fn versions_of(&self, m: &Meta) -> String {
        m.versions
            .iter()
            .map(|v| v.n.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn versions(&self, slug: &str) -> Result<Vec<VersionInfo>> {
        Ok(self.meta(slug)?.versions)
    }

    /// Update fields; a content change with `snapshot` bumps the version.
    pub fn update(&self, slug: &str, u: Update, snapshot: bool) -> Result<Meta> {
        if u.clear_tags && u.tags.as_ref().is_some_and(|t| !t.is_empty()) {
            bail!("clear_tags cannot be combined with non-empty tags");
        }
        let _g = self.lock()?;
        let mut m = self.meta(slug)?;
        if let Some(n) = u.name {
            let n = n.trim().to_string();
            if n.is_empty() || n.chars().count() > MAX_NAME {
                bail!("name must be 1-{MAX_NAME} characters");
            }
            m.name = n;
        }
        if let Some(d) = u.description {
            if d.chars().count() > MAX_DESCRIPTION {
                bail!("description exceeds {MAX_DESCRIPTION} characters");
            }
            m.description = d;
        }
        if u.clear_tags {
            m.tags.clear();
        } else if let Some(t) = u.tags {
            m.tags = normalize_tags(&t)?;
        }
        if let Some(c) = u.content {
            validate_content(&c)?;
            validate_kind_content(&m.kind, &c)?;
            let d = self.dir(slug)?;
            atomic_write(&d.join("content"), c.as_bytes())?;
            if snapshot {
                m.version += 1;
                self.push_version(&mut m, &c, None)?;
            }
        }
        m.updated = now();
        self.write_meta(&m)?;
        Ok(m)
    }

    fn push_version(&self, m: &mut Meta, content: &str, note: Option<String>) -> Result<()> {
        let d = self.dir(&m.slug)?;
        atomic_write(
            &d.join("versions").join(format!("v{}", m.version)),
            content.as_bytes(),
        )?;
        m.versions.push(VersionInfo {
            n: m.version,
            at: now(),
            bytes: content.len(),
            note,
        });
        while m.versions.len() > MAX_VERSIONS {
            let old = m.versions.remove(0);
            let _ = std::fs::remove_file(d.join("versions").join(format!("v{}", old.n)));
        }
        Ok(())
    }

    /// Restore `version` as the live state, recorded as a NEW version tagged `reverted`.
    pub fn revert(&self, slug: &str, version: u32) -> Result<Meta> {
        let _g = self.lock()?;
        let mut m = self.meta(slug)?;
        if !m.versions.iter().any(|v| v.n == version) {
            bail!(
                "`{slug}` has no version {version} (available: {})",
                self.versions_of(&m)
            );
        }
        let d = self.dir(slug)?;
        let content = std::fs::read_to_string(d.join("versions").join(format!("v{version}")))?;
        atomic_write(&d.join("content"), content.as_bytes())?;
        m.version += 1;
        self.push_version(&mut m, &content, Some(format!("reverted to v{version}")))?;
        m.updated = now();
        self.write_meta(&m)?;
        Ok(m)
    }

    pub fn delete(&self, slug: &str) -> Result<()> {
        let _g = self.lock()?;
        let d = self.dir(slug)?;
        if !d.join("meta.json").exists() {
            bail!("no such artifact `{slug}`");
        }
        std::fs::remove_dir_all(&d)?;
        Ok(())
    }

    pub fn set_pinned(&self, slug: &str, pinned: bool) -> Result<Meta> {
        let _g = self.lock()?;
        let mut m = self.meta(slug)?;
        m.pinned = pinned;
        self.write_meta(&m)?;
        Ok(m)
    }

    pub fn list(&self, f: &Filter) -> Result<Vec<Meta>> {
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(&self.root) else {
            return Ok(out);
        };
        let folder_ids: Option<BTreeSet<String>> = match &f.folder {
            Some(p) => Some(self.folder_subtree(&self.resolve_folder(p)?)?),
            None => None,
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !valid_slug(&name) {
                continue;
            }
            let Ok(m) = self.meta(&name) else { continue };
            if f.tag.as_ref().is_some_and(|t| !m.tags.contains(t)) {
                continue;
            }
            if f.kind.as_ref().is_some_and(|k| &m.kind != k) {
                continue;
            }
            if let Some(q) = &f.q {
                let q = q.to_lowercase();
                if !m.name.to_lowercase().contains(&q) && !m.slug.contains(&q) {
                    continue;
                }
            }
            if let Some(ids) = &folder_ids {
                if !m.folder.as_ref().is_some_and(|x| ids.contains(x)) {
                    continue;
                }
            }
            out.push(m);
        }
        out.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then(b.updated.cmp(&a.updated))
                .then(a.slug.cmp(&b.slug))
        });
        Ok(out)
    }

    // ---------- folders ----------

    fn folders_path(&self) -> PathBuf {
        self.root.join("_folders.json")
    }
    pub fn folders(&self) -> Result<Vec<Folder>> {
        match std::fs::read_to_string(self.folders_path()) {
            Ok(s) => Ok(serde_json::from_str(&s).unwrap_or_default()),
            Err(_) => Ok(vec![]),
        }
    }
    fn write_folders(&self, f: &[Folder]) -> Result<()> {
        atomic_write(
            &self.folders_path(),
            serde_json::to_string_pretty(f)?.as_bytes(),
        )
    }
    pub fn folder_path(&self, folders: &[Folder], id: &str) -> String {
        let mut parts = vec![];
        let mut cur = folders.iter().find(|f| f.id == id);
        let mut guard = 0;
        while let Some(f) = cur {
            parts.push(f.name.clone());
            cur = f
                .parent
                .as_ref()
                .and_then(|p| folders.iter().find(|x| &x.id == p));
            guard += 1;
            if guard > 64 {
                break;
            }
        }
        parts.reverse();
        parts.join("/")
    }

    /// Folder id from an id or a `/`-separated path.
    pub fn resolve_folder(&self, r: &str) -> Result<String> {
        let fs = self.folders()?;
        if fs.iter().any(|f| f.id == r) {
            return Ok(r.to_string());
        }
        let mut parent: Option<String> = None;
        for part in r.split('/').filter(|p| !p.is_empty()) {
            let Some(f) = fs.iter().find(|f| f.name == part && f.parent == parent) else {
                bail!("no such folder `{r}`");
            };
            parent = Some(f.id.clone());
        }
        parent.ok_or_else(|| anyhow!("no such folder `{r}`"))
    }

    fn resolve_folder_locked(&self, r: &str, mkdir: bool) -> Result<String> {
        if !mkdir {
            return self.resolve_folder(r);
        }
        let mut fs = self.folders()?;
        if fs.iter().any(|f| f.id == r) {
            return Ok(r.to_string());
        }
        let mut parent: Option<String> = None;
        let mut changed = false;
        for part in r.split('/').filter(|p| !p.is_empty()) {
            let found = fs
                .iter()
                .find(|f| f.name == part && f.parent == parent)
                .map(|f| f.id.clone());
            parent = Some(match found {
                Some(id) => id,
                None => {
                    let id = format!("f{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
                    fs.push(Folder {
                        id: id.clone(),
                        name: part.into(),
                        parent: parent.clone(),
                    });
                    changed = true;
                    id
                }
            });
        }
        let id = parent.ok_or_else(|| anyhow!("empty folder path"))?;
        if changed {
            self.write_folders(&fs)?;
        }
        Ok(id)
    }

    /// `parent` is an id or path; created as needed (mkdir -p) for the new folder's own name.
    pub fn folder_create(&self, name_or_path: &str, parent: Option<&str>) -> Result<Folder> {
        let _g = self.lock()?;
        let full = match parent {
            Some(p) => format!("{}/{}", p.trim_end_matches('/'), name_or_path),
            None => name_or_path.to_string(),
        };
        // Parent may be an id: resolve it to a path first.
        let full = if let Some(p) = parent {
            let fs = self.folders()?;
            if fs.iter().any(|f| f.id == p) {
                format!("{}/{}", self.folder_path(&fs, p), name_or_path)
            } else {
                full
            }
        } else {
            full
        };
        let id = self.resolve_folder_locked(&full, true)?;
        let fs = self.folders()?;
        fs.into_iter()
            .find(|f| f.id == id)
            .ok_or_else(|| anyhow!("folder not created"))
    }

    pub fn folder_rename(&self, r: &str, new_name: &str) -> Result<()> {
        let new_name = new_name.trim();
        if new_name.is_empty() || new_name.contains('/') {
            bail!("folder name must be non-empty and contain no `/`");
        }
        let _g = self.lock()?;
        let id = self.resolve_folder(r)?;
        let mut fs = self.folders()?;
        let parent = fs
            .iter()
            .find(|f| f.id == id)
            .and_then(|f| f.parent.clone());
        if fs
            .iter()
            .any(|f| f.id != id && f.parent == parent && f.name == new_name)
        {
            bail!("a sibling folder named `{new_name}` exists");
        }
        fs.iter_mut().find(|f| f.id == id).unwrap().name = new_name.into();
        self.write_folders(&fs)
    }

    fn folder_subtree(&self, id: &str) -> Result<BTreeSet<String>> {
        let fs = self.folders()?;
        let mut out = BTreeSet::from([id.to_string()]);
        loop {
            let before = out.len();
            for f in &fs {
                if f.parent.as_ref().is_some_and(|p| out.contains(p)) {
                    out.insert(f.id.clone());
                }
            }
            if out.len() == before {
                return Ok(out);
            }
        }
    }

    /// Reparent a folder (`None` = top level); refuses cycles.
    pub fn folder_move(&self, r: &str, new_parent: Option<&str>) -> Result<()> {
        let _g = self.lock()?;
        let id = self.resolve_folder(r)?;
        let np = match new_parent {
            Some(p) if !p.is_empty() => Some(self.resolve_folder(p)?),
            _ => None,
        };
        if let Some(p) = &np {
            if self.folder_subtree(&id)?.contains(p) {
                bail!("cannot move a folder into itself or its own subfolder");
            }
        }
        let mut fs = self.folders()?;
        let name = fs
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.name.clone())
            .unwrap_or_default();
        if fs
            .iter()
            .any(|f| f.id != id && f.parent == np && f.name == name)
        {
            bail!("a sibling folder named `{name}` exists at the destination");
        }
        fs.iter_mut().find(|f| f.id == id).unwrap().parent = np;
        self.write_folders(&fs)
    }

    /// Delete a folder. By default children (folders and artifacts) move up to its parent; with
    /// `delete_contents` the whole subtree and its artifacts go. Returns artifacts deleted.
    pub fn folder_delete(&self, r: &str, delete_contents: bool) -> Result<usize> {
        let id = self.resolve_folder(r)?;
        let _g = self.lock()?;
        let mut fs = self.folders()?;
        let parent = fs
            .iter()
            .find(|f| f.id == id)
            .and_then(|f| f.parent.clone());
        let mut deleted = 0;
        if delete_contents {
            let tree = self.folder_subtree(&id)?;
            for m in self.list(&Filter::default())? {
                if m.folder.as_ref().is_some_and(|f| tree.contains(f)) {
                    std::fs::remove_dir_all(self.dir(&m.slug)?)?;
                    deleted += 1;
                }
            }
            fs.retain(|f| !tree.contains(&f.id));
        } else {
            for f in fs
                .iter_mut()
                .filter(|f| f.parent.as_deref() == Some(id.as_str()))
            {
                f.parent = parent.clone();
            }
            for mut m in self.list(&Filter::default())? {
                if m.folder.as_deref() == Some(id.as_str()) {
                    m.folder = parent.clone();
                    self.write_meta(&m)?;
                }
            }
            fs.retain(|f| f.id != id);
        }
        self.write_folders(&fs)?;
        Ok(deleted)
    }

    /// Count of artifacts that deleting `r` with `delete_contents` would remove.
    pub fn folder_subtree_count(&self, r: &str) -> Result<usize> {
        let tree = self.folder_subtree(&self.resolve_folder(r)?)?;
        Ok(self
            .list(&Filter::default())?
            .iter()
            .filter(|m| m.folder.as_ref().is_some_and(|f| tree.contains(f)))
            .count())
    }

    /// Move an artifact into a folder (id or path) or unfile it (`None`). Metadata only.
    pub fn move_to(&self, slug: &str, folder: Option<&str>) -> Result<Meta> {
        let _g = self.lock()?;
        let mut m = self.meta(slug)?;
        m.folder = match folder {
            Some(f) if !f.is_empty() => Some(self.resolve_folder(f)?),
            _ => None,
        };
        self.write_meta(&m)?;
        Ok(m)
    }

    // ---------- comments ----------

    fn comments_path(&self, slug: &str) -> Result<PathBuf> {
        Ok(self.dir(slug)?.join("comments.json"))
    }
    pub fn comments(&self, slug: &str, exclude_resolved: bool) -> Result<Vec<Comment>> {
        self.meta(slug)?;
        let all: Vec<Comment> = match std::fs::read_to_string(self.comments_path(slug)?) {
            Ok(s) => serde_json::from_str(&s).unwrap_or_default(),
            Err(_) => vec![],
        };
        if !exclude_resolved {
            return Ok(all);
        }
        // root-granular: a resolved root hides its replies too
        let resolved: BTreeSet<String> = all
            .iter()
            .filter(|c| c.parent.is_none() && c.status == CStatus::Resolved)
            .map(|c| c.id.clone())
            .collect();
        Ok(all
            .into_iter()
            .filter(|c| {
                !resolved.contains(&c.id)
                    && !c.parent.as_ref().is_some_and(|p| resolved.contains(p))
            })
            .collect())
    }
    fn write_comments(&self, slug: &str, c: &[Comment]) -> Result<()> {
        atomic_write(
            &self.comments_path(slug)?,
            serde_json::to_string_pretty(c)?.as_bytes(),
        )
    }

    pub fn post_comment(
        &self,
        slug: &str,
        body: &str,
        anchor: Option<&str>,
        is_agent: bool,
    ) -> Result<Comment> {
        self.add_comment(slug, None, body, anchor, is_agent, "local")
    }
    pub fn reply_comment(
        &self,
        slug: &str,
        parent: &str,
        body: &str,
        is_agent: bool,
    ) -> Result<Comment> {
        self.add_comment(slug, Some(parent), body, None, is_agent, "local")
    }
    fn add_comment(
        &self,
        slug: &str,
        parent: Option<&str>,
        body: &str,
        anchor: Option<&str>,
        is_agent: bool,
        origin: &str,
    ) -> Result<Comment> {
        let body = body.trim();
        if body.is_empty() || body.chars().count() > MAX_COMMENT {
            bail!("comment must be 1-{MAX_COMMENT} characters");
        }
        let _g = self.lock()?;
        let mut all = self.comments(slug, false)?;
        if let Some(p) = parent {
            let Some(pc) = all.iter().find(|c| c.id == p) else {
                bail!("no such comment `{p}`")
            };
            if pc.parent.is_some() {
                bail!("reply to the thread's root comment, not to a reply");
            }
        }
        let c = Comment {
            id: format!("c{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
            parent: parent.map(String::from),
            body: body.into(),
            is_agent,
            anchor: anchor.map(String::from),
            status: CStatus::Open,
            origin: origin.into(),
            created: now(),
        };
        all.push(c.clone());
        self.write_comments(slug, &all)?;
        Ok(c)
    }

    /// Agent-reachable: open -> review. (The agent can never resolve.)
    pub fn mark_review(&self, slug: &str, id: &str) -> Result<()> {
        self.set_status(slug, id, CStatus::Review, false)
    }
    /// Human-only: resolve a thread.
    pub fn resolve_comment(&self, slug: &str, id: &str) -> Result<()> {
        self.set_status(slug, id, CStatus::Resolved, true)
    }
    fn set_status(&self, slug: &str, id: &str, st: CStatus, human: bool) -> Result<()> {
        if st == CStatus::Resolved && !human {
            bail!("only a person can resolve a comment thread");
        }
        let _g = self.lock()?;
        let mut all = self.comments(slug, false)?;
        let c = all
            .iter_mut()
            .find(|c| c.id == id)
            .ok_or_else(|| anyhow!("no such comment `{id}`"))?;
        if c.parent.is_some() {
            bail!("status applies to the thread's root comment");
        }
        c.status = st;
        self.write_comments(slug, &all)
    }

    /// Delete a thread (root cascades to replies). Provider-origin comments are refused; the
    /// caller must state a reason (the tool layer audits it).
    pub fn delete_comment(&self, slug: &str, id: &str, reason: &str) -> Result<usize> {
        if reason.trim().is_empty() {
            bail!("a reason is required to delete a comment");
        }
        let _g = self.lock()?;
        let all = self.comments(slug, false)?;
        let c = all
            .iter()
            .find(|c| c.id == id)
            .ok_or_else(|| anyhow!("no such comment `{id}`"))?;
        if c.origin != "local" {
            bail!("comments synced from a provider cannot be deleted here");
        }
        let keep: Vec<Comment> = all
            .iter()
            .filter(|x| x.id != id && x.parent.as_deref() != Some(id))
            .cloned()
            .collect();
        let n = all.len() - keep.len();
        self.write_comments(slug, &keep)?;
        Ok(n)
    }
}

// ---------- diff ----------

/// Line diff of `a` -> `b` with 2 lines of context (`-`, `+`, ` ` prefixes, `@@` hunks).
pub fn diff(a: &str, b: &str) -> String {
    let (x, y): (Vec<&str>, Vec<&str>) = (a.lines().collect(), b.lines().collect());
    let (n, m) = (x.len(), y.len());
    let mut l = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            l[i][j] = if x[i] == y[j] {
                l[i + 1][j + 1] + 1
            } else {
                l[i + 1][j].max(l[i][j + 1])
            };
        }
    }
    let mut ops: Vec<(char, &str)> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if x[i] == y[j] {
            ops.push((' ', x[i]));
            i += 1;
            j += 1;
        } else if l[i + 1][j] >= l[i][j + 1] {
            ops.push(('-', x[i]));
            i += 1;
        } else {
            ops.push(('+', y[j]));
            j += 1;
        }
    }
    ops.extend(x[i..].iter().map(|s| ('-', *s)));
    ops.extend(y[j..].iter().map(|s| ('+', *s)));
    let ctx = 2usize;
    let mut show = vec![false; ops.len()];
    for (k, (c, _)) in ops.iter().enumerate() {
        if *c != ' ' {
            for s in show
                .iter_mut()
                .take((k + ctx + 1).min(ops.len()))
                .skip(k.saturating_sub(ctx))
            {
                *s = true;
            }
        }
    }
    let mut out = String::new();
    let mut gap = false;
    for (k, (c, t)) in ops.iter().enumerate() {
        if show[k] {
            if gap {
                out.push_str("@@\n");
                gap = false;
            }
            out.push_str(&format!("{c} {t}\n"));
        } else {
            gap = !out.is_empty();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st() -> (tempfile::TempDir, ArtifactStore) {
        let d = tempfile::tempdir().unwrap();
        let s = ArtifactStore::new(d.path().join("artifacts"));
        (d, s)
    }
    fn new(name: &str, content: &str) -> NewArtifact {
        NewArtifact {
            name: name.into(),
            content: content.into(),
            ..Default::default()
        }
    }

    #[test]
    fn kind_inference() {
        assert_eq!(infer_kind("x", None, Some("svg")), "svg");
        assert_eq!(infer_kind("<div>", Some("a.md"), None), "markdown");
        assert_eq!(infer_kind("{}", Some("a.json"), None), "json");
        assert_eq!(infer_kind("", Some("a.weird"), None), "text");
        assert_eq!(infer_kind("<table><tr></tr></table>", None, None), "widget");
        assert_eq!(infer_kind("# Title\n<b>x</b>", None, None), "markdown");
        assert_eq!(infer_kind("plain words", None, None), "markdown");
        assert_eq!(infer_kind("<svg/>", None, None), "widget");
        assert_eq!(infer_kind("  ", None, None), "widget");
    }

    #[test]
    fn slugs_and_tags() {
        assert_eq!(slugify("CR Queue!! Report"), "cr-queue-report");
        assert_eq!(slugify("!!!"), "artifact");
        assert!(valid_slug("a-b") && !valid_slug("-a") && !valid_slug("A") && !valid_slug("a\n"));
        assert!(normalize_tag("ops:team.1").is_ok());
        assert!(
            normalize_tag("-x").is_err()
                && normalize_tag("a b").is_err()
                && normalize_tag("").is_err()
        );
    }

    #[test]
    fn create_get_update_versions_revert() {
        let (_d, s) = st();
        let m = s
            .create(NewArtifact {
                tags: vec!["ops".into(), "ops".into()],
                ..new("My Doc", "# v1")
            })
            .unwrap();
        assert_eq!(
            (m.slug.as_str(), m.version, m.kind.as_str(), m.tags.len()),
            ("my-doc", 1, "markdown", 1)
        );
        let m2 = s.create(new("My Doc", "other")).unwrap();
        assert_eq!(m2.slug, "my-doc-2");
        assert!(s
            .create(NewArtifact {
                slug: Some("my-doc".into()),
                ..new("x", "y")
            })
            .is_err());
        let m = s
            .update(
                "my-doc",
                Update {
                    content: Some("# v2".into()),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        assert_eq!(m.version, 2);
        // non-snapshot edit changes live content only
        s.update(
            "my-doc",
            Update {
                content: Some("# live".into()),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(s.get("my-doc", None).unwrap().content, "# live");
        assert_eq!(s.get("my-doc", Some(2)).unwrap().content, "# v2");
        assert!(s
            .get("my-doc", Some(9))
            .unwrap_err()
            .to_string()
            .contains("available: 1, 2"));
        let r = s.revert("my-doc", 1).unwrap();
        assert_eq!(r.version, 3);
        assert_eq!(s.get("my-doc", None).unwrap().content, "# v1");
        assert_eq!(
            r.versions.last().unwrap().note.as_deref(),
            Some("reverted to v1")
        );
        assert_eq!(s.versions("my-doc").unwrap().len(), 3);
        assert!(s.revert("my-doc", 42).is_err());
        // tags
        assert!(s
            .update(
                "my-doc",
                Update {
                    clear_tags: true,
                    tags: Some(vec!["a".into()]),
                    ..Default::default()
                },
                true
            )
            .is_err());
        assert!(s
            .update(
                "my-doc",
                Update {
                    clear_tags: true,
                    ..Default::default()
                },
                true
            )
            .unwrap()
            .tags
            .is_empty());
        s.delete("my-doc").unwrap();
        assert!(s.get("my-doc", None).is_err());
        assert!(s.delete("my-doc").is_err());
    }

    #[test]
    fn version_pruning() {
        let (_d, s) = st();
        s.create(new("p", "0")).unwrap();
        for i in 1..=(MAX_VERSIONS + 5) {
            s.update(
                "p",
                Update {
                    content: Some(i.to_string()),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        }
        let v = s.versions("p").unwrap();
        assert_eq!(v.len(), MAX_VERSIONS);
        assert_eq!(v.last().unwrap().n as usize, MAX_VERSIONS + 6);
        assert!(s.get("p", Some(1)).is_err());
        assert_eq!(
            s.get("p", None).unwrap().content,
            (MAX_VERSIONS + 5).to_string()
        );
    }

    #[test]
    fn validation_errors() {
        let (_d, s) = st();
        assert!(s.create(new("  ", "x")).is_err());
        assert!(s
            .create(NewArtifact {
                kind: Some("bogus".into()),
                ..new("a", "x")
            })
            .is_err());
        assert!(s
            .create(NewArtifact {
                source: Some("bogus".into()),
                ..new("a", "x")
            })
            .is_err());
        assert!(s
            .create(NewArtifact {
                description: "d".repeat(MAX_DESCRIPTION + 1),
                ..new("a", "x")
            })
            .is_err());
        assert!(s.get("../etc", None).is_err());
    }

    #[test]
    fn list_filters_and_pins() {
        let (_d, s) = st();
        s.create(NewArtifact {
            tags: vec!["a".into()],
            ..new("Alpha", "x")
        })
        .unwrap();
        s.create(NewArtifact {
            kind: Some("html".into()),
            ..new("Beta", "<p>")
        })
        .unwrap();
        s.set_pinned("alpha", true).unwrap();
        let all = s.list(&Filter::default()).unwrap();
        assert_eq!(all[0].slug, "alpha");
        assert_eq!(
            s.list(&Filter {
                tag: Some("a".into()),
                ..Default::default()
            })
            .unwrap()
            .len(),
            1
        );
        assert_eq!(
            s.list(&Filter {
                kind: Some("html".into()),
                ..Default::default()
            })
            .unwrap()[0]
                .slug,
            "beta"
        );
        assert_eq!(
            s.list(&Filter {
                q: Some("BET".into()),
                ..Default::default()
            })
            .unwrap()
            .len(),
            1
        );
    }

    #[test]
    fn folders_tree_move_delete() {
        let (_d, s) = st();
        let m = s
            .create(NewArtifact {
                folder: Some("work/reports".into()),
                ..new("r", "x")
            })
            .unwrap();
        let fs = s.folders().unwrap();
        assert_eq!(fs.len(), 2);
        assert_eq!(
            s.folder_path(&fs, m.folder.as_ref().unwrap()),
            "work/reports"
        );
        // mkdir -p reuses existing
        s.create(NewArtifact {
            folder: Some("work/reports".into()),
            ..new("r2", "x")
        })
        .unwrap();
        assert_eq!(s.folders().unwrap().len(), 2);
        assert_eq!(
            s.list(&Filter {
                folder: Some("work".into()),
                ..Default::default()
            })
            .unwrap()
            .len(),
            2
        );
        // cycle guard
        assert!(s.folder_move("work", Some("work/reports")).is_err());
        assert!(s.folder_move("work", Some("work")).is_err());
        s.folder_create("misc", None).unwrap();
        s.folder_move("work/reports", Some("misc")).unwrap();
        assert!(s.resolve_folder("misc/reports").is_ok());
        s.folder_rename("misc/reports", "docs").unwrap();
        assert!(s.resolve_folder("misc/docs").is_ok());
        assert!(s.folder_rename("misc", "work").is_err());
        // safe delete re-parents
        assert_eq!(s.folder_delete("misc", false).unwrap(), 0);
        let moved = s.get("r", None).unwrap().meta;
        assert_eq!(
            s.folder_path(&s.folders().unwrap(), moved.folder.as_ref().unwrap()),
            "docs"
        );
        // subtree delete counts and cascades
        assert_eq!(s.folder_subtree_count("docs").unwrap(), 2);
        assert_eq!(s.folder_delete("docs", true).unwrap(), 2);
        assert!(s.get("r", None).is_err());
        s.move_to("nothing", None).unwrap_err();
    }

    #[test]
    fn move_to_folder_and_unfile() {
        let (_d, s) = st();
        s.create(new("a", "x")).unwrap();
        s.folder_create("f", None).unwrap();
        let m = s.move_to("a", Some("f")).unwrap();
        assert!(m.folder.is_some());
        assert_eq!(m.version, 1, "no version bump");
        assert!(s.move_to("a", None).unwrap().folder.is_none());
        assert!(s.move_to("a", Some("nope")).is_err());
    }

    #[test]
    fn comments_lifecycle_agent_cannot_resolve() {
        let (_d, s) = st();
        s.create(new("a", "text")).unwrap();
        let c = s
            .post_comment("a", "fix this typo", Some("text"), false)
            .unwrap();
        let r = s.reply_comment("a", &c.id, "done", true).unwrap();
        assert!(r.is_agent && r.parent.as_deref() == Some(c.id.as_str()));
        assert!(s.reply_comment("a", &r.id, "nested", true).is_err());
        s.mark_review("a", &c.id).unwrap();
        assert_eq!(s.comments("a", false).unwrap()[0].status, CStatus::Review);
        assert!(s.set_status("a", &c.id, CStatus::Resolved, false).is_err());
        s.resolve_comment("a", &c.id).unwrap();
        assert!(s.comments("a", true).unwrap().is_empty());
        assert_eq!(s.comments("a", false).unwrap().len(), 2);
        // delete needs a reason, cascades replies
        assert!(s.delete_comment("a", &c.id, " ").is_err());
        assert_eq!(s.delete_comment("a", &c.id, "applied typo fix").unwrap(), 2);
        // provider-origin cannot be deleted
        let p = s
            .add_comment("a", None, "from github", None, false, "github")
            .unwrap();
        assert!(s
            .delete_comment("a", &p.id, "x")
            .unwrap_err()
            .to_string()
            .contains("provider"));
        assert!(s.post_comment("a", "", None, true).is_err());
        assert!(s.comments("zzz", false).is_err());
    }

    #[test]
    fn line_diff() {
        let d = diff("a\nb\nc\nd\ne\nf\ng", "a\nb\nX\nd\ne\nf\ng\nh");
        assert!(d.contains("- c\n+ X\n"), "{d}");
        assert!(d.contains("+ h"));
        assert_eq!(diff("same", "same"), "");
        assert!(!diff(
            "1\n2\n3\n4\n5\n6\n7\n8\n9\n10",
            "1\n2\n3\n4\n5\n6\n7\n8\n9\nTEN"
        )
        .contains("@@"));
        let far = diff("A\n1\n2\n3\n4\n5\n6\nB", "a\n1\n2\n3\n4\n5\n6\nb");
        assert!(far.contains("@@"), "{far}");
    }

    #[test]
    fn extra_kinds_and_tag_forms() {
        let d = tempfile::tempdir().unwrap();
        let st = ArtifactStore::new(d.path());
        let mk = |kind: &str, content: &str| {
            st.create(NewArtifact {
                name: format!("a {kind}"),
                content: content.into(),
                kind: Some(kind.into()),
                ..Default::default()
            })
        };
        assert!(mk("canvas", "{\"nodes\":[]}").is_ok());
        assert!(mk("dashboard", "[1]").is_err());
        assert!(mk("webapp", "<html></html>").is_ok());
        assert!(mk("webapp", "plain").is_err());
        let png = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            [0x89, b'P', b'N', b'G', 1, 2, 3],
        );
        assert!(mk("image", &format!("data:image/png;base64,{png}")).is_ok());
        assert!(mk("image", "AAAA").is_err());
        assert!(mk("nope", "x").is_err());
        assert!(normalize_tag("ops").is_ok());
        assert!(normalize_tag("\u{ff4f}\u{ff50}\u{ff53}").is_err());
        assert!(normalize_tag("o\u{200b}ps").is_err());
        assert!(normalize_tag("caf\u{e9}:x.y-z_1").is_ok());
    }
}
