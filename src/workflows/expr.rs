//! The workflow expression language: JSON in, JSON out, no code execution.
//!
//! * A **string** is a template. `"{{steps.review.findings}}"` (the whole string) evaluates to the
//!   referenced value with its type; `"CR={{args.cr}}"` interpolates (strings raw, everything else as
//!   compact JSON).
//! * An **array** evaluates element-wise; an **object** evaluates value-wise, except an object with
//!   exactly one key starting with `$`, which is an **operator** (`{"$len": "{{vars.seen}}"}`).
//! * Anything else is a literal.
//!
//! Paths are dotted (`item.file`, `steps.verdict.is_real`, `vars.rounds.0`). A path through a null
//! or missing value is null (never an error); only an unknown *root* is an error.
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

/// Every operator, for the static linter.
pub const OPS: &[&str] = &[
    "$ref",
    "$len",
    "$not",
    "$and",
    "$or",
    "$eq",
    "$ne",
    "$gt",
    "$gte",
    "$lt",
    "$lte",
    "$in",
    "$add",
    "$sub",
    "$mul",
    "$div",
    "$concat",
    "$if",
    "$default",
    "$get",
    "$pluck",
    "$filter",
    "$map",
    "$any",
    "$all",
    "$flatten",
    "$compact",
    "$unique",
    "$join",
    "$merge",
    "$keys",
    "$str",
    "$json",
    "$truthy",
    "$first",
    "$last",
    "$slice",
    "$append",
    "$substr",
    "$lower",
    "$contains",
];

fn tpl_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\{\{\s*([^{}]*?)\s*\}\}").unwrap())
}

/// Lookup environment: `extra` bindings (operator locals, newest last) shadow `locals`
/// (foreach bindings and step results) which shadow `base` (args, vars, consts, budget, ...).
pub struct Env<'a> {
    pub base: &'a Map<String, Value>,
    pub locals: &'a Map<String, Value>,
    extra: Vec<(String, Value)>,
}

impl<'a> Env<'a> {
    pub fn new(base: &'a Map<String, Value>, locals: &'a Map<String, Value>) -> Self {
        Self {
            base,
            locals,
            extra: vec![],
        }
    }
    fn with(&self, name: &str, v: Value) -> Env<'a> {
        let mut extra = self.extra.clone();
        extra.push((name.to_string(), v));
        Env {
            base: self.base,
            locals: self.locals,
            extra,
        }
    }
    fn root(&self, name: &str) -> Option<&Value> {
        self.extra
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v)
            .or_else(|| self.locals.get(name))
            .or_else(|| self.base.get(name))
    }
}

/// Resolve a dotted path against the environment.
pub fn lookup(path: &str, env: &Env) -> Result<Value, String> {
    let path = path.trim();
    let mut segs = path.split('.');
    let root = segs.next().unwrap_or("");
    let Some(mut cur) = env.root(root) else {
        return Err(format!("unknown name `{root}` in `{path}`"));
    };
    for s in segs {
        cur = match cur {
            Value::Object(o) => match o.get(s) {
                Some(v) => v,
                None => return Ok(Value::Null),
            },
            Value::Array(a) => match s.parse::<usize>().ok().and_then(|i| a.get(i)) {
                Some(v) => v,
                None => return Ok(Value::Null),
            },
            _ => return Ok(Value::Null),
        };
    }
    Ok(cur.clone())
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Plain text of a value for interpolation: strings raw, null empty, the rest compact JSON.
pub fn to_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        o => o.to_string(),
    }
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(_) | Value::Null => None,
        _ => None,
    }
}

fn from_f64(f: f64) -> Value {
    if f.fract() == 0.0 && f.abs() < 9e15 {
        json!(f as i64)
    } else {
        json!(f)
    }
}

/// Order for comparison operators: numbers numerically, strings lexically, else incomparable.
fn cmp(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Number(_), Value::Number(_)) => num(a)?.partial_cmp(&num(b)?),
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

fn eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(_), Value::Number(_)) => num(a) == num(b),
        _ => a == b,
    }
}

/// Evaluate an expression.
pub fn eval(e: &Value, env: &Env) -> Result<Value, String> {
    match e {
        Value::String(s) => eval_template(s, env),
        Value::Array(a) => a
            .iter()
            .map(|x| eval(x, env))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Value::Object(o) => {
            if o.len() == 1 {
                let (k, v) = o.iter().next().unwrap();
                if k.starts_with('$') {
                    return eval_op(k, v, env);
                }
            }
            let mut out = Map::new();
            for (k, v) in o {
                out.insert(k.clone(), eval(v, env)?);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other.clone()),
    }
}

fn eval_template(s: &str, env: &Env) -> Result<Value, String> {
    let re = tpl_re();
    if let Some(m) = re.find(s) {
        if m.start() == 0 && m.end() == s.len() {
            let inner = re.captures(s).unwrap().get(1).unwrap().as_str();
            return lookup(inner, env);
        }
    } else {
        return Ok(Value::String(s.to_string()));
    }
    let mut err = None;
    let out = re.replace_all(s, |c: &regex::Captures| match lookup(&c[1], env) {
        Ok(v) => to_text(&v),
        Err(e) => {
            err.get_or_insert(e);
            String::new()
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(Value::String(out.into_owned())),
    }
}

fn args_of<'a>(op: &str, v: &'a Value, n: usize) -> Result<&'a Vec<Value>, String> {
    match v {
        Value::Array(a) if a.len() == n => Ok(a),
        _ => Err(format!("{op} takes an array of {n} arguments")),
    }
}

fn list_of(op: &str, v: Value) -> Result<Vec<Value>, String> {
    match v {
        Value::Array(a) => Ok(a),
        Value::Null => Ok(vec![]),
        _ => Err(format!("{op}: expected a list")),
    }
}

fn eval_op(op: &str, a: &Value, env: &Env) -> Result<Value, String> {
    // Special forms (binders and lazy branches) first.
    match op {
        "$ref" => {
            let p = a.as_str().ok_or("$ref takes a path string")?;
            return lookup(p, env);
        }
        "$if" => {
            let a = args_of(op, a, 3)?;
            return if truthy(&eval(&a[0], env)?) {
                eval(&a[1], env)
            } else {
                eval(&a[2], env)
            };
        }
        "$and" => {
            let list = a.as_array().ok_or("$and takes an array")?;
            for x in list {
                if !truthy(&eval(x, env)?) {
                    return Ok(Value::Bool(false));
                }
            }
            return Ok(Value::Bool(true));
        }
        "$or" => {
            let list = a.as_array().ok_or("$or takes an array")?;
            for x in list {
                if truthy(&eval(x, env)?) {
                    return Ok(Value::Bool(true));
                }
            }
            return Ok(Value::Bool(false));
        }
        "$default" => {
            let a = args_of(op, a, 2)?;
            let v = eval(&a[0], env)?;
            return if v.is_null() { eval(&a[1], env) } else { Ok(v) };
        }
        "$filter" | "$map" | "$any" | "$all" => {
            let o = a
                .as_object()
                .ok_or_else(|| format!("{op} takes an object"))?;
            let list = list_of(
                op,
                eval(o.get("in").ok_or_else(|| format!("{op} needs `in`"))?, env)?,
            )?;
            let name = o.get("as").and_then(Value::as_str).unwrap_or("item");
            let body_key = if op == "$map" { "do" } else { "where" };
            let body = o
                .get(body_key)
                .ok_or_else(|| format!("{op} needs `{body_key}`"))?;
            let mut out = vec![];
            for (i, el) in list.into_iter().enumerate() {
                let e2 = env.with(name, el.clone()).with("index", json!(i));
                let r = eval(body, &e2)?;
                match op {
                    "$filter" if truthy(&r) => out.push(el),
                    "$map" => out.push(r),
                    "$any" if truthy(&r) => return Ok(Value::Bool(true)),
                    "$all" if !truthy(&r) => return Ok(Value::Bool(false)),
                    _ => {}
                }
            }
            return Ok(match op {
                "$any" => Value::Bool(false),
                "$all" => Value::Bool(true),
                _ => Value::Array(out),
            });
        }
        "$unique" => {
            let (list, by, name) = match a {
                Value::Object(o) if o.contains_key("in") => (
                    list_of(op, eval(&o["in"], env)?)?,
                    o.get("by"),
                    o.get("as")
                        .and_then(Value::as_str)
                        .unwrap_or("item")
                        .to_string(),
                ),
                other => (list_of(op, eval(other, env)?)?, None, "item".to_string()),
            };
            let mut seen: Vec<Value> = vec![];
            let mut out = vec![];
            for el in list {
                let key = match by {
                    Some(b) => eval(b, &env.with(&name, el.clone()))?,
                    None => el.clone(),
                };
                if !seen.contains(&key) {
                    seen.push(key);
                    out.push(el);
                }
            }
            return Ok(Value::Array(out));
        }
        _ => {}
    }
    // Eager operators: evaluate the argument once, then dispatch.
    let v = eval(a, env)?;
    match op {
        "$len" => Ok(json!(match &v {
            Value::Array(a) => a.len(),
            Value::String(s) => s.chars().count(),
            Value::Object(o) => o.len(),
            Value::Null => 0,
            _ => return Err("$len: expected a list, string or object".into()),
        })),
        "$not" => Ok(Value::Bool(!truthy(&v))),
        "$truthy" => Ok(Value::Bool(truthy(&v))),
        "$eq" | "$ne" | "$gt" | "$gte" | "$lt" | "$lte" => {
            let a = args_of(op, &v, 2)?;
            let (x, y) = (&a[0], &a[1]);
            Ok(Value::Bool(match op {
                "$eq" => eq(x, y),
                "$ne" => !eq(x, y),
                _ => match cmp(x, y) {
                    Some(o) => match op {
                        "$gt" => o.is_gt(),
                        "$gte" => o.is_ge(),
                        "$lt" => o.is_lt(),
                        _ => o.is_le(),
                    },
                    None => false,
                },
            }))
        }
        "$in" => {
            let a = args_of(op, &v, 2)?;
            Ok(Value::Bool(match &a[1] {
                Value::Array(h) => h.iter().any(|x| eq(x, &a[0])),
                Value::String(s) => a[0].as_str().is_some_and(|n| s.contains(n)),
                Value::Object(o) => a[0].as_str().is_some_and(|k| o.contains_key(k)),
                _ => false,
            }))
        }
        "$contains" => {
            let a = args_of(op, &v, 2)?;
            Ok(Value::Bool(match &a[0] {
                Value::Array(h) => h.iter().any(|x| eq(x, &a[1])),
                Value::String(s) => a[1].as_str().is_some_and(|n| s.contains(n)),
                Value::Object(o) => a[1].as_str().is_some_and(|k| o.contains_key(k)),
                _ => false,
            }))
        }
        "$add" | "$sub" | "$mul" | "$div" => {
            let a = args_of(op, &v, 2)?;
            let (x, y) = (
                num(&a[0]).ok_or_else(|| format!("{op}: not a number: {}", a[0]))?,
                num(&a[1]).ok_or_else(|| format!("{op}: not a number: {}", a[1]))?,
            );
            if op == "$div" && y == 0.0 {
                return Err("$div: division by zero".into());
            }
            Ok(from_f64(match op {
                "$add" => x + y,
                "$sub" => x - y,
                "$mul" => x * y,
                _ => x / y,
            }))
        }
        "$concat" => {
            let a = v.as_array().ok_or("$concat takes an array")?;
            if !a.is_empty() && a.iter().all(|x| x.is_array() || x.is_null()) {
                let mut out = vec![];
                for x in a {
                    if let Value::Array(l) = x {
                        out.extend(l.iter().cloned());
                    }
                }
                Ok(Value::Array(out))
            } else {
                Ok(Value::String(a.iter().map(to_text).collect()))
            }
        }
        "$get" => {
            let a = args_of(op, &v, 2)?;
            let path = to_text(&a[1]);
            let mut cur = &a[0];
            for s in path.split('.') {
                cur = match cur {
                    Value::Object(o) => o.get(s).unwrap_or(&Value::Null),
                    Value::Array(l) => s
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| l.get(i))
                        .unwrap_or(&Value::Null),
                    _ => &Value::Null,
                };
            }
            Ok(cur.clone())
        }
        "$pluck" => {
            let a = args_of(op, &v, 2)?;
            let field = to_text(&a[1]);
            Ok(Value::Array(
                list_of(op, a[0].clone())?
                    .iter()
                    .map(|o| o.get(&field).cloned().unwrap_or(Value::Null))
                    .collect(),
            ))
        }
        "$flatten" => {
            let mut out = vec![];
            for x in list_of(op, v)? {
                match x {
                    Value::Array(l) => out.extend(l),
                    Value::Null => {}
                    o => out.push(o),
                }
            }
            Ok(Value::Array(out))
        }
        "$compact" => Ok(Value::Array(
            list_of(op, v)?
                .into_iter()
                .filter(|x| !matches!(x, Value::Null | Value::Bool(false)))
                .collect(),
        )),
        "$join" => {
            let a = args_of(op, &v, 2)?;
            let sep = to_text(&a[1]);
            Ok(Value::String(
                list_of(op, a[0].clone())?
                    .iter()
                    .map(to_text)
                    .collect::<Vec<_>>()
                    .join(&sep),
            ))
        }
        "$merge" => {
            let a = v.as_array().ok_or("$merge takes an array of objects")?;
            let mut out = Map::new();
            for x in a {
                match x {
                    Value::Object(o) => out.extend(o.clone()),
                    Value::Null => {}
                    _ => return Err("$merge: expected objects".into()),
                }
            }
            Ok(Value::Object(out))
        }
        "$keys" => Ok(Value::Array(
            v.as_object()
                .map(|o| o.keys().cloned().map(Value::String).collect())
                .unwrap_or_default(),
        )),
        "$str" => Ok(Value::String(to_text(&v))),
        "$json" => Ok(Value::String(v.to_string())),
        "$lower" => Ok(Value::String(to_text(&v).to_lowercase())),
        "$first" => Ok(list_of(op, v)?.into_iter().next().unwrap_or(Value::Null)),
        "$last" => Ok(list_of(op, v)?.pop().unwrap_or(Value::Null)),
        "$slice" => {
            let a = v
                .as_array()
                .filter(|a| a.len() == 2 || a.len() == 3)
                .ok_or("$slice takes [list, from, to?]")?;
            let l = list_of(op, a[0].clone())?;
            let from = num(&a[1]).unwrap_or(0.0).max(0.0) as usize;
            let to = a
                .get(2)
                .and_then(num)
                .map(|f| f.max(0.0) as usize)
                .unwrap_or(l.len());
            Ok(Value::Array(
                l.into_iter()
                    .skip(from)
                    .take(to.saturating_sub(from))
                    .collect(),
            ))
        }
        "$append" => {
            let a = args_of(op, &v, 2)?;
            let mut l = list_of(op, a[0].clone())?;
            l.push(a[1].clone());
            Ok(Value::Array(l))
        }
        "$substr" => {
            let a = v
                .as_array()
                .filter(|a| a.len() == 2 || a.len() == 3)
                .ok_or("$substr takes [text, start, len?]")?;
            let s = to_text(&a[0]);
            let start = num(&a[1]).unwrap_or(0.0).max(0.0) as usize;
            let it = s.chars().skip(start);
            Ok(Value::String(match a.get(2).and_then(num) {
                Some(n) => it.take(n.max(0.0) as usize).collect(),
                None => it.collect(),
            }))
        }
        other => Err(format!("unknown operator `{other}`")),
    }
}

// ---------------------------------------------------------------------------------------------
// Static lint

/// One path reference found by [`lint`].
#[derive(Debug, Clone, PartialEq)]
pub struct PathRef {
    pub root: String,
    pub first: Option<String>,
}

/// Walk an expression collecting path references (given the names already bound by enclosing
/// foreach/operator binders) and unknown operators.
pub fn lint(
    e: &Value,
    bound: &mut Vec<String>,
    refs: &mut Vec<PathRef>,
    problems: &mut Vec<String>,
) {
    match e {
        Value::String(s) => {
            for c in tpl_re().captures_iter(s) {
                let p = c[1].trim();
                if p.is_empty() {
                    problems.push("empty `{{ }}` reference".into());
                    continue;
                }
                let mut it = p.split('.');
                let root = it.next().unwrap_or("").to_string();
                if !root.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    problems.push(format!(
                        "`{p}` is not a path (use $ operators for expressions)"
                    ));
                    continue;
                }
                if !bound.contains(&root) {
                    refs.push(PathRef {
                        root,
                        first: it.next().map(String::from),
                    });
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| lint(x, bound, refs, problems)),
        Value::Object(o) => {
            if o.len() == 1 {
                let (k, v) = o.iter().next().unwrap();
                if k.starts_with('$') {
                    if !OPS.contains(&k.as_str()) {
                        problems.push(format!("unknown operator `{k}`"));
                        return;
                    }
                    if k == "$ref" {
                        if let Some(p) = v.as_str() {
                            lint(
                                &Value::String(format!("{{{{{p}}}}}")),
                                bound,
                                refs,
                                problems,
                            );
                        }
                        return;
                    }
                    if matches!(k.as_str(), "$filter" | "$map" | "$any" | "$all" | "$unique") {
                        if let Value::Object(b) = v {
                            let name = b
                                .get("as")
                                .and_then(Value::as_str)
                                .unwrap_or("item")
                                .to_string();
                            if let Some(i) = b.get("in") {
                                lint(i, bound, refs, problems);
                            }
                            let n0 = bound.len();
                            bound.push(name);
                            bound.push("index".into());
                            for (bk, bv) in b {
                                if bk != "in" && bk != "as" {
                                    lint(bv, bound, refs, problems);
                                }
                            }
                            bound.truncate(n0);
                            return;
                        }
                    }
                    lint(v, bound, refs, problems);
                    return;
                }
            }
            o.values().for_each(|x| lint(x, bound, refs, problems));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(e: Value, base: Value) -> Result<Value, String> {
        let b = base.as_object().cloned().unwrap_or_default();
        let l = Map::new();
        eval(&e, &Env::new(&b, &l))
    }

    #[test]
    fn templates_keep_type_when_whole_and_interpolate_otherwise() {
        let base = json!({"args":{"cr":"CR-7","n":3,"l":[1,2]}});
        assert_eq!(run(json!("{{args.n}}"), base.clone()).unwrap(), json!(3));
        assert_eq!(
            run(json!("{{args.l}}"), base.clone()).unwrap(),
            json!([1, 2])
        );
        assert_eq!(
            run(
                json!("review {{args.cr}} x{{args.n}} {{args.l}}"),
                base.clone()
            )
            .unwrap(),
            json!("review CR-7 x3 [1,2]")
        );
        assert_eq!(run(json!("plain"), base.clone()).unwrap(), json!("plain"));
        assert_eq!(
            run(json!("{{args.missing.deep}}"), base.clone()).unwrap(),
            Value::Null
        );
        assert_eq!(run(json!("{{args.l.1}}"), base.clone()).unwrap(), json!(2));
        assert!(run(json!("{{nope.x}}"), base)
            .unwrap_err()
            .contains("unknown name `nope`"));
    }

    #[test]
    fn literals_and_object_values_evaluate() {
        let base = json!({"vars":{"a":1}});
        assert_eq!(
            run(
                json!({"x":"{{vars.a}}","y":[true,"{{vars.a}}"],"z":null}),
                base
            )
            .unwrap(),
            json!({"x":1,"y":[true,1],"z":null})
        );
    }

    #[test]
    fn comparison_and_logic() {
        let b = json!({"vars":{"dry":1,"max":2}});
        let t = |e: Value| run(e, b.clone()).unwrap();
        assert_eq!(
            t(json!({"$lt":["{{vars.dry}}","{{vars.max}}"]})),
            json!(true)
        );
        assert_eq!(t(json!({"$gte":["{{vars.dry}}",2]})), json!(false));
        assert_eq!(t(json!({"$eq":[1,1.0]})), json!(true));
        assert_eq!(t(json!({"$and":[true,{"$not":false}]})), json!(true));
        assert_eq!(t(json!({"$or":[0,"",null]})), json!(false));
        assert_eq!(t(json!({"$in":["a",["a","b"]]})), json!(true));
        assert_eq!(t(json!({"$if":[{"$truthy":0},"y","n"]})), json!("n"));
        assert_eq!(t(json!({"$default":[null,5]})), json!(5));
        assert_eq!(t(json!({"$add":["{{vars.dry}}",1]})), json!(2));
        assert_eq!(t(json!({"$sub":[3,1.5]})), json!(1.5));
        assert_eq!(t(json!({"$mul":[4,0.5]})), json!(2));
        assert_eq!(t(json!({"$div":[1,4]})), json!(0.25));
        assert!(run(json!({"$div":[1,0]}), json!({})).is_err());
    }

    #[test]
    fn list_operators() {
        let b =
            json!({"vars":{"rounds":[{"bugs":[{"f":"a"},{"f":"b"}]},null,{"bugs":[{"f":"a"}]}]}});
        let t = |e: Value| run(e, b.clone()).unwrap();
        let all = json!({"$flatten":{"$pluck":[{"$compact":"{{vars.rounds}}"},"bugs"]}});
        assert_eq!(t(all.clone()), json!([{"f":"a"},{"f":"b"},{"f":"a"}]));
        assert_eq!(
            t(json!({"$unique":{"in":all.clone(),"by":"{{item.f}}"}})),
            json!([{"f":"a"},{"f":"b"}])
        );
        assert_eq!(
            t(json!({"$map":{"in":all.clone(),"as":"b","do":"{{b.f}}"}})),
            json!(["a", "b", "a"])
        );
        assert_eq!(
            t(json!({"$filter":{"in":all.clone(),"as":"b","where":{"$eq":["{{b.f}}","a"]}}})),
            json!([{"f":"a"},{"f":"a"}])
        );
        assert_eq!(t(json!({"$len":all.clone()})), json!(3));
        assert_eq!(
            t(json!({"$any":{"in":all.clone(),"as":"b","where":{"$eq":["{{b.f}}","b"]}}})),
            json!(true)
        );
        assert_eq!(
            t(json!({"$all":{"in":all,"as":"b","where":{"$eq":["{{b.f}}","b"]}}})),
            json!(false)
        );
        assert_eq!(t(json!({"$concat":[[1],[2,3]]})), json!([1, 2, 3]));
        assert_eq!(t(json!({"$concat":["a",1,"b"]})), json!("a1b"));
        assert_eq!(t(json!({"$join":[["a","b"],", "]})), json!("a, b"));
        assert_eq!(t(json!({"$merge":[{"a":1},{"b":2}]})), json!({"a":1,"b":2}));
        assert_eq!(t(json!({"$slice":[[1,2,3,4],1,3]})), json!([2, 3]));
        assert_eq!(t(json!({"$substr":["abcdef",1,3]})), json!("bcd"));
        assert_eq!(t(json!({"$append":[[1],2]})), json!([1, 2]));
        assert_eq!(t(json!({"$first":[]})), Value::Null);
    }

    #[test]
    fn errors_are_reported() {
        assert!(run(json!({"$nope":1}), json!({}))
            .unwrap_err()
            .contains("unknown operator"));
        assert!(run(json!({"$add":["x",1]}), json!({})).is_err());
        assert!(run(json!({"$len":5}), json!({})).is_err());
    }

    #[test]
    fn lint_finds_refs_and_respects_binders() {
        let e = json!({"$filter":{"in":"{{vars.xs}}","as":"b","where":{"$eq":["{{b.f}}","{{args.k}}"]}}});
        let (mut refs, mut probs) = (vec![], vec![]);
        lint(&e, &mut vec![], &mut refs, &mut probs);
        assert!(probs.is_empty());
        let roots: Vec<&str> = refs.iter().map(|r| r.root.as_str()).collect();
        assert_eq!(roots, ["vars", "args"]);
        let (mut refs, mut probs) = (vec![], vec![]);
        lint(&json!({"$bogus":1}), &mut vec![], &mut refs, &mut probs);
        assert!(probs[0].contains("unknown operator"));
        let (mut refs, mut probs) = (vec![], vec![]);
        lint(&json!("{{ a b }}"), &mut vec![], &mut refs, &mut probs);
        assert!(probs[0].contains("not a path"));
    }
}
