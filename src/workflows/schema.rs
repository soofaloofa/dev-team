//! Dependency-free validator for the JSON-Schema subset workflows use for `schema=` steps:
//! `type` (string | array of strings), `properties`, `required`, `items`, `enum`. Unknown
//! keywords are ignored. Plus a tolerant JSON extractor for model replies (fenced block, or JSON
//! wrapped in prose) and the re-ask prompt builders used by the runner's bounded retry loop.
use serde_json::Value;

/// Re-asks after the first attempt when a reply is not schema-valid.
pub const DEFAULT_SCHEMA_RETRIES: u32 = 2;

fn type_matches(t: &str, v: &Value) -> bool {
    match t {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        // bool is never a number; a float with no fractional part is an integer.
        "integer" => {
            v.as_i64().is_some()
                || v.as_u64().is_some()
                || v.as_f64()
                    .is_some_and(|f| f.fract() == 0.0 && f.is_finite())
        }
        "number" => v.is_number(),
        _ => true,
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Validate `v` against `schema`; returns every violation as `path: message`.
pub fn validate(v: &Value, schema: &Value) -> Vec<String> {
    let mut errs = vec![];
    check(v, schema, "$", &mut errs);
    errs
}

fn check(v: &Value, schema: &Value, path: &str, errs: &mut Vec<String>) {
    let Some(s) = schema.as_object() else {
        return;
    };
    if let Some(t) = s.get("type") {
        let ok = match t {
            Value::String(t) => type_matches(t, v),
            Value::Array(ts) => ts
                .iter()
                .filter_map(Value::as_str)
                .any(|t| type_matches(t, v)),
            _ => true,
        };
        if !ok {
            errs.push(format!("{path}: expected {t}, got {}", type_name(v)));
            return;
        }
    }
    if let Some(Value::Array(en)) = s.get("enum") {
        // An enum member matches a bool only when it is a bool too (serde_json already
        // distinguishes `true` from `1`).
        if !en.iter().any(|m| m == v) {
            errs.push(format!("{path}: not one of {}", Value::Array(en.clone())));
        }
    }
    if let (Some(o), Some(Value::Object(props))) = (v.as_object(), s.get("properties")) {
        for (k, sub) in props {
            if let Some(child) = o.get(k) {
                check(child, sub, &format!("{path}.{k}"), errs);
            }
        }
    }
    if let (Some(o), Some(Value::Array(req))) = (v.as_object(), s.get("required")) {
        for k in req.iter().filter_map(Value::as_str) {
            if !o.contains_key(k) {
                errs.push(format!("{path}: missing required property `{k}`"));
            }
        }
    }
    if let (Some(a), Some(items)) = (v.as_array(), s.get("items")) {
        for (i, el) in a.iter().enumerate() {
            check(el, items, &format!("{path}[{i}]"), errs);
        }
    }
}

/// Candidate JSON texts in `text`: a fenced block first, then every balanced `{...}` / `[...]`
/// scan hit in order of appearance.
fn candidates(text: &str) -> Vec<Value> {
    let mut out = vec![];
    // Fenced blocks (``` or ```json).
    let mut rest = text;
    while let Some(i) = rest.find("```") {
        let after = &rest[i + 3..];
        let body_start = after.find('\n').map(|n| n + 1).unwrap_or(0);
        let after = &after[body_start..];
        match after.find("```") {
            Some(end) => {
                if let Ok(v) = serde_json::from_str::<Value>(after[..end].trim()) {
                    out.push(v);
                }
                rest = &after[end + 3..];
            }
            None => break,
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        out.insert(0, v);
    }
    // Prose recovery: raw-decode at successive `{` / `[` offsets.
    let bytes: Vec<usize> = text
        .char_indices()
        .filter(|(_, c)| *c == '{' || *c == '[')
        .map(|(i, _)| i)
        .collect();
    let mut skip_until = 0;
    for i in bytes {
        if i < skip_until {
            continue;
        }
        let mut de = serde_json::Deserializer::from_str(&text[i..]).into_iter::<Value>();
        if let Some(Ok(v)) = de.next() {
            skip_until = i + de.byte_offset();
            out.push(v);
        }
    }
    out
}

/// Parse a model reply into a value that satisfies `schema`. The schema's container `type`
/// decides which candidate is preferred (an object schema selects the object even when stray
/// prose parses as an array first). Two *different* valid candidates of the preferred shape refuse
/// the guess. `Err` carries the validation errors (or a parse failure) for the re-ask prompt.
pub fn coerce_and_validate(text: &str, schema: &Value) -> Result<Value, Vec<String>> {
    let cands = candidates(text);
    if cands.is_empty() {
        return Err(vec!["reply contained no JSON".into()]);
    }
    let want = schema.get("type").and_then(Value::as_str).unwrap_or("");
    let preferred: Vec<&Value> = cands
        .iter()
        .filter(|c| match want {
            "object" => c.is_object(),
            "array" => c.is_array(),
            _ => true,
        })
        .collect();
    let pool: Vec<&Value> = if preferred.is_empty() {
        cands.iter().collect()
    } else {
        preferred
    };
    let mut distinct: Vec<&Value> = vec![];
    for c in &pool {
        if !distinct.contains(c) {
            distinct.push(c);
        }
    }
    // Prefer the first schema-valid candidate; a fenced/whole-text duplicate collapses above.
    let mut first_err: Option<Vec<String>> = None;
    let mut valid: Vec<&Value> = vec![];
    for c in &distinct {
        let e = validate(c, schema);
        if e.is_empty() {
            valid.push(c);
        } else if first_err.is_none() {
            first_err = Some(e);
        }
    }
    match valid.len() {
        1 => Ok(valid[0].clone()),
        0 => Err(first_err.unwrap_or_else(|| vec!["no valid JSON found".into()])),
        // Several different valid answers: refuse the guess and let the re-ask sort it out.
        _ => Err(vec!["reply contained several different JSON answers".into()]),
    }
}

/// The first-attempt prompt: the task plus the serialized schema and a JSON-only instruction.
pub fn augment_prompt(prompt: &str, schema: &Value) -> String {
    format!(
        "{prompt}\n\nRespond with ONLY a JSON value matching this JSON Schema (no prose, no code fence):\n{}",
        serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string())
    )
}

/// The re-ask prompt after an invalid reply.
pub fn reask_prompt(errors: &[String], schema: &Value) -> String {
    let shown: Vec<&str> = errors.iter().take(8).map(String::as_str).collect();
    format!(
        "Your previous reply was not valid:\n- {}\n\nReply again with ONLY a JSON value matching this schema:\n{}",
        shown.join("\n- "),
        serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string())
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn findings() -> Value {
        json!({"type":"object","properties":{"findings":{"type":"array","items":{
            "type":"object","properties":{"file":{"type":"string"},"line":{"type":"integer"}},
            "required":["file"]}}},"required":["findings"]})
    }

    #[test]
    fn validates_subset() {
        let s = findings();
        assert!(validate(&json!({"findings":[{"file":"a","line":3}]}), &s).is_empty());
        assert!(validate(&json!({"findings":[{"file":"a","line":3.0}]}), &s).is_empty());
        let e = validate(&json!({"findings":[{"line":"x"}]}), &s);
        assert!(e
            .iter()
            .any(|m| m.contains("missing required property `file`")));
        assert!(e.iter().any(|m| m.contains("expected \"integer\"")));
        assert!(!validate(&json!({}), &s).is_empty());
    }

    #[test]
    fn bool_is_not_a_number_and_enum_is_strict() {
        assert!(!validate(&json!(true), &json!({"type":"integer"})).is_empty());
        assert!(!validate(&json!(1), &json!({"enum":[true]})).is_empty());
        assert!(validate(&json!("P1"), &json!({"enum":["P1","P2"]})).is_empty());
        assert!(validate(&json!(null), &json!({"type":["string","null"]})).is_empty());
        assert!(validate(&json!(2.5), &json!({"type":"number"})).is_empty());
        assert!(!validate(&json!(2.5), &json!({"type":"integer"})).is_empty());
    }

    #[test]
    fn extracts_fenced_and_prose_wrapped_json() {
        let s = json!({"type":"object","required":["a"]});
        let fenced = "Sure!\n```json\n{\"a\": 1}\n```\nDone.";
        assert_eq!(coerce_and_validate(fenced, &s).unwrap(), json!({"a":1}));
        let prose = "The answer is {\"a\": 2} as requested [1].";
        assert_eq!(coerce_and_validate(prose, &s).unwrap(), json!({"a":2}));
        // An object schema picks the object even when an array parses first.
        let mixed = "see [1,2] then {\"a\": 3}";
        assert_eq!(coerce_and_validate(mixed, &s).unwrap(), json!({"a":3}));
        assert!(coerce_and_validate("no json here", &s).is_err());
        let bad = coerce_and_validate("{\"b\": 1}", &s).unwrap_err();
        assert!(bad[0].contains("missing required"));
    }

    #[test]
    fn array_schema_prefers_outer_array() {
        let s = json!({"type":"array"});
        assert_eq!(
            coerce_and_validate("here: [{\"x\":1},{\"x\":2}]", &s).unwrap(),
            json!([{"x":1},{"x":2}])
        );
    }

    #[test]
    fn ambiguous_answers_are_refused() {
        let s = json!({"type":"object"});
        assert!(coerce_and_validate("first {\"a\":1} then {\"a\":2}", &s).is_err());
    }

    #[test]
    fn prompts_carry_schema_and_errors() {
        let s = json!({"type":"object"});
        assert!(augment_prompt("do it", &s).contains("JSON Schema"));
        let r = reask_prompt(&["$: missing required property `a`".into()], &s);
        assert!(r.contains("missing required property `a`"));
    }
}
