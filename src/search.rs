pub(crate) mod hybrid;

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
};

use arrow_array::{Array, Float32Array, RecordBatch, StringArray, UInt64Array};
use futures::TryStreamExt;
use lance_index::scalar::{
    FullTextSearchQuery,
    inverted::query::{MatchQuery, Operator},
};
use lancedb::{
    Table,
    expr::{DfExpr, col, contains, expr_to_sql_string, is_in, lit},
    query::{ExecutableQuery, HasQuery, Query, QueryBase, QueryExecutionOptions, Select},
};
use serde_json::Value;

use crate::{
    api::Principal,
    cache::{Page, SearchCache},
    error::{Error, Result},
    facets::Facets,
    filter::{self, Sort},
    model::{Attribute, Config, Document, Results, Search},
    query::{Fields, Mode as TextMode, Program, Scan},
    store::Collection,
    text,
};

pub(crate) fn column<'a, T: Array + 'static>(batch: &'a RecordBatch, name: &str) -> Result<&'a T> {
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
    substrings: Vec<String>,
    fulltext_fields: Vec<String>,
    substring_match: Option<DfExpr>,
    number: bool,
    literal: bool,
    all_substrings: bool,
}

impl<'a> Plan<'a> {
    fn new(q: &'a str, config: &Config, fields: Fields) -> Self {
        let terms = q.split_whitespace().collect::<Vec<_>>();
        let initial = text::is_initial_query(q);
        let compact = text::allow_compact(q);
        let literal = initial || q.chars().any(|c| !c.is_alphanumeric() && c != ' ');
        let number = !q.is_empty() && fields.number && q.bytes().all(|c| c.is_ascii_digit());
        let mut predicates = Vec::new();
        let mut substrings = Vec::new();
        let mut fulltext_fields = Vec::new();
        if number {
            predicates.push(col("doc_number").eq(lit(q.to_owned())));
        }
        let mut all_substrings = true;
        for (i, attr) in config.searchable_attributes.iter().enumerate() {
            if !fields.includes(i) {
                if matches!(attr, Attribute::Substring { .. }) {
                    all_substrings = false;
                }
                continue;
            }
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
                    substrings.push(name);
                }
                Attribute::Fulltext { .. } => fulltext_fields.push(format!("body{i}")),
            }
        }
        Self {
            q,
            terms,
            substrings,
            fulltext_fields,
            substring_match: any(predicates),
            number,
            literal,
            all_substrings,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Number,
    Exact,
    Substring,
    Normalized,
    Fulltext,
}

struct Hit {
    id: String,
    row: u64,
    sort: Vec<Value>,
    rank: Rank,
    score: f32,
    coverage: u32,
}

struct Window {
    sort: Sort,
    sorted: bool,
    keep: usize,
    hits: Vec<Hit>,
    seen: HashSet<u64>,
    facets: Facets,
}

impl Window {
    fn columns(&self) -> Vec<&str> {
        let mut columns = vec!["doc_key"];
        if self.sorted {
            columns.push("sort_data");
        }
        columns.extend(self.facets.columns());
        columns
    }

    fn options(&self) -> QueryExecutionOptions {
        let mut options = QueryExecutionOptions::default();
        let fields = self.facets.columns().len();
        if fields > 0 {
            // Bound the number of multi-valued lists in each output batch.
            options.max_batch_length = 256 / fields as u32;
        }
        options
    }

    fn compare(sort: &Sort, left: &Hit, right: &Hit) -> Ordering {
        sort.compare(&left.sort, &right.sort)
            .then_with(|| left.rank.cmp(&right.rank))
            .then_with(|| right.coverage.cmp(&left.coverage))
            .then_with(|| right.score.total_cmp(&left.score))
            .then_with(|| left.id.cmp(&right.id))
    }

    // Only the requested page needs full document JSON. Keep a bounded
    // shortlist of ranks and use row IDs to deduplicate substring and full-text hits.
    fn trim(&mut self) {
        if self.hits.len() > self.keep {
            self.hits
                .select_nth_unstable_by(self.keep, |l, r| Self::compare(&self.sort, l, r));
            self.hits.truncate(self.keep);
        }
    }

    fn add(&mut self, id: &str, row: u64, sort: Option<&str>, evidence: Evidence) -> Result<bool> {
        if !self.seen.insert(row) {
            return Ok(false);
        }
        let sort = match sort {
            None => Vec::new(),
            Some(data) => serde_json::from_str(data).map_err(Error::internal)?,
        };
        self.hits.push(Hit {
            id: id.to_owned(),
            row,
            rank: evidence.rank,
            sort,
            score: evidence.score,
            coverage: evidence.mask.count_ones(),
        });
        if self.hits.len() >= (self.keep * 2).max(512) {
            self.trim();
        }
        Ok(true)
    }

    // Positive expressions can use sparse lookups. For a query such as NOT X, rows
    // matching no leaf may qualify too. Stream their keys through the original
    // visibility gate instead of computing the complement against the whole index.
    async fn resolve(
        &mut self,
        table: &Table,
        base: &Query,
        program: Option<&Program>,
        mut evidence: HashMap<u64, Evidence>,
    ) -> Result<()> {
        let projection = Select::columns(&self.columns());
        let options = self.options();
        let counting = self.facets.columns().len() != 0;
        let mut accepted = Vec::new();
        // Natural and hybrid candidates already have their final membership.
        let matches = |mask| program.is_none_or(|p| p.matches(mask));
        let complement = program.is_some_and(|p| p.matches(0));
        let mut rows = Vec::new();
        if !complement {
            rows.extend(
                evidence
                    .iter()
                    .filter_map(|(&row, item)| matches(item.mask).then_some(row)),
            );
            rows.sort_unstable();
        }
        let mut chunks = rows.chunks(2048);
        loop {
            let query = if complement {
                base.clone()
            } else if let Some(chunk) = chunks.next() {
                // Only previously authorized IDs from this exact snapshot. Order
                // is irrelevant here, so stream matches without restoring input order.
                let ids = chunk.iter().copied().map(lit).collect();
                table.query().only_if_expr(is_in(col("_rowid"), ids))
            } else {
                break;
            };
            let mut stream = query
                .select(projection.clone())
                .with_row_id()
                .execute_with_options(options.clone())
                .await?;
            while let Some(batch) = stream.try_next().await? {
                accepted.clear();
                let ids = column::<StringArray>(&batch, "doc_key")?;
                let row_ids = column::<UInt64Array>(&batch, "_rowid")?;
                let sort = self
                    .sorted
                    .then(|| column::<StringArray>(&batch, "sort_data"))
                    .transpose()?;
                for i in 0..batch.num_rows() {
                    let row = row_ids.value(i);
                    let mut item = evidence.remove(&row).unwrap_or_default();
                    if !matches(item.mask) {
                        continue;
                    }
                    if let Some(program) = program {
                        item.mask &= program.positive_text;
                    }
                    if self.add(ids.value(i), row, sort.map(|s| s.value(i)), item)? && counting {
                        accepted.push(i);
                    }
                }
                self.facets.count(&batch, &accepted)?;
            }
            if complement {
                break;
            }
        }
        if !complement && self.seen.len() != rows.len() {
            return Err(Error::internal("incomplete search result keys"));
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

#[derive(Clone, Copy)]
enum Source<'a> {
    Substring(&'a Plan<'a>),
    Unscored(Rank),
    Fulltext,
    ScopedSpelling(&'a Plan<'a>),
}

fn fulltext(q: &str, columns: &[String], distance: u32) -> Result<FullTextSearchQuery> {
    let terms = MatchQuery::new(q.to_owned())
        .with_operator(Operator::And)
        .with_fuzziness(Some(distance));
    FullTextSearchQuery::new_query(terms.into())
        .with_columns(columns)
        .map_err(Error::internal)
}

// One entry per distinct row across all Boolean leaves. No payloads or text
// survive a scan. The ordinary q path keeps the original bounded shortlist.
struct Evidence {
    mask: u16,
    rank: Rank,
    score: f32,
}

impl Default for Evidence {
    fn default() -> Self {
        Self {
            mask: 0,
            rank: Rank::Fulltext,
            score: 0.,
        }
    }
}

fn check_candidate_limit<T>(rows: &HashMap<u64, T>, row: u64) -> Result<()> {
    if rows.len() >= 1_000_000 && !rows.contains_key(&row) {
        return Err(Error::bad(
            "query exceeds one million candidate rows, narrow the top-level filter",
        ));
    }
    Ok(())
}

enum Collector<'a> {
    Page(&'a mut Window),
    Concept(&'a mut (dyn FnMut(u64, Rank, f32) -> Result<()> + Send)),
    Leaf {
        rows: &'a mut HashMap<u64, Evidence>,
        bit: u16,
        score: bool,
    },
}

impl Collector<'_> {
    // True only for a newly accepted final result, never for an intermediate clause.
    fn collect(
        &mut self,
        id: &str,
        row: u64,
        sort: Option<&str>,
        rank: Rank,
        score: f32,
    ) -> Result<bool> {
        match self {
            Self::Concept(record) => {
                record(row, rank, score)?;
                Ok(false)
            }
            Self::Page(window) => window.add(
                id,
                row,
                sort,
                Evidence {
                    mask: 0,
                    rank,
                    score,
                },
            ),
            Self::Leaf {
                rows,
                bit,
                score: scoring,
            } => {
                check_candidate_limit(rows, row)?;
                let item = rows.entry(row).or_default();
                // An indexed term may match through both substring and full-text
                // scans. The higher-priority substring scan always runs first.
                if item.mask & *bit == 0 {
                    item.mask |= *bit;
                    if *scoring {
                        item.rank = item.rank.min(rank);
                        item.score += score;
                    }
                }
                Ok(false)
            }
        }
    }

    async fn scan(&mut self, mut query: Query, source: Source<'_>) -> Result<()> {
        let (mut names, sorted, counting, options) = match self {
            Self::Page(w) => (
                w.columns(),
                w.sorted,
                w.facets.columns().len() != 0,
                w.options(),
            ),
            Self::Leaf { .. } | Self::Concept(_) => {
                (Vec::new(), false, false, QueryExecutionOptions::default())
            }
        };
        let columns = match source {
            Source::Substring(plan) | Source::ScopedSpelling(plan) => plan.substrings.as_slice(),
            _ => &[],
        };
        names.extend(columns.iter().map(String::as_str));
        let numbered = matches!(source, Source::Substring(plan) if plan.number);
        if numbered {
            names.push("doc_number");
        }
        if matches!(source, Source::Fulltext | Source::ScopedSpelling(_)) {
            names.push("_score");
            // The SDK sets a top-10 default for FTS. We need every eligible
            // score to compute exact totals, custom sorts and stable tie breaks.
            query.mut_query().limit = None;
        }
        let mut batches = query
            .select(Select::columns(&names))
            .with_row_id()
            .execute_with_options(options)
            .await?;
        let mut accepted = Vec::new();
        while let Some(batch) = batches.try_next().await? {
            accepted.clear();
            // Intermediate scans need only row IDs. Resolve keys just once
            // for the authorized union before pagination.
            let ids = matches!(self, Self::Page(_))
                .then(|| column::<StringArray>(&batch, "doc_key"))
                .transpose()?;
            let rows = column::<UInt64Array>(&batch, "_rowid")?;
            let sort_data = sorted
                .then(|| column::<StringArray>(&batch, "sort_data"))
                .transpose()?;
            let scores = matches!(source, Source::Fulltext)
                .then(|| column::<Float32Array>(&batch, "_score"))
                .transpose()?;
            let numbers = numbered
                .then(|| column::<StringArray>(&batch, "doc_number"))
                .transpose()?;
            let texts = columns
                .iter()
                .map(|name| column::<StringArray>(&batch, name))
                .collect::<Result<Vec<_>>>()?;
            for i in 0..batch.num_rows() {
                let rank = match source {
                    Source::Unscored(rank) => rank,
                    Source::Fulltext => Rank::Fulltext,
                    Source::ScopedSpelling(plan) => {
                        if !texts.iter().any(|t| word_matches(t.value(i), plan.q)) {
                            continue;
                        }
                        Rank::Fulltext
                    }
                    Source::Substring(plan) => {
                        if numbers.is_some_and(|n| n.value(i) == plan.q) {
                            Rank::Number
                        } else if texts.iter().any(|t| t.value(i) == plan.q) {
                            Rank::Exact
                        } else if texts
                            .iter()
                            .any(|t| plan.terms.iter().all(|term| t.value(i).contains(term)))
                        {
                            Rank::Substring
                        } else {
                            Rank::Normalized
                        }
                    }
                };
                let score = scores.map_or(0., |s| s.value(i));
                if self.collect(
                    ids.map_or("", |ids| ids.value(i)),
                    rows.value(i),
                    sort_data.map(|s| s.value(i)),
                    rank,
                    score,
                )? && counting
                {
                    accepted.push(i);
                }
            }
            if let Self::Page(window) = self {
                window.facets.count(&batch, &accepted)?;
            }
        }
        Ok(())
    }

    async fn term(&mut self, base: &Query, plan: &Plan<'_>) -> Result<()> {
        if let Some(substring_match) = &plan.substring_match {
            let substrings = base.clone().only_if(expr_to_sql_string(substring_match)?);
            self.scan(substrings, Source::Substring(plan)).await?;
        }
        if !plan.fulltext_fields.is_empty() {
            if plan.literal {
                // Preserve symbols such as C++ and queries made of initial consonants.
                let expr = any(plan
                    .fulltext_fields
                    .iter()
                    .map(|c| contains(col(c), lit(plan.q.to_owned())))
                    .collect())
                .expect("body columns checked");
                self.scan(
                    base.clone().only_if(expr_to_sql_string(&expr)?),
                    Source::Unscored(Rank::Fulltext),
                )
                .await?;
            } else {
                let body =
                    base.clone()
                        .full_text_search(fulltext(plan.q, &plan.fulltext_fields, 0)?);
                self.scan(body, Source::Fulltext).await?;
            }
        }
        Ok(())
    }

    async fn literal(&mut self, base: &Query, plan: &Plan<'_>, mode: TextMode) -> Result<()> {
        let mut conditions = Vec::new();
        let value = lit(plan.q.to_owned());
        if plan.number {
            conditions.push(expr_to_sql_string(&col("doc_number").eq(value.clone()))?);
        }
        for name in plan.substrings.iter().chain(&plan.fulltext_fields) {
            let sql = match mode {
                TextMode::Phrase => expr_to_sql_string(&contains(col(name), value.clone()))?,
                TextMode::Exact => expr_to_sql_string(&col(name).eq(value.clone()))?,
                TextMode::Prefix => format!("starts_with({name}, {})", expr_to_sql_string(&value)?),
                _ => unreachable!("non-literal query mode"),
            };
            conditions.push(sql);
        }
        if conditions.is_empty() {
            return Ok(());
        }
        let rank = if matches!(mode, TextMode::Exact) {
            Rank::Exact
        } else {
            Rank::Substring
        };
        self.scan(
            base.clone()
                .only_if(format!("({})", conditions.join(" OR "))),
            Source::Unscored(rank),
        )
        .await
    }

    async fn fuzzy(&mut self, base: Query, plan: &Plan<'_>) -> Result<()> {
        let mut fields = plan.fulltext_fields.clone();
        if plan.all_substrings && !plan.substrings.is_empty() {
            fields.push("spelling".into());
        }
        if !fields.is_empty() {
            let correction = base.clone().full_text_search(fulltext(plan.q, &fields, 1)?);
            self.scan(correction, Source::Fulltext).await?;
        }
        if !plan.all_substrings && !plan.substrings.is_empty() {
            // Older tables have one shared spelling column. Verify restricted
            // candidates against selected words and never rank by the shared score.
            let candidates = base.full_text_search(fulltext(plan.q, &["spelling".into()], 1)?);
            self.scan(candidates, Source::ScopedSpelling(plan)).await?;
        }
        Ok(())
    }
}

fn word_matches(value: &str, q: &str) -> bool {
    value.split(|c: char| !c.is_alphanumeric()).any(|word| {
        let mut a = word.chars().peekable();
        let mut b = q.chars().peekable();
        while a.peek() == b.peek() {
            if a.next().is_none() {
                return true;
            }
            b.next();
        }
        let left = a.count();
        let right = b.count();
        if left.abs_diff(right) > 1 {
            return false;
        }
        let same = left.max(right).saturating_sub(1);
        word.chars().rev().take(same).eq(q.chars().rev().take(same))
    })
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
        let mut gate = gate(who, &request, &self.config)?;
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
        let window = Window {
            keep: request.offset + request.limit,
            sorted: !request.sort.is_empty(),
            sort: Sort::parse(&request.sort, &self.config.sortable_attributes)
                .map_err(Error::bad)?,
            hits: Vec::new(),
            seen: HashSet::new(),
            facets,
        };
        let table = self.snapshot().await?;
        // The gate contains both the effective visibility predicate and the typed filter.
        // Only a validated query against this exact pinned revision may reuse a page.
        let key = cache
            .key(
                &table,
                &self.config,
                &q,
                &gate,
                &request,
                &self.profile.revision,
            )
            .await;
        // Keep the full query plan off the handler stack while the cache
        // coalesces misses, including the nested embedding-cache operation.
        let run = Box::pin(self.execute(&table, gate, window, request, input, cache));
        cache.resolve(key, run).await
    }

    async fn execute(
        &self,
        table: &Table,
        gate: String,
        mut window: Window,
        request: Search,
        input: Input<'_>,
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
                let plan = Plan::new(q, &self.config, fields);
                Collector::Page(&mut window).term(&base, &plan).await?;
                if request.fuzzy.unwrap_or(true)
                    && window.seen.is_empty()
                    && text::allow_fuzzy(plan.q)
                {
                    Collector::Page(&mut window).fuzzy(base, &plan).await?;
                    fuzzy = !window.seen.is_empty();
                }
            }
            Input::Boolean(program) => {
                let mut rows = HashMap::new();
                for (i, scan) in program.scans.iter().enumerate() {
                    let bit = 1 << i;
                    let mut collect = Collector::Leaf {
                        rows: &mut rows,
                        bit,
                        score: program.positive_text & bit != 0,
                    };
                    match scan {
                        Scan::Term(term, fields) => {
                            let plan = Plan::new(term, &self.config, *fields);
                            collect.term(&base, &plan).await?;
                        }
                        Scan::Literal(term, fields, mode) => {
                            let plan = Plan::new(term, &self.config, *fields);
                            collect.literal(&base, &plan, *mode).await?;
                        }
                        Scan::Filter(condition) => {
                            collect
                                .scan(
                                    base.clone().only_if(condition),
                                    Source::Unscored(Rank::Fulltext),
                                )
                                .await?;
                        }
                    }
                }
                window.resolve(table, &base, Some(&program), rows).await?;
            }
        }
        let hits = window.documents(table, &request).await?;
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
    fn scoped_spelling_checks_one_unicode_edit_per_word() {
        for value in ["a camera lens", "camer", "cammera", "camara", "camera."] {
            assert!(word_matches(value, "camera"), "{value}");
        }
        for value in ["camel", "camerxy", "camxerx", "abc-cameraabc"] {
            assert!(!word_matches(value, "camera"), "{value}");
        }
        assert!(word_matches("좋은 다익스트라 예제", "다익스티라"));
        assert!(!word_matches("다익스트라", "다익이터라"));
    }
}
