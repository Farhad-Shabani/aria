use std::borrow::Cow;
use std::ops::Range;

use super::Vocabulary;
use super::claim::{Claimed, Word};

const ACRONYMS: [&str; 32] = [
    "TLDR", "FAQ", "FYI", "ASAP", "ETA", "DIY", "RSVP", "CEO", "CTO", "CFO", "HR", "PDF", "URL",
    "API", "CPU", "GPU", "USB", "HTML", "CSS", "SQL", "AWS", "LLM", "UI", "UX", "IDE", "CLI",
    "SDK", "DNS", "VPN", "SSH", "HTTP", "HTTPS",
];

// Capitals said one by one also pick options: "pick A B or C". So only
// listed acronyms join, and none spelled by one-letter words alone, as
// "A I" is in "plan A I guess".
const _: () = {
    let mut index = 0;
    while index < ACRONYMS.len() {
        assert!(!is_spelled_by_one_letter_words(ACRONYMS[index]));
        index += 1;
    }
};

/// Claims each run of capitals said one by one that spells a listed
/// acronym, built in or in the dictionary: "T L D R" → `TLDR`. The run
/// must be whole, so "T L D R S" stays words, and so does a run that goes
/// on from a letter typed before it. A mark or a line break ends a run,
/// as in "T. L D R".
///
/// Two or more letters the text ends on are deferred while they start an
/// acronym, since more letters may still change them, as "T L D" or
/// "H T T P" may. A lone letter is typed, so "so do I" doesn't wait.
pub(super) fn claim(text: &str, vocabulary: &Vocabulary, claimed: &mut Claimed<'_>) {
    // Most text holds no two letters in a row. Moving its words out and
    // back would slow every dictation.
    let opens_a_run = |pair: &[Word<'_>]| {
        pair[0].claim.is_none() && pair[1].claim.is_none() && touch(text, &pair[0], &pair[1])
    };
    if !claimed.words().windows(2).any(opens_a_run) {
        return;
    }
    let mut words = claimed.take_words().into_iter();
    while !words.as_slice().is_empty() {
        let Some(run) = leading_run(text, words.as_slice()) else {
            claimed.extend(words.next());
            continue;
        };
        let (inside, after) = words.as_slice().split_at(run.word_count);
        let touched_before = claimed
            .words()
            .last()
            .is_some_and(|before| touch(text, before, &inside[0]));
        let touched_after = after
            .first()
            .is_some_and(|next| touch(text, &inside[inside.len() - 1], next));
        let letters = run.letters(text);
        let whole = !touched_before && !touched_after;
        let ends_text = after.is_empty() && run.marks.trail.is_empty();
        let starts_one =
            || acronyms(vocabulary).any(|acronym| begins_with(acronym, letters.clone()));
        if whole && ends_text && run.word_count > 1 && starts_one() {
            claimed.defer_at(run.span.start);
        }
        let joins =
            whole && acronyms(vocabulary).any(|acronym| acronym.chars().eq(letters.clone()));
        // A spoken form outranks the letters, so one the text ends partway
        // through holds them too: "T L D R and" may go on as "R and D".
        if joins
            && inside[1..]
                .iter()
                .any(|word| vocabulary.begins_a_form(&text[word.span.start..]))
        {
            claimed.defer_at(run.span.start);
        }
        if joins {
            claimed.push(Word::claimed(run.span.clone(), Cow::Owned(run.typed(text))));
            words.nth(run.word_count - 1);
        } else {
            claimed.extend(words.by_ref().take(run.word_count));
        }
    }
}

/// The acronyms that join: the built-in ones, then the dictionary's words
/// in capitals.
fn acronyms(vocabulary: &Vocabulary) -> impl Iterator<Item = &str> {
    let dictionary = vocabulary
        .acronyms()
        .filter(|acronym| !is_spelled_by_one_letter_words(acronym));
    ACRONYMS.into_iter().chain(dictionary)
}

fn begins_with(acronym: &str, mut letters: impl Iterator<Item = char>) -> bool {
    let mut rest = acronym.chars();
    letters.all(|letter| rest.next() == Some(letter))
}

const fn is_spelled_by_one_letter_words(acronym: &str) -> bool {
    let bytes = acronym.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !matches!(bytes[index], b'A' | b'I' | b'O') {
            return false;
        }
        index += 1;
    }
    true
}

/// A run of words that are each one capital letter, as "T L D R".
struct Run<'t> {
    word_count: usize,
    span: Range<usize>,
    /// Before its first letter and after its last: `(T L D R).`.
    marks: Marks<'t>,
}

impl Run<'_> {
    fn letters<'s>(&self, text: &'s str) -> impl Iterator<Item = char> + Clone + 's {
        // A run's only letters or digits are its capitals.
        text[self.span.clone()]
            .chars()
            .filter(|c| c.is_alphanumeric())
    }

    /// The run as one word inside its marks: `(T L D R).` → `(TLDR).`.
    fn typed(&self, text: &str) -> String {
        let Marks { lead, trail } = self.marks;
        let mut typed = String::with_capacity(lead.len() + self.word_count + trail.len());
        typed.push_str(lead);
        typed.extend(self.letters(text));
        typed.push_str(trail);
        typed
    }
}

/// The run `words` start with: the letters that touch, unclaimed.
fn leading_run<'t>(text: &'t str, words: &[Word<'_>]) -> Option<Run<'t>> {
    let first = words.first().filter(|word| word.claim.is_none())?;
    let mut run = Run {
        word_count: 1,
        span: first.span.clone(),
        marks: Marks::around_capital(&text[first.span.clone()])?,
    };
    for (before, word) in words.iter().zip(&words[1..]) {
        if word.claim.is_some() || !touch(text, before, word) {
            break;
        }
        let Some(marks) = Marks::around_capital(&text[word.span.clone()]) else {
            break;
        };
        run.word_count += 1;
        run.span.end = word.span.end;
        run.marks.trail = marks.trail;
    }
    Some(run)
}

/// Whether `after` spells on from `before`: both are one capital letter,
/// as typed, with no mark or line break between them.
fn touch(text: &str, before: &Word<'_>, after: &Word<'_>) -> bool {
    Marks::around_capital(before.typed(text)).is_some_and(|marks| marks.trail.is_empty())
        && Marks::around_capital(after.typed(text)).is_some_and(|marks| marks.lead.is_empty())
        && !text[before.span.end..after.span.start].contains('\n')
}

/// Whether `word`, said alone, is a letter spelled rather than a word, as
/// "T" is but "I" is not.
pub(super) fn is_spelled_letter(word: &str) -> bool {
    let mut letters = word.chars();
    letters
        .next()
        .is_some_and(|letter| letter.is_uppercase() && !is_spelled_by_one_letter_words(word))
        && letters.next().is_none()
}

/// The marks around a letter, as `(` and `,` around `(T,`.
#[derive(Clone, Copy)]
struct Marks<'t> {
    lead: &'t str,
    trail: &'t str,
}

impl<'t> Marks<'t> {
    /// The marks around `word` when it is one capital letter.
    fn around_capital(word: &'t str) -> Option<Self> {
        let start = word.find(char::is_alphanumeric)?;
        let mut rest = word[start..].chars();
        rest.next().filter(|c| c.is_uppercase())?;
        let trail = rest.as_str();
        (!trail.contains(char::is_alphanumeric)).then_some(Self {
            lead: &word[..start],
            trail,
        })
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::corrector::tests::{listing, streamed};
    use super::super::vocabulary::PersonalRules;
    use super::super::{Vocabulary, Writing};

    fn corrected(heard: &str, listed: &[&str]) -> String {
        listing(listed)
            .correct_spoken(heard, Writing::Commands)
            .map_or_else(|| heard.to_owned(), |corrected| corrected.text)
    }

    #[rstest]
    #[case::between_words("say T L D R now", &[], "say TLDR now")]
    #[case::before_a_sentence_end("T L D R.", &[], "TLDR.")]
    #[case::inside_marks("(F A Q)", &[], "(FAQ)")]
    #[case::a_dictionary_word("deploy to G C P now", &["GCP"], "deploy to GCP now")]
    fn letters_that_spell_an_acronym_join(
        #[case] heard: &str,
        #[case] listed: &[&str],
        #[case] typed: &str,
    ) {
        assert_eq!(corrected(heard, listed), typed);
    }

    #[rstest]
    #[case::one_letter_words("plan A I guess", &["AI"])]
    #[case::options("pick A B or C", &[])]
    #[case::a_longer_run("T L D R S", &[])]
    #[case::a_dictionary_word_inside_a_longer_run("say G C P U now", &["GCP"])]
    #[case::a_mark_inside("T. L D R", &[])]
    #[case::small_letters("t l d r", &[])]
    #[case::a_dictionary_word_in_small_letters("g c p", &["GCP"])]
    #[case::a_plain_word("F A R", &[])]
    #[case::a_line_break_inside("section T L\nD R next", &[])]
    fn other_letters_stay_words(#[case] heard: &str, #[case] listed: &[&str]) {
        assert_eq!(corrected(heard, listed), heard);
    }

    #[rstest]
    #[case::finished_in_the_next_segment(&["say T L", "D R now"], "say TLDR now")]
    #[case::grown_by_the_next_segment(&["open H T T P", "S now"], "open HTTPS now")]
    #[case::made_longer_by_the_next_segment(&["say T L D R", "S now"], "say T L D R S now")]
    #[case::a_run_started_in_the_typed_text(&["say X G", "C P U now"], "say X G C P U now")]
    #[case::a_lone_letter_typed_before(&["say X", "C P U now"], "say X C P U now")]
    fn letters_split_across_segments_type_as_one_run(#[case] pieces: &[&str], #[case] typed: &str) {
        let pieces: Vec<_> = pieces.iter().map(|piece| (*piece, None)).collect();
        assert_eq!(streamed(&pieces, &listing(&[]), Writing::Commands), typed);
    }

    #[test]
    fn a_spoken_form_the_next_segment_finishes_keeps_its_letters() {
        let rules = PersonalRules::new(vec!["TLD".into()], vec![("r and d".into(), "R&D".into())]);
        let vocabulary = Vocabulary::compile(&[], rules).unwrap();
        let pieces = [("say T L D R and", None), ("D team", None)];

        assert_eq!(
            streamed(&pieces, &vocabulary, Writing::Commands),
            "say TLD R&D team"
        );
    }
}
