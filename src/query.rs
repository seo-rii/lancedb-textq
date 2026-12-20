//! Compile field-scoped Boolean search into a short list of scans and a membership test.
//! Every scan uses the same authorized snapshot. A NOT can only complement that set.
use serde::{Deserialize, Serialize};

use crate::{
    error::{Error, Result},
    filter::{self, Filter},
    model::Config,
    text,
};

const MAX_NODES: usize = 64;
const MAX_DEPTH: usize = 8;
const MAX_TERMS: usize = 16;
const MAX_BYTES: usize = 1024;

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

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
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
        #[serde(default, deserialize_with = "provided")]
        fields: Option<Vec<String>>,
        #[serde(default)]
        mode: Mode,
    },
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
    Literal(String, Fields, Mode),
    Filter(String),
}

enum Condition {
    All(Vec<Condition>),
    Any(Vec<Condition>),
    Not(Box<Condition>),
    Leaf(u16),
}

impl Condition {
    fn matches(&self, mask: u16) -> bool {
        match self {
            Self::All(nodes) => nodes.iter().all(|n| n.matches(mask)),
            Self::Any(nodes) => nodes.iter().any(|n| n.matches(mask)),
            Self::Not(node) => !node.matches(mask),
            Self::Leaf(bit) => mask & bit != 0,
        }
    }
}

pub(crate) struct Program {
    condition: Condition,
    pub scans: Vec<Scan>,
    pub positive_text: u16,
}

impl Program {
    pub fn matches(&self, mask: u16) -> bool {
        self.condition.matches(mask)
    }
}

#[derive(Default)]
struct Compiler {
    scans: Vec<Scan>,
    positive_text: u16,
    nodes: usize,
    terms: usize,
    bytes: usize,
}

impl Compiler {
    fn scan(&mut self, scan: Scan, score: bool) -> Result<Condition> {
        if self.scans.len() >= MAX_TERMS {
            return Err(Error::bad("query exceeds 16 text or filter scans"));
        }
        let bit = 1_u16 << self.scans.len();
        if score {
            self.positive_text |= bit;
        }
        self.scans.push(scan);
        Ok(Condition::Leaf(bit))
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
                let sql =
                    filter::predicate(filter, &config.filterable_attributes).map_err(Error::bad)?;
                self.scan(Scan::Filter(sql), false)
            }
            Query::Text { q, fields, mode } => {
                self.bytes += q.len();
                if self.bytes > MAX_BYTES || q.contains('\0') {
                    return Err(Error::bad("query text exceeds 1024 bytes or contains NUL"));
                }
                *q = text::normalize(q);
                self.terms += q.split_whitespace().count();
                if q.is_empty() || self.terms > MAX_TERMS {
                    return Err(Error::bad(
                        "text leaves must be nonempty with up to 16 terms in total",
                    ));
                }
                let fields = Fields::select(config, fields.as_deref_mut())?;
                match mode {
                    Mode::All | Mode::Any => {
                        let terms = q
                            .split_whitespace()
                            .map(|term| self.scan(Scan::Term(term.to_owned(), fields), positive))
                            .collect::<Result<_>>()?;
                        Ok(if matches!(mode, Mode::All) {
                            Condition::All(terms)
                        } else {
                            Condition::Any(terms)
                        })
                    }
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
            assert_eq!(plan.matches(mask), expected, "mask {mask:04b}");
        }
    }

    #[test]
    fn limits_apply_to_the_entire_tree() {
        let text = json!({"q":"x ".repeat(16)});
        let exact = compile(text).unwrap();
        assert_eq!(exact.positive_text, u16::MAX);
        assert!(exact.matches(u16::MAX));
        assert!(!exact.matches(u16::MAX >> 1));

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
