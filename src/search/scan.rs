//! Run one query over the pinned revision and hand every match to its collector.
use std::collections::HashMap;

use arrow_array::{Float32Array, StringArray, UInt64Array};
use futures::TryStreamExt;
use lance_index::scalar::{
    FullTextSearchQuery,
    inverted::query::{MatchQuery, Operator},
};
use lancedb::{
    expr::{DfExpr, col, contains, expr_to_sql_string, lit},
    query::{ExecutableQuery, HasQuery, Query, QueryBase, QueryExecutionOptions, Select},
};

use super::{
    column,
    plan::{Plan, any},
    spelling::word_matches,
    window::{Evidence, Rank, Window, check_candidate_limit},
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
    ScopedSpelling(&'a Plan<'a>, &'a str),
}

fn fulltext(q: &str, columns: &[String], distance: u32) -> Result<FullTextSearchQuery> {
    let terms = MatchQuery::new(q.to_owned())
        .with_operator(Operator::And)
        .with_fuzziness(Some(distance))
        .with_max_expansions(MAX_EXPANSIONS);
    FullTextSearchQuery::new_query(terms.into())
        .with_columns(columns)
        .map_err(Error::internal)
}

pub(super) enum Collector<'a> {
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
                    rank,
                    score,
                    ..Default::default()
                },
            ),
            Self::Leaf {
                rows,
                bit,
                score: scoring,
            } => {
                check_candidate_limit(rows, row)?;
                let item = rows.entry(row).or_default();
                if rank == Rank::Fulltext {
                    item.fulltext |= *bit;
                }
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

    pub async fn scan(&mut self, mut query: Query, source: Source<'_>) -> Result<()> {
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
            Source::Substring(plan) | Source::ScopedSpelling(plan, _) => plan.substrings.as_slice(),
            _ => &[],
        };
        names.extend(columns.iter().map(String::as_str));
        let numbered = matches!(source, Source::Substring(plan) if plan.number);
        if numbered {
            names.push(columns::NUMBER);
        }
        if matches!(source, Source::Fulltext | Source::ScopedSpelling(..)) {
            names.push(columns::SCORE);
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
                .then(|| column::<StringArray>(&batch, columns::DOC_KEY))
                .transpose()?;
            let rows = column::<UInt64Array>(&batch, columns::ROW_ID)?;
            let sort_data = sorted
                .then(|| column::<StringArray>(&batch, columns::SORT))
                .transpose()?;
            let scores = matches!(source, Source::Fulltext)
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
                    Source::Fulltext => Rank::Fulltext,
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
        }
        Ok(())
    }

    pub async fn term(&mut self, base: &Query, plan: &Plan<'_>) -> Result<()> {
        if let Some(substring_match) = &plan.substring_match {
            let substrings = base.clone().only_if(expr_to_sql_string(substring_match)?);
            self.scan(substrings, Source::Substring(plan)).await?;
        }
        self.bodies(base, plan).await
    }

    // Every term must occur in the same full-text field.
    async fn bodies(&mut self, base: &Query, plan: &Plan<'_>) -> Result<()> {
        if plan.bodies.is_empty() {
            return Ok(());
        }
        let words = plan.words.join(" ");
        if plan.symbols.is_empty() {
            let columns: Vec<_> = plan.bodies.iter().map(|b| b.column.clone()).collect();
            let query = base
                .clone()
                .full_text_search(fulltext(&words, &columns, 0)?);
            return self.scan(query, Source::Fulltext).await;
        }
        let mut literal = Vec::new();
        for body in &plan.bodies {
            let symbols = plan
                .symbols
                .iter()
                .map(|symbol| contains(col(&body.column), lit((*symbol).to_owned())))
                .reduce(DfExpr::and)
                .expect("symbols checked");
            // The tokenizer drops a particle on its own. Requiring it would discard
            // every row that contains the symbols.
            if !plan
                .words
                .iter()
                .any(|word| text::has_tokens(body.tokenizer, word))
            {
                literal.push(symbols);
                continue;
            }
            let column = std::slice::from_ref(&body.column);
            let query = base
                .clone()
                .only_if(expr_to_sql_string(&symbols)?)
                .full_text_search(fulltext(&words, column, 0)?);
            // A row that matches in several fields keeps its first score.
            self.scan(query, Source::Fulltext).await?;
        }
        if let Some(condition) = any(literal) {
            self.scan(
                base.clone().only_if(expr_to_sql_string(&condition)?),
                Source::Unscored(Rank::Fulltext),
            )
            .await?;
        }
        Ok(())
    }

    /// Compare whole field values instead of words.
    pub async fn literal(&mut self, base: &Query, plan: &Plan<'_>, mode: TextMode) -> Result<()> {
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

    pub async fn fuzzy(&mut self, base: Query, plan: &Plan<'_>) -> Result<()> {
        let Some(word) = plan.correctable else {
            return Ok(());
        };
        let spelling = columns::SPELLING.to_owned();
        let mut fields: Vec<_> = plan.bodies.iter().map(|b| b.column.clone()).collect();
        if plan.all_substrings && !plan.substrings.is_empty() {
            fields.push(spelling.clone());
        }
        if !fields.is_empty() {
            let correction = base.clone().full_text_search(fulltext(word, &fields, 1)?);
            self.scan(correction, Source::Fulltext).await?;
        }
        if !plan.all_substrings && !plan.substrings.is_empty() {
            // The one spelling column is shared by all substring fields. Verify
            // restricted candidates against selected words and never rank by the
            // shared score.
            let candidates = base.full_text_search(fulltext(word, &[spelling], 1)?);
            self.scan(candidates, Source::ScopedSpelling(plan, word))
                .await?;
        }
        Ok(())
    }
}
