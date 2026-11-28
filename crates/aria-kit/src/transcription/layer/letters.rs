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
/// must be whole, so "T L D R S" stays words, and a mark inside it ends
/// it, as in "T. L D R".
///
/// Two or more letters the text ends on are deferred while they start an
/// acronym, since more letters may still change them, as "T L D" or
/// "H T T P" may. A lone letter is typed, so "so do I" doesn't wait.
pub(super) fn claim(text: &str, vocabulary: &Vocabulary, claimed: &mut Claimed<'_>) {
    // Most text holds no lone capital. Moving its words out and back would
    // slow every dictation.
    let unclaimed_capital = |word: &Word<'_>| {
        word.claim.is_none() && Marks::around_capital(&text[word.span.clone()]).is_some()
    };
    if !claimed.words().iter().any(unclaimed_capital) {
        return;
    }
    let mut words = claimed.take_words().into_iter();
    while !words.as_slice().is_empty() {
        let Some(run) = leading_run(text, words.as_slice()) else {
            claimed.extend(words.next());
            continue;
        };
        let letters = run.letters(text);
        let ends_text = run.word_count == words.len() && run.marks.trail.is_empty();
        let starts_one =
            || acronyms(vocabulary).any(|acronym| begins_with(acronym, letters.clone()));
        if ends_text && run.word_count > 1 && starts_one() {
            claimed.defer_at(run.span.start);
        }
        if acronyms(vocabulary).any(|acronym| acronym.chars().eq(letters.clone())) {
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

/// The run `words` start with. Only its first letter may open on a mark,
/// and only its last close on one.
fn leading_run<'t>(text: &'t str, words: &[Word<'_>]) -> Option<Run<'t>> {
    let mut run: Option<Run<'t>> = None;
    for word in words.iter().take_while(|word| word.claim.is_none()) {
        let Some(marks) = Marks::around_capital(&text[word.span.clone()]) else {
            break;
        };
        let run = match &mut run {
            None => run.insert(Run {
                word_count: 0,
                span: word.span.clone(),
                marks,
            }),
            Some(_) if !marks.lead.is_empty() => break,
            Some(run) => run,
        };
        run.word_count += 1;
        run.span.end = word.span.end;
        run.marks.trail = marks.trail;
        if !marks.trail.is_empty() {
            break;
        }
    }
    run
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

    use super::super::Writing;
    use super::super::corrector::tests::{listing, streamed};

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
    fn other_letters_stay_words(#[case] heard: &str, #[case] listed: &[&str]) {
        assert_eq!(corrected(heard, listed), heard);
    }

    #[rstest]
    #[case::finished_in_the_next_segment(&["say T L", "D R now"], "say TLDR now")]
    #[case::grown_by_the_next_segment(&["open H T T P", "S now"], "open HTTPS now")]
    #[case::made_longer_by_the_next_segment(&["say T L D R", "S now"], "say T L D R S now")]
    fn letters_split_across_segments_type_as_one_run(#[case] pieces: &[&str], #[case] typed: &str) {
        let pieces: Vec<_> = pieces.iter().map(|piece| (*piece, None)).collect();
        assert_eq!(streamed(&pieces, &listing(&[]), Writing::Commands), typed);
    }
}
