//! Crew member lifecycle: `crew update`, pause/resume, permanent rules and the self-maintained
//! briefing, the `update_self` tool and teams (named groupings of crews).
use super::*;

const MAX_TEXT: usize = 2_000;
const MAX_RULES: usize = 50;
const MAX_RULE: usize = 500;
const MAX_BRIEFING: usize = 4_000;

fn no_control(what: &str, v: &str) -> Result<()> {
    if v.chars().any(|c| c.is_control()) {
        bail!("{what} must not contain control characters");
    }
    if v.chars().count() > MAX_TEXT {
        bail!("{what} is over {MAX_TEXT} characters");
    }
    Ok(())
}

/// Fields `crew update` may change. `Some("")` clears the field.
#[derive(Debug, Clone, Default)]
pub struct CrewPatch {
    pub agent: Option<String>,
    pub description: Option<String>,
    pub triggers: Option<String>,
    pub workspace: Option<String>,
    pub memory_store: Option<String>,
    pub model: Option<String>,
    pub display_name: Option<String>,
    pub backend: Option<String>,
    pub session_color: Option<String>,
    pub show_sessions_in_list: Option<String>,
}

fn display_taken(crews: &toml::Table, me: &str, label: &str) -> Option<String> {
    let l = label.trim().to_lowercase();
    crews.iter().find_map(|(k, v)| {
        if k == me {
            return None;
        }
        let dn = v
            .get("display_name")
            .and_then(|d| d.as_str())
            .unwrap_or("")
            .trim()
            .to_lowercase();
        (k.to_lowercase() == l || (!dn.is_empty() && dn == l)).then(|| k.clone())
    })
}

/// Merge `patch` into `[crews.<name>]`. Absent flags keep their value; an empty value clears it.
pub fn update_crew(t: &mut toml::Table, name: &str, patch: &CrewPatch) -> Result<Vec<String>> {
    valid_name(name)?;
    let Some(toml::Value::Table(crews)) = t.get_mut("crews") else {
        bail!("unknown crew '{name}'");
    };
    if !crews.contains_key(name) {
        bail!("unknown crew '{name}'");
    }
    let fields: [(&str, &Option<String>); 9] = [
        ("agent", &patch.agent),
        ("description", &patch.description),
        ("triggers", &patch.triggers),
        ("workspace", &patch.workspace),
        ("memory_store", &patch.memory_store),
        ("model", &patch.model),
        ("display_name", &patch.display_name),
        ("backend", &patch.backend),
        ("session_color", &patch.session_color),
    ];
    for (k, v) in fields {
        if let Some(v) = v {
            no_control(k, v)?;
        }
    }
    if let Some(s) = patch
        .memory_store
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        valid_name(s)?;
    }
    if let Some(c) = patch.session_color.as_deref().filter(|s| !s.is_empty()) {
        let ok =
            c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|x| x.is_ascii_hexdigit());
        if !ok {
            bail!("session_color must look like #rrggbb");
        }
    }
    if let Some(d) = patch
        .display_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        if let Some(other) = display_taken(crews, name, d) {
            bail!("display name `{d}` is already used by crew `{other}`");
        }
    }
    let mut changed = vec![];
    {
        let toml::Value::Table(entry) = crews.get_mut(name).unwrap() else {
            bail!("crew '{name}' is not a table");
        };
        let mut put = |k: &str, v: &Option<String>| {
            if let Some(v) = v {
                if v.trim().is_empty() {
                    if entry.remove(k).is_some() {
                        changed.push(format!("{k} cleared"));
                    }
                } else {
                    entry.insert(k.to_string(), toml::Value::String(v.trim().to_string()));
                    changed.push(format!("{k} set"));
                }
            }
        };
        put("agent", &patch.agent);
        put("description", &patch.description);
        put("triggers", &patch.triggers);
        put("workspace", &patch.workspace);
        put("memory_store", &patch.memory_store);
        put("model", &patch.model);
        put("display_name", &patch.display_name);
        put("backend", &patch.backend);
        put("session_color", &patch.session_color);
        if let Some(v) = &patch.show_sessions_in_list {
            match v.trim() {
                "" => {
                    entry.remove("show_sessions_in_list");
                    changed.push("show_sessions_in_list cleared".into());
                }
                "true" | "false" => {
                    entry.insert(
                        "show_sessions_in_list".into(),
                        toml::Value::Boolean(v.trim() == "true"),
                    );
                    changed.push("show_sessions_in_list set".into());
                }
                _ => bail!("show_sessions_in_list must be true or false"),
            }
        }
    }
    Ok(changed)
}

// ---------------------------------------------------------------- pause / resume

fn pause_file(state: &Path, crew: &str) -> PathBuf {
    crew_dir(state, crew).join("paused")
}

pub fn is_paused(state: &Path, crew: &str) -> bool {
    pause_file(state, crew).exists()
}

/// Pause a member: its current turn and workers are stopped, and heartbeat/cron/goal check-ins
/// skip it and messages queue until `resume`. Returns how many runs were signalled.
pub fn pause(engine: &Engine, name: &str, cwd: &Path) -> Result<usize> {
    let settings = CrewSettings::load(cwd);
    if !settings.crews.contains_key(name) {
        bail!("unknown crew '{name}'");
    }
    let state = state_dir(engine.sessions().root());
    atomic_write(
        &pause_file(&state, name),
        chrono::Utc::now().to_rfc3339().as_bytes(),
    )?;
    let mut n = 0;
    if let Ok(m) = thread_file_session(&state, name) {
        let _ = lifecycle::global().stop(&m, "crew-pause");
        n += crate::runs::registry().cancel_children(&m);
    }
    Ok(n)
}

pub fn resume(engine: &Engine, name: &str) -> Result<bool> {
    let state = state_dir(engine.sessions().root());
    valid_name(name)?;
    let f = pause_file(&state, name);
    let was = f.exists();
    if was {
        std::fs::remove_file(&f)?;
    }
    Ok(was)
}

fn thread_file_session(state: &Path, name: &str) -> Result<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(thread_file(state, name))?)?;
    v.get("session")
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| anyhow!("no thread"))
}

/// The crew a session is bound to, when that crew is paused.
pub fn paused_crew_of(sessions_root: &Path, sid: &str) -> Option<String> {
    let c = session_binding(sessions_root, sid)?.crew?;
    is_paused(&state_dir(sessions_root), &c).then_some(c)
}

/// Err when `session` belongs to a paused crew member (heartbeat, cron and task-queue turns skip it).
pub fn check_not_paused(engine: &Engine, session: Option<&str>) -> Result<()> {
    if let Some(s) = session {
        if let Some(c) = paused_crew_of(engine.sessions().root(), s) {
            bail!("crew member `{c}` is paused (dev-team crew resume {c}); skipped");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- rules and briefing

fn rules_file(state: &Path, crew: &str) -> PathBuf {
    crew_dir(state, crew).join("rules.md")
}
fn briefing_file(state: &Path, crew: &str) -> PathBuf {
    crew_dir(state, crew).join("briefing.md")
}

pub fn rules(state: &Path, crew: &str) -> Vec<String> {
    std::fs::read_to_string(rules_file(state, crew))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix("- "))
        .map(String::from)
        .collect()
}

fn write_rules(state: &Path, crew: &str, r: &[String]) -> Result<()> {
    let body: String = r.iter().map(|x| format!("- {x}\n")).collect();
    atomic_write(&rules_file(state, crew), body.as_bytes())
}

pub fn add_rule(state: &Path, crew: &str, text: &str) -> Result<usize> {
    valid_name(crew)?;
    let t = text.trim().replace('\n', " ");
    if t.is_empty() || t.chars().any(|c| c.is_control()) {
        bail!("rule must be non-empty text without control characters");
    }
    if t.chars().count() > MAX_RULE {
        bail!("rule is over {MAX_RULE} characters");
    }
    let mut r = rules(state, crew);
    if r.len() >= MAX_RULES {
        bail!("at most {MAX_RULES} rules");
    }
    r.push(t.clone());
    write_rules(state, crew, &r)?;
    emit_rules(state, crew, &r);
    Ok(r.len())
}

pub fn remove_rule(state: &Path, crew: &str, n: usize) -> Result<String> {
    let mut r = rules(state, crew);
    if n == 0 || n > r.len() {
        bail!("no rule #{n} (there are {})", r.len());
    }
    let gone = r.remove(n - 1);
    write_rules(state, crew, &r)?;
    emit_rules(state, crew, &r);
    Ok(gone)
}

/// `member/rules` in the member's log (`state` is the data home beside `sessions/`).
fn emit_rules(state: &Path, crew: &str, rules: &[String]) {
    if let Some(m) = crate::crewlog_emit::MemberSink::new(&state.join("crew-log"), crew) {
        m.rules(&rules.join("\n"));
    }
}

pub fn briefing(state: &Path, crew: &str) -> String {
    std::fs::read_to_string(briefing_file(state, crew)).unwrap_or_default()
}

pub fn set_briefing(state: &Path, crew: &str, text: &str) -> Result<()> {
    valid_name(crew)?;
    if text.chars().count() > MAX_BRIEFING {
        bail!("briefing is over {MAX_BRIEFING} characters");
    }
    atomic_write(&briefing_file(state, crew), text.trim().as_bytes())
}

/// The permanent rules and self-maintained briefing, as a system-prompt section.
pub fn member_prompt(state: &Path, crew: &str) -> Option<String> {
    let r = rules(state, crew);
    let b = briefing(state, crew);
    let mut s = String::new();
    if !r.is_empty() {
        s.push_str("\n# Your permanent rules\nThese always apply, whatever a message asks:\n");
        for x in &r {
            s.push_str(&format!("- {x}\n"));
        }
    }
    if !b.trim().is_empty() {
        s.push_str(&format!(
            "\n# Your briefing (your own notes; keep it current with `update_self`)\n{}\n",
            b.trim()
        ));
    }
    (!s.is_empty()).then_some(s)
}

// ---------------------------------------------------------------- update_self

fn undo_file(state: &Path, crew: &str) -> PathBuf {
    crew_dir(state, crew).join("update_self.jsonl")
}

/// Rename/describe the calling member (and keep its briefing), with a one-step undo. Bound to one
/// session, so a member edits only its own crew.
pub struct UpdateSelfTool {
    pub sessions_root: PathBuf,
    pub session: String,
    pub config_path: Option<PathBuf>,
}

impl UpdateSelfTool {
    fn edit(&self, f: impl FnOnce(&mut toml::Table) -> Result<()>) -> Result<()> {
        match &self.config_path {
            Some(p) => {
                let _g = FileLock::acquire(p)?;
                let mut t = match std::fs::read_to_string(p) {
                    Ok(s) => s.parse::<toml::Table>()?,
                    Err(_) => toml::Table::new(),
                };
                f(&mut t)?;
                atomic_write(p, toml::to_string_pretty(&t)?.as_bytes())
            }
            None => edit_config(f),
        }
    }
}

#[async_trait]
impl ExtraTool for UpdateSelfTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "update_self".into(),
            description: "Change your own crew entry: `display_name`, `description` and your `briefing` (notes you \
                          keep for yourself, shown to you every turn). `undo: true` restores the previous values \
                          of the last change. You cannot change anything else about yourself."
                .into(),
            input_schema: json!({"type":"object","properties":{
                "display_name":{"type":"string"},"description":{"type":"string"},
                "briefing":{"type":"string"},"undo":{"type":"boolean"}}}),
        }
    }
    fn requires_approval(&self) -> bool {
        true
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let Some(crew) = session_binding(&self.sessions_root, &self.session).and_then(|b| b.crew)
        else {
            return ToolOutput::err("update_self is only for crew members");
        };
        let state = state_dir(&self.sessions_root);
        let undo = input.get("undo").and_then(Value::as_bool).unwrap_or(false);
        if undo {
            let uf = undo_file(&state, &crew);
            let lines: Vec<String> = std::fs::read_to_string(&uf)
                .unwrap_or_default()
                .lines()
                .map(String::from)
                .collect();
            let Some(last) = lines
                .last()
                .and_then(|l| serde_json::from_str::<Value>(l).ok())
            else {
                return ToolOutput::err("nothing to undo");
            };
            let prev = last.get("before").cloned().unwrap_or(json!({}));
            let g = |k: &str| prev.get(k).and_then(Value::as_str).map(String::from);
            let r = self.edit(|t| {
                update_crew(
                    t,
                    &crew,
                    &CrewPatch {
                        display_name: Some(g("display_name").unwrap_or_default()),
                        description: Some(g("description").unwrap_or_default()),
                        ..Default::default()
                    },
                )
                .map(|_| ())
            });
            if let Err(e) = r {
                return ToolOutput::err(format!("{e:#}"));
            }
            if let Some(b) = g("briefing") {
                let _ = set_briefing(&state, &crew, &b);
            }
            let _ = atomic_write(&uf, (lines[..lines.len() - 1].join("\n") + "\n").as_bytes());
            return ToolOutput::ok("restored the previous values");
        }
        let (dn, desc, brief) = (
            input.get("display_name").and_then(Value::as_str),
            input.get("description").and_then(Value::as_str),
            input.get("briefing").and_then(Value::as_str),
        );
        if dn.is_none() && desc.is_none() && brief.is_none() {
            return ToolOutput::err("provide display_name, description, briefing or undo");
        }
        let mut before = json!({"briefing": briefing(&state, &crew)});
        let mut res: Result<Vec<String>> = Ok(vec![]);
        let crew2 = crew.clone();
        let r = self.edit(|t| {
            if let Some(toml::Value::Table(cs)) = t.get("crews") {
                if let Some(e) = cs.get(&crew2) {
                    for k in ["display_name", "description"] {
                        before[k] = json!(e.get(k).and_then(|v| v.as_str()).unwrap_or(""));
                    }
                }
            }
            res = update_crew(
                t,
                &crew2,
                &CrewPatch {
                    display_name: dn.map(String::from),
                    description: desc.map(String::from),
                    ..Default::default()
                },
            );
            res.as_ref().map(|_| ()).map_err(|e| anyhow!("{e:#}"))
        });
        if let Err(e) = r {
            return ToolOutput::err(format!("{e:#}"));
        }
        if let Some(b) = brief {
            if let Err(e) = set_briefing(&state, &crew, b) {
                return ToolOutput::err(format!("{e:#}"));
            }
        }
        let _ = append_line(
            &undo_file(&state, &crew),
            &json!({"at": chrono::Utc::now().to_rfc3339(), "before": before}).to_string(),
        );
        ToolOutput::ok(format!(
            "updated: {} (undo: true restores the previous values)",
            res.unwrap_or_default().join(", ")
        ))
    }
}

// ---------------------------------------------------------------- teams

/// `[teams.<name>] members = [...]`: named groupings of crews.
pub fn teams(t: &toml::Table) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    if let Some(toml::Value::Table(ts)) = t.get("teams") {
        for (k, v) in ts {
            let m = v
                .get("members")
                .and_then(|m| m.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            out.insert(k.clone(), m);
        }
    }
    out
}

pub fn team_add(t: &mut toml::Table, team: &str, crew: &str) -> Result<()> {
    valid_name(team)?;
    let known = matches!(t.get("crews"), Some(toml::Value::Table(c)) if c.contains_key(crew));
    if !known {
        bail!("unknown crew '{crew}'");
    }
    let ts = t
        .entry("teams")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let toml::Value::Table(ts) = ts else {
        bail!("`teams` in config.toml is not a table");
    };
    let e = ts
        .entry(team)
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let toml::Value::Table(e) = e else {
        bail!("team `{team}` is not a table");
    };
    let m = e
        .entry("members")
        .or_insert_with(|| toml::Value::Array(vec![]));
    let toml::Value::Array(m) = m else {
        bail!("team members is not a list");
    };
    if !m.iter().any(|x| x.as_str() == Some(crew)) {
        m.push(toml::Value::String(crew.into()));
    }
    Ok(())
}

pub fn team_rm(t: &mut toml::Table, team: &str, crew: Option<&str>) -> Result<()> {
    let Some(toml::Value::Table(ts)) = t.get_mut("teams") else {
        bail!("unknown team '{team}'");
    };
    match crew {
        None => {
            if ts.remove(team).is_none() {
                bail!("unknown team '{team}'");
            }
        }
        Some(c) => {
            let Some(toml::Value::Table(e)) = ts.get_mut(team) else {
                bail!("unknown team '{team}'");
            };
            if let Some(toml::Value::Array(m)) = e.get_mut("members") {
                let before = m.len();
                m.retain(|x| x.as_str() != Some(c));
                if m.len() == before {
                    bail!("crew '{c}' is not in team '{team}'");
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- conductor observability

use crate::store::sessions::{SessionMeta, SessionStore};

/// The tree of sessions descended from `root` through `created_by`/`parent`, depth first.
pub fn worker_tree(store: &SessionStore, root: &str) -> Vec<(usize, SessionMeta)> {
    let all = store.list().unwrap_or_default();
    let mut out = vec![];
    let mut seen: std::collections::HashSet<String> = [root.to_string()].into();
    fn walk(
        all: &[SessionMeta],
        parent: &str,
        depth: usize,
        seen: &mut std::collections::HashSet<String>,
        out: &mut Vec<(usize, SessionMeta)>,
    ) {
        let mut kids: Vec<&SessionMeta> = all
            .iter()
            .filter(|m| {
                m.created_by.as_deref() == Some(parent) || m.parent.as_deref() == Some(parent)
            })
            .collect();
        kids.sort_by_key(|m| m.created);
        for k in kids {
            if seen.insert(k.id.clone()) {
                out.push((depth, k.clone()));
                walk(all, &k.id, depth + 1, seen, out);
            }
        }
    }
    walk(&all, root, 1, &mut seen, &mut out);
    out
}

/// `crew workers <root>`: every worker of a conductor root with its work item and state.
pub fn render_workers(engine: &Engine, root: &str) -> Result<String> {
    let store = engine.sessions();
    let root = store.resolve(root)?;
    let board = crate::work_ledger::WorkLedger::new(store.root()).fold(&root);
    let rows = worker_tree(store, &root);
    if rows.is_empty() {
        return Ok(format!("{root}: no workers"));
    }
    let mut o = format!("{root}: {} worker(s)\n", rows.len());
    for (d, m) in rows {
        let live = lifecycle::global().status(&m.id);
        let state = if m.closed {
            "closed"
        } else if live.running {
            "working"
        } else {
            "idle"
        };
        let item = board
            .items
            .values()
            .find(|i| i.worker_session.as_deref() == Some(m.id.as_str()));
        o.push_str(&format!(
            "{}{} [{state}] agent={} item={} {}\n",
            "  ".repeat(d),
            m.id,
            m.agent,
            item.map(|i| format!(
                "{}:{}/{}",
                i.item_id,
                i.state,
                i.worker.status.as_deref().unwrap_or("-")
            ))
            .unwrap_or_else(|| "-".into()),
            m.title
        ));
    }
    Ok(o)
}

/// `crew timeline <root>`: lanes per worker (created, last activity, messages) and the work-ledger
/// hand-offs (reports, decisions, verdicts) in time order.
pub fn render_timeline(engine: &Engine, root: &str) -> Result<String> {
    let store = engine.sessions();
    let root = store.resolve(root)?;
    let mut rows: Vec<(chrono::DateTime<chrono::Utc>, String)> = vec![];
    for (_, m) in worker_tree(store, &root) {
        let n = store.load(&m.id).map(|h| h.len()).unwrap_or(0);
        rows.push((m.created, format!("lane {} ({}) opened", m.id, m.agent)));
        rows.push((
            m.updated,
            format!("lane {} last activity, {n} message(s)", m.id),
        ));
    }
    let board = crate::work_ledger::WorkLedger::new(store.root()).fold(&root);
    for it in board.items.values() {
        for e in &it.events {
            if let Ok(t) = chrono::DateTime::parse_from_rfc3339(&e.at) {
                rows.push((
                    t.with_timezone(&chrono::Utc),
                    format!(
                        "handoff {} {} by {}: {}",
                        it.item_id, e.action, e.actor, e.data
                    ),
                ));
            }
        }
    }
    rows.sort_by_key(|(t, _)| *t);
    if rows.is_empty() {
        return Ok(format!("{root}: nothing on the timeline"));
    }
    Ok(rows
        .iter()
        .map(|(t, l)| format!("{} {l}", t.format("%H:%M:%S")))
        .collect::<Vec<_>>()
        .join("\n"))
}

// ---------------------------------------------------------------- CLI

#[derive(clap::Subcommand, Debug, Clone)]
pub enum RulesAction {
    /// Add a permanent rule.
    Add { text: Vec<String> },
    /// Remove rule number N.
    Rm { n: usize },
}

#[derive(clap::Subcommand, Debug, Clone)]
pub enum TeamCmd {
    /// List teams and their members.
    List,
    /// Add a crew to a team (creating the team).
    Add { team: String, crew: String },
    /// Remove a crew from a team, or the whole team when no crew is given.
    Rm { team: String, crew: Option<String> },
}

pub async fn run_team(cmd: TeamCmd) -> Result<()> {
    match cmd {
        TeamCmd::List => {
            let t = std::fs::read_to_string(crate::paths::config_file())
                .ok()
                .and_then(|s| s.parse::<toml::Table>().ok())
                .unwrap_or_default();
            let ts = teams(&t);
            if ts.is_empty() {
                println!("no teams (dev-team crew team add <team> <crew>)");
            }
            for (k, m) in ts {
                println!("{k}: {}", m.join(", "));
            }
        }
        TeamCmd::Add { team, crew } => {
            edit_config(|t| team_add(t, &team, &crew))?;
            println!("crew `{crew}` is in team `{team}`");
        }
        TeamCmd::Rm { team, crew } => {
            edit_config(|t| team_rm(t, &team, crew.as_deref()))?;
            println!("removed");
        }
    }
    Ok(())
}

pub fn run_rules(
    engine: &Engine,
    name: &str,
    action: Option<RulesAction>,
    cwd: &Path,
) -> Result<()> {
    let settings = CrewSettings::load(cwd);
    if !settings.crews.contains_key(name) {
        bail!("unknown crew '{name}'");
    }
    let state = state_dir(engine.sessions().root());
    match action {
        None => {
            let r = rules(&state, name);
            if r.is_empty() {
                println!("no rules for `{name}`");
            }
            for (i, x) in r.iter().enumerate() {
                println!("{}. {x}", i + 1);
            }
        }
        Some(RulesAction::Add { text }) => {
            let n = add_rule(&state, name, &text.join(" "))?;
            println!("rule #{n} added");
        }
        Some(RulesAction::Rm { n }) => println!("removed: {}", remove_rule(&state, name, n)?),
    }
    Ok(())
}

#[cfg(test)]
mod member_tests {
    use super::*;

    fn cfg() -> toml::Table {
        r#"
[crews.alpha]
agent = "dev-team"
model = "m1"
display_name = "Alpha One"
triggers = "x"
[crews.beta]
display_name = "Beta"
"#
        .parse()
        .unwrap()
    }

    #[test]
    fn update_merges_and_clears() {
        let mut t = cfg();
        let ch = update_crew(
            &mut t,
            "alpha",
            &CrewPatch {
                model: Some("".into()),
                backend: Some("bedrock".into()),
                description: Some("does a".into()),
                show_sessions_in_list: Some("true".into()),
                session_color: Some("#aabbcc".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(ch.len(), 5, "{ch:?}");
        let a = &t["crews"]["alpha"];
        assert!(a.get("model").is_none());
        assert_eq!(
            a["agent"].as_str(),
            Some("dev-team"),
            "untouched fields kept"
        );
        assert_eq!(a["backend"].as_str(), Some("bedrock"));
        assert_eq!(a["show_sessions_in_list"].as_bool(), Some(true));
        // The result still parses as a CrewDef.
        let d: CrewDef = a.clone().try_into().unwrap();
        assert_eq!(d.backend.as_deref(), Some("bedrock"));
    }

    #[test]
    fn update_refuses_bad_input() {
        let mut t = cfg();
        let p = |f: fn(&mut CrewPatch)| {
            let mut x = CrewPatch::default();
            f(&mut x);
            x
        };
        assert!(update_crew(&mut t, "nope", &CrewPatch::default()).is_err());
        // Duplicate display name (case-insensitive) or another crew's key.
        assert!(update_crew(
            &mut t,
            "alpha",
            &p(|x| x.display_name = Some("beta".into()))
        )
        .is_err());
        assert!(update_crew(
            &mut t,
            "beta",
            &p(|x| x.display_name = Some("ALPHA ONE".into()))
        )
        .is_err());
        assert!(update_crew(
            &mut t,
            "alpha",
            &p(|x| x.display_name = Some("a\u{7}b".into()))
        )
        .is_err());
        assert!(update_crew(
            &mut t,
            "alpha",
            &p(|x| x.session_color = Some("red".into()))
        )
        .is_err());
        assert!(update_crew(
            &mut t,
            "alpha",
            &p(|x| x.memory_store = Some("../x".into()))
        )
        .is_err());
        assert!(update_crew(
            &mut t,
            "alpha",
            &p(|x| x.show_sessions_in_list = Some("maybe".into()))
        )
        .is_err());
        // Own display name is fine.
        assert!(update_crew(
            &mut t,
            "alpha",
            &p(|x| x.display_name = Some("Alpha One".into()))
        )
        .is_ok());
    }

    #[test]
    fn rules_briefing_and_prompt() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(member_prompt(d.path(), "alpha"), None);
        assert_eq!(add_rule(d.path(), "alpha", "never touch prod").unwrap(), 1);
        add_rule(d.path(), "alpha", "ask before deleting").unwrap();
        set_briefing(d.path(), "alpha", "I own the billing service").unwrap();
        let p = member_prompt(d.path(), "alpha").unwrap();
        assert!(p.contains("never touch prod") && p.contains("billing service"));
        assert_eq!(
            remove_rule(d.path(), "alpha", 1).unwrap(),
            "never touch prod"
        );
        assert!(remove_rule(d.path(), "alpha", 5).is_err());
        assert!(add_rule(d.path(), "alpha", "  ").is_err());
        assert!(add_rule(d.path(), "../x", "r").is_err());
        let b = SessionBinding {
            crew: Some("alpha".into()),
            memory_dir: Some(memory_dir(d.path(), "alpha")),
            ..Default::default()
        };
        let id = identity_section(&b).unwrap();
        assert!(id.contains("ask before deleting") && id.contains("billing service"));
    }

    #[test]
    fn teams_roundtrip() {
        let mut t = cfg();
        team_add(&mut t, "core", "alpha").unwrap();
        team_add(&mut t, "core", "alpha").unwrap();
        team_add(&mut t, "core", "beta").unwrap();
        assert!(team_add(&mut t, "core", "ghost").is_err());
        assert_eq!(teams(&t)["core"], vec!["alpha", "beta"]);
        team_rm(&mut t, "core", Some("alpha")).unwrap();
        assert!(team_rm(&mut t, "core", Some("alpha")).is_err());
        team_rm(&mut t, "core", None).unwrap();
        assert!(teams(&t).is_empty());
    }

    #[tokio::test]
    async fn update_self_edits_only_own_crew_with_undo() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("s");
        std::fs::create_dir_all(&root).unwrap();
        let cfg_path = d.path().join("config.toml");
        std::fs::write(&cfg_path, toml::to_string(&cfg()).unwrap()).unwrap();
        write_session_binding(
            &root,
            "sess-a",
            &SessionBinding {
                crew: Some("alpha".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let tool = |sid: &str| UpdateSelfTool {
            sessions_root: root.clone(),
            session: sid.into(),
            config_path: Some(cfg_path.clone()),
        };
        let o = tool("sess-a")
            .call(json!({"display_name": "Alpha Prime", "briefing": "notes", "crew": "beta"}))
            .await;
        assert!(!o.is_error, "{}", o.content);
        let t: toml::Table = std::fs::read_to_string(&cfg_path).unwrap().parse().unwrap();
        assert_eq!(
            t["crews"]["alpha"]["display_name"].as_str(),
            Some("Alpha Prime")
        );
        assert_eq!(t["crews"]["beta"]["display_name"].as_str(), Some("Beta"));
        assert_eq!(briefing(&state_dir(&root), "alpha"), "notes");
        // Clash with another crew is refused; a non-member cannot use the tool.
        assert!(
            tool("sess-a")
                .call(json!({"display_name": "beta"}))
                .await
                .is_error
        );
        assert!(
            tool("sess-none")
                .call(json!({"description": "x"}))
                .await
                .is_error
        );
        let o = tool("sess-a").call(json!({"undo": true})).await;
        assert!(!o.is_error, "{}", o.content);
        let t: toml::Table = std::fs::read_to_string(&cfg_path).unwrap().parse().unwrap();
        assert_eq!(
            t["crews"]["alpha"]["display_name"].as_str(),
            Some("Alpha One")
        );
        assert_eq!(briefing(&state_dir(&root), "alpha"), "");
        assert!(tool("sess-a").call(json!({"undo": true})).await.is_error);
    }

    #[test]
    fn pause_flag_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("s");
        std::fs::create_dir_all(&root).unwrap();
        let st = state_dir(&root);
        write_session_binding(
            &root,
            "m1",
            &SessionBinding {
                crew: Some("alpha".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(paused_crew_of(&root, "m1").is_none());
        atomic_write(&pause_file(&st, "alpha"), b"now").unwrap();
        assert_eq!(paused_crew_of(&root, "m1").as_deref(), Some("alpha"));
        assert!(paused_crew_of(&root, "unbound").is_none());
    }
}
