//! Run one query over the pinned revision and hand every match to its collector.
use std::collections::HashMap;

use arrow_array::{Float32Array, RecordBatch, StringArray, UInt64Array};
use futures::{TryStreamExt, future::try_join_all};
use lance_index::scalar::{
    FullTextSearchQuery,
    inverted::query::{MatchQuery, Operator},
};
use lancedb::{
    arrow::SendableRecordBatchStream,
    expr::{DfExpr, col, contains, expr_to_sql_string, lit},
    query::{ExecutableQuery, HasQuery, Query, QueryBase, QueryExecutionOptions, Select},
};

use super::{
    column,
    plan::{Plan, join},
    spelling::word_matches,
    window::{Evidence, Last, Rank, Window, check_candidate_limit},
};
use crate::{
    columns,
    error::{Error, Result},
    query::Mode as TextMode,
    text,
};

/// Lance expands a misspelled word to at most 50 indexed words by default and
/// ignores the others without saying so. A single edit rarely reaches hundreds.
const MAX_EXPANSIONS: usize = 10_000;

#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    Substring(&'a Plan<'a>),
    Unscored(Rank),
    Fulltext,
    /// Another full-text field of the same term. A row keeps its best score.
    FulltextAgain,
    ScopedSpelling(&'a Plan<'a>, &'a str),
}

impl<'a> Source<'a> {
    fn fulltext(first: bool) -> Self {
        if first {
            Self::Fulltext
        } else {
            Self::FulltextAgain
        }
    }

    /// Text to compare with the query after the scan.
    fn columns(self) -> &'a [String] {
        match self {
            Self::Substring(plan) | Self::ScopedSpelling(plan, _) => &plan.substrings,
            _ => &[],
        }
    }

    fn numbered(self) -> bool {
        matches!(self, Self::Substring(plan) if plan.number)
    }
}

pub(super) struct Started<'a> {
    source: Source<'a>,
    first: Option<RecordBatch>,
    rest: SendableRecordBatchStream,
}

// One field per query. If a query names several, Lance scores rows that are not indexed
// yet on a scale of their own.
fn fulltext(q: &str, column: &str, distance: u32) -> Result<FullTextSearchQuery> {
    let terms = MatchQuery::new(q.to_owned())
        .with_operator(Operator::And)
        .with_fuzziness(Some(distance))
        .with_max_expansions(MAX_EXPANSIONS);
    FullTextSearchQuery::new_query(terms.into())
        .with_column(column.to_owned())
        .map_err(Error::internal)
}

pub(super) enum Collector<'a> {
    Page(&'a mut Window),
    Concept(&'a mut (dyn FnMut(u64, Rank, f32) -> Result<()> + Send)),
    Leaf {
        rows: &'a mut HashMap<u64, Evidence>,
        scan: usize,
        /// The clauses that a match satisfies.
        bits: u16,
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
                    rank,
                    score,
                    ..Default::default()
                },
            ),
            Self::Leaf {
                rows,
                scan,
                bits,
                score: scoring,
            } => {
                check_candidate_limit(rows, row)?;
                let item = rows.entry(row).or_default();
                let fulltext = rank == Rank::Fulltext;
                if fulltext {
                    item.fulltext |= *bits;
                }
                // An indexed term may match through both substring and full-text
                // scans. The higher-priority substring scan always runs first.
                let missing = *bits & !item.mask;
                item.mask |= *bits;
                if !*scoring {
                    return Ok(false);
                }
                if missing != 0 {
                    // Words that matched on their own already have their score.
                    let share = missing.count_ones() as f32 / bits.count_ones() as f32;
                    item.rank = item.rank.min(rank);
                    item.last = fulltext.then_some(Last {
                        scan: *scan,
                        before: item.score,
                        share,
                    });
                    item.score += score * share;
                } else if let Some(last) = &item.last
                    && last.scan == *scan
                {
                    item.score = item.score.max(last.before + score * last.share);
                }
                Ok(false)
            }
        }
    }

    pub async fn scan(&mut self, query: Query, source: Source<'_>) -> Result<()> {
        self.scan_all(vec![(query, source)]).await
    }

    /// Start all scans at the same time, but collect their matches in this order.
    async fn scan_all(&mut self, scans: Vec<(Query, Source<'_>)>) -> Result<()> {
        let started = scans
            .into_iter()
            .map(|(query, source)| self.start(query, source));
        for scan in try_join_all(started).await? {
            self.finish(scan).await?;
        }
        Ok(())
    }

    fn start<'a>(
        &self,
        query: Query,
        source: Source<'a>,
    ) -> impl Future<Output = Result<Started<'a>>> + use<'a> {
        let (names, options) = match self {
            Self::Page(w) => (w.columns(), w.options()),
            Self::Leaf { .. } | Self::Concept(_) => Default::default(),
        };
        start(query, source, names, options)
    }

    pub async fn finish(&mut self, scan: Started<'_>) -> Result<()> {
        let Started {
            source,
            first: mut next,
            rest: mut batches,
        } = scan;
        let (sorted, counting) = match self {
            Self::Page(w) => (w.sorted, w.facets.columns().len() != 0),
            Self::Leaf { .. } | Self::Concept(_) => (false, false),
        };
        if let (Self::Page(window), Source::FulltextAgain) = (&mut *self, source) {
            window.repeats = true;
        }
        let columns = source.columns();
        let numbered = source.numbered();
        let mut accepted = Vec::new();
        while let Some(batch) = next {
            accepted.clear();
            // Intermediate scans need only row IDs. Resolve keys just once
            // for the authorized union before pagination.
            let ids = matches!(self, Self::Page(_))
                .then(|| column::<StringArray>(&batch, columns::DOC_KEY))
                .transpose()?;
            let rows = column::<UInt64Array>(&batch, columns::ROW_ID)?;
            let sort_data = sorted
                .then(|| column::<StringArray>(&batch, columns::SORT))
                .transpose()?;
            let scores = matches!(source, Source::Fulltext | Source::FulltextAgain)
                .then(|| column::<Float32Array>(&batch, columns::SCORE))
                .transpose()?;
            let numbers = numbered
                .then(|| column::<StringArray>(&batch, columns::NUMBER))
                .transpose()?;
            let texts = columns
                .iter()
                .map(|name| column::<StringArray>(&batch, name))
                .collect::<Result<Vec<_>>>()?;
            for i in 0..batch.num_rows() {
                let rank = match source {
                    Source::Unscored(rank) => rank,
                    Source::Fulltext | Source::FulltextAgain => Rank::Fulltext,
                    Source::ScopedSpelling(_, word) => {
                        if !texts.iter().any(|t| word_matches(t.value(i), word)) {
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
            next = batches.try_next().await?;
        }
        Ok(())
    }

    pub async fn term(&mut self, base: &Query, plan: &Plan<'_>) -> Result<()> {
        self.scan_all(term(base, plan)?).await
    }

    /// Compare whole field values instead of words.
    pub async fn literal(&mut self, base: &Query, plan: &Plan<'_>, mode: TextMode) -> Result<()> {
        self.scan_all(literal(base, plan, mode)?).await
    }

    pub async fn fuzzy(&mut self, base: Query, plan: &Plan<'_>) -> Result<()> {
        let Some(word) = plan.correctable else {
            return Ok(());
        };
        let mut fields: Vec<_> = plan.bodies.iter().map(|b| b.column.as_str()).collect();
        if plan.all_substrings && !plan.substrings.is_empty() {
            fields.push(columns::SPELLING);
        }
        let mut scans = Vec::new();
        for field in fields {
            let correction = base.clone().full_text_search(fulltext(word, field, 1)?);
            scans.push((correction, Source::fulltext(scans.is_empty())));
        }
        if !plan.all_substrings && !plan.substrings.is_empty() {
            // The one spelling column is shared by all substring fields. Verify
            // restricted candidates against selected words and never rank by the
            // shared score.
            let candidates = base.full_text_search(fulltext(word, columns::SPELLING, 1)?);
            scans.push((candidates, Source::ScopedSpelling(plan, word)));
        }
        self.scan_all(scans).await
    }
}

/// Run a scan up to its first batch. Later batches wait until someone asks for them.
fn start<'a>(
    mut query: Query,
    source: Source<'a>,
    names: Vec<&str>,
    options: QueryExecutionOptions,
) -> impl Future<Output = Result<Started<'a>>> + use<'a> {
    let compared = source.columns().iter().map(String::as_str);
    let mut names: Vec<_> = names.into_iter().chain(compared).collect();
    if source.numbered() {
        names.push(columns::NUMBER);
    }
    if matches!(
        source,
        Source::Fulltext | Source::FulltextAgain | Source::ScopedSpelling(..)
    ) {
        names.push(columns::SCORE);
        // The SDK sets a top-10 default for FTS. We need every eligible
        // score to compute exact totals, custom sorts and stable tie breaks.
        query.mut_query().limit = None;
    }
    let query = query.select(Select::columns(&names)).with_row_id();
    async move {
        let mut rest = query.execute_with_options(options).await?;
        let first = rest.try_next().await?;
        Ok(Started {
            source,
            first,
            rest,
        })
    }
}

/// Every scan holds its first matches in memory until its turn comes.
const MAX_STARTED: usize = 8;

/// The scans of several terms for a `Leaf` or `Concept`, each with the term it belongs to.
/// They start a few at a time, but their matches come in this order.
pub(super) struct Scans<'a, T> {
    waiting: std::vec::IntoIter<(T, (Query, Source<'a>))>,
    started: std::vec::IntoIter<(T, Started<'a>)>,
}

impl<'a, T> Scans<'a, T> {
    pub fn new(scans: Vec<(T, (Query, Source<'a>))>) -> Self {
        Self {
            waiting: scans.into_iter(),
            started: Vec::new().into_iter(),
        }
    }

    pub async fn next(&mut self) -> Result<Option<(T, Started<'a>)>> {
        if self.started.len() == 0 {
            // Complete all of these before the caller reads the first one. A scan that
            // nobody polls could otherwise stop while others wait for an index it loads.
            let started = self.waiting.by_ref().take(MAX_STARTED);
            let started = started.map(|(term, (query, source))| async move {
                let scan = start(query, source, Vec::new(), QueryExecutionOptions::default());
                Ok::<_, Error>((term, scan.await?))
            });
            self.started = try_join_all(started).await?.into_iter();
        }
        Ok(self.started.next())
    }
}

/// The scans that find a term in the searched fields.
pub(super) fn term<'a>(base: &Query, plan: &'a Plan<'a>) -> Result<Vec<(Query, Source<'a>)>> {
    let mut scans = Vec::new();
    if let Some(substring_match) = &plan.substring_match {
        let substrings = base.clone().only_if(expr_to_sql_string(substring_match)?);
        scans.push((substrings, Source::Substring(plan)));
    }
    scans.extend(bodies(base, plan)?);
    Ok(scans)
}

// Every term must occur in the same full-text field.
fn bodies<'a>(base: &Query, plan: &Plan<'_>) -> Result<Vec<(Query, Source<'a>)>> {
    let mut scans = Vec::new();
    if plan.bodies.is_empty() {
        return Ok(scans);
    }
    let words = plan.words.join(" ");
    let mut literal = Vec::new();
    for body in &plan.bodies {
        let symbols = plan
            .symbols
            .iter()
            .map(|symbol| contains(col(&body.column), lit((*symbol).to_owned())))
            .collect();
        let symbols = join(symbols, DfExpr::and);
        let mut query = base.clone();
        if let Some(symbols) = symbols {
            // The tokenizer drops a particle on its own. Requiring it would discard
            // every row that contains the symbols.
            let tokens = |word: &&str| text::has_tokens(body.tokenizer, word);
            if !plan.words.iter().any(tokens) {
                literal.push(symbols);
                continue;
            }
            query = query.only_if(expr_to_sql_string(&symbols)?);
        }
        let query = query.full_text_search(fulltext(&words, &body.column, 0)?);
        scans.push((query, Source::fulltext(scans.is_empty())));
    }
    if let Some(condition) = join(literal, DfExpr::or) {
        scans.push((
            base.clone().only_if(expr_to_sql_string(&condition)?),
            Source::Unscored(Rank::Fulltext),
        ));
    }
    Ok(scans)
}

/// At most one scan. No condition is left if the fields hold no such text.
pub(super) fn literal<'a>(
    base: &Query,
    plan: &Plan<'_>,
    mode: TextMode,
) -> Result<Vec<(Query, Source<'a>)>> {
    let mut conditions = Vec::new();
    let value = lit(plan.q.to_owned());
    if plan.number {
        conditions.push(expr_to_sql_string(&col(columns::NUMBER).eq(value.clone()))?);
    }
    let bodies = plan.bodies.iter().map(|b| &b.column);
    for name in plan.substrings.iter().chain(bodies) {
        let sql = match mode {
            TextMode::Phrase => expr_to_sql_string(&contains(col(name), value.clone()))?,
            TextMode::Exact => expr_to_sql_string(&col(name).eq(value.clone()))?,
            TextMode::Prefix => format!("starts_with({name}, {})", expr_to_sql_string(&value)?),
            _ => unreachable!("non-literal query mode"),
        };
        conditions.push(sql);
    }
    if conditions.is_empty() {
        return Ok(Vec::new());
    }
    let rank = if matches!(mode, TextMode::Exact) {
        Rank::Exact
    } else {
        Rank::Substring
    };
    let condition = format!("({})", conditions.join(" OR "));
    Ok(vec![(
        base.clone().only_if(condition),
        Source::Unscored(rank),
    )])
}
