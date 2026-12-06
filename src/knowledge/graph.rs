//! Local entity/relation extraction (no model needed) and conservative lexical resolution.
//! An LLM extractor can implement [`Extractor`] later; the store only sees [`Extraction`].
use regex::Regex;
use std::collections::BTreeMap;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entity {
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    pub src: String, // normalized keys
    pub dst: String,
    pub relation: String,
}

#[derive(Debug, Clone, Default)]
pub struct Extraction {
    /// norm key -> entity (first surface form wins)
    pub entities: BTreeMap<String, Entity>,
    pub relations: Vec<Relation>,
}

pub trait Extractor: Send + Sync {
    fn extract(&self, chunk: &str) -> Extraction;
}

pub struct LocalExtractor;

impl Extractor for LocalExtractor {
    fn extract(&self, chunk: &str) -> Extraction {
        extract_local(chunk)
    }
}

/// Conservative lexical resolution key: lowercase alphanumerics with single spaces, a trailing
/// plural `s` folded on words longer than 3 chars (never `ss`/`us`/`is`).
pub fn norm_key(name: &str) -> String {
    let words: Vec<String> = name
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| {
            if w.len() > 3
                && w.ends_with('s')
                && !w.ends_with("ss")
                && !w.ends_with("us")
                && !w.ends_with("is")
            {
                w[..w.len() - 1].to_string()
            } else {
                w.to_string()
            }
        })
        .collect();
    words.join(" ")
}

const STOP: &[&str] = &[
    "the", "this", "that", "these", "those", "a", "an", "and", "or", "but", "if", "then", "when",
    "while", "we", "you", "they", "it", "he", "she", "i", "in", "on", "at", "for", "to", "of",
    "by", "with", "from", "as", "is", "are", "was", "were", "be", "not", "no", "yes", "note",
    "see", "also", "however", "there", "here", "what", "which", "who", "how", "why", "each", "all",
    "any", "some", "use", "using", "after", "before", "so", "our", "your", "their", "its", "can",
    "will", "should", "must", "may", "one", "two",
];

fn re(cell: &'static OnceLock<Regex>, p: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(p).expect("static regex"))
}

fn keep(name: &str) -> bool {
    let n = norm_key(name);
    if n.len() < 2 || n.len() > 80 {
        return false;
    }
    !n.split(' ').all(|w| STOP.contains(&w))
}

pub fn extract_local(chunk: &str) -> Extraction {
    static CODE: OnceLock<Regex> = OnceLock::new();
    static PHRASE: OnceLock<Regex> = OnceLock::new();
    static IDENT: OnceLock<Regex> = OnceLock::new();
    static ACRO: OnceLock<Regex> = OnceLock::new();
    static PATH: OnceLock<Regex> = OnceLock::new();
    static REL: OnceLock<Regex> = OnceLock::new();

    let mut ex = Extraction::default();
    let add = |ex: &mut Extraction, name: &str, kind: &str| {
        let name = name.trim_matches(|c: char| {
            !c.is_alphanumeric() && c != '_' && c != '.' && c != '/' && c != '-'
        });
        if !keep(name) {
            return;
        }
        let k = norm_key(name);
        ex.entities.entry(k).or_insert(Entity {
            name: name.into(),
            kind: kind.into(),
        });
    };
    for c in re(&CODE, r"`([^`\n]{2,60})`").captures_iter(chunk) {
        add(&mut ex, &c[1], "code");
    }
    for m in re(&PATH, r"\b[\w.-]+(?:/[\w.-]+)+\.[A-Za-z]{1,6}\b").find_iter(chunk) {
        add(&mut ex, m.as_str(), "path");
    }
    for m in re(
        &IDENT,
        r"\b(?:[a-z]+_[a-z0-9_]+|[a-z]+(?:[A-Z][a-z0-9]+)+|[A-Z][a-z0-9]+(?:[A-Z][a-z0-9]+)+)\b",
    )
    .find_iter(chunk)
    {
        add(&mut ex, m.as_str(), "identifier");
    }
    for m in re(&ACRO, r"\b[A-Z][A-Z0-9]{1,7}\b").find_iter(chunk) {
        add(&mut ex, m.as_str(), "acronym");
    }
    // Capitalized phrases: 2+ capitalized words, or a single one that is not sentence-initial.
    for m in re(&PHRASE, r"\b[A-Z][a-z]+(?:\s+[A-Z][a-z]+)*\b").find_iter(chunk) {
        let s = m.as_str();
        let multi = s.split_whitespace().count() > 1;
        let before = chunk[..m.start()].trim_end();
        let sentence_start =
            before.is_empty() || before.ends_with(['.', '!', '?', ':', '\n', '#', '-', '*']);
        if multi || !sentence_start {
            add(&mut ex, s, "name");
        }
    }
    // Relations per sentence: verb pattern between known entities, else co-occurrence.
    let known: Vec<(String, String)> = ex
        .entities
        .iter()
        .map(|(k, e)| (k.clone(), e.name.clone()))
        .collect();
    let verbs = re(
        &REL,
        r"(?i)\b(uses|depends on|imports|calls|extends|implements|returns|contains|requires|wraps|reads|writes)\b",
    );
    let mut rels: Vec<Relation> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for sent in chunk.split(['.', '\n', '!', '?']) {
        let sl = sent.to_lowercase();
        let mut here: Vec<(usize, &String)> = known
            .iter()
            .filter_map(|(k, n)| sl.find(&n.to_lowercase()).map(|p| (p, k)))
            .collect();
        here.sort();
        here.dedup_by(|a, b| a.1 == b.1);
        if here.len() < 2 {
            continue;
        }
        let verb = verbs
            .find(sent)
            .map(|m| (m.start(), m.as_str().to_lowercase()));
        for i in 0..here.len().min(6) {
            for j in i + 1..here.len().min(6) {
                let (a, b) = (here[i].1, here[j].1);
                let relation = match &verb {
                    Some((vp, v)) if here[i].0 < *vp && *vp < here[j].0 => v.replace(' ', "_"),
                    _ => "related_to".into(),
                };
                if seen.insert((a.clone(), b.clone(), relation.clone())) {
                    rels.push(Relation {
                        src: a.clone(),
                        dst: b.clone(),
                        relation,
                    });
                }
            }
        }
        if rels.len() >= 40 {
            break;
        }
    }
    ex.relations = rels;
    ex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_resolves_case_plural_punct() {
        assert_eq!(norm_key("Auth Services"), norm_key("auth service"));
        assert_eq!(norm_key("session_store"), "session store");
        assert_ne!(norm_key("class"), "clas");
        assert_eq!(norm_key("Bus"), "bus");
    }

    #[test]
    fn extracts_entities_and_relations() {
        let t = "The `SessionStore` uses Bedrock Converse for turns. See src/store/sessions.rs for details. \
                 MCP servers call tool_runner. Today it works.";
        let e = extract_local(t);
        let keys: Vec<&String> = e.entities.keys().collect();
        assert!(keys.contains(&&norm_key("SessionStore")), "{keys:?}");
        assert!(keys.contains(&&norm_key("Bedrock Converse")), "{keys:?}");
        assert!(keys.contains(&&norm_key("src/store/sessions.rs")));
        assert!(keys.contains(&&norm_key("MCP")));
        assert!(keys.contains(&&norm_key("tool_runner")));
        // sentence-initial single word "Today"/"The" is not an entity
        assert!(!keys
            .iter()
            .any(|k| k.as_str() == "today" || k.as_str() == "the"));
        let r = e
            .relations
            .iter()
            .find(|r| r.src == norm_key("SessionStore") && r.dst == norm_key("Bedrock Converse"))
            .expect("relation");
        assert_eq!(r.relation, "uses");
    }

    #[test]
    fn empty_and_stop_only() {
        assert!(extract_local("the and of").entities.is_empty());
        assert!(extract_local("").relations.is_empty());
    }
}
