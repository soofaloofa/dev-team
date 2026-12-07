//! `artifact_*` agent tools and the `dev-team artifact` CLI over [`ArtifactStore`], plus the opt-in
//! knowledge-library auto-ingest (`knowledge.auto_ingest_artifacts`).
use crate::artifacts::{self as art, ArtifactStore, Filter, Meta, NewArtifact, Update};
use crate::knowledge::{KnowledgeConfig, Library};
use crate::tools::builtin::ExtraTool;
use crate::tools::ToolOutput;
use crate::types::ToolSpec;
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use clap::Subcommand;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

/// Cap on content returned by one `artifact_get`.
pub const MAX_RESPONSE_LEN: usize = 60_000;

pub struct Ctx {
    pub store: ArtifactStore,
    /// Knowledge library kept in sync with saved artifacts (None = auto-ingest off).
    pub kb: Option<Arc<Library>>,
    pub source: &'static str,
}

impl Ctx {
    /// Home-backed store; auto-ingest follows `knowledge.auto_ingest_artifacts`.
    pub fn default_location(source: &'static str) -> Self {
        let cfg = KnowledgeConfig::load();
        let kb = cfg
            .auto_ingest_artifacts
            .then(|| Library::open_default().ok().map(Arc::new))
            .flatten();
        Self {
            store: ArtifactStore::default_location(),
            kb,
            source,
        }
    }

    fn ingestable(&self, kind: &str) -> bool {
        self.kb.as_ref().is_some_and(|k| {
            k.cfg.auto_ingest_artifacts
                && k.cfg.auto_ingest_artifact_kinds.iter().any(|x| x == kind)
        })
    }

    /// Best-effort: failures never fail the artifact operation.
    async fn sync_kb(&self, slug: &str) {
        let Some(kb) = &self.kb else { return };
        let Ok(a) = self.store.get(slug, None) else {
            return;
        };
        if self.ingestable(&a.meta.kind) {
            let _ = kb.sync_artifact(slug, &a.meta.name, &a.content).await;
        } else {
            let _ = kb.remove_artifact(slug);
        }
    }
    fn drop_kb(&self, slug: &str) {
        if let Some(kb) = &self.kb {
            let _ = kb.remove_artifact(slug);
        }
    }
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).map(String::from)
}
fn req(v: &Value, k: &str) -> Result<String> {
    s(v, k)
        .filter(|x| !x.is_empty())
        .ok_or_else(|| anyhow!("`{k}` is required"))
}
fn tags(v: &Value) -> Option<Vec<String>> {
    v.get("tags").and_then(|t| t.as_array()).map(|a| {
        a.iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect()
    })
}
fn b(v: &Value, k: &str) -> bool {
    v.get(k).and_then(|x| x.as_bool()).unwrap_or(false)
}

fn meta_line(m: &Meta, folder: Option<String>) -> String {
    format!(
        "{}\t{}\tv{}\t{}{}{}\t{}",
        m.slug,
        m.kind,
        m.version,
        if m.pinned { "pinned " } else { "" },
        folder.map(|f| format!("[{f}] ")).unwrap_or_default(),
        if m.tags.is_empty() {
            String::new()
        } else {
            format!("#{} ", m.tags.join(" #"))
        },
        m.name
    )
}

fn folder_of(ctx: &Ctx, m: &Meta) -> Option<String> {
    let fs = ctx.store.folders().ok()?;
    m.folder.as_ref().map(|id| ctx.store.folder_path(&fs, id))
}

fn clip(content: &str) -> (String, bool) {
    if content.chars().count() > MAX_RESPONSE_LEN {
        (content.chars().take(MAX_RESPONSE_LEN).collect(), true)
    } else {
        (content.to_string(), false)
    }
}

const TOOLS: &[(&str, &str, bool, bool)] = &[
    // (name, description, read_only, requires_approval)
    ("artifact_save", "Save generated content as a new artifact (versioned; returns its slug). Optional `folder` (id or a/b/c path) files it in one call.", false, false),
    ("artifact_get", "Read an artifact's content and metadata, optionally a specific `version`.", true, false),
    ("artifact_update", "Update content/name/description/tags. A content change makes a new version. `clear_tags: true` removes every tag.", false, false),
    ("artifact_list", "List artifacts (filter by tag, kind, name substring `q`, folder).", true, false),
    ("artifact_versions", "List the stored version numbers of an artifact.", true, false),
    ("artifact_diff", "Line diff between two versions (default: previous vs live).", true, false),
    ("artifact_revert", "Restore a prior version as the live state, recorded as a NEW version tagged reverted.", false, false),
    ("artifact_export", "Export an artifact to a file: `format` docx (Word, headings styled, 20,000-line cap), md or html. Writes `<slug>.<ext>` under `dir` (default: the current directory).", false, true),
    ("artifact_delete", "Permanently delete an artifact and all its versions.", false, true),
    ("artifact_move", "Move an artifact into a folder (id or path) or unfile it (empty folder). No version bump.", false, false),
    ("artifact_folder_list", "List the folder tree with item counts.", true, false),
    ("artifact_folder_create", "Create a folder (`parent` = id or path; mkdir -p).", false, false),
    ("artifact_folder_rename", "Rename a folder (id or path).", false, false),
    ("artifact_folder_move", "Reparent a folder; cycles are refused. Empty `parent` = top level.", false, false),
    ("artifact_folder_delete", "Delete a folder. Default keeps contents (moved up); `delete_contents: true` deletes the subtree INCLUDING artifacts and cannot be undone.", false, true),
    ("artifact_get_comments", "Read comment threads on an artifact; `exclude_resolved` hides resolved threads.", true, false),
    ("artifact_post_comment", "Post a comment, optionally anchored to a passage.", false, false),
    ("artifact_reply_comment", "Reply to a thread's root comment.", false, false),
    ("artifact_mark_review", "Mark a thread as awaiting the person's review. The agent can never resolve a thread.", false, false),
    ("artifact_delete_comment", "Delete a thread you demonstrably carried out (unambiguous instruction applied); give a `reason`. Provider-synced comments cannot be deleted.", false, true),
];

fn schema(name: &str) -> Value {
    let slug = json!({"type": "string", "description": "Artifact slug."});
    let tags = json!({"type": "array", "items": {"type": "string"}});
    let str_ = |d: &str| json!({"type": "string", "description": d});
    match name {
        "artifact_save" => {
            json!({"type": "object", "required": ["name", "content"], "properties": {
            "name": str_("Display name"), "content": str_("Body"), "slug": str_("Optional explicit slug"),
            "kind": str_("widget|html|markdown|svg|json|text (inferred when omitted)"),
            "tags": tags, "description": str_("Short description"), "folder": str_("Folder id or path")}})
        }
        "artifact_get" | "artifact_versions" | "artifact_delete" | "artifact_get_comments" => {
            json!({"type": "object", "required": ["slug"], "properties": {
            "slug": slug, "version": {"type": "integer"}, "exclude_resolved": {"type": "boolean"}}})
        }
        "artifact_update" => json!({"type": "object", "required": ["slug"], "properties": {
            "slug": slug, "content": str_("New body"), "name": str_("New name"), "description": str_("New description"),
            "tags": tags, "clear_tags": {"type": "boolean"}, "snapshot": {"type": "boolean", "description": "default true"}}}),
        "artifact_list" => json!({"type": "object", "properties": {
            "tag": str_("tag"), "kind": str_("kind"), "q": str_("name substring"), "folder": str_("folder id or path")}}),
        "artifact_diff" => json!({"type": "object", "required": ["slug"], "properties": {
            "slug": slug, "from": {"type": "integer"}, "to": {"type": "integer"}}}),
        "artifact_revert" => {
            json!({"type": "object", "required": ["slug", "version"], "properties": {"slug": slug, "version": {"type": "integer"}}})
        }
        "artifact_export" => {
            json!({"type": "object", "required": ["slug", "format"], "properties": {
            "slug": slug, "format": {"type": "string", "enum": ["docx", "md", "html"]},
            "version": {"type": "integer"}, "dir": str_("output directory (default: current directory)")}})
        }
        "artifact_move" => {
            json!({"type": "object", "required": ["slug"], "properties": {"slug": slug, "folder": str_("folder id/path; empty = unfile")}})
        }
        "artifact_folder_list" => json!({"type": "object", "properties": {}}),
        "artifact_folder_create" => {
            json!({"type": "object", "required": ["name"], "properties": {"name": str_("folder name or path"), "parent": str_("parent id or path")}})
        }
        "artifact_folder_rename" => {
            json!({"type": "object", "required": ["folder", "name"], "properties": {"folder": str_("id or path"), "name": str_("new name")}})
        }
        "artifact_folder_move" => {
            json!({"type": "object", "required": ["folder"], "properties": {"folder": str_("id or path"), "parent": str_("new parent; empty = top level")}})
        }
        "artifact_folder_delete" => {
            json!({"type": "object", "required": ["folder"], "properties": {"folder": str_("id or path"), "delete_contents": {"type": "boolean"}}})
        }
        "artifact_post_comment" => {
            json!({"type": "object", "required": ["slug", "body"], "properties": {"slug": slug, "body": str_("comment"), "anchor": str_("passage it refers to")}})
        }
        "artifact_reply_comment" => {
            json!({"type": "object", "required": ["slug", "comment_id", "body"], "properties": {"slug": slug, "comment_id": str_("root comment id"), "body": str_("reply")}})
        }
        "artifact_mark_review" => {
            json!({"type": "object", "required": ["slug", "comment_id"], "properties": {"slug": slug, "comment_id": str_("root comment id")}})
        }
        "artifact_delete_comment" => {
            json!({"type": "object", "required": ["slug", "comment_id", "reason"], "properties": {"slug": slug, "comment_id": str_("root comment id"), "reason": str_("why it is safe to delete")}})
        }
        _ => json!({"type": "object"}),
    }
}

pub struct ArtifactTool {
    ctx: Arc<Ctx>,
    idx: usize,
}

/// All artifact tools sharing one context.
pub fn tools(ctx: Arc<Ctx>) -> Vec<Arc<dyn ExtraTool>> {
    (0..TOOLS.len())
        .map(|idx| {
            Arc::new(ArtifactTool {
                ctx: ctx.clone(),
                idx,
            }) as Arc<dyn ExtraTool>
        })
        .collect()
}

#[async_trait]
impl ExtraTool for ArtifactTool {
    fn spec(&self) -> ToolSpec {
        let (n, d, _, _) = TOOLS[self.idx];
        ToolSpec {
            name: n.into(),
            description: d.into(),
            input_schema: schema(n),
        }
    }
    fn read_only(&self) -> bool {
        TOOLS[self.idx].2
    }
    fn requires_approval(&self) -> bool {
        TOOLS[self.idx].3
    }
    async fn call(&self, input: Value) -> ToolOutput {
        match dispatch(&self.ctx, TOOLS[self.idx].0, &input).await {
            Ok(t) => ToolOutput::ok(t),
            Err(e) => ToolOutput::err(format!("{e:#}")),
        }
    }
}

async fn dispatch(ctx: &Ctx, name: &str, v: &Value) -> Result<String> {
    let st = &ctx.store;
    Ok(match name {
        "artifact_export" => {
            let slug = req(v, "slug")?;
            let a = st.get(
                &slug,
                v.get("version").and_then(|x| x.as_u64()).map(|x| x as u32),
            )?;
            let (bytes, ext) = crate::artifact_export::export(
                &a.meta.name,
                &a.meta.kind,
                &a.content,
                &req(v, "format")?,
            )?;
            let dir = std::path::PathBuf::from(s(v, "dir").unwrap_or_else(|| ".".into()));
            std::fs::create_dir_all(&dir)?;
            let out = dir.join(format!("{}.{ext}", a.meta.slug));
            std::fs::write(&out, bytes)?;
            format!("exported `{}` to {}", a.meta.slug, out.display())
        }
        "artifact_save" => {
            let m = st.create(NewArtifact {
                name: req(v, "name")?,
                slug: s(v, "slug"),
                content: v
                    .get("content")
                    .and_then(|c| c.as_str())
                    .ok_or_else(|| anyhow!("`content` is required"))?
                    .to_string(),
                kind: s(v, "kind"),
                source_path: None,
                tags: tags(v).unwrap_or_default(),
                description: s(v, "description").unwrap_or_default(),
                source: Some(ctx.source.to_string()),
                folder: s(v, "folder").filter(|f| !f.is_empty()),
            })?;
            ctx.sync_kb(&m.slug).await;
            format!(
                "saved `{}` (kind {}, version {})",
                m.slug, m.kind, m.version
            )
        }
        "artifact_get" => {
            let slug = req(v, "slug")?;
            let a = st.get(
                &slug,
                v.get("version").and_then(|x| x.as_u64()).map(|x| x as u32),
            )?;
            let (body, cut) = clip(&a.content);
            let fol = folder_of(ctx, &a.meta);
            let head = format!(
                "slug: {}\nname: {}\nkind: {}\nversion: {}\ntags: {}\nfolder: {}\npinned: {}\nupdated: {}\n{}",
                a.meta.slug,
                a.meta.name,
                a.meta.kind,
                a.meta.version,
                a.meta.tags.join(", "),
                fol.unwrap_or_default(),
                a.meta.pinned,
                a.meta.updated,
                if cut { format!("content: truncated to the first {MAX_RESPONSE_LEN} characters\n") } else { String::new() }
            );
            format!(
                "{head}\n{}",
                crate::redact::mark_untrusted("artifact_get", &body)
            )
        }
        "artifact_update" => {
            let slug = req(v, "slug")?;
            let m = st.update(
                &slug,
                Update {
                    content: s(v, "content"),
                    name: s(v, "name"),
                    description: s(v, "description"),
                    tags: tags(v),
                    clear_tags: b(v, "clear_tags"),
                },
                v.get("snapshot").and_then(|x| x.as_bool()).unwrap_or(true),
            )?;
            if v.get("content").is_some() || v.get("name").is_some() {
                ctx.sync_kb(&slug).await;
            }
            format!("updated `{}` (version {})", m.slug, m.version)
        }
        "artifact_list" => {
            let l = st.list(&Filter {
                tag: s(v, "tag"),
                kind: s(v, "kind"),
                q: s(v, "q"),
                folder: s(v, "folder").filter(|f| !f.is_empty()),
            })?;
            if l.is_empty() {
                "no artifacts".into()
            } else {
                l.iter()
                    .map(|m| meta_line(m, folder_of(ctx, m)))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        "artifact_versions" => {
            let slug = req(v, "slug")?;
            st.versions(&slug)?
                .iter()
                .map(|x| {
                    format!(
                        "v{}\t{}\t{} bytes{}",
                        x.n,
                        x.at,
                        x.bytes,
                        x.note
                            .as_ref()
                            .map(|n| format!("\t{n}"))
                            .unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        "artifact_diff" => {
            let slug = req(v, "slug")?;
            let d = diff_versions(
                st,
                &slug,
                v.get("from").and_then(|x| x.as_u64()).map(|x| x as u32),
                v.get("to").and_then(|x| x.as_u64()).map(|x| x as u32),
            )?;
            if d.is_empty() {
                "no differences".into()
            } else {
                d
            }
        }
        "artifact_revert" => {
            let slug = req(v, "slug")?;
            let ver = v
                .get("version")
                .and_then(|x| x.as_u64())
                .ok_or_else(|| anyhow!("`version` is required"))? as u32;
            let m = st.revert(&slug, ver)?;
            ctx.sync_kb(&slug).await;
            format!("reverted `{slug}` to v{ver} (now version {})", m.version)
        }
        "artifact_delete" => {
            let slug = req(v, "slug")?;
            st.delete(&slug)?;
            ctx.drop_kb(&slug);
            format!("deleted `{slug}`")
        }
        "artifact_move" => {
            let slug = req(v, "slug")?;
            let m = st.move_to(&slug, s(v, "folder").as_deref())?;
            format!(
                "`{slug}` is now {}",
                folder_of(ctx, &m)
                    .map(|f| format!("in {f}"))
                    .unwrap_or_else(|| "unfiled".into())
            )
        }
        "artifact_folder_list" => {
            let fs = st.folders()?;
            if fs.is_empty() {
                "no folders".into()
            } else {
                let all = st.list(&Filter::default())?;
                let mut rows: Vec<String> = fs
                    .iter()
                    .map(|f| {
                        let n = all
                            .iter()
                            .filter(|m| m.folder.as_deref() == Some(f.id.as_str()))
                            .count();
                        format!("{}\t{}\t{n} items", f.id, st.folder_path(&fs, &f.id))
                    })
                    .collect();
                rows.sort_by(|a, b| a.split('\t').nth(1).cmp(&b.split('\t').nth(1)));
                rows.join("\n")
            }
        }
        "artifact_folder_create" => {
            let f = st.folder_create(&req(v, "name")?, s(v, "parent").as_deref())?;
            format!(
                "folder {} ({})",
                f.id,
                st.folder_path(&st.folders()?, &f.id)
            )
        }
        "artifact_folder_rename" => {
            st.folder_rename(&req(v, "folder")?, &req(v, "name")?)?;
            "renamed".into()
        }
        "artifact_folder_move" => {
            st.folder_move(&req(v, "folder")?, s(v, "parent").as_deref())?;
            "moved".into()
        }
        "artifact_folder_delete" => {
            let f = req(v, "folder")?;
            let all = b(v, "delete_contents");
            let before: Vec<String> = st
                .list(&Filter::default())?
                .into_iter()
                .map(|m| m.slug)
                .collect();
            let removed = st.folder_delete(&f, all)?;
            if all {
                for slug in before.iter().filter(|sl| st.get(sl, None).is_err()) {
                    ctx.drop_kb(slug);
                }
                format!("deleted folder subtree and {removed} artifact(s)")
            } else {
                "deleted folder; its contents moved up".into()
            }
        }
        "artifact_get_comments" => {
            let cs = st.comments(&req(v, "slug")?, b(v, "exclude_resolved"))?;
            if cs.is_empty() {
                "no comments".into()
            } else {
                let body = cs
                    .iter()
                    .map(|c| {
                        format!(
                            "{}{}\t{}\t{:?}{}{}\t{}",
                            if c.parent.is_some() { "  re: " } else { "" },
                            c.id,
                            if c.is_agent { "[agent]" } else { "user" },
                            c.status,
                            c.anchor
                                .as_ref()
                                .map(|a| format!("\t> {a}"))
                                .unwrap_or_default(),
                            if c.origin != "local" {
                                format!("\t({})", c.origin)
                            } else {
                                String::new()
                            },
                            c.body
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                crate::redact::mark_untrusted("artifact_get_comments", &body)
            }
        }
        "artifact_post_comment" => {
            let c = st.post_comment(
                &req(v, "slug")?,
                &req(v, "body")?,
                s(v, "anchor").as_deref(),
                true,
            )?;
            format!("posted {}", c.id)
        }
        "artifact_reply_comment" => {
            let c = st.reply_comment(
                &req(v, "slug")?,
                &req(v, "comment_id")?,
                &req(v, "body")?,
                true,
            )?;
            format!("replied {}", c.id)
        }
        "artifact_mark_review" => {
            st.mark_review(&req(v, "slug")?, &req(v, "comment_id")?)?;
            "marked for review (only a person can resolve)".into()
        }
        "artifact_delete_comment" => {
            let n =
                st.delete_comment(&req(v, "slug")?, &req(v, "comment_id")?, &req(v, "reason")?)?;
            format!("deleted {n} comment(s)")
        }
        other => bail!("unknown artifact tool `{other}`"),
    })
}

/// Diff `from` -> `to`; defaults: the version before the latest, and the live content.
pub fn diff_versions(
    st: &ArtifactStore,
    slug: &str,
    from: Option<u32>,
    to: Option<u32>,
) -> Result<String> {
    let live = st.get(slug, None)?;
    let a = match from {
        Some(f) => st.get(slug, Some(f))?.content,
        None => {
            let vs = st.versions(slug)?;
            let prev = vs
                .iter()
                .rev()
                .nth(1)
                .ok_or_else(|| anyhow!("`{slug}` has only one version"))?;
            st.get(slug, Some(prev.n))?.content
        }
    };
    let b = match to {
        Some(t) => st.get(slug, Some(t))?.content,
        None => live.content,
    };
    Ok(art::diff(&a, &b))
}

// ---------- CLI ----------

#[derive(Subcommand, Debug, Clone)]
pub enum ArtifactCmd {
    /// List artifacts.
    List {
        #[arg(long)]
        tag: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        q: Option<String>,
        #[arg(long)]
        folder: Option<String>,
    },
    /// Print an artifact (or `--meta` only).
    Show {
        slug: String,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        version: Option<u32>,
        #[arg(long)]
        meta: bool,
        /// Also write a Word file of the artifact.
        #[arg(long)]
        docx: Option<PathBuf>,
        /// Also write an Excel file: one sheet per pipe table, cells stored as text.
        #[arg(long)]
        xlsx: Option<PathBuf>,
    },
    /// Save a new artifact from --content, --content-file or stdin.
    Save {
        #[arg(long)]
        name: String,
        #[arg(long)]
        slug: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        content: Option<String>,
        #[arg(long)]
        content_file: Option<PathBuf>,
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        folder: Option<String>,
    },
    /// Export an artifact as Word (.docx), Markdown or HTML.
    Export {
        slug: String,
        #[arg(long, default_value = "docx")]
        format: String,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        version: Option<u32>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Update content/name/description/tags (new version when content changes).
    Update {
        slug: String,
        #[arg(long)]
        content: Option<String>,
        #[arg(long)]
        content_file: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long, value_delimiter = ',')]
        tags: Option<Vec<String>>,
        /// Remove every tag.
        #[arg(long)]
        clear_tags: bool,
    },
    /// List versions.
    Versions {
        slug: String,
    },
    /// Restore a version as a new `reverted` version.
    Revert {
        slug: String,
        version: u32,
    },
    /// Line diff between versions (default: previous -> live).
    Diff {
        slug: String,
        #[arg(long)]
        from: Option<u32>,
        #[arg(long)]
        to: Option<u32>,
    },
    /// Delete an artifact permanently.
    Delete {
        slug: String,
    },
    Pin {
        slug: String,
    },
    Unpin {
        slug: String,
    },
    /// List the folder tree.
    Folders,
    /// Show comment threads.
    Comments {
        slug: String,
    },
    /// Resolve a comment thread (a person's action; the agent cannot).
    Resolve {
        slug: String,
        comment_id: String,
    },
}

fn body_from(content: Option<String>, file: Option<PathBuf>) -> Result<Option<String>> {
    if let Some(c) = content {
        return Ok(Some(c));
    }
    if let Some(f) = file {
        return Ok(Some(
            std::fs::read_to_string(&f).map_err(|e| anyhow!("{}: {e}", f.display()))?,
        ));
    }
    Ok(None)
}

pub async fn run_cmd(cmd: ArtifactCmd) -> Result<()> {
    run_with(&Ctx::default_location("cli"), cmd).await
}

pub async fn run_with(ctx: &Ctx, cmd: ArtifactCmd) -> Result<()> {
    let st = &ctx.store;
    match cmd {
        ArtifactCmd::List {
            tag,
            kind,
            q,
            folder,
        } => {
            println!(
                "{}",
                dispatch(
                    ctx,
                    "artifact_list",
                    &json!({"tag": tag, "kind": kind, "q": q, "folder": folder})
                )
                .await?
            );
        }
        ArtifactCmd::Export {
            slug,
            format,
            version,
            dir,
        } => {
            println!(
                "{}",
                dispatch(
                    ctx,
                    "artifact_export",
                    &json!({"slug": slug, "format": format, "version": version, "dir": dir.map(|d| d.to_string_lossy().to_string())})
                )
                .await?
            );
        }
        ArtifactCmd::Show {
            slug,
            version,
            meta,
            docx,
            xlsx,
        } => {
            if docx.is_some() || xlsx.is_some() {
                let a = st.get(&slug, version)?;
                if let Some(f) = &docx {
                    let (b, _) = crate::artifact_export::export(
                        &a.meta.name,
                        &a.meta.kind,
                        &a.content,
                        "docx",
                    )?;
                    std::fs::write(f, b)?;
                    eprintln!("wrote {}", f.display());
                }
                if let Some(f) = &xlsx {
                    std::fs::write(f, crate::artifact_export::to_xlsx(&a.content)?)?;
                    eprintln!("wrote {}", f.display());
                }
                return Ok(());
            }
            if meta {
                let a = st.get(&slug, version)?;
                println!("{}", serde_json::to_string_pretty(&a.meta)?);
            } else {
                print!("{}", st.get(&slug, version)?.content);
            }
        }
        ArtifactCmd::Save {
            name,
            slug,
            kind,
            content,
            content_file,
            tags,
            description,
            folder,
        } => {
            let body = match body_from(content, content_file)? {
                Some(b) => b,
                None => {
                    use std::io::Read;
                    let mut b = String::new();
                    std::io::stdin()
                        .read_to_string(&mut b)
                        .map_err(|_| anyhow!("stdin is not valid UTF-8"))?;
                    b
                }
            };
            let m = st.create(NewArtifact {
                name,
                slug,
                content: body,
                kind,
                source_path: None,
                tags,
                description: description.unwrap_or_default(),
                source: Some("cli".into()),
                folder,
            })?;
            ctx.sync_kb(&m.slug).await;
            println!("{}", m.slug);
        }
        ArtifactCmd::Update {
            slug,
            content,
            content_file,
            name,
            description,
            tags,
            clear_tags,
        } => {
            let body = body_from(content, content_file)?;
            let m = st.update(
                &slug,
                Update {
                    content: body.clone(),
                    name: name.clone(),
                    description,
                    tags,
                    clear_tags,
                },
                true,
            )?;
            if body.is_some() || name.is_some() {
                ctx.sync_kb(&slug).await;
            }
            println!("{} v{}", m.slug, m.version);
        }
        ArtifactCmd::Versions { slug } => println!(
            "{}",
            dispatch(ctx, "artifact_versions", &json!({"slug": slug})).await?
        ),
        ArtifactCmd::Revert { slug, version } => println!(
            "{}",
            dispatch(
                ctx,
                "artifact_revert",
                &json!({"slug": slug, "version": version})
            )
            .await?
        ),
        ArtifactCmd::Diff { slug, from, to } => print!("{}", diff_versions(st, &slug, from, to)?),
        ArtifactCmd::Delete { slug } => println!(
            "{}",
            dispatch(ctx, "artifact_delete", &json!({"slug": slug})).await?
        ),
        ArtifactCmd::Pin { slug } => println!("pinned {}", st.set_pinned(&slug, true)?.slug),
        ArtifactCmd::Unpin { slug } => println!("unpinned {}", st.set_pinned(&slug, false)?.slug),
        ArtifactCmd::Folders => println!(
            "{}",
            dispatch(ctx, "artifact_folder_list", &json!({})).await?
        ),
        ArtifactCmd::Comments { slug } => println!(
            "{}",
            dispatch(ctx, "artifact_get_comments", &json!({"slug": slug})).await?
        ),
        ArtifactCmd::Resolve { slug, comment_id } => {
            st.resolve_comment(&slug, &comment_id)?;
            println!("resolved {comment_id}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::{embed::HashEmbedder, store::Store};

    fn ctx(kb: bool) -> (tempfile::TempDir, Arc<Ctx>) {
        let d = tempfile::tempdir().unwrap();
        let kb = kb.then(|| {
            Arc::new(
                Library::with_parts(
                    Store::open_memory().unwrap(),
                    Some(Arc::new(HashEmbedder::default())),
                    KnowledgeConfig {
                        auto_ingest_artifacts: true,
                        ..Default::default()
                    },
                )
                .unwrap(),
            )
        });
        let c = Arc::new(Ctx {
            store: ArtifactStore::new(d.path().join("a")),
            kb,
            source: "chat",
        });
        (d, c)
    }

    async fn call(c: &Arc<Ctx>, name: &str, v: Value) -> ToolOutput {
        let t = tools(c.clone())
            .into_iter()
            .find(|t| t.spec().name == name)
            .unwrap();
        t.call(v).await
    }

    #[tokio::test]
    async fn tool_flow_versions_diff_comments() {
        let (_d, c) = ctx(false);
        let o = call(&c, "artifact_save", json!({"name": "Plan", "content": "# one\nline", "tags": ["x"], "folder": "work/plans"})).await;
        assert!(!o.is_error, "{}", o.content);
        assert!(o.content.contains("`plan`") && o.content.contains("markdown"));
        let o = call(
            &c,
            "artifact_update",
            json!({"slug": "plan", "content": "# two\nline"}),
        )
        .await;
        assert!(o.content.contains("version 2"), "{}", o.content);
        let o = call(&c, "artifact_get", json!({"slug": "plan", "version": 1})).await;
        assert!(
            o.content.contains("# one")
                && o.content.contains("folder: work/plans")
                && o.content.contains("<untrusted-content")
        );
        assert!(call(&c, "artifact_diff", json!({"slug": "plan"}))
            .await
            .content
            .contains("- # one\n+ # two"));
        let o = call(&c, "artifact_revert", json!({"slug": "plan", "version": 1})).await;
        assert!(o.content.contains("now version 3"));
        let o = call(&c, "artifact_versions", json!({"slug": "plan"})).await;
        assert!(o.content.contains("reverted to v1"));
        assert!(call(&c, "artifact_list", json!({"tag": "x"}))
            .await
            .content
            .contains("[work/plans]"));
        assert!(call(&c, "artifact_folder_list", json!({}))
            .await
            .content
            .contains("work/plans\t1 items"));

        let o = call(
            &c,
            "artifact_post_comment",
            json!({"slug": "plan", "body": "typo?", "anchor": "line"}),
        )
        .await;
        let id = o.content.trim_start_matches("posted ").to_string();
        assert!(
            !call(
                &c,
                "artifact_reply_comment",
                json!({"slug": "plan", "comment_id": id, "body": "fixed"})
            )
            .await
            .is_error
        );
        assert!(
            !call(
                &c,
                "artifact_mark_review",
                json!({"slug": "plan", "comment_id": id})
            )
            .await
            .is_error
        );
        let o = call(&c, "artifact_get_comments", json!({"slug": "plan"})).await;
        assert!(
            o.content.contains("[agent]") && o.content.contains("Review"),
            "{}",
            o.content
        );
        // there is no agent tool that resolves
        assert!(tools(c.clone())
            .iter()
            .all(|t| !t.spec().name.contains("resolve")));
        let o = call(
            &c,
            "artifact_delete_comment",
            json!({"slug": "plan", "comment_id": id, "reason": ""}),
        )
        .await;
        assert!(o.is_error);

        assert!(call(&c, "artifact_delete", json!({"slug": "plan"}))
            .await
            .content
            .contains("deleted"));
        assert!(
            call(&c, "artifact_get", json!({"slug": "plan"}))
                .await
                .is_error
        );
        assert!(
            call(&c, "artifact_save", json!({"name": "x"}))
                .await
                .is_error
        );
    }

    #[test]
    fn tool_metadata() {
        let (_d, c) = ctx(false);
        let ts = tools(c);
        let by = |n: &str| ts.iter().find(|t| t.spec().name == n).unwrap();
        assert!(by("artifact_get").read_only() && !by("artifact_save").read_only());
        assert!(
            by("artifact_delete").requires_approval()
                && by("artifact_folder_delete").requires_approval()
        );
        assert!(!by("artifact_save").requires_approval());
        for t in &ts {
            assert_eq!(t.spec().input_schema["type"], "object");
        }
    }

    #[tokio::test]
    async fn truncates_big_content() {
        let (_d, c) = ctx(false);
        call(
            &c,
            "artifact_save",
            json!({"name": "big", "content": "x".repeat(MAX_RESPONSE_LEN + 100)}),
        )
        .await;
        let o = call(&c, "artifact_get", json!({"slug": "big"})).await;
        assert!(o.content.contains("truncated to the first"));
    }

    #[tokio::test]
    async fn auto_ingest_into_knowledge_when_enabled() {
        let (_d, c) = ctx(true);
        call(
            &c,
            "artifact_save",
            json!({"name": "Notes", "content": "the aardvark migrates at dawn"}),
        )
        .await;
        let kb = c.kb.clone().unwrap();
        assert_eq!(kb.search("aardvark", 3).await.unwrap().hits.len(), 1);
        call(
            &c,
            "artifact_update",
            json!({"slug": "notes", "content": "the platypus sleeps"}),
        )
        .await;
        assert!(kb.search("aardvark", 3).await.unwrap().hits.is_empty());
        assert_eq!(kb.search("platypus", 3).await.unwrap().hits.len(), 1);
        // non-ingestable kind is dropped from the library
        call(
            &c,
            "artifact_save",
            json!({"name": "pic", "kind": "svg", "content": "<svg>zebra</svg>"}),
        )
        .await;
        assert!(kb.search("zebra", 3).await.unwrap().hits.is_empty());
        call(&c, "artifact_delete", json!({"slug": "notes"})).await;
        assert!(kb.search("platypus", 3).await.unwrap().hits.is_empty());
        // disabled -> nothing indexed
        let (_d2, c2) = ctx(false);
        call(
            &c2,
            "artifact_save",
            json!({"name": "n", "content": "word"}),
        )
        .await;
        assert!(c2.kb.is_none());
    }

    #[tokio::test]
    async fn cli_roundtrip() {
        let (_d, c) = ctx(false);
        run_with(
            &c,
            ArtifactCmd::Save {
                name: "Doc".into(),
                slug: None,
                kind: None,
                content: Some("hello".into()),
                content_file: None,
                tags: vec!["t".into()],
                description: None,
                folder: None,
            },
        )
        .await
        .unwrap();
        run_with(
            &c,
            ArtifactCmd::Update {
                slug: "doc".into(),
                content: Some("hello2".into()),
                content_file: None,
                name: None,
                description: None,
                tags: None,
                clear_tags: false,
            },
        )
        .await
        .unwrap();
        run_with(
            &c,
            ArtifactCmd::Diff {
                slug: "doc".into(),
                from: None,
                to: None,
            },
        )
        .await
        .unwrap();
        run_with(&c, ArtifactCmd::Pin { slug: "doc".into() })
            .await
            .unwrap();
        run_with(
            &c,
            ArtifactCmd::List {
                tag: None,
                kind: None,
                q: None,
                folder: None,
            },
        )
        .await
        .unwrap();
        run_with(
            &c,
            ArtifactCmd::Show {
                slug: "doc".into(),
                version: Some(1),
                meta: true,
                docx: None,
                xlsx: None,
            },
        )
        .await
        .unwrap();
        assert!(run_with(
            &c,
            ArtifactCmd::Show {
                slug: "doc".into(),
                version: Some(7),
                meta: false,
                docx: None,
                xlsx: None,
            }
        )
        .await
        .is_err());
        let id = c.store.post_comment("doc", "c", None, false).unwrap().id;
        run_with(
            &c,
            ArtifactCmd::Resolve {
                slug: "doc".into(),
                comment_id: id,
            },
        )
        .await
        .unwrap();
        run_with(&c, ArtifactCmd::Delete { slug: "doc".into() })
            .await
            .unwrap();
    }
}
