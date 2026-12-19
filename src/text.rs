use std::path::Path;

use anyhow::{Context, Result, ensure};
use lance_index::scalar::inverted::tokenizer::language_model_home;
use unicode_normalization::UnicodeNormalization;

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
        for invalid in ["", " ", "ㄱㅏ", "ㄳ", "ㄱ래프", "abc", "트리"] {
            assert!(!is_initial_query(invalid));
        }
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
