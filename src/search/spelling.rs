//! Confirm spelling candidates against the words of selected fields.

/// Whether some word equals `q` or is one insertion, deletion or substitution away.
pub(super) fn word_matches(value: &str, q: &str) -> bool {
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
