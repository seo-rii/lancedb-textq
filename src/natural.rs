//! Bounded, single-hop query expansion. Only a phrase in the original query can
//! activate a filter. Expanded text never goes back through the rule matcher.
use std::{collections::HashMap, sync::OnceLock};

use serde::{Deserialize, Serialize};

use crate::{
    error::{Error, Result},
    filter::{self, Filter},
    model::Config,
    text::{self, MAX_QUERY_BYTES, MAX_QUERY_TERMS, Term},
};

const MAX_PHRASES: usize = 4096;
const MAX_PHRASE_BYTES: usize = 256;
const MAX_SCANS: usize = 32;

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Rules {
    synonyms: Vec<Vec<String>>,
    related: Vec<Relation>,
    stop_words: Vec<String>,
    keywords: Vec<String>,
    filters: Vec<FilterRule>,
    #[serde(skip)]
    dictionary: OnceLock<Result<Dictionary>>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Relation {
    from: String,
    to: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FilterRule {
    phrase: String,
    filter: Filter,
}

#[derive(Debug, Default)]
pub(crate) struct Analysis {
    pub groups: Vec<Group>,
    pub filters: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Group {
    pub originals: Vec<String>,
    pub synonyms: Vec<String>,
    pub related: Vec<String>,
}

type Dictionary = HashMap<String, Rule>;

#[derive(Debug)]
enum Rule {
    Stop,
    Filter(usize),
    Search(Group),
}

fn phrase(raw: &str) -> Result<String> {
    if raw.len() > MAX_PHRASE_BYTES {
        return Err(Error::bad("natural search phrase exceeds 256 bytes"));
    }
    let name = text::normalize(raw);
    if name.len() > MAX_PHRASE_BYTES
        || name.is_empty()
        || name.contains('\0')
        || name.split_whitespace().count() > MAX_QUERY_TERMS
    {
        return Err(Error::bad(
            "natural search phrases must contain 1 to 16 words, at most 256 bytes and no NUL",
        ));
    }
    Ok(name)
}

// A protected keyword can have both exact synonyms and directed suggestions.
fn group<'a>(dictionary: &'a mut Dictionary, name: &str) -> Result<&'a mut Group> {
    match dictionary.entry(name.to_owned()).or_insert_with(|| {
        Rule::Search(Group {
            originals: vec![name.to_owned()],
            ..Group::default()
        })
    }) {
        Rule::Search(group) => Ok(group),
        _ => Err(Error::bad("conflicting natural search phrase")),
    }
}

impl Rules {
    pub(crate) fn validate(&self) -> Result<()> {
        self.dictionary().map(|_| ())
    }

    fn dictionary(&self) -> Result<&Dictionary> {
        self.dictionary
            .get_or_init(|| self.compile())
            .as_ref()
            .map_err(Clone::clone)
    }

    fn compile(&self) -> Result<Dictionary> {
        let count = self.stop_words.len()
            + self.keywords.len()
            + self.filters.len()
            + self.synonyms.iter().map(Vec::len).sum::<usize>()
            + self.related.iter().map(|r| 1 + r.to.len()).sum::<usize>();
        if count > MAX_PHRASES {
            return Err(Error::bad("natural search rules exceed 4096 phrases"));
        }

        let mut dictionary = Dictionary::new();
        for word in &self.stop_words {
            if dictionary.insert(phrase(word)?, Rule::Stop).is_some() {
                return Err(Error::bad("duplicate natural search stop word"));
            }
        }
        for (i, rule) in self.filters.iter().enumerate() {
            if dictionary
                .insert(phrase(&rule.phrase)?, Rule::Filter(i))
                .is_some()
            {
                return Err(Error::bad(
                    "duplicate or conflicting natural search filter phrase",
                ));
            }
        }
        for word in &self.keywords {
            let name = phrase(word)?;
            if dictionary.contains_key(&name) {
                return Err(Error::bad(
                    "duplicate or conflicting natural search keyword",
                ));
            }
            group(&mut dictionary, &name)?;
        }
        for set in &self.synonyms {
            if !(2..=8).contains(&set.len()) {
                return Err(Error::bad("expected 2 to 8 phrases per synonym set"));
            }
            let names = set.iter().map(|s| phrase(s)).collect::<Result<Vec<_>>>()?;
            for (i, name) in names.iter().enumerate() {
                let entry = group(&mut dictionary, name)?;
                if !entry.synonyms.is_empty() {
                    return Err(Error::bad(
                        "duplicate or overlapping natural search synonyms",
                    ));
                }
                entry.synonyms = names.clone();
                entry.synonyms.remove(i);
            }
        }
        for relation in &self.related {
            if !(1..=8).contains(&relation.to.len()) {
                return Err(Error::bad("expected 1 to 8 related phrases"));
            }
            let entry = group(&mut dictionary, &phrase(&relation.from)?)?;
            if !entry.related.is_empty() {
                return Err(Error::bad("duplicate related phrase source"));
            }
            for target in &relation.to {
                let target = phrase(target)?;
                if entry.originals.contains(&target)
                    || entry.synonyms.contains(&target)
                    || entry.related.contains(&target)
                {
                    return Err(Error::bad("duplicate or redundant related phrase"));
                }
                entry.related.push(target);
            }
        }
        Ok(dictionary)
    }

    pub(crate) fn analyze(&self, q: &str, config: &Config) -> Result<Analysis> {
        if q.len() > MAX_QUERY_BYTES
            || q.contains('\0')
            || q.split_whitespace().count() > MAX_QUERY_TERMS
        {
            return Err(Error::bad(
                "natural search exceeds 1024 bytes, contains NUL, or has over 16 terms",
            ));
        }
        let dictionary = self.dictionary()?;
        let mut result = Analysis::default();
        let mut scans = 0;
        let mut rest = q.trim();
        let mut punctuation = None;
        while !rest.is_empty() {
            let (span, rule) = longest(rest, dictionary);
            rest = rest[span.len()..].trim_start();
            let group = match rule {
                Some(Rule::Stop) => continue,
                Some(Rule::Filter(i)) => {
                    let predicate = filter::predicate(
                        &self.filters[*i].filter,
                        &config.filterable_attributes,
                        config.format,
                    )
                    .map_err(|reason| {
                        // The caller only typed the phrase.
                        tracing::error!(index = %config.name, reason, "profile filter unusable");
                        Error::misconfigured(
                            "the server's search profile does not match this index",
                        )
                    })?;
                    if !result.filters.contains(&predicate) {
                        result.filters.push(predicate);
                    }
                    continue;
                }
                Some(Rule::Search(group)) => group.clone(),
                None => {
                    let (Term::Word(word) | Term::Symbol(word)) = text::classify(span) else {
                        punctuation.get_or_insert(span);
                        continue;
                    };
                    Group {
                        originals: vec![word.to_owned()],
                        ..Group::default()
                    }
                }
            };
            // Typing two names for the same concept should not increase its
            // weight. Both names are now original terms, and either may have
            // its own explicitly triggered one-way suggestions.
            let typed = &group.originals[0];
            if let Some(existing) = result
                .groups
                .iter_mut()
                .find(|g| g.originals.contains(typed) || g.synonyms.contains(typed))
            {
                if existing.originals.contains(typed) {
                    continue;
                }
                existing.synonyms.retain(|s| s != typed);
                existing.originals.push(typed.clone());
                for target in group.related {
                    if !existing.related.contains(&target) {
                        existing.related.push(target);
                        scans += 1;
                    }
                }
            } else {
                scans += 1 + group.synonyms.len() + group.related.len();
                result.groups.push(group);
            }
            if scans > MAX_SCANS {
                return Err(Error::bad("natural search exceeds 32 expanded terms"));
            }
        }
        if result.groups.is_empty()
            && result.filters.is_empty()
            && let Some(span) = punctuation
        {
            result.groups.push(Group {
                originals: vec![span.to_owned()],
                ..Group::default()
            });
        }
        if result.groups.is_empty() && result.filters.is_empty() {
            return Err(Error::bad(
                "natural search requires a searchable term or a filter phrase",
            ));
        }
        Ok(result)
    }
}

// The caller has already normalized q to NFC, lower case and single spaces.
// Probe whole phrases from longest to shortest. Unknown words keep symbols, as in
// C++ and A+B, and endings such as 로. They lose only sentence punctuation.
fn longest<'q, 'd>(q: &'q str, dictionary: &'d Dictionary) -> (&'q str, Option<&'d Rule>) {
    let mut span = q;
    loop {
        if let Some(rule) = lookup(span, dictionary) {
            return (span, Some(rule));
        }
        let Some((prefix, _)) = span.rsplit_once(' ') else {
            return (span, None);
        };
        span = prefix;
    }
}

fn lookup<'a>(span: &str, dictionary: &'a Dictionary) -> Option<&'a Rule> {
    if let Some(rule) = dictionary.get(span) {
        return Some(rule);
    }
    let base = text::trim_punctuation(span);
    if base != span
        && let Some(rule) = dictionary.get(base)
    {
        return Some(rule);
    }
    if !matches!(base.chars().next_back(), Some('가'..='힣')) {
        return None;
    }
    // Prefer the longest registered stem. Never strip a particle unless the
    // entire remaining phrase is explicitly present in the dictionary.
    const PARTICLES: &[&str] = &[
        "은",
        "는",
        "이",
        "가",
        "을",
        "를",
        "의",
        "에",
        "와",
        "과",
        "도",
        "만",
        "로",
        "랑",
        "인",
        "으로",
        "에서",
        "에게",
        "부터",
        "까지",
        "처럼",
        "보다",
        "이랑",
        "하고",
        "라는",
        "로는",
        "로도",
        "에는",
        "에도",
        "으로는",
        "으로도",
        "에서는",
        "에서만",
        "이라는",
    ];
    PARTICLES
        .iter()
        .find_map(|&suffix| dictionary.get(base.strip_suffix(suffix)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn config() -> Config {
        serde_json::from_value(json!({
            "name": "articles",
            "searchableAttributes": [{"field": "title", "type": "substring"}],
            "filterableAttributes": ["level"]
        }))
        .unwrap()
    }

    fn rules(input: Value) -> Rules {
        let rules: Rules = serde_json::from_value(input).unwrap();
        rules.validate().unwrap();
        rules
    }

    #[test]
    fn longest_phrase_wins_and_expansions_are_single_hop() {
        let rules = rules(json!({
            "synonyms": [["DP", "동적  계획법", "Dynamic Programming"]],
            "related": [{"from":"dp","to":["memoization"]}, {"from":"memoization","to":["cache"]}],
            "keywords": ["dp", "new york", "new york city"],
            "stopWords": ["동적", "please find", "알려줘"]
        }));
        let input = text::normalize("Please find DP로 new york city 알려줘?");
        let result = rules.analyze(&input, &config()).unwrap();
        assert_eq!(result.groups.len(), 2);
        assert_eq!(result.groups[0].originals, ["dp"]);
        assert_eq!(
            result.groups[0].synonyms,
            ["동적 계획법", "dynamic programming"]
        );
        assert_eq!(result.groups[0].related, ["memoization"]);
        assert_eq!(result.groups[1].originals, ["new york city"]);

        let result = rules.analyze("동적 계획법을", &config()).unwrap();
        assert_eq!(result.groups[0].originals, ["동적 계획법"]);
        assert_eq!(result.groups[0].synonyms, ["dp", "dynamic programming"]);
        assert!(result.groups[0].related.is_empty());

        let both = rules.analyze("동적 계획법 dp dp", &config()).unwrap();
        assert_eq!(both.groups.len(), 1);
        assert_eq!(both.groups[0].originals, ["동적 계획법", "dp"]);
        assert_eq!(both.groups[0].synonyms, ["dynamic programming"]);
        assert_eq!(both.groups[0].related, ["memoization"]);
    }

    #[test]
    fn exact_terms_win_and_unrecognized_suffixes_are_preserved() {
        let rules = rules(json!({
            "keywords": ["c++", "a+b", "가로"],
            "stopWords": ["가", "a", "c"]
        }));
        let result = rules
            .analyze("c++로 a+b를 가로 세로 a+b2 c++", &config())
            .unwrap();
        let terms: Vec<_> = result
            .groups
            .iter()
            .map(|g| g.originals[0].as_str())
            .collect();
        assert_eq!(terms, ["c++", "a+b", "가로", "세로", "a+b2"]);
    }

    #[test]
    fn unknown_words_lose_sentence_punctuation() {
        let rules = Rules::default();
        let originals = |q: &str| -> Vec<String> {
            let analysis = rules.analyze(q, &config()).unwrap();
            let groups = analysis.groups.into_iter();
            groups.flat_map(|group| group.originals).collect()
        };
        assert_eq!(
            originals("node.js? 그래프, 그래프 !"),
            ["node.js", "그래프"]
        );
        assert_eq!(originals("?!"), ["?!"]);
    }

    #[test]
    fn filter_phrases_require_index_permission_and_can_stand_alone() {
        let rules = rules(json!({
            "filters": [{"phrase":"for beginners","filter":{"field":"level","op":"lte","value":2}}],
            "stopWords":["show me"],
            "related":[{"from":"easy","to":["for beginners"]}]
        }));
        let mut config = config();
        let result = rules.analyze("show me for beginners", &config).unwrap();
        assert_eq!(result.filters, ["(f0_num <= 2 OR f0_dec <= 2.0)"]);
        assert!(result.groups.is_empty());
        assert!(rules.analyze("easy", &config).unwrap().filters.is_empty());
        assert!(rules.analyze("show me", &config).is_err());
        config.filterable_attributes.clear();
        assert!(rules.analyze("for beginners", &config).is_err());
    }

    #[test]
    fn reject_ambiguous_or_unbounded_rules_at_startup() {
        for invalid in [
            json!({"synonyms":[["dp"]]}),
            json!({"synonyms":[["dp","DP"]]}),
            json!({"synonyms":[["a","b"],["c","A"]]}),
            json!({"related":[{"from":"dp","to":[]}]}),
            json!({"related":[{"from":"dp","to":["DP"]}]}),
            json!({"related":[{"from":"dp","to":["x"]},{"from":"DP","to":["y"]}]}),
            json!({"stopWords":["a  b"], "keywords":["A b"]}),
            json!({"keywords":["\t"]}),
            json!({"keywords":["x".repeat(MAX_PHRASE_BYTES+1)]}),
            json!({"keywords": vec!["x";MAX_PHRASES + 1]}),
        ] {
            assert!(
                serde_json::from_value::<Rules>(invalid)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        assert!(serde_json::from_value::<Rules>(json!({"unknown":true})).is_err());
    }

    #[test]
    fn limits_apply_to_inputs_and_all_expanded_terms() {
        let sets: Vec<_> = (0..5)
            .map(|i| (0..8).map(|j| format!("q{i}{j}")).collect::<Vec<_>>())
            .collect();
        let rules = rules(json!({"synonyms":sets}));
        let config = config();
        assert!(rules.analyze("q00 q10 q20 q30", &config).is_ok());
        for invalid in [
            "",
            "   ",
            "a\0b",
            &"x".repeat(1025),
            &"q ".repeat(17),
            "q00 q10 q20 q30 q40",
        ] {
            assert!(rules.analyze(invalid, &config).is_err());
        }
    }
}
