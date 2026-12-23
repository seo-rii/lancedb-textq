//! Validate a request, choose the scans for it and assemble the page.
pub(crate) mod hybrid;
mod parallel;
mod plan;
mod scan;
mod spelling;
mod window;

use std::collections::{HashMap, HashSet};

use arrow_array::{Array, RecordBatch, StringArray};
use futures::TryStreamExt;
use lancedb::{
    Table,
    expr::{col, expr_to_sql_string, lit},
    query::{ExecutableQuery, QueryBase, Select},
};
use serde_json::value::RawValue;

use self::{
    plan::Plan,
    scan::{Collector, Source},
    window::{Evidence, Rank, Window},
};
use crate::{
    auth::Principal,
    cache::{Page, SearchCache},
    columns, document,
    error::{Error, Result},
    facets::Facets,
    filter::Sort,
    model::{self, Results, Search},
    query::{Fields, Program, Scan},
    store::Collection,
    text::{MAX_QUERY_BYTES, MAX_QUERY_TERMS},
};

/// Listing more documents than this in advance would take too long.
const MAX_LISTED: usize = 100_000;

/// A random word that a search tries to correct, so it consists of letters only.
fn unknown_word() -> String {
    let digits = uuid::Uuid::new_v4().simple().to_string();
    let letter = |digit| match digit {
        '0'..='9' => (digit as u8 - b'0' + b'g') as char,
        letter => letter,
    };
    digits.chars().map(letter).collect()
}

pub(crate) fn column<'a, T: Array + 'static>(batch: &'a RecordBatch, name: &str) -> Result<&'a T> {
    batch
        .column_by_name(name)
        .and_then(|arr| arr.as_any().downcast_ref::<T>())
        .ok_or_else(|| Error::internal(format!("unexpected result column {name}")))
}

enum Input<'a> {
    Simple(&'a str, Fields),
    Boolean(Program),
    Natural(hybrid::Analyzed<'a>),
}

impl Collection {
    pub async fn search(
        &self,
        who: &Principal,
        mut request: Search,
        cache: &SearchCache,
    ) -> Result<Page> {
        let q = self.config.format.normalize(&request.q);
        if request.q.len() > MAX_QUERY_BYTES
            || q.split_whitespace().count() > MAX_QUERY_TERMS
            || q.contains('\0')
        {
            return Err(Error::bad(
                "query exceeds 1024 bytes, contains NUL, or has over 16 terms",
            ));
        }
        if !(1..=100).contains(&request.limit) || request.offset > 100_000 {
            return Err(Error::bad(
                "limit must be 1 to 100 and offset at most 100000",
            ));
        }
        let mut gate = plan::gate(who, &request, &self.config)?;
        let input = match &mut request.query {
            Some(query) => {
                if request.natural.is_some()
                    || !q.is_empty()
                    || request.restrict_searchable_attributes.is_some()
                    || request.fuzzy == Some(true)
                {
                    return Err(Error::bad(
                        "query cannot be combined with natural, q, restrictSearchableAttributes or fuzzy:true",
                    ));
                }
                Input::Boolean(query.compile(&self.config)?)
            }
            None => {
                let names = request.restrict_searchable_attributes.as_deref_mut();
                let fields = Fields::select(&self.config, names)?;
                if let Some(options) = &mut request.natural {
                    if request.fuzzy == Some(true) {
                        return Err(Error::bad("natural cannot be combined with fuzzy:true"));
                    }
                    let plan = options.analyze(self, &q, fields, &mut gate)?;
                    Input::Natural(plan)
                } else {
                    Input::Simple(&q, fields)
                }
            }
        };
        let facets = Facets::new(
            &request.facets,
            request.max_values_per_facet,
            &self.config.filterable_attributes,
        )?;
        request.facets.sort_unstable();
        let sort =
            Sort::parse(&request.sort, &self.config.sortable_attributes).map_err(Error::bad)?;
        let (q, gate, sort, facets) = (&q, &gate, &sort, &facets);
        let (request, input) = (&request, &input);
        let run = |table: Table| async move {
            // The gate contains both the effective visibility predicate and the typed filter.
            // Only a validated query against this exact pinned revision may reuse a page.
            let profile = &self.profile.revision;
            let key = cache
                .key(&table, &self.config, q, gate, request, profile)
                .await;
            let window = Window {
                keep: request.offset + request.limit,
                sorted: !request.sort.is_empty(),
                sort: sort.clone(),
                hits: Vec::new(),
                seen: HashSet::new(),
                repeats: false,
                facets: facets.clone(),
            };
            // Keep the full query plan off the handler stack while the cache
            // coalesces misses, including the nested embedding-cache operation.
            let run = Box::pin(self.execute(&table, gate, window, request, input, cache));
            cache.resolve(key, run).await
        };
        // Nobody should pay for an embedding that belongs to an outdated search.
        let hybrid = request.natural.as_ref().and_then(|n| n.initial_status());
        self.read(hybrid.is_none(), run).await
    }

    /// Load what every search needs with two of them.
    pub async fn warm(&self, cache: &SearchCache) -> Result<()> {
        // Correcting a word that nobody wrote opens every index for text.
        let word = unknown_word();
        let mut searches = vec![serde_json::json!({"q": word})];
        // Listing the documents opens the data files.
        if self.snapshot().await?.count_rows(None).await? <= MAX_LISTED {
            searches.push(serde_json::json!({"limit": 1}));
        }
        // No cache has a page for this reader, who also needs the index of owners.
        let reader = Principal::Reader {
            indexes: Default::default(),
            subject: Some(word),
        };
        for request in searches {
            let request = serde_json::from_value(request).map_err(Error::internal)?;
            self.search(&reader, request, cache).await?;
        }
        Ok(())
    }

    /// One document by ID, under the same visibility rules as a search.
    pub async fn document(&self, who: &Principal, id: &str) -> Result<Box<RawValue>> {
        model::check_id(id)?;
        let key = expr_to_sql_string(&col(columns::DOC_KEY).eq(lit(id.to_owned())))?;
        let visible = plan::visibility(who)?;
        self.read(true, |table| Self::lookup(table, &visible, &key))
            .await
    }

    async fn lookup(table: Table, visible: &str, key: &str) -> Result<Box<RawValue>> {
        let mut stream = table
            .query()
            .only_if(visible)
            .only_if(key)
            .select(Select::columns(&[columns::PAYLOAD]))
            .execute()
            .await?;
        while let Some(batch) = stream.try_next().await? {
            if batch.num_rows() != 0 {
                let payload = column::<StringArray>(&batch, columns::PAYLOAD)?.value(0);
                return document::project(payload, None);
            }
        }
        // A hidden document is indistinguishable from a missing one.
        Err(Error::document_not_found())
    }

    async fn execute(
        &self,
        table: &Table,
        gate: &str,
        mut window: Window,
        request: &Search,
        input: &Input<'_>,
        cache: &SearchCache,
    ) -> Result<Results> {
        let base = table.query().only_if(gate);
        let mut fuzzy = false;
        let mut semantic = request.natural.as_ref().and_then(|n| n.initial_status());
        match input {
            Input::Simple("", _) => {
                Collector::Page(&mut window)
                    .scan(base, Source::Unscored(Rank::Fulltext))
                    .await?;
            }
            _ if table.count_rows(None).await? == 0 => {}
            Input::Natural(plan) => {
                semantic = plan.run(self, table, &base, &mut window, cache).await?;
            }
            Input::Simple(q, fields) => {
                let plan = Plan::new(q, &self.config, *fields);
                Collector::Page(&mut window).term(&base, &plan).await?;
                if request.fuzzy.unwrap_or(true) && window.seen.is_empty() {
                    Collector::Page(&mut window).fuzzy(base, &plan).await?;
                    fuzzy = !window.seen.is_empty();
                }
            }
            Input::Boolean(program) => {
                let mut rows = HashMap::new();
                let plans: Vec<_> = program
                    .scans
                    .iter()
                    .map(|(scan, _)| match scan {
                        Scan::Term(term, fields) | Scan::Literal(term, fields, _) => {
                            Some(Plan::new(term, &self.config, *fields))
                        }
                        Scan::Body(text, fields) => {
                            Some(Plan::new(text, &self.config, *fields).bodies_only())
                        }
                        Scan::Filter(_) => None,
                    })
                    .collect();
                let mut scans = Vec::new();
                for (i, ((scan, _), plan)) in program.scans.iter().zip(&plans).enumerate() {
                    let found = match (scan, plan) {
                        (Scan::Filter(condition), _) => vec![(
                            base.clone().only_if(condition),
                            Source::Unscored(Rank::Fulltext),
                        )],
                        (Scan::Literal(_, _, mode), Some(plan)) => {
                            scan::literal(&base, plan, *mode)?
                        }
                        (_, Some(plan)) => scan::term(&base, plan)?,
                        (_, None) => unreachable!("only filters have no plan"),
                    };
                    scans.extend(found.into_iter().map(|found| (i, found)));
                }
                let mut scans = scan::terms(scans);
                while let Some((scan, source)) = scans.next() {
                    let bits = program.scans[scan].1;
                    Collector::Leaf {
                        rows: &mut rows,
                        scan,
                        bits,
                        score: program.positive_text & bits != 0,
                    }
                    .collect_all(source, &mut scans)
                    .await?;
                }
                window.resolve(table, &base, Some(program), rows).await?;
            }
        }
        let hits = window.documents(table, request).await?;
        let facets = window.facets.finish()?;
        Ok(Results {
            hits,
            facets,
            total: window.seen.len(),
            offset: request.offset,
            limit: request.limit,
            fuzzy,
            semantic,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_word_can_be_corrected() {
        let words = [unknown_word(), unknown_word()];
        assert!(words.iter().all(|word| crate::text::allow_fuzzy(word)));
        assert_ne!(words[0], words[1]);
    }
}
