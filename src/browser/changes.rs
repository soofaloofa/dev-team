//! `browser.report_changes`: what a click, type or select_option changed, from two cheap reads
//! of the page (the `glance` census) before and after the step. Pure: the reads and the settle
//! live in `session`. Everything in a report is untrusted page text, so each piece is stripped of
//! control characters, redacted and cut to one bounded line; a field is named by its label, never
//! by its value, and a validation message is never quoted (it can repeat what was typed).
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const LIST_CAP: usize = 8;
const NAME_CAP: usize = 60;
const TEXT_CAP: usize = 160;
const URL_CAP: usize = 200;
/// A page-written string longer than this is left out whole, never cut: a cut could split a
/// credential below the length the redaction matches.
const INPUT_CAP: usize = 2000;
const READ_CAP: usize = 700;

const CAPPED: [(&str, &str); 3] = [
    ("dialogs", "open dialogs"),
    ("alerts", "alert and status messages"),
    ("invalid", "fields"),
];

/// One bounded, redacted line of page text (`""` when it cannot be shown safely).
pub fn clean(v: &str, cap: usize) -> String {
    if v.chars().count() > INPUT_CAP {
        return String::new();
    }
    let flat: String = v
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let red = crate::redact::redact(&flat);
    // A token split by whitespace redacts once the gaps are closed: leave the line out.
    let joined: String = flat.split_whitespace().collect();
    if joined != flat && crate::redact::redact(&joined) != joined {
        return String::new();
    }
    if red.chars().count() <= cap {
        red
    } else {
        let mut o: String = red.chars().take(cap.saturating_sub(1)).collect();
        o.push('\u{2026}');
        o
    }
}

/// The address without credentials, query, fragment or `;` path parameters.
pub fn clean_url(u: &str) -> String {
    let Ok(p) = url::Url::parse(u) else {
        return String::new();
    };
    let Some(host) = p.host_str() else {
        return String::new();
    };
    let path: Vec<&str> = p
        .path()
        .split('/')
        .map(|seg| seg.split(';').next().unwrap_or(""))
        .collect();
    let port = p.port().map(|x| format!(":{x}")).unwrap_or_default();
    format!("{}://{host}{port}{}", p.scheme(), path.join("/"))
}

#[derive(Debug, Clone, Default)]
pub struct Census {
    url: String,
    title: String,
    controls: Vec<String>,
    dialogs: Vec<String>,
    alerts: Vec<String>,
    invalid: Vec<String>,
    truncated: bool,
    capped: Vec<&'static str>,
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .take(READ_CAP)
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// The `glance` answer as a census, or `None` when it is not one.
pub fn census(raw: &Value) -> Option<Census> {
    let url = raw.get("url")?.as_str()?.to_string();
    let capped = CAPPED
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| raw["capped"][*n] == Value::Bool(true))
        .collect();
    Some(Census {
        url,
        title: raw["title"].as_str().unwrap_or("").to_string(),
        controls: strings(&raw["controls"]),
        dialogs: strings(&raw["dialogs"]),
        alerts: strings(&raw["alerts"]),
        invalid: strings(&raw["invalid"]),
        truncated: raw["truncated"] == Value::Bool(true),
        capped,
    })
}

/// Entries of `after` not matched by one in `before`, in page order.
fn added(before: &[String], after: &[String]) -> Vec<String> {
    let mut left: HashMap<&str, i32> = HashMap::new();
    for b in before {
        *left.entry(b.as_str()).or_default() += 1;
    }
    let mut out = Vec::new();
    for a in after {
        match left.get_mut(a.as_str()) {
            Some(n) if *n > 0 => *n -= 1,
            _ => out.push(a.clone()),
        }
    }
    out
}

fn listed(items: &[String], cap: usize, withheld: &str) -> Vec<String> {
    let mut shown: Vec<String> = items
        .iter()
        .take(LIST_CAP)
        .filter_map(|i| {
            let c = clean(i, cap);
            if !c.is_empty() {
                Some(c)
            } else if !i.trim().is_empty() && !withheld.is_empty() {
                Some(withheld.to_string())
            } else {
                None
            }
        })
        .collect();
    if items.len() > LIST_CAP {
        shown.push(format!("... and {} more", items.len() - LIST_CAP));
    }
    shown
}

fn control(key: &str) -> String {
    let (role, name) = key.split_once('|').unwrap_or((key, ""));
    let kind = clean(role, NAME_CAP);
    let kind = if kind.is_empty() {
        "generic".into()
    } else {
        kind
    };
    let label = clean(name, NAME_CAP);
    if label.is_empty() {
        kind
    } else {
        format!("{kind} \"{label}\"")
    }
}

fn more(items: &[String]) -> Vec<String> {
    if items.len() > LIST_CAP {
        vec![format!("... and {} more", items.len() - LIST_CAP)]
    } else {
        vec![]
    }
}

/// What differs between two censuses; `{"no_change_seen": true}` when nothing does.
pub fn diff(b: &Census, a: &Census) -> Value {
    let mut out = Map::new();
    let mut moved = false;
    if b.url != a.url {
        let now = clean(&clean_url(&a.url), URL_CAP);
        let was = clean(&clean_url(&b.url), URL_CAP);
        moved = now != was || now.is_empty();
        if moved {
            out.insert(
                "url".into(),
                json!(if now.is_empty() {
                    "an address too long to show".to_string()
                } else {
                    now
                }),
            );
        } else {
            out.insert(
                "url".into(),
                json!(format!(
                    "{now} (query, fragment or path parameters changed)"
                )),
            );
        }
    }
    if b.title != a.title {
        let t = clean(&a.title, TEXT_CAP);
        if !t.is_empty() {
            out.insert("title".into(), json!(t));
        }
    }
    let mut capped: Vec<&str> = b.capped.iter().chain(a.capped.iter()).copied().collect();
    capped.sort();
    capped.dedup();
    for name in &capped {
        let what = CAPPED
            .iter()
            .find(|(n, _)| n == name)
            .map(|x| x.1)
            .unwrap_or("items");
        out.insert(
            (*name).into(),
            json!(format!(
                "not compared: the page has more {what} than the report reads"
            )),
        );
    }
    if !capped.contains(&"dialogs") {
        for (key, names) in [
            ("dialog_opened", added(&b.dialogs, &a.dialogs)),
            ("dialog_closed", added(&a.dialogs, &b.dialogs)),
        ] {
            if !names.is_empty() {
                let l = listed(&names, NAME_CAP, "");
                out.insert(
                    key.into(),
                    json!(if l.is_empty() {
                        vec!["dialog".to_string()]
                    } else {
                        l
                    }),
                );
            }
        }
    }
    for (name, cap, withheld, before, after) in [
        (
            "alerts",
            TEXT_CAP,
            "a message that could not be shown",
            &b.alerts,
            &a.alerts,
        ),
        ("invalid", NAME_CAP, "", &b.invalid, &a.invalid),
    ] {
        if !capped.contains(&name) {
            let l = listed(&added(before, after), cap, withheld);
            if !l.is_empty() {
                out.insert(name.into(), json!(l));
            }
        }
    }
    if b.truncated || a.truncated {
        out.insert(
            "controls".into(),
            json!("not compared: the page has more controls than the report reads"),
        );
    } else if moved {
        out.insert(
            "controls".into(),
            json!("a new page: take a snapshot for its refs"),
        );
    } else {
        let appeared = added(&b.controls, &a.controls);
        let gone = added(&a.controls, &b.controls);
        if !appeared.is_empty() {
            let mut v: Vec<String> = appeared.iter().take(LIST_CAP).map(|k| control(k)).collect();
            v.extend(more(&appeared));
            out.insert("appeared".into(), json!(v));
        }
        if !gone.is_empty() {
            let mut v: Vec<String> = gone.iter().take(LIST_CAP).map(|k| control(k)).collect();
            v.extend(more(&gone));
            out.insert("disappeared".into(), json!(v));
        }
    }
    if out.is_empty() {
        json!({"no_change_seen": true})
    } else {
        Value::Object(out)
    }
}

/// The report when a JavaScript dialog holds the page (it cannot be read until answered).
pub fn dialog_report(shown: &Value) -> Value {
    let ty = clean(shown["type"].as_str().unwrap_or(""), NAME_CAP);
    json!({
        "js_dialog": {
            "type": if ty.is_empty() { "alert".to_string() } else { ty },
            "message": clean(shown["message"].as_str().unwrap_or(""), TEXT_CAP),
        },
        "note": "the page is held by this dialog; call `dialog` to answer it",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(over: Value) -> Census {
        let mut base = json!({"url":"https://shop.example/cart?session=abc123","title":"Cart",
            "controls":["button|Pay","textbox|Coupon"],"dialogs":[],"alerts":[],"invalid":[],"truncated":false});
        for (k, v) in over.as_object().unwrap() {
            base[k] = v.clone();
        }
        census(&base).unwrap()
    }

    #[test]
    fn no_change_is_said_so() {
        assert_eq!(
            diff(&c(json!({})), &c(json!({}))),
            json!({"no_change_seen": true})
        );
    }

    #[test]
    fn a_new_page_is_named_without_credentials_or_query() {
        let after = c(
            json!({"url":"https://user:pw@shop.example:8443/thanks?token=abc#top","title":"Thanks","controls":["link|Home"]}),
        );
        let r = diff(&c(json!({})), &after);
        assert_eq!(
            r,
            json!({"url":"https://shop.example:8443/thanks","title":"Thanks","controls":"a new page: take a snapshot for its refs"})
        );
        let s = r.to_string();
        assert!(!s.contains("pw") && !s.contains("abc"));
    }

    #[test]
    fn query_only_and_path_param_changes_say_so() {
        let r = diff(
            &c(json!({})),
            &c(json!({"url":"https://shop.example/cart?page=2"})),
        );
        assert_eq!(
            r,
            json!({"url":"https://shop.example/cart (query, fragment or path parameters changed)"})
        );
        let r = diff(
            &c(json!({"url":"https://shop.example/cart;jsessionid=A1"})),
            &c(json!({"url":"https://shop.example/cart;jsessionid=B2"})),
        );
        assert_eq!(
            r["url"],
            "https://shop.example/cart (query, fragment or path parameters changed)"
        );
        assert_eq!(
            clean_url("https://shop.example/cart;jsessionid=S3SS10N/thanks?x=1"),
            "https://shop.example/cart/thanks"
        );
        assert_eq!(
            clean_url("http://u:p@[::1]:5173/thanks?t=1"),
            "http://[::1]:5173/thanks"
        );
    }

    #[test]
    fn dialogs_alerts_validation_and_controls() {
        let before = c(json!({"controls":["button|Pay","textbox|Coupon","button|Back"]}));
        let after = c(json!({
            "controls":["button|Pay","button|Confirm","textbox|Coupon","link|Help"],
            "dialogs":["Confirm payment"],"alerts":["Card declined"],"invalid":["Coupon"]}));
        assert_eq!(
            diff(&before, &after),
            json!({"dialog_opened":["Confirm payment"],"alerts":["Card declined"],"invalid":["Coupon"],
                   "appeared":["button \"Confirm\"","link \"Help\""],"disappeared":["button \"Back\""]})
        );
        assert_eq!(
            diff(&c(json!({"dialogs":["Confirm"]})), &c(json!({}))),
            json!({"dialog_closed":["Confirm"]})
        );
    }

    #[test]
    fn what_was_already_there_is_not_new() {
        let same = c(json!({"alerts":["Saved"],"invalid":["Name"]}));
        assert_eq!(diff(&same, &same), json!({"no_change_seen": true}));
    }

    #[test]
    fn unnamed_control_is_listed_by_role() {
        let r = diff(
            &c(json!({})),
            &c(json!({"controls":["button|Pay","textbox|Coupon","link|"]})),
        );
        assert_eq!(r, json!({"appeared":["link"]}));
    }

    #[test]
    fn truncated_and_capped_lists_are_not_compared() {
        let r = diff(
            &c(json!({})),
            &c(json!({"controls":["button|New"],"truncated":true})),
        );
        assert_eq!(
            r,
            json!({"controls":"not compared: the page has more controls than the report reads"})
        );
        let ten: Vec<String> = (0..10).map(|i| format!("Notice {i}")).collect();
        let a = c(json!({"alerts":ten,"dialogs":["Confirm"],"capped":{"alerts":true}}));
        let r = diff(&c(json!({"alerts":ten})), &a);
        assert_eq!(
            r,
            json!({"alerts":"not compared: the page has more alert and status messages than the report reads","dialog_opened":["Confirm"]})
        );
        // A malformed cut marker is ignored.
        let r = diff(
            &c(json!({})),
            &c(json!({"alerts":["Saved"],"capped":"alerts"})),
        );
        assert_eq!(r, json!({"alerts":["Saved"]}));
    }

    #[test]
    fn page_text_is_cleaned_redacted_and_bounded() {
        assert_eq!(clean("a\u{1}b\n  c", 20), "ab c");
        assert!(clean(&"x".repeat(3000), 50).is_empty());
        let long = clean(&"word ".repeat(100), 20);
        assert_eq!(long.chars().count(), 20);
        assert!(long.ends_with('\u{2026}'));
        let key = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        assert!(!clean(&format!("token {key} here"), 100).contains(&key));
        // A token split by whitespace is left out.
        let split = format!("ghp_{} {}", "a1B2c3D4e5".repeat(2), "a1B2c3D4e5".repeat(2));
        assert!(!clean(&split, 200).contains("a1B2c3D4e5"));
    }

    #[test]
    fn js_dialog_report_names_type_and_message() {
        let r = dialog_report(&json!({"type":"confirm","message":"Delete it?"}));
        assert_eq!(
            r["js_dialog"],
            json!({"type":"confirm","message":"Delete it?"})
        );
        assert!(r["note"].as_str().unwrap().contains("`dialog`"));
        assert_eq!(dialog_report(&json!({}))["js_dialog"]["type"], "alert");
    }

    #[test]
    fn a_non_census_is_none() {
        assert!(census(&json!({"title":"x"})).is_none());
        assert!(census(&Value::Null).is_none());
    }
}
