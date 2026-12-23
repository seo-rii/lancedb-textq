//! Explicit natural search. Lexical and vector candidates always start with
//! the same gated query and end in the ordinary projection / facet window.
use std::{cmp::Ordering, collections::HashMap};

use futures::try_join;
use lancedb::{Table, query::Query};
use serde::{Deserialize, Serialize};

use super::{
    Collector, Evidence, Plan, Rank, Scans, Source, Window, scan, window::check_candidate_limit,
};
use crate::{
    cache::SearchCache,
    error::{Error, Result},
    natural::{Analysis, Group},
    query::{Fields, Mode, provided},
    store::Collection,
    text, vector,
};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Natural {
    #[serde(default, deserialize_with = "provided")]
    minimum_match: Option<usize>,
    #[serde(default, deserialize_with = "provided")]
    hybrid: Option<Hybrid>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Hybrid {
    #[serde(default, deserialize_with = "provided")]
    vector: Option<Vec<f32>>,
    #[serde(default = "default_k")]
    k: usize,
    #[serde(default = "default_min_score")]
    min_score: f32,
    #[serde(default, deserialize_with = "provided")]
    when: Option<When>,
}

fn default_k() -> usize {
    50
}
fn default_min_score() -> f32 {
    0.5
}

impl Natural {
    /// Whether the search can need the embedding endpoint.
    pub fn may_embed(&self) -> bool {
        self.hybrid.as_ref().is_some_and(|h| h.vector.is_none())
    }
}

impl Hybrid {
    fn when(&self) -> When {
        self.when.unwrap_or(if self.vector.is_some() {
            When::Always
        } else {
            When::Auto
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum When {
    Auto,
    Always,
    NoHits,
}

#[derive(Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Semantic {
    Used,
    Skipped,
    Unavailable,
}

pub(super) struct Analyzed<'a> {
    q: &'a str,
    fields: Fields,
    groups: Vec<Group>,
    /// All words in one text, if a field may split them differently next to each other.
    together: Option<String>,
    minimum: usize,
    hybrid: Option<Hybrid>,
}

impl Natural {
    pub(super) fn initial_status(&self) -> Option<Semantic> {
        self.hybrid.as_ref().map(|_| Semantic::Skipped)
    }

    pub(super) fn analyze<'a>(
        &mut self,
        collection: &Collection,
        q: &'a str,
        fields: Fields,
        gate: &mut String,
    ) -> Result<Analyzed<'a>> {
        let config = &collection.config;
        let Analysis {
            mut groups,
            filters,
        } = collection.profile.rules.analyze(q, config)?;
        for condition in filters {
            *gate = format!("({gate}) AND ({condition})");
        }
        let words: Vec<_> = groups.iter().map(|g| g.originals[0].as_str()).collect();
        let together =
            (words.len() > 1 && fields.depend_on_context(config)).then(|| words.join(" "));
        let minimum = self.minimum_match.unwrap_or(groups.len());
        if self.minimum_match.is_some() && !(1..=groups.len()).contains(&minimum) {
            return Err(Error::bad(
                "minimumMatch must be 1 to the number of search concepts",
            ));
        }
        // ko-dic drops particles such as 에서. No document could match that concept.
        let ignorable = |group: &Group| {
            group.synonyms.is_empty()
                && group.related.is_empty()
                && group
                    .originals
                    .iter()
                    .all(|word| fields.ignore(config, word))
        };
        if !groups.iter().all(ignorable) {
            groups.retain(|group| !ignorable(group));
        }
        let minimum = minimum.min(groups.len());

        if let Some(hybrid) = &mut self.hybrid {
            if groups.is_empty() {
                return Err(Error::bad("hybrid search requires a text concept"));
            }
            if !(1..=1000).contains(&hybrid.k) || !(-1.0..=1.0).contains(&hybrid.min_score) {
                return Err(Error::bad(
                    "hybrid k must be 1 to 1000 and minScore between -1 and 1",
                ));
            }
            let vector = config
                .vector
                .as_ref()
                .ok_or_else(|| Error::bad("index has no vector configuration"))?;
            if config
                .searchable_attributes
                .iter()
                .enumerate()
                .any(|(i, a)| {
                    !fields.includes(i) && vector.fields.iter().any(|name| name == a.field())
                })
            {
                return Err(Error::bad(
                    "hybrid search must include every vector source field",
                ));
            }
            if let Some(input) = hybrid.vector.take() {
                hybrid.vector = Some(vector::normalize(input, vector.dimensions)?);
            } else if collection.profile.encoder(config)?.is_none() {
                return Err(Error::bad(
                    "hybrid search requires a query vector or an embedding provider",
                ));
            }
        }
        Ok(Analyzed {
            q,
            fields,
            groups,
            together,
            minimum,
            hybrid: self.hybrid.clone(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Original,
    Synonym,
    Related,
}

struct Match {
    concept: u8,
    kind: Kind,
    rank: Rank,
    score: f32,
}

impl Match {
    fn better_than(&self, other: &Self) -> bool {
        self.kind
            .cmp(&other.kind)
            .then_with(|| self.rank.cmp(&other.rank))
            .then_with(|| other.score.total_cmp(&self.score))
            .is_lt()
    }
}

#[derive(Default)]
struct Lexical {
    concepts: u8,
    original: u8,
    synonyms: u8,
    /// Every word was found by searching for all of them at once.
    together: bool,
    evidence: Evidence,
    pin: Option<Rank>,
    best: Option<Match>,
}

impl Lexical {
    // Variants of a concept are scanned consecutively. Keep only the best
    // evidence per row and roll it into the aggregate at the next concept.
    fn record(&mut self, hit: Match) {
        if let Some(current) = &self.best
            && current.concept == hit.concept
        {
            if hit.better_than(current) {
                self.best = Some(hit);
            }
            return;
        }
        self.finish_concept();
        self.best = Some(hit);
    }

    fn finish_concept(&mut self) {
        let Some(hit) = self.best.take() else { return };
        self.concepts += 1;
        self.original += u8::from(hit.kind == Kind::Original);
        self.synonyms += u8::from(hit.kind == Kind::Synonym);
        self.evidence.rank = self.evidence.rank.min(hit.rank);
        self.evidence.score += hit.score;
    }

    fn compare(&self, other: &Self) -> Ordering {
        // A literal ID or whole title is pinned even when vector evidence disagrees.
        self.pin
            .unwrap_or(Rank::Fulltext)
            .cmp(&other.pin.unwrap_or(Rank::Fulltext))
            .then_with(|| other.concepts.cmp(&self.concepts))
            .then_with(|| other.original.cmp(&self.original))
            .then_with(|| other.synonyms.cmp(&self.synonyms))
            .then_with(|| self.evidence.rank.cmp(&other.evidence.rank))
            .then_with(|| other.evidence.score.total_cmp(&self.evidence.score))
    }
}

impl Analyzed<'_> {
    async fn lexical(
        &self,
        collection: &Collection,
        base: &Query,
    ) -> Result<HashMap<u64, Lexical>> {
        let mut rows = HashMap::<u64, Lexical>::new();
        let mut plans = Vec::new();
        for (concept, group) in self.groups.iter().enumerate() {
            let variants = group
                .originals
                .iter()
                .map(|s| (Kind::Original, s))
                .chain(group.synonyms.iter().map(|s| (Kind::Synonym, s)))
                .chain(group.related.iter().map(|s| (Kind::Related, s)));
            for (kind, term) in variants {
                let plan = Plan::new(term, &collection.config, self.fields);
                plans.push(((concept as u8, kind, term == self.q), plan));
            }
        }
        let mut scans = Vec::new();
        for (term, plan) in &plans {
            let found = scan::term(base, plan)?;
            scans.extend(found.into_iter().map(|found| (*term, found)));
        }
        let mut scans = Scans::new(scans);
        while let Some(((concept, kind, whole), started)) = scans.next().await? {
            Collector::Concept(&mut |row, rank, score| {
                check_candidate_limit(&rows, row)?;
                let result = rows.entry(row).or_default();
                if whole && matches!(rank, Rank::Number | Rank::Exact) {
                    result.pin = Some(rank);
                }
                result.record(Match {
                    concept,
                    kind,
                    rank,
                    score,
                });
                Ok(())
            })
            .finish(started)
            .await?;
        }
        rows.values_mut().for_each(Lexical::finish_concept);
        if let Some(text) = &self.together {
            let all = self.groups.len() as u8;
            let plan = Plan::new(text, &collection.config, self.fields).bodies_only();
            Collector::Concept(&mut |row, _, score| {
                check_candidate_limit(&rows, row)?;
                let item = rows.entry(row).or_default();
                if item.original < all || item.together {
                    item.together = true;
                    (item.concepts, item.original, item.synonyms) = (all, all, 0);
                    item.evidence.score = item.evidence.score.max(score);
                }
                Ok(())
            })
            .term(base, &plan)
            .await?;
        }
        rows.retain(|_, item| usize::from(item.concepts) >= self.minimum);
        if !rows.is_empty() && (self.groups.len() != 1 || self.groups[0].originals[0] != self.q) {
            // A title can match the original request exactly even after a
            // stop phrase, a filter or a particle left only one concept.
            let plan = Plan::new(self.q, &collection.config, self.fields).substrings_only();
            Collector::Concept(&mut |row, _, _| {
                if let Some(item) = rows.get_mut(&row) {
                    item.pin = Some(Rank::Exact);
                }
                Ok(())
            })
            .literal(base, &plan, Mode::Exact)
            .await?;
        }
        Ok(rows)
    }

    fn should_embed(&self, hybrid: &Hybrid, rows: &HashMap<u64, Lexical>) -> bool {
        match hybrid.when() {
            When::Always => true,
            When::NoHits => rows.is_empty(),
            When::Auto => {
                let q = text::trim_punctuation(self.q);
                let identifier = q.bytes().all(|b| b.is_ascii_digit())
                    || text::initial_query(q).is_some()
                    || (!q.contains(' ') && q.chars().any(|c| !c.is_alphanumeric()));
                !identifier
                    && (rows.is_empty() || self.q.split_whitespace().count() >= 3)
                    && !rows.values().any(|r| r.pin.is_some())
            }
        }
    }

    pub(super) async fn run(
        &self,
        collection: &Collection,
        table: &Table,
        base: &Query,
        window: &mut Window,
        cache: &SearchCache,
    ) -> Result<Option<Semantic>> {
        if self.groups.is_empty() {
            // A recognized filter-only request is explicit. Stop words alone
            // were rejected during analysis, so they cannot list the index.
            Collector::Page(window)
                .scan(base.clone(), Source::Unscored(Rank::Fulltext))
                .await?;
            return Ok(None);
        }
        let hybrid = self.hybrid.as_ref();
        let vectors = |hybrid| self.vectors(hybrid, collection, table, base, cache);
        // Only the other cases depend on the lexical matches.
        let always = async {
            match hybrid.filter(|hybrid| hybrid.when() == When::Always) {
                Some(hybrid) => vectors(hybrid).await.map(Some),
                None => Ok(None),
            }
        };
        let (lexical, semantic) = try_join!(self.lexical(collection, base), always)?;
        let (status, vectors) = match (hybrid, semantic) {
            (None, _) => (None, Vec::new()),
            (_, Some((status, vectors))) => (Some(status), vectors),
            (Some(hybrid), None) if self.should_embed(hybrid, &lexical) => {
                let (status, vectors) = vectors(hybrid).await?;
                (Some(status), vectors)
            }
            (Some(_), None) => (Some(Semantic::Skipped), Vec::new()),
        };
        let evidence = fuse(lexical, vectors)?;
        window.resolve(table, base, None, evidence).await?;
        Ok(status)
    }

    /// The nearest documents. An unavailable provider only costs the semantic matches.
    async fn vectors(
        &self,
        hybrid: &Hybrid,
        collection: &Collection,
        table: &Table,
        base: &Query,
        cache: &SearchCache,
    ) -> Result<(Semantic, Vec<(u64, f32)>)> {
        if !vector::has_candidates(base).await? {
            return Ok((Semantic::Skipped, Vec::new()));
        }
        let input = match &hybrid.vector {
            Some(input) => Ok(input.clone()),
            None => {
                let encoder = collection
                    .profile
                    .encoder(&collection.config)?
                    .ok_or_else(|| Error::bad("no embedding provider"))?;
                cache.embedding(table, &encoder, self.q).await
            }
        };
        let Ok(input) = input else {
            tracing::warn!("embedding unavailable, returning lexical matches only");
            return Ok((Semantic::Unavailable, Vec::new()));
        };
        let found = vector::nearest(base, &input, hybrid.k, hybrid.min_score).await?;
        Ok((Semantic::Used, found))
    }
}

// Reciprocal rank fusion, k=60. Equal scores share a rank so arbitrary scan
// order never changes a page. Explicit sorts and document-ID ties stay in Window.
fn fuse(
    lexical: HashMap<u64, Lexical>,
    vectors: Vec<(u64, f32)>,
) -> Result<HashMap<u64, Evidence>> {
    let mut ranks = HashMap::with_capacity(vectors.len());
    let mut rank = 0;
    for (i, &(id, similarity)) in vectors.iter().enumerate() {
        if i == 0 || similarity != vectors[i - 1].1 {
            rank = i + 1;
        }
        ranks.insert(id, rank);
    }
    let mut ordered: Vec<_> = lexical.into_iter().collect();
    ordered.sort_unstable_by(|(_, left), (_, right)| left.compare(right));
    let mut rows = HashMap::with_capacity(ordered.len());
    for (i, (id, item)) in ordered.iter().enumerate() {
        if i == 0 || item.compare(&ordered[i - 1].1) != Ordering::Equal {
            rank = i + 1;
        }
        rows.insert(
            *id,
            Evidence {
                rank: item.pin.unwrap_or(Rank::Fulltext),
                score: reciprocal(rank, ranks.remove(id)),
                ..Evidence::default()
            },
        );
    }
    for (id, rank) in ranks {
        check_candidate_limit(&rows, id)?;
        rows.insert(
            id,
            Evidence {
                score: reciprocal(rank, None),
                ..Evidence::default()
            },
        );
    }
    Ok(rows)
}

fn reciprocal(rank: usize, other: Option<usize>) -> f32 {
    let a = (60 + rank) as f64;
    // Round once so equal rational sums keep the document-ID tiebreak.
    match other {
        Some(rank) => {
            let b = (60 + rank) as f64;
            ((a + b) / (a * b)) as f32
        }
        None => (1. / a) as f32,
    }
}

#[cfg(test)]
mod tests {
    use super::reciprocal;

    #[test]
    fn equivalent_rank_pairs_share_a_score() {
        assert_eq!(reciprocal(12, Some(12)), reciprocal(24, Some(3)));
        assert!(reciprocal(1, Some(2)) > reciprocal(1, None));
    }
}
