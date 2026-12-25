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

/// The letters `word` spells with hyphens, then what follows them in one
/// piece, as "S", "Q", "L" and `ops` for `S-Q-L-ops`. A closing mark stays on
/// the last piece.
pub(in crate::transcription) fn hyphenated_letters(word: &str) -> Option<Vec<&str>> {
    if !word.contains('-') {
        return None;
    }
    let mut said = Vec::new();
    let mut rest = word;
    while !rest.is_empty() {
        let (piece, after) = rest.split_once('-').unwrap_or((rest, ""));
        if !is_capital(piece.trim_end_matches(|mark: char| !mark.is_alphanumeric())) {
            break;
        }
        said.push(piece);
        rest = after;
    }
    if !matches!(said.as_slice(), [_, _, ..]) {
        return None;
    }
    said.extend((!rest.is_empty()).then_some(rest));
    Some(said)
}
