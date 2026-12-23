//! Turn a query into the conditions and columns that each scan needs.
use lancedb::expr::{DfExpr, col, contains, expr_to_sql_string, lit};

use crate::{
    auth::Principal,
    columns,
    error::{Error, Result},
    filter,
    model::{Attribute, Config, Search, Tokenizer},
    query::Fields,
    text::{self, Term},
};

/// Limit a scan to live documents that this key can see.
pub(super) fn visibility(principal: &Principal) -> Result<String> {
    let mut scope = col(columns::DELETED).eq(lit(false));
    match principal {
        Principal::Admin => {}
        Principal::Writer { .. } | Principal::Optimizer => return Err(Error::forbidden()),
        Principal::Reader { subject, .. } => {
            let mut allowed = col(columns::PUBLIC).eq(lit(true));
            if let Some(owner) = subject {
                allowed = allowed.or(col(columns::OWNER).eq(lit(owner.clone())));
            }
            scope = scope.and(allowed);
        }
    }
    Ok(expr_to_sql_string(&scope)?)
}

// Authorization lives outside user-supplied AND / OR groups and is applied to
// every scan, including fallback searches, before any rows are counted.
pub(super) fn gate(principal: &Principal, request: &Search, config: &Config) -> Result<String> {
    let mut sql = visibility(principal)?;
    if let Some(filter) = &request.filter {
        let condition = filter::predicate(filter, &config.filterable_attributes, config.format)
            .map_err(Error::bad)?;
        sql = format!("({sql}) AND ({condition})");
    }
    Ok(sql)
}

/// Join conditions as a balanced tree. Planning recurses into it, and a long chain could
/// overflow the stack of its thread.
pub(super) fn join(
    mut conditions: Vec<DfExpr>,
    operator: fn(DfExpr, DfExpr) -> DfExpr,
) -> Option<DfExpr> {
    while conditions.len() > 1 {
        let mut rest = conditions.into_iter();
        let mut pairs = Vec::with_capacity(rest.len().div_ceil(2));
        while let Some(left) = rest.next() {
            pairs.push(match rest.next() {
                Some(right) => operator(left, right),
                None => left,
            });
        }
        conditions = pairs;
    }
    conditions.pop()
}

pub(super) struct Body {
    pub column: String,
    pub tokenizer: Tokenizer,
}

pub(super) struct Plan<'a> {
    pub q: &'a str,
    pub terms: Vec<&'a str>,
    pub substrings: Vec<String>,
    pub substring_match: Option<DfExpr>,
    pub bodies: Vec<Body>,
    /// Words for the full-text tokenizer.
    pub words: Vec<&'a str>,
    /// Text that must appear unchanged in a full-text field.
    pub symbols: Vec<&'a str>,
    pub number: bool,
    /// The shared spelling column covers every substring field.
    pub all_substrings: bool,
    /// The single word that spelling correction can replace.
    pub correctable: Option<&'a str>,
}

impl<'a> Plan<'a> {
    pub fn new(q: &'a str, config: &Config, fields: Fields) -> Self {
        let terms = q.split_whitespace().collect::<Vec<_>>();
        let initials = text::initial_query(q);
        let compact = text::allow_compact(q);
        let number = !q.is_empty() && fields.number && q.bytes().all(|c| c.is_ascii_digit());
        let mut predicates = Vec::new();
        if number {
            predicates.push(col(columns::NUMBER).eq(lit(q.to_owned())));
        }
        let mut substrings = Vec::new();
        let mut bodies = Vec::new();
        let mut all_substrings = true;
        for (i, attr) in config.searchable_attributes.iter().enumerate() {
            let selected = fields.includes(i);
            match attr {
                Attribute::Substring { .. } if !selected => all_substrings = false,
                Attribute::Fulltext { .. } if !selected => (),
                Attribute::Substring {
                    ignore_spaces,
                    korean_initials,
                    ..
                } => {
                    let name = columns::text(i);
                    let found = terms
                        .iter()
                        .map(|term| contains(col(&name), lit((*term).to_owned())))
                        .collect();
                    predicates.extend(join(found, DfExpr::and));
                    if *ignore_spaces && compact {
                        predicates.push(contains(col(columns::compact(i)), lit(text::compact(q))));
                    }
                    if *korean_initials && let Some(initials) = &initials {
                        predicates.push(contains(col(columns::initials(i)), lit(initials.clone())));
                    }
                    substrings.push(name);
                }
                Attribute::Fulltext { tokenizer, .. } => bodies.push(Body {
                    column: columns::body(i),
                    tokenizer: *tokenizer,
                }),
            }
        }
        let (words, symbols) = body_terms(q, &terms);
        let correctable = match terms[..] {
            [term] => match text::classify(term) {
                Term::Word(word) if text::allow_fuzzy(word) => Some(word),
                _ => None,
            },
            _ => None,
        };
        Self {
            q,
            terms,
            substrings,
            substring_match: join(predicates, DfExpr::or),
            bodies,
            words,
            symbols,
            number,
            all_substrings,
            correctable,
        }
    }

    /// Ignore full-text fields, for example to compare whole titles only.
    pub fn substrings_only(mut self) -> Self {
        self.bodies.clear();
        self
    }

    /// Search full-text fields only.
    pub fn bodies_only(mut self) -> Self {
        self.substring_match = None;
        self
    }
}

// The tokenizer handles words. It would reduce C++ to C, so symbols are matched as
// text. Punctuation that ends a sentence belongs to neither.
fn body_terms<'a>(q: &'a str, terms: &[&'a str]) -> (Vec<&'a str>, Vec<&'a str>) {
    // A full-text field has no initials. Look for the letters themselves.
    if text::is_initial_query(q) {
        return (Vec::new(), vec![q]);
    }
    let (mut words, mut symbols) = (Vec::new(), Vec::new());
    for term in terms {
        match text::classify(term) {
            Term::Word(word) => words.push(word),
            Term::Symbol(symbol) => symbols.push(symbol),
            Term::Punctuation => (),
        }
    }
    if words.is_empty() && symbols.is_empty() {
        // Nothing but punctuation is an explicit search for it.
        symbols.push(q);
    }
    (words, symbols)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined_conditions_form_a_shallow_tree() {
        let names = |count: usize| (0..count).map(|i| col(format!("c{i}"))).collect();
        assert!(join(names(0), DfExpr::and).is_none());
        for (count, sql) in [
            (1, "c0"),
            (3, "((c0 AND c1) AND c2)"),
            (5, "(((c0 AND c1) AND (c2 AND c3)) AND c4)"),
        ] {
            let joined = join(names(count), DfExpr::and).unwrap();
            assert_eq!(expr_to_sql_string(&joined).unwrap(), sql);
        }
    }

    #[test]
    fn full_text_terms_separate_words_symbols_and_punctuation() {
        let split = |q: &'static str| body_terms(q, &q.split_whitespace().collect::<Vec<_>>());
        assert_eq!(split("경로 그래프?"), (vec!["경로", "그래프"], vec![]));
        assert_eq!(
            split("c++ tutorial, now"),
            (vec!["tutorial", "now"], vec!["c++"])
        );
        assert_eq!(split("graph ?"), (vec!["graph"], vec![]));
        assert_eq!(split("? !"), (vec![], vec!["? !"]));
        assert_eq!(split("ㄱㄹㅍ ㅌ"), (vec![], vec!["ㄱㄹㅍ ㅌ"]));
    }
}
