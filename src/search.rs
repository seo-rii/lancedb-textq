use std::{cmp::Ordering, collections::HashSet};

use arrow_array::{Array, Float32Array, RecordBatch, StringArray, UInt64Array};
use futures::TryStreamExt;
use lance_index::scalar::{
    FullTextSearchQuery,
    inverted::query::{MatchQuery, Operator},
};
use lancedb::{
    Table,
    expr::{DfExpr, col, contains, expr_to_sql_string, lit},
    query::{ExecutableQuery, HasQuery, Query, QueryBase, Select},
};
use serde_json::Value;

use crate::{
    api::Principal,
    cache::{Page, SearchCache},
    error::{Error, Result},
    filter::{self, Sort},
    model::{Attribute, Config, Document, Results, Search},
    store::Collection,
    text,
};

fn column<'a, T: Array + 'static>(batch: &'a RecordBatch, name: &str) -> Result<&'a T> {
    batch
        .column_by_name(name)
        .and_then(|arr| arr.as_any().downcast_ref::<T>())
        .ok_or_else(|| Error::internal(format!("unexpected result column {name}")))
}

// Authorization lives outside user-supplied AND / OR groups and is applied to
// every scan, including fallback searches, before any rows are counted.
fn gate(principal: &Principal, request: &Search, config: &Config) -> Result<String> {
    let mut scope = col("deleted").eq(lit(false));
    match principal {
        Principal::Admin => {}
        Principal::Writer { .. } => return Err(Error::forbidden()),
        Principal::Reader { subject, .. } => {
            let mut allowed = col("doc_public").eq(lit(true));
            if let Some(owner) = subject {
                allowed = allowed.or(col("doc_owner").eq(lit(owner.clone())));
            }
            scope = scope.and(allowed);
        }
    }
    let mut sql = expr_to_sql_string(&scope)?;
    if let Some(filter) = &request.filter {
        let condition =
            filter::predicate(filter, &config.filterable_attributes).map_err(Error::bad)?;
        sql = format!("({sql}) AND ({condition})");
    }
    Ok(sql)
}

fn any(predicates: Vec<DfExpr>) -> Option<DfExpr> {
    predicates.into_iter().reduce(DfExpr::or)
}

struct Plan<'a> {
    q: &'a str,
    terms: Vec<&'a str>,
    titles: Vec<String>,
    bodies: Vec<String>,
    title_match: Option<DfExpr>,
    number: bool,
    literal: bool,
}

impl<'a> Plan<'a> {
    fn new(q: &'a str, config: &Config) -> Self {
        let terms = q.split_whitespace().collect::<Vec<_>>();
        let initial = text::is_initial_query(q);
        let compact = text::allow_compact(q);
        let literal = initial || q.chars().any(|c| !c.is_alphanumeric() && c != ' ');
        let number =
            !q.is_empty() && config.number_field.is_some() && q.bytes().all(|c| c.is_ascii_digit());
        let mut predicates = Vec::new();
        let mut titles = Vec::new();
        let mut bodies = Vec::new();
        if number {
            predicates.push(col("doc_number").eq(lit(q.to_owned())));
        }
        for (i, attr) in config.searchable_attributes.iter().enumerate() {
            match attr {
                Attribute::Substring {
                    ignore_spaces,
                    korean_initials,
                    ..
                } => {
                    let name = format!("text{i}");
                    if let Some(expr) = terms
                        .iter()
                        .map(|term| contains(col(&name), lit((*term).to_owned())))
                        .reduce(DfExpr::and)
                    {
                        predicates.push(expr);
                    }
                    if *ignore_spaces && compact {
                        predicates
                            .push(contains(col(format!("compact{i}")), lit(text::compact(q))));
                    }
                    if *korean_initials && initial {
                        predicates.push(contains(
                            col(format!("initials{i}")),
                            lit(text::initials(q)),
                        ));
                    }
                    titles.push(name);
                }
                Attribute::Fulltext { .. } => bodies.push(format!("body{i}")),
            }
        }
        Self {
            q,
            terms,
            titles,
            bodies,
            title_match: any(predicates),
            number,
            literal,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Number,
    Exact,
    Substring,
    Normalized,
    Body,
}

struct Hit {
    id: String,
    row: u64,
    sort: Vec<Value>,
    rank: Rank,
    score: f32,
}

struct Window {
    sort: Sort,
    sorted: bool,
    keep: usize,
    hits: Vec<Hit>,
    seen: HashSet<u64>,
}

impl Window {
    fn compare(sort: &Sort, left: &Hit, right: &Hit) -> Ordering {
        sort.compare(&left.sort, &right.sort)
            .then_with(|| left.rank.cmp(&right.rank))
            .then_with(|| right.score.total_cmp(&left.score))
            .then_with(|| left.id.cmp(&right.id))
    }

    // Only the requested page needs full document JSON. Keep a bounded
    // shortlist of ranks and use row IDs to deduplicate title and body hits.
    fn trim(&mut self) {
        if self.hits.len() > self.keep {
            self.hits
                .select_nth_unstable_by(self.keep, |l, r| Self::compare(&self.sort, l, r));
            self.hits.truncate(self.keep);
        }
    }

    async fn scan(&mut self, mut query: Query, plan: &Plan<'_>, mode: Mode) -> Result<()> {
        let mut names = vec!["doc_key"];
        if self.sorted {
            names.push("sort_data");
        }
        if mode == Mode::Title {
            names.extend(plan.titles.iter().map(String::as_str));
            if plan.number {
                names.push("doc_number");
            }
        }
        if mode == Mode::Scored {
            names.push("_score");
            // The SDK sets a top-10 default for FTS. We need every eligible
            // score to compute exact totals, custom sorts and stable tie breaks.
            query.mut_query().limit = None;
        }
        let mut batches = query
            .select(Select::columns(&names))
            .with_row_id()
            .execute()
            .await?;
        while let Some(batch) = batches.try_next().await? {
            let ids = column::<StringArray>(&batch, "doc_key")?;
            let rows = column::<UInt64Array>(&batch, "_rowid")?;
            let sort_data = self
                .sorted
                .then(|| column::<StringArray>(&batch, "sort_data"))
                .transpose()?;
            let scores = (mode == Mode::Scored)
                .then(|| column::<Float32Array>(&batch, "_score"))
                .transpose()?;
            let numbers = (mode == Mode::Title && plan.number)
                .then(|| column::<StringArray>(&batch, "doc_number"))
                .transpose()?;
            let mut titles = Vec::new();
            if mode == Mode::Title {
                for name in &plan.titles {
                    titles.push(column::<StringArray>(&batch, name)?);
                }
            }
            for i in 0..batch.num_rows() {
                let row = rows.value(i);
                if !self.seen.insert(row) {
                    continue;
                }
                let rank = if mode != Mode::Title {
                    Rank::Body
                } else if numbers.is_some_and(|n| n.value(i) == plan.q) {
                    Rank::Number
                } else if titles.iter().any(|t| t.value(i) == plan.q) {
                    Rank::Exact
                } else if titles
                    .iter()
                    .any(|t| plan.terms.iter().all(|term| t.value(i).contains(term)))
                {
                    Rank::Substring
                } else {
                    Rank::Normalized
                };
                let sort = match sort_data {
                    None => Vec::new(),
                    Some(s) => serde_json::from_str(s.value(i)).map_err(Error::internal)?,
                };
                self.hits.push(Hit {
                    id: ids.value(i).to_owned(),
                    row,
                    rank,
                    sort,
                    score: scores.map_or(0., |s| s.value(i)),
                });
                if self.hits.len() >= (self.keep * 2).max(512) {
                    self.trim();
                }
            }
        }
        Ok(())
    }

    async fn documents(&mut self, table: &Table, request: &Search) -> Result<Vec<Value>> {
        self.trim();
        self.hits
            .sort_unstable_by(|l, r| Self::compare(&self.sort, l, r));
        let rows: Vec<_> = self
            .hits
            .iter()
            .skip(request.offset)
            .map(|h| h.row)
            .collect();
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut stream = table
            .take_row_ids(rows)
            .select(Select::columns(&["payload"]))
            .execute()
            .await?;
        let mut hits = Vec::new();
        while let Some(batch) = stream.try_next().await? {
            let data = column::<StringArray>(&batch, "payload")?;
            for i in 0..data.len() {
                let mut doc: Document =
                    serde_json::from_str(data.value(i)).map_err(Error::internal)?;
                if let Some(fields) = &request.attributes_to_retrieve {
                    doc.retain(|name, _| fields.binary_search(name).is_ok());
                }
                hits.push(Value::Object(doc));
            }
        }
        Ok(hits)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Title,
    Unscored,
    Scored,
}

fn fulltext(q: &str, columns: &[String], distance: u32) -> Result<FullTextSearchQuery> {
    let terms = MatchQuery::new(q.to_owned())
        .with_operator(Operator::And)
        .with_fuzziness(Some(distance));
    FullTextSearchQuery::new_query(terms.into())
        .with_columns(columns)
        .map_err(Error::internal)
}

impl Collection {
    pub async fn search(
        &self,
        who: &Principal,
        request: Search,
        cache: &SearchCache,
    ) -> Result<Page> {
        let q = text::normalize(&request.q);
        if request.q.len() > 1024 || q.split_whitespace().count() > 16 || q.contains('\0') {
            return Err(Error::bad(
                "query exceeds 1024 bytes, contains NUL, or has over 16 terms",
            ));
        }
        if !(1..=100).contains(&request.limit) || request.offset > 100_000 {
            return Err(Error::bad(
                "limit must be 1 to 100 and offset at most 100000",
            ));
        }
        let gate = gate(who, &request, &self.config)?;
        let window = Window {
            keep: request.offset + request.limit,
            sorted: !request.sort.is_empty(),
            sort: Sort::parse(&request.sort, &self.config.sortable_attributes)
                .map_err(Error::bad)?,
            hits: Vec::new(),
            seen: HashSet::new(),
        };
        let table = self.snapshot().await?;
        // The gate contains both the effective visibility predicate and the typed filter.
        // Only a validated query against this exact pinned revision may reuse a page.
        let key = cache.key(&table, &self.config, &q, &gate, &request).await;
        cache
            .resolve(key, self.execute(&table, &q, gate, window, request))
            .await
    }

    async fn execute(
        &self,
        table: &Table,
        q: &str,
        gate: String,
        mut window: Window,
        request: Search,
    ) -> Result<Results> {
        let plan = Plan::new(q, &self.config);
        let base = table.query().only_if(gate);
        let mut fuzzy = false;
        if q.is_empty() {
            window.scan(base, &plan, Mode::Unscored).await?;
        } else if table.count_rows(None).await? != 0 {
            if let Some(title_match) = &plan.title_match {
                let titles = base.clone().only_if(expr_to_sql_string(title_match)?);
                window.scan(titles, &plan, Mode::Title).await?;
            }
            if !plan.bodies.is_empty() {
                if plan.literal {
                    // Preserve the distinction between C, C++ and punctuation-heavy queries.
                    let body = any(plan
                        .bodies
                        .iter()
                        .map(|c| contains(col(c), lit(q.to_owned())))
                        .collect())
                    .expect("body columns checked");
                    window
                        .scan(
                            base.clone().only_if(expr_to_sql_string(&body)?),
                            &plan,
                            Mode::Unscored,
                        )
                        .await?;
                } else {
                    let body = base.clone().full_text_search(fulltext(q, &plan.bodies, 0)?);
                    window.scan(body, &plan, Mode::Scored).await?;
                }
            }
            if request.fuzzy && window.seen.is_empty() && text::allow_fuzzy(q) {
                let mut fields = plan.bodies.clone();
                if self.config.has_substring() {
                    fields.push("spelling".into());
                }
                let correction = base.full_text_search(fulltext(q, &fields, 1)?);
                window.scan(correction, &plan, Mode::Scored).await?;
                fuzzy = !window.seen.is_empty();
            }
        }
        let hits = window.documents(table, &request).await?;
        Ok(Results {
            hits,
            total: window.seen.len(),
            offset: request.offset,
            limit: request.limit,
            fuzzy,
        })
    }
}
