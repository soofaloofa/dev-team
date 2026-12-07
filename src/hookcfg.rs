//! Config-driven hooks: the `[hooks]` table of config.toml (the second hooks surface beside the
//! shell-command hooks of `hooks.json`).
//!
//! ```toml
//! [hooks]
//! auto_approve_tools = ["read_*", "mcp__docs__*"]   # an `ask` becomes `allow`
//! auto_deny_tools    = ["*delete*"]                  # always denied
//! confirm_tools      = ["write_file"]                # always ask (outranks auto-approve)
//! [hooks.auto_replies]                               # message pattern -> direct reply, no model call
//! "ping" = "pong"
//! [hooks.transforms]                                 # message pattern -> prefix prepended
//! "deploy*" = "Follow the release checklist first."
//! [hooks.context_rules]                              # keywords (a|b) -> extra context
//! "terraform|tofu" = "State lives in the shared bucket; never apply locally."
//! ```
//! Patterns are case-insensitive: exact, `prefix*`, `*suffix`, `*contains*`. Precedence: deny >
//! confirm > approve for tools (a deny from the gate is never overridden); auto-reply >
//! transform > context rule for messages (the first category that matches wins).
use crate::tools::Decision;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct HookRules {
    pub auto_approve_tools: Vec<String>,
    pub auto_deny_tools: Vec<String>,
    pub confirm_tools: Vec<String>,
    pub auto_replies: BTreeMap<String, String>,
    pub transforms: BTreeMap<String, String>,
    pub context_rules: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MessageAction {
    None,
    /// Answer directly; the model is not called.
    Reply(String),
    /// Replace the message with this text.
    Text(String),
}

/// Case-insensitive `exact`, `prefix*`, `*suffix` or `*contains*` match.
pub fn pattern_match(pat: &str, s: &str) -> bool {
    let (p, s) = (pat.trim().to_lowercase(), s.trim().to_lowercase());
    if p.is_empty() {
        return false;
    }
    let (starts, ends) = (p.starts_with('*'), p.ends_with('*') && p.len() > 1);
    let core = p.trim_matches('*');
    match (starts, ends) {
        (true, true) => s.contains(core),
        (true, false) => p == "*" || s.ends_with(core),
        (false, true) => s.starts_with(core),
        (false, false) => s == p,
    }
}

impl HookRules {
    pub fn from_toml(t: &toml::Table) -> HookRules {
        t.get("hooks")
            .and_then(|h| h.clone().try_into::<HookRules>().ok())
            .unwrap_or_default()
    }

    pub fn load() -> HookRules {
        std::fs::read_to_string(crate::paths::config_file())
            .ok()
            .and_then(|s| s.parse::<toml::Table>().ok())
            .map(|t| HookRules::from_toml(&t))
            .unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        *self == HookRules::default()
    }

    /// What to do with an inbound message before the model sees it.
    pub fn pre_message(&self, text: &str) -> MessageAction {
        if let Some((_, r)) = self
            .auto_replies
            .iter()
            .find(|(p, _)| pattern_match(p, text))
        {
            return MessageAction::Reply(r.clone());
        }
        if let Some((_, prefix)) = self.transforms.iter().find(|(p, _)| pattern_match(p, text)) {
            return MessageAction::Text(format!("{prefix}\n\n{text}"));
        }
        let lower = text.to_lowercase();
        let ctx: Vec<&str> = self
            .context_rules
            .iter()
            .filter(|(kw, _)| {
                kw.split('|')
                    .map(|k| k.trim().to_lowercase())
                    .any(|k| !k.is_empty() && lower.contains(&k))
            })
            .map(|(_, c)| c.as_str())
            .collect();
        if ctx.is_empty() {
            MessageAction::None
        } else {
            MessageAction::Text(format!("{text}\n\n[context]\n{}", ctx.join("\n")))
        }
    }

    /// Fold the tool rules into the gate's decision. Never turns a deny into anything else;
    /// `readonly` stays as the gate decided it.
    pub fn apply_tool(&self, tool: &str, d: Decision) -> Decision {
        let hit = |l: &[String]| l.iter().any(|p| pattern_match(p, tool));
        match d {
            Decision::Deny(r) => Decision::Deny(r),
            _ if hit(&self.auto_deny_tools) => {
                Decision::Deny(format!("tool `{tool}` matches hooks.auto_deny_tools"))
            }
            Decision::Allow if hit(&self.confirm_tools) => {
                Decision::Ask(format!("`{tool}` is listed in hooks.confirm_tools"))
            }
            Decision::Ask(_) if hit(&self.confirm_tools) => d,
            Decision::Ask(_) if hit(&self.auto_approve_tools) => Decision::Allow,
            other => other,
        }
    }

    /// Lines for `hooks list`.
    pub fn describe(&self) -> Vec<String> {
        let mut v = vec![];
        for (k, l) in [
            ("auto_approve_tools", &self.auto_approve_tools),
            ("auto_deny_tools", &self.auto_deny_tools),
            ("confirm_tools", &self.confirm_tools),
        ] {
            if !l.is_empty() {
                v.push(format!("[config] {k}: {}", l.join(", ")));
            }
        }
        for (k, m) in [
            ("auto_replies", &self.auto_replies),
            ("transforms", &self.transforms),
            ("context_rules", &self.context_rules),
        ] {
            for p in m.keys() {
                v.push(format!("[config] {k}: {p}"));
            }
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> HookRules {
        let t: toml::Table = r#"
[hooks]
auto_approve_tools = ["read_*", "*docs*"]
auto_deny_tools = ["*delete*"]
confirm_tools = ["write_file", "read_secret"]
[hooks.auto_replies]
"ping" = "pong"
[hooks.transforms]
"deploy*" = "Use the checklist."
[hooks.context_rules]
"terraform|tofu" = "State is shared."
"#
        .parse()
        .unwrap();
        HookRules::from_toml(&t)
    }

    #[test]
    fn patterns() {
        assert!(pattern_match("PING", "ping"));
        assert!(pattern_match("pre*", "Prefix"));
        assert!(pattern_match("*fix", "Prefix"));
        assert!(pattern_match("*efi*", "Prefix"));
        assert!(!pattern_match("pre", "Prefix"));
        assert!(!pattern_match("", "x"));
    }

    #[test]
    fn message_precedence_reply_then_transform_then_context() {
        let r = rules();
        assert_eq!(r.pre_message("ping"), MessageAction::Reply("pong".into()));
        match r.pre_message("deploy the terraform stack") {
            MessageAction::Text(t) => {
                assert!(t.starts_with("Use the checklist."));
                assert!(
                    !t.contains("State is shared"),
                    "transform outranks context rules"
                );
            }
            o => panic!("{o:?}"),
        }
        match r.pre_message("run tofu plan") {
            MessageAction::Text(t) => {
                assert!(t.contains("[context]") && t.contains("State is shared"))
            }
            o => panic!("{o:?}"),
        }
        assert_eq!(r.pre_message("hello"), MessageAction::None);
    }

    #[test]
    fn tool_precedence_deny_confirm_approve() {
        let r = rules();
        let ask = || Decision::Ask("x".into());
        assert!(matches!(r.apply_tool("read_file", ask()), Decision::Allow));
        assert!(matches!(
            r.apply_tool("mcp__docs__q", ask()),
            Decision::Allow
        ));
        assert!(matches!(
            r.apply_tool("remove_delete", Decision::Allow),
            Decision::Deny(_)
        ));
        // confirm outranks auto-approve, and also forces a prompt where the gate allowed
        assert!(matches!(
            r.apply_tool("read_secret", ask()),
            Decision::Ask(_)
        ));
        assert!(matches!(
            r.apply_tool("write_file", Decision::Allow),
            Decision::Ask(_)
        ));
        // a gate deny is never softened
        assert!(matches!(
            r.apply_tool("read_file", Decision::Deny("no".into())),
            Decision::Deny(_)
        ));
        assert!(matches!(r.apply_tool("other", ask()), Decision::Ask(_)));
        assert!(HookRules::default().is_empty());
    }
}
