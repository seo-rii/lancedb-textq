//! Text normalization, query terms and tokenization.
use std::{
    path::Path,
    sync::{Mutex, OnceLock},
};

use anyhow::{Context, Result, ensure};
use lance_index::scalar::{
    InvertedIndexParams,
    inverted::tokenizer::{document_tokenizer::LanceTokenizer, language_model_home},
};
use unicode_normalization::UnicodeNormalization;

use crate::model::Tokenizer;

/// Limits for the text of one search, shared by every query mode.
pub(crate) const MAX_QUERY_BYTES: usize = 1024;
pub(crate) const MAX_QUERY_TERMS: usize = 16;

/// Lance drops longer tokens from both documents and queries. Normalization can
/// triple the length of a query, and any word that fits in one must stay searchable.
pub(crate) const TOKEN_LIMIT: usize = 4 * MAX_QUERY_BYTES;

const INITIALS: [char; 19] = [
    'ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ', 'ㅋ',
    'ㅌ', 'ㅍ', 'ㅎ',
];

/// Keep symbols such as the two plus signs in C++ intact.
pub(crate) fn normalize(s: &str) -> String {
    s.nfc()
        .flat_map(char::to_lowercase)
        .nfc()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Map full-width ASCII such as ＡＢＣ１２３ to its usual form. NFKC would also turn
/// initials such as ㄱ into conjoining jamo and break searches for them.
pub(crate) fn fold_width(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            _ => c,
        })
        .collect()
}

/// Ignore quotes, enclosing brackets and punctuation that ends a sentence, as in
/// "그래프"? A bracket with its partner inside the word stays, as in f(x).
pub(crate) fn trim_punctuation(s: &str) -> &str {
    const SENTENCE: &[char] = &[
        '.', ',', '!', '?', ';', ':', '~', '…', '。', '！', '？', '：', '～',
    ];
    const QUOTES: &[char] = &['"', '\'', '“', '”', '‘', '’', '「', '」', '『', '』'];
    const BRACKETS: &[(char, char)] = &[('(', ')'), ('[', ']'), ('《', '》'), ('〈', '〉')];
    let mut s = s;
    loop {
        let before = s.len();
        s = s.trim_end_matches(SENTENCE).trim_matches(QUOTES);
        for (open, close) in BRACKETS {
            if let Some(rest) = s.strip_prefix(*open) {
                match rest.find(*close) {
                    Some(i) if i + close.len_utf8() == rest.len() => s = &rest[..i],
                    Some(_) => {}
                    None => s = rest,
                }
            } else if let Some(rest) = s.strip_suffix(*close)
                && !rest.contains(*open)
            {
                s = rest;
            }
        }
        if s.len() == before {
            return s;
        }
    }
}

/// How a full-text field searches for one whitespace-separated query term.
#[derive(Debug, PartialEq)]
pub(crate) enum Term<'a> {
    Word(&'a str),
    /// The tokenizer would split C++ or node.js, so look for the exact text.
    Symbol(&'a str),
    Punctuation,
}

/// Symbols that only connect words when they stand alone, as in cats & dogs.
const JOINERS: &[&str] = &["-", "–", "—", "&", "/", "|", "·", "ㆍ", "・", "•"];

pub(crate) fn classify(term: &str) -> Term<'_> {
    let term = trim_punctuation(term);
    if term.is_empty() || JOINERS.contains(&term) {
        Term::Punctuation
    } else if term.chars().all(char::is_alphanumeric) {
        Term::Word(term)
    } else {
        Term::Symbol(term)
    }
}

pub(crate) fn compact(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn initial(c: char) -> char {
    match c {
        // Each leading consonant has 21 vowels and 28 possible endings.
        '가'..='힣' => INITIALS[(c as usize - '가' as usize) / (21 * 28)],
        '\u{1100}'..='\u{1112}' => INITIALS[c as usize - 0x1100],
        _ => c,
    }
}

pub(crate) fn initials(s: &str) -> String {
    s.chars().map(initial).collect()
}

pub(crate) fn is_initial_query(s: &str) -> bool {
    !s.trim().is_empty()
        && s.chars().all(|c| {
            c.is_whitespace() || INITIALS.contains(&c) || ('\u{1100}'..='\u{1112}').contains(&c)
        })
}

/// Two-set keyboards combine ㄱ and ㅅ typed in a row into ㄳ. Split such pairs in
/// queries. The indexed text is unchanged.
pub(crate) fn initial_query(s: &str) -> Option<String> {
    let mut query = String::with_capacity(s.len());
    for c in s.chars() {
        let pair = match c {
            'ㄳ' => "ㄱㅅ",
            'ㄵ' => "ㄴㅈ",
            'ㄶ' => "ㄴㅎ",
            'ㄺ' => "ㄹㄱ",
            'ㄻ' => "ㄹㅁ",
            'ㄼ' => "ㄹㅂ",
            'ㄽ' => "ㄹㅅ",
            'ㄾ' => "ㄹㅌ",
            'ㄿ' => "ㄹㅍ",
            'ㅀ' => "ㄹㅎ",
            'ㅄ' => "ㅂㅅ",
            _ => {
                query.push(initial(c));
                continue;
            }
        };
        query.push_str(pair);
    }
    // Check the input first. A syllable such as 가 would become an initial.
    let syllable = s.chars().any(|c| ('가'..='힣').contains(&c));
    (!syllable && is_initial_query(&query)).then_some(query)
}

/// Short queries such as 트리 would also match across the space in 테스트 리포트.
pub(crate) fn allow_compact(s: &str) -> bool {
    let mut count = 0;
    for c in s.chars().filter(|c| !c.is_whitespace()) {
        if !('가'..='힣').contains(&c) {
            return false;
        }
        count += 1;
    }
    count >= 4
}

/// Keep edit-distance expansion away from short terms, code and identifiers.
pub(crate) fn allow_fuzzy(s: &str) -> bool {
    (4..=32).contains(&s.chars().count())
        && (s.chars().all(|c| c.is_ascii_alphabetic())
            || s.chars().all(|c| ('가'..='힣').contains(&c)))
}

/// Both the stored index and query analysis use these settings.
pub(crate) fn analyzer(tokenizer: Tokenizer) -> InvertedIndexParams {
    InvertedIndexParams::default()
        .base_tokenizer(tokenizer.name().to_owned())
        .with_position(true)
        .stem(false)
        .remove_stop_words(false)
        .ascii_folding(false)
        .max_token_length(Some(TOKEN_LIMIT))
}

/// Whether a word leaves something to search for. ko-dic removes particles such
/// as 에서, and requiring one would match nothing.
pub(crate) fn has_tokens(tokenizer: Tokenizer, word: &str) -> bool {
    static KO_DIC: OnceLock<Option<Mutex<Box<dyn LanceTokenizer>>>> = OnceLock::new();
    if tokenizer == Tokenizer::Simple {
        return word.chars().any(char::is_alphanumeric);
    }
    let shared = KO_DIC.get_or_init(|| match analyzer(Tokenizer::KoDic).build() {
        Ok(tokenizer) => Some(Mutex::new(tokenizer)),
        Err(e) => {
            tracing::error!(error = %e, "cannot load ko-dic for query analysis");
            None
        }
    });
    let Some(mut tokenizer) = shared.as_ref().and_then(|t| t.lock().ok()) else {
        return true;
    };
    let mut tokens = tokenizer.token_stream_for_search(word);
    // An analysis failure must not widen the search by dropping the word.
    !matches!(tokens.try_next(), Ok(None))
}

pub(crate) fn verify_ko_dic() -> Result<()> {
    let home = language_model_home().context("set LANCE_LANGUAGE_MODEL_HOME for ko-dic")?;
    check_dictionary(&home.join("lindera/ko-dic"))
}

fn check_dictionary(dir: &Path) -> Result<()> {
    for file in [
        "config.yml",
        "main/char_def.bin",
        "main/dict.da",
        "main/dict.vals",
        "main/dict.words",
        "main/dict.wordsidx",
        "main/matrix.mtx",
        "main/metadata.json",
        "main/unk.bin",
    ] {
        let path = dir.join(file);
        ensure!(
            path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0),
            "missing or empty {}. Run scripts/install-ko-dic.sh and set LANCE_LANGUAGE_MODEL_HOME",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_preserves_symbols_and_composes_hangul() {
        let input = "  동적\u{3000}계획법\n  A+B\tC++  ";
        let text = normalize(input);
        assert_eq!(text, "동적 계획법 a+b c++");
        assert_eq!(text, normalize(&text));
        assert_eq!(compact(&text), "동적계획법a+bc++");
        assert_eq!(normalize(" \t\n"), "");
    }

    #[test]
    fn initials_cover_every_leading_consonant() {
        let sample = "가까나다따라마바빠사싸아자짜차카타파힣";
        assert_eq!(initials(sample), "ㄱㄲㄴㄷㄸㄹㅁㅂㅃㅅㅆㅇㅈㅉㅊㅋㅌㅍㅎ");
        assert_eq!(initials("그래프 탐색 C++ ㄱ ᄅ"), "ㄱㄹㅍ ㅌㅅ C++ ㄱ ㄹ");
        assert!(is_initial_query("ㄱㄹㅍ ㅌㅅ"));
        assert!(is_initial_query("ᄀᄅᄑ"));
        for invalid in ["", " ", "ㄱㅏ", "ㄱ래프", "abc", "트리"] {
            assert!(!is_initial_query(invalid));
            assert!(initial_query(invalid).is_none());
        }
    }

    #[test]
    fn compound_consonants_split_only_in_queries() {
        for (query, expected) in [("ㄳ", "ㄱㅅ"), ("ㄱㅄ ㄺ", "ㄱㅂㅅ ㄹㄱ"), ("ᄀᄅ", "ㄱㄹ")]
        {
            assert_eq!(initial_query(query).unwrap(), expected);
        }
        assert_eq!(initials("ㄳ"), "ㄳ");
        assert!(initial_query("ㄳ래프").is_none());
    }

    #[test]
    fn full_width_ascii_folds_without_touching_initials() {
        assert_eq!(fold_width("ＡＢＣ１２３＋！ ㄱㄴ 가"), "ABC123+! ㄱㄴ 가");
    }

    #[test]
    fn sentence_punctuation_is_not_part_of_a_word() {
        assert_eq!(classify("그래프?"), Term::Word("그래프"));
        assert_eq!(classify("c++,"), Term::Symbol("c++"));
        assert_eq!(classify("node.js."), Term::Symbol("node.js"));
        assert_eq!(classify("?!"), Term::Punctuation);
        for joiner in ["-", "&", "/", "·", "~", ":", "—", "(-)"] {
            assert_eq!(classify(joiner), Term::Punctuation, "{joiner}");
        }
        for operator in ["--", "&&", "+", "->"] {
            assert_eq!(classify(operator), Term::Symbol(operator));
        }
        assert_eq!(classify("std::"), Term::Word("std"));
        assert_eq!(classify("a/b"), Term::Symbol("a/b"));
        for (typed, word) in [
            ("\"graph\"", "graph"),
            ("\u{201c}그래프\u{201d}?", "그래프"),
            ("(graph).", "graph"),
            ("(graph", "graph"),
            ("graph),", "graph"),
            ("students'", "students"),
        ] {
            assert_eq!(classify(typed), Term::Word(word), "{typed}");
        }
        assert_eq!(classify("(f(x))"), Term::Symbol("(f(x))"));
        assert_eq!(classify("f(x)"), Term::Symbol("f(x)"));
        assert_eq!(classify("\"('\""), Term::Punctuation);
    }

    #[test]
    fn expanding_a_query_requires_a_sufficiently_specific_term() {
        assert!(allow_compact("동적 계획법"));
        assert!(allow_compact("최단경로"));
        for query in ["", "트리", "그래프  ", "한글과A", "ㄷㅈㄱㅎㅂ"] {
            assert!(!allow_compact(query));
        }
        assert!(allow_fuzzy("다익스티라"));
        assert!(allow_fuzzy("dijksta"));
        for query in [
            "거리",
            "BFS",
            "12345",
            "C++17",
            "A+B",
            "abc1",
            "최단 경로",
            "ㄱㄹㅍㅌㅅ",
        ] {
            assert!(!allow_fuzzy(query));
        }
        assert!(!allow_fuzzy(&"a".repeat(33)));
    }

    #[test]
    fn incomplete_model_fails_before_indexing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check_dictionary(dir.path()).is_err());
        std::fs::write(dir.path().join("config.yml"), "segmenter: {}").unwrap();
        assert!(check_dictionary(dir.path()).is_err());
    }
}
