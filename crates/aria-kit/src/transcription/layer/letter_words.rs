//! Letters said one by one, and the ones that are also words.

/// Whether each of `letters` is also a word on its own, as "A", "I" and
/// "O" are: "plan A I guess" spells nothing.
pub(super) const fn is_spelled_by_one_letter_words(letters: &str) -> bool {
    let bytes = letters.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !matches!(bytes[index].to_ascii_uppercase(), b'A' | b'I' | b'O') {
            return false;
        }
        index += 1;
    }
    true
}

/// Whether `word`, said alone, is a letter spelled rather than a word, as
/// "T" is but "I" is not.
pub(super) fn is_spelled_letter(word: &str) -> bool {
    is_capital(word) && !is_spelled_by_one_letter_words(word)
}

pub(in crate::transcription) fn is_capital(word: &str) -> bool {
    let mut letters = word.chars();
    letters.next().is_some_and(char::is_uppercase) && letters.next().is_none()
}

/// Keeps the suffix and its punctuation together, as in `S-Q-L-ops.`
pub(in crate::transcription) fn hyphenated_letters(word: &str) -> Option<Vec<&str>> {
    let (first, mut rest) = word.split_once('-')?;
    if !is_capital(first) || rest.ends_with('-') || rest.contains("--") {
        return None;
    }
    let mut said = vec![first];
    loop {
        let (piece, after) = rest.split_once('-').unwrap_or((rest, ""));
        let letter = piece.trim_end_matches(|mark: char| !mark.is_alphanumeric());
        if !is_capital(letter) {
            if said.len() == 1 || !piece.starts_with(char::is_alphanumeric) {
                return None;
            }
            said.push(rest);
            break;
        }
        if after.is_empty() {
            said.push(piece);
            break;
        }
        if piece != letter {
            return None;
        }
        said.push(piece);
        rest = after;
    }
    Some(said)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hyphenated_spelling_has_no_missing_or_punctuated_internal_letters() {
        for malformed in ["P-Q-", "P-Q--ops", "U.-S.", "U-S.-A", "P-Q-ops-"] {
            assert_eq!(hyphenated_letters(malformed), None, "{malformed}");
        }
        assert_eq!(hyphenated_letters("P-Q."), Some(vec!["P", "Q."]));
        assert_eq!(
            hyphenated_letters("P-Q-post-op."),
            Some(vec!["P", "Q", "post-op."])
        );
    }
}
