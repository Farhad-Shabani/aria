//! The written words holding a digit that every vocabulary types, and the
//! words that say them: "four K" says `4K`.

use std::collections::HashMap;
use std::sync::LazyLock;

use super::variants::variant_pairs;

// Only shapes the number step can't make: a number first, several letters
// first, or a digit inside. A capital and the number after it make a
// known name there, as "P zero" → `P0`.
const BUILT_IN_WORDS: [&str; 12] = [
    "2FA", "3D", "4K", "5G", "8K", "B2B", "B2C", "E2E", "EC2", "MP3", "MP4", "P2P",
];

/// The words of a spoken form after its first, and the word it types.
type Form = (Vec<String>, String);

/// The spoken forms of the built-in words by their first word, the longest
/// first. None opens on a digit the recognizer wrote: a text ending on "2"
/// would then wait for "FA" in every dictation. "two FA" waits only as any
/// number word does.
fn forms() -> &'static HashMap<String, Vec<Form>> {
    static FORMS: LazyLock<HashMap<String, Vec<Form>>> = LazyLock::new(|| {
        let words: Vec<String> = BUILT_IN_WORDS
            .iter()
            .map(|word| (*word).to_owned())
            .collect();
        let mut forms: HashMap<String, Vec<Form>> = HashMap::new();
        for (spoken, word) in variant_pairs(&words) {
            let mut said = spoken.split_whitespace().map(str::to_lowercase);
            let first = said
                .next()
                .filter(|first| !first.starts_with(|c: char| c.is_ascii_digit()));
            if let Some(first) = first {
                forms.entry(first).or_default().push((said.collect(), word));
            }
        }
        for forms in forms.values_mut() {
            forms.sort_by_key(|(rest, _)| std::cmp::Reverse(rest.len()));
        }
        forms
    });
    &FORMS
}

/// How many words of `said` say the built-in word it opens with, and the
/// word. Each word of `said` is in small letters, without the marks around
/// it, and reads on from the one before.
pub(in super::super) fn opening<'w>(
    mut said: impl Iterator<Item = &'w str>,
) -> Option<(usize, &'static str)> {
    let forms = forms().get(said.next()?)?;
    let longest = forms.first().map_or(0, |(rest, _)| rest.len());
    let rest: Vec<&str> = said.take(longest).collect();
    let says = |form: &[String]| {
        rest.len() >= form.len() && form.iter().zip(&rest).all(|(said, heard)| said == heard)
    };
    forms
        .iter()
        .find(|(form, _)| says(form))
        .map(|(form, word)| (form.len() + 1, word.as_str()))
}

/// The most words that say one built-in word.
pub(in super::super) fn longest() -> usize {
    static LONGEST: LazyLock<usize> = LazyLock::new(|| {
        let rests = forms().values().flatten().map(|(rest, _)| rest.len());
        rests.max().map_or(0, |rest| rest + 1)
    });
    *LONGEST
}

/// Whether `said` stops partway through a built-in word: "four" may go on
/// as "four K". Each word of `said` is in small letters.
pub(in super::super) fn begins_a_word(said: &[&str]) -> bool {
    let Some((first, rest)) = said.split_first() else {
        return false;
    };
    forms().get(*first).is_some_and(|forms| {
        forms
            .iter()
            .any(|(form, _)| form.len() > rest.len() && form.iter().zip(rest).all(|(a, b)| a == b))
    })
}

/// Whether the words `said` opens with say a built-in word, or stop
/// partway through one, in any case: "mp three oh", "four".
pub(in super::super) fn may_open_with_a_word(said: &str) -> bool {
    let said: Vec<String> = said.split_whitespace().map(str::to_lowercase).collect();
    let said: Vec<&str> = said.iter().map(String::as_str).collect();
    opening(said.iter().copied()).is_some() || begins_a_word(&said)
}

/// Whether the words that say a built-in word may share a word with
/// `phrase`, in any case and inside its marks. "four K" does in "Studio
/// Four K, Inc.", and past the end of "Grid MP four".
pub(super) fn may_share_a_word_with(phrase: &str) -> bool {
    let said: Vec<String> = phrase
        .split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .collect();
    // Each way to lay a form over the phrase: `at` is where its first word
    // falls, before the phrase when it is under `rest.len()`.
    let lies_over = |first: &str, rest: &[String], at: usize| {
        let form = std::iter::once(first).chain(rest.iter().map(String::as_str));
        form.enumerate()
            .filter_map(|(index, word)| {
                Some((word, said.get((at + index).checked_sub(rest.len())?)?))
            })
            .all(|(word, said)| word == said)
    };
    forms().iter().any(|(first, forms)| {
        forms
            .iter()
            .any(|(rest, _)| (0..said.len() + rest.len()).any(|at| lies_over(first, rest, at)))
    })
}
