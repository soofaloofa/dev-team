//! Validation and sanitising of model-supplied tool input against the tool's declared JSON
//! schema, before the call: unknown fields are rejected (when the schema lists `properties` and
//! does not set `additionalProperties: true`), types, enums, required fields and lengths are
//! checked, and every string is cleaned of hidden control/format characters (zero-width, bidi,
//! BOM, C0/C1 controls other than tab/newline/CR). Short single-line strings are also folded to
//! their compatibility forms (full-width ASCII and no-break spaces), the part of NFKC that
//! matters for identifiers, so look-alike spellings of a name cannot dodge a name-based rule.
use serde_json::{Map, Value};

/// Longest string accepted when the schema sets no `maxLength`.
pub const DEFAULT_MAX_LEN: usize = 1 << 20;
const FOLD_MAX: usize = 512;

fn is_hidden(c: char) -> bool {
    matches!(c,
        '\u{200b}'..='\u{200f}'   // zero-width space/joiners, LRM/RLM
        | '\u{202a}'..='\u{202e}' // bidi embeddings/overrides
        | '\u{2060}'..='\u{2064}' // word joiner, invisible operators
        | '\u{2066}'..='\u{2069}' // bidi isolates
        | '\u{feff}' | '\u{00ad}' | '\u{061c}' | '\u{180e}' | '\u{fff9}'..='\u{fffb}'
        | '\u{e0000}'..='\u{e007f}' // tag characters
    ) || (c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
}

/// Strip hidden characters (zero-width, bidi, BOM, tag characters, C0/C1 controls other than
/// tab/newline/CR) from third-party tool OUTPUT. Unlike [`clean_string`] it never folds, so the
/// visible text is unchanged.
pub fn strip_hidden(s: &str) -> String {
    if s.chars().any(is_hidden) {
        s.chars().filter(|c| !is_hidden(*c)).collect()
    } else {
        s.to_string()
    }
}

/// Strip hidden characters from `s`; fold compatibility forms of short single-line text.
pub fn clean_string(s: &str) -> String {
    let stripped: String = s.chars().filter(|c| !is_hidden(*c)).collect();
    if stripped.chars().count() > FOLD_MAX || stripped.contains('\n') {
        return stripped;
    }
    stripped
        .chars()
        .map(|c| match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            '\u{3000}' | '\u{00a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' => ' ',
            _ => c,
        })
        .collect()
}

fn type_ok(t: &str, v: &Value) -> bool {
    match t {
        "string" => v.is_string(),
        "integer" => v.is_i64() || v.is_u64() || v.as_f64().is_some_and(|f| f.fract() == 0.0),
        "number" => v.is_number(),
        "boolean" => v.is_boolean(),
        "array" => v.is_array(),
        "object" => v.is_object(),
        "null" => v.is_null(),
        _ => true,
    }
}

fn check(schema: &Value, v: Value, path: &str) -> Result<Value, String> {
    let at = if path.is_empty() { "input" } else { path };
    if let Some(t) = schema.get("type") {
        let ok = match t {
            Value::String(t) => type_ok(t, &v),
            Value::Array(ts) => ts.iter().filter_map(|t| t.as_str()).any(|t| type_ok(t, &v)),
            _ => true,
        };
        if !ok {
            return Err(format!("`{at}` has the wrong type (expected {t})"));
        }
    }
    if let Some(en) = schema.get("enum").and_then(|e| e.as_array()) {
        if !en.contains(&v) {
            return Err(format!("`{at}` is not one of the allowed values"));
        }
    }
    match v {
        Value::String(s) => {
            let s = clean_string(&s);
            let max = schema
                .get("maxLength")
                .and_then(|m| m.as_u64())
                .map(|m| m as usize)
                .unwrap_or(DEFAULT_MAX_LEN);
            if s.chars().count() > max {
                return Err(format!("`{at}` is longer than {max} characters"));
            }
            if let Some(min) = schema.get("minLength").and_then(|m| m.as_u64()) {
                if (s.chars().count() as u64) < min {
                    return Err(format!("`{at}` is shorter than {min} characters"));
                }
            }
            Ok(Value::String(s))
        }
        Value::Number(ref n) => {
            let f = n.as_f64().unwrap_or(0.0);
            if let Some(m) = schema.get("minimum").and_then(|m| m.as_f64()) {
                if f < m {
                    return Err(format!("`{at}` is below the minimum {m}"));
                }
            }
            if let Some(m) = schema.get("maximum").and_then(|m| m.as_f64()) {
                if f > m {
                    return Err(format!("`{at}` is above the maximum {m}"));
                }
            }
            Ok(v)
        }
        Value::Array(items) => {
            if let Some(m) = schema.get("maxItems").and_then(|m| m.as_u64()) {
                if items.len() as u64 > m {
                    return Err(format!("`{at}` has more than {m} items"));
                }
            }
            let item_schema = schema.get("items").cloned().unwrap_or(Value::Null);
            items
                .into_iter()
                .enumerate()
                .map(|(i, x)| check(&item_schema, x, &format!("{at}[{i}]")))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        Value::Object(map) => check_object(schema, map, at),
        other => Ok(other),
    }
}

fn check_object(schema: &Value, map: Map<String, Value>, at: &str) -> Result<Value, String> {
    let props = schema.get("properties").and_then(|p| p.as_object());
    let extra_ok = match schema.get("additionalProperties") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Object(_)) => true,
        _ => props.is_none(),
    };
    if let Some(req) = schema.get("required").and_then(|r| r.as_array()) {
        for k in req.iter().filter_map(|k| k.as_str()) {
            if !map.contains_key(k) {
                return Err(format!("missing required field `{k}`"));
            }
        }
    }
    let mut out = Map::new();
    for (k, v) in map {
        let key = clean_string(&k);
        let sub = props.and_then(|p| p.get(&key));
        let v = match sub {
            Some(s) => check(s, v, &format!("{at}.{key}"))?,
            None if extra_ok => {
                let free = schema
                    .get("additionalProperties")
                    .filter(|a| a.is_object())
                    .cloned()
                    .unwrap_or(Value::Null);
                check(&free, v, &format!("{at}.{key}"))?
            }
            None => return Err(format!("unknown field `{key}`")),
        };
        out.insert(key, v);
    }
    Ok(Value::Object(out))
}

/// Validate `input` against `schema`; returns the cleaned input or a short error.
pub fn validate(schema: &Value, input: Value) -> Result<Value, String> {
    // Providers sometimes send `null` for a tool without arguments.
    let input = if input.is_null() {
        Value::Object(Map::new())
    } else {
        input
    };
    if !input.is_object() {
        return Err("input must be a JSON object".into());
    }
    check(schema, input, "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({"type":"object","properties":{
            "name":{"type":"string","maxLength":10},
            "n":{"type":"integer","minimum":1,"maximum":5},
            "mode":{"type":"string","enum":["a","b"]},
            "tags":{"type":"array","items":{"type":"string"}}
        },"required":["name"]})
    }

    #[test]
    fn rejects_unknown_wrong_type_and_range() {
        assert!(validate(&schema(), json!({"name":"x"})).is_ok());
        assert!(validate(&schema(), json!({"name":"x","evil":1}))
            .unwrap_err()
            .contains("unknown field"));
        assert!(validate(&schema(), json!({"name":1}))
            .unwrap_err()
            .contains("wrong type"));
        assert!(validate(&schema(), json!({}))
            .unwrap_err()
            .contains("required"));
        assert!(validate(&schema(), json!({"name":"x","n":9}))
            .unwrap_err()
            .contains("maximum"));
        assert!(validate(&schema(), json!({"name":"x","mode":"c"}))
            .unwrap_err()
            .contains("allowed"));
        assert!(validate(&schema(), json!({"name":"x".repeat(11)}))
            .unwrap_err()
            .contains("longer"));
        assert!(validate(&schema(), json!({"name":"x","tags":[1]}))
            .unwrap_err()
            .contains("wrong type"));
        assert!(validate(&schema(), json!(["x"])).is_err());
    }

    #[test]
    fn open_schemas_stay_open() {
        // no `properties`: arbitrary keys allowed (MCP tools that declare nothing)
        assert!(validate(&json!({"type":"object"}), json!({"anything":1})).is_ok());
        assert!(validate(&json!({}), Value::Null).is_ok());
        let s = json!({"type":"object","properties":{"a":{}},"additionalProperties":true});
        assert!(validate(&s, json!({"a":1,"b":2})).is_ok());
    }

    #[test]
    fn hidden_characters_are_stripped_and_lookalikes_folded() {
        let v = validate(&schema(), json!({"name":"a\u{200b}b\u{202e}c\u{0007}"})).unwrap();
        assert_eq!(v["name"], "abc");
        let v = validate(
            &json!({"type":"object"}),
            json!({"k\u{200b}ey":"ｒｍ\u{3000}-rf"}),
        )
        .unwrap();
        assert_eq!(v["key"], "rm -rf");
        // newlines and tabs survive; long multi-line text is not folded
        let v = validate(&json!({"type":"object"}), json!({"c":"a\n\tｂ"})).unwrap();
        assert_eq!(v["c"], "a\n\tｂ");
    }
}
