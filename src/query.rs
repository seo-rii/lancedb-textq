//! Compile field-scoped Boolean search into a short list of scans and a membership test.
//! Every scan uses the same authorized snapshot. A NOT can only complement that set.
use std::fmt;

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, Visitor},
};

use crate::{
    error::{Error, Result},
    filter::{self, Filter},
    model::{Attribute, Config, Tokenizer},
    text::{self, MAX_QUERY_BYTES, MAX_QUERY_TERMS, Term},
};

const MAX_NODES: usize = 64;
const MAX_DEPTH: usize = 8;
/// One bit per clause in the membership mask of a row.
const MAX_CLAUSES: usize = 16;

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    #[default]
    All,
    Any,
    Phrase,
    Prefix,
    Exact,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Query {
    And {
        and: Vec<Query>,
    },
    Or {
        or: Vec<Query>,
    },
    Not {
        not: Box<Query>,
    },
    Filter {
        filter: Filter,
    },
    Text {
        q: String,
        fields: Option<Vec<String>>,
        mode: Mode,
    },
}

// As with filters, choose the variant from its keys. An untagged enum would copy
// the remaining input at every nesting level.
impl<'de> Deserialize<'de> for Query {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "lowercase")]
        enum Key {
            And,
            Or,
            Not,
            Filter,
            Q,
            Fields,
            Mode,
        }

        struct QueryVisitor;

        impl<'de> Visitor<'de> for QueryVisitor {
            type Value = Query;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a query object")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Query, A::Error> {
                let mut group = None;
                let (mut q, mut fields, mut mode) = (None, None, None);
                while let Some(key) = map.next_key()? {
                    let repeated = match key {
                        Key::And => group
                            .replace(Query::And {
                                and: map.next_value()?,
                            })
                            .is_some(),
                        Key::Or => group
                            .replace(Query::Or {
                                or: map.next_value()?,
                            })
                            .is_some(),
                        Key::Not => group
                            .replace(Query::Not {
                                not: map.next_value()?,
                            })
                            .is_some(),
                        Key::Filter => group
                            .replace(Query::Filter {
                                filter: map.next_value()?,
                            })
                            .is_some(),
                        Key::Q => q.replace(map.next_value()?).is_some(),
                        // Null must not select every field.
                        Key::Fields => fields.replace(map.next_value::<Vec<_>>()?).is_some(),
                        Key::Mode => mode.replace(map.next_value()?).is_some(),
                    };
                    if repeated {
                        return Err(de::Error::custom("a query object allows one operation"));
                    }
                }
                match (group, q, fields, mode) {
                    (Some(group), None, None, None) => Ok(group),
                    (None, Some(q), fields, mode) => Ok(Query::Text {
                        q,
                        fields,
                        mode: mode.unwrap_or_default(),
                    }),
                    _ => Err(de::Error::custom(
                        "expected one of and, or, not, filter, or q with optional fields and mode",
                    )),
                }
            }
        }

        deserializer.deserialize_map(QueryVisitor)
    }
}

// Null must never widen a query to include every field, or turn a missing expression
// into a request to list the entire index.
pub(crate) fn provided<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Clone, Copy)]
pub(crate) struct Fields {
    mask: u16,
    pub number: bool,
}

impl Fields {
    pub fn includes(self, index: usize) -> bool {
        self.mask & (1 << index) != 0
    }

    /// The same selection without its full-text fields, if a substring field is left.
    fn substrings(mut self, config: &Config) -> Option<Self> {
        let mut found = false;
        for (i, attribute) in config.searchable_attributes.iter().enumerate() {
            match attribute {
                Attribute::Fulltext { .. } => self.mask &= !(1 << i),
                Attribute::Substring { .. } => found |= self.includes(i),
            }
        }
        found.then_some(self)
    }

    /// Whether a selected field can split a word differently next to other words. Such words
    /// must also be searched together.
    pub fn depend_on_context(self, config: &Config) -> bool {
        let attributes = config.searchable_attributes.iter().enumerate();
        attributes.into_iter().any(|(i, attribute)| {
            self.includes(i)
                && matches!(attribute, Attribute::Fulltext { tokenizer, .. } if *tokenizer == Tokenizer::KoDic)
        })
    }

    /// Whether the selected full-text fields all skip this term.
    pub fn ignore(self, config: &Config, term: &str) -> bool {
        let term = text::classify(term);
        let mut fulltext = false;
        for (i, attribute) in config.searchable_attributes.iter().enumerate() {
            let Attribute::Fulltext { tokenizer, .. } = attribute else {
                continue;
            };
            if !self.includes(i) {
                continue;
            }
            fulltext = true;
            match term {
                Term::Punctuation => {}
                Term::Word(word) if !text::has_tokens(*tokenizer, word) => {}
                _ => return false,
            }
        }
        fulltext
    }

    pub fn select(config: &Config, names: Option<&mut [String]>) -> Result<Self> {
        let Some(names) = names else {
            return Ok(Self {
                mask: u16::MAX,
                number: config.number_field.is_some(),
            });
        };
        if !(1..=9).contains(&names.len()) {
            return Err(Error::bad("expected 1 to 9 searchable fields"));
        }
        // The selection is a set. Canonicalize it before deriving a cache key.
        names.sort_unstable();
        let mut selected = Self {
            mask: 0,
            number: false,
        };
        for (j, name) in names.iter().enumerate() {
            if j > 0 && names[j - 1] == *name {
                return Err(Error::bad("duplicate search field"));
            }
            let mut found = config.number_field.as_ref() == Some(name);
            selected.number |= found;
            for (i, attr) in config.searchable_attributes.iter().enumerate() {
                if attr.field() == name {
                    selected.mask |= 1 << i;
                    found = true;
                }
            }
            if !found {
                return Err(Error::bad("unknown search field"));
            }
        }
        Ok(selected)
    }
}

pub(crate) enum Scan {
    Term(String, Fields),
    /// Several words in the same full-text field.
    Body(String, Fields),
    Literal(String, Fields, Mode),
    Filter(String),
}

enum Condition {
    All(Vec<Condition>),
    Any(Vec<Condition>),
    Not(Box<Condition>),
    Leaf(u16),
    Fulltext(u16),
}

impl Condition {
    fn matches(&self, mask: u16, fulltext: u16) -> bool {
        match self {
            Self::All(nodes) => nodes.iter().all(|n| n.matches(mask, fulltext)),
            Self::Any(nodes) => nodes.iter().any(|n| n.matches(mask, fulltext)),
            Self::Not(node) => !node.matches(mask, fulltext),
            Self::Leaf(bit) => mask & bit != 0,
            Self::Fulltext(bits) => fulltext & bits != 0,
        }
    }
}

pub(crate) struct Program {
    condition: Condition,
    /// Every scan with the clauses that its matches satisfy.
    pub scans: Vec<(Scan, u16)>,
    pub positive_text: u16,
}

impl Program {
    /// `fulltext` holds the clauses that matched in a full-text field.
    pub fn matches(&self, mask: u16, fulltext: u16) -> bool {
        self.condition.matches(mask, fulltext)
    }
}

#[derive(Default)]
struct Compiler {
    scans: Vec<(Scan, u16)>,
    clauses: usize,
    positive_text: u16,
    nodes: usize,
    terms: usize,
    bytes: usize,
}

impl Compiler {
    fn scan(&mut self, scan: Scan, score: bool) -> Result<Condition> {
        if self.clauses >= MAX_CLAUSES {
            return Err(Error::bad("query exceeds 16 text or filter scans"));
        }
        let bit = 1_u16 << self.clauses;
        self.clauses += 1;
        if score {
            self.positive_text |= bit;
        }
        self.scans.push((scan, bit));
        Ok(Condition::Leaf(bit))
    }

    fn term(&mut self, term: &str, fields: Fields, score: bool) -> Result<Condition> {
        self.scan(Scan::Term(term.to_owned(), fields), score)
    }

    // Plain search skips a word inside each full-text field that has no tokens for it.
    // Here such a word needs another field that contains it, or a full-text field that
    // matches one of the other words and would have skipped this one.
    fn all(&mut self, config: &Config, q: &str, fields: Fields, score: bool) -> Result<Condition> {
        let (skipped, words): (Vec<_>, Vec<_>) = q
            .split_whitespace()
            .partition(|word| fields.ignore(config, word));
        if words.is_empty() {
            let terms = skipped.iter().map(|word| self.term(word, fields, score));
            return Ok(Condition::All(terms.collect::<Result<_>>()?));
        }
        let first = self.clauses;
        let mut terms = words
            .iter()
            .map(|word| self.term(word, fields, score))
            .collect::<Result<Vec<_>>>()?;
        let matched = (first..self.clauses).fold(0, |bits, i| bits | 1 << i);
        if words.len() + skipped.len() > 1 && fields.depend_on_context(config) {
            self.scans.push((Scan::Body(q.to_owned(), fields), matched));
        }
        for word in skipped {
            let mut found = vec![Condition::Fulltext(matched)];
            if let Some(fields) = fields.substrings(config) {
                found.push(self.term(word, fields, score)?);
            }
            terms.push(Condition::Any(found));
        }
        Ok(Condition::All(terms))
    }

    // A lone question mark must not match every text that contains one.
    fn any(&mut self, config: &Config, q: &str, fields: Fields, score: bool) -> Result<Condition> {
        let searchable = q
            .split_whitespace()
            .any(|word| !fields.ignore(config, word));
        let mut terms = Vec::new();
        for word in q.split_whitespace() {
            let fields = if searchable && fields.ignore(config, word) {
                fields.substrings(config)
            } else {
                Some(fields)
            };
            if let Some(fields) = fields {
                terms.push(self.term(word, fields, score)?);
            }
        }
        Ok(Condition::Any(terms))
    }

    fn visit(
        &mut self,
        config: &Config,
        node: &mut Query,
        depth: usize,
        positive: bool,
    ) -> Result<Condition> {
        self.nodes += 1;
        if depth > MAX_DEPTH || self.nodes > MAX_NODES {
            return Err(Error::bad("query exceeds depth 8 or 64 nodes"));
        }
        match node {
            Query::And { and: children } | Query::Or { or: children } => {
                if children.is_empty() {
                    return Err(Error::bad("query groups cannot be empty"));
                }
                let nodes = children
                    .iter_mut()
                    .map(|child| self.visit(config, child, depth + 1, positive))
                    .collect::<Result<_>>()?;
                Ok(if matches!(node, Query::And { .. }) {
                    Condition::All(nodes)
                } else {
                    Condition::Any(nodes)
                })
            }
            Query::Not { not } => Ok(Condition::Not(Box::new(self.visit(
                config,
                not,
                depth + 1,
                !positive,
            )?))),
            Query::Filter { filter } => {
                let sql = filter::predicate(filter, &config.filterable_attributes, config.format)
                    .map_err(Error::bad)?;
                self.scan(Scan::Filter(sql), false)
            }
            Query::Text { q, fields, mode } => {
                self.bytes += q.len();
                if self.bytes > MAX_QUERY_BYTES || q.contains('\0') {
                    return Err(Error::bad("query text exceeds 1024 bytes or contains NUL"));
                }
                *q = config.format.normalize(q);
                self.terms += q.split_whitespace().count();
                if q.is_empty() || self.terms > MAX_QUERY_TERMS {
                    return Err(Error::bad(
                        "text leaves must be nonempty with up to 16 terms in total",
                    ));
                }
                let fields = Fields::select(config, fields.as_deref_mut())?;
                match mode {
                    Mode::All => self.all(config, q, fields, positive),
                    Mode::Any => self.any(config, q, fields, positive),
                    _ => self.scan(Scan::Literal(q.clone(), fields, *mode), positive),
                }
            }
        }
    }
}

impl Query {
    pub fn compile(&mut self, config: &Config) -> Result<Program> {
        let mut compiler = Compiler::default();
        let condition = compiler.visit(config, self, 1, true)?;
        Ok(Program {
            condition,
            scans: compiler.scans,
            positive_text: compiler.positive_text,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn compile(input: Value) -> Result<Program> {
        let config = serde_json::from_value(json!({
            "name":"files", "searchableAttributes":[{"field":"name","type":"substring"}],
            "filterableAttributes":["type"]
        }))
        .unwrap();
        serde_json::from_value::<Query>(input)
            .unwrap()
            .compile(&config)
    }

    #[test]
    fn negation_changes_membership_and_excludes_negative_terms_from_ranking() {
        let plan = compile(json!({"or":[
            {"and":[{"q":"alpha"},{"not":{"q":"beta"}}]},
            {"and":[{"not":{"not":{"q":"gamma"}}},{"filter":{"field":"type","op":"eq","value":"file"}}]}
        ]})).unwrap();
        assert_eq!(plan.positive_text, 0b0101);
        for mask in 0..16 {
            let expected = mask & 3 == 1 || mask & 12 == 12;
            assert_eq!(plan.matches(mask, 0), expected, "mask {mask:04b}");
        }
    }

    #[test]
    fn expressions_name_exactly_one_operation() {
        for bad in [
            json!({}),
            json!([]),
            json!({"and":[],"or":[]}),
            json!({"q":"x","not":{"q":"y"}}),
            json!({"q":"x","fields":null}),
            json!({"q":"x","mode":null}),
            json!({"fields":["name"]}),
            json!({"q":"x","unknown":1}),
        ] {
            assert!(serde_json::from_value::<Query>(bad).is_err());
        }
        assert!(serde_json::from_str::<Query>(r#"{"q":"x","q":"y"}"#).is_err());
        let query = json!({"and":[{"q":"x","fields":["name"],"mode":"any"}]});
        let parsed: Query = serde_json::from_value(query.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), query);
    }

    #[test]
    fn limits_apply_to_the_entire_tree() {
        let text = json!({"q":"x ".repeat(16)});
        let exact = compile(text).unwrap();
        assert_eq!(exact.positive_text, u16::MAX);
        assert!(exact.matches(u16::MAX, 0));
        assert!(!exact.matches(u16::MAX >> 1, 0));

        let mut group = json!({"q":"x"});
        for _ in 0..3 {
            group = json!({"not":group});
        }
        // Root + 15 groups of 4 nodes + 3 more nodes = 64, with 16 scans.
        let mut children = vec![group.clone(); 15];
        children.push(json!({"not":{"not":{"q":"x"}}}));
        assert!(compile(json!({"or":children})).is_ok());
        children[15] = group;
        assert!(compile(json!({"or":children})).is_err());
    }
}
