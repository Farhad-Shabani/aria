use std::borrow::Cow;

use super::Vocabulary;
use super::claim::{Claimed, Word};

const ACRONYMS: [&str; 32] = [
    "TLDR", "FAQ", "FYI", "ASAP", "ETA", "DIY", "RSVP", "CEO", "CTO", "CFO", "HR", "PDF", "URL",
    "API", "CPU", "GPU", "USB", "HTML", "CSS", "SQL", "AWS", "LLM", "UI", "UX", "IDE", "CLI",
    "SDK", "DNS", "VPN", "SSH", "HTTP", "HTTPS",
];

/// Claims each run of capitals said one by one that spells a listed
/// acronym, built in or in the dictionary: "T L D R" → `TLDR`. The run
/// must be whole, so "T L D R S" stays words, and a mark inside it ends
/// it, as in "T. L D R".
///
/// Two or more letters the text ends on are deferred while more letters
/// may change them, as "T L D" or "H T T P" may. A lone letter is typed,
/// so "so do I" doesn't wait.
pub(super) fn claim(text: &str, vocabulary: &Vocabulary, claimed: &mut Claimed<'_>) {
    // Capitals said one by one also pick options: "pick A B or C". So only
    // listed acronyms join, and none spelled by one-letter words alone, as
    // "A I" is in "plan A I guess".
    let acronyms = || {
        vocabulary
            .acronyms()
            .chain(ACRONYMS)
            .filter(|acronym| !acronym.chars().all(|letter| "AIO".contains(letter)))
    };
    let words = claimed.take_words();
    let mut index = 0;
    while index < words.len() {
        let run = letters_from(text, &words[index..]);
        let (Some(first), Some(last)) = (run.first(), run.last()) else {
            claimed.push(words[index].clone());
            index += 1;
            continue;
        };
        let end = index + run.len();
        let spelled: String = run.iter().map(|letter| letter.capital).collect();
        let span = words[index].span.start..words[end - 1].span.end;
        let may_change = run.len() > 1 && end == words.len() && last.trail.is_empty();
        if may_change && acronyms().any(|acronym| acronym.starts_with(spelled.as_str())) {
            claimed.defer_at(span.start);
        }
        if acronyms().any(|acronym| acronym == spelled) {
            let typed = format!("{}{spelled}{}", first.lead, last.trail);
            claimed.push(Word::claimed(span, Cow::Owned(typed)));
        } else {
            claimed.extend(words[index..end].iter().cloned());
        }
        index = end;
    }
}

/// The run of letters `words` open with. Only the first letter may open
/// on a mark, and the last close on one.
fn letters_from<'t>(text: &'t str, words: &[Word<'_>]) -> Vec<Letter<'t>> {
    let mut run = Vec::new();
    for word in words.iter().take_while(|word| word.claim.is_none()) {
        let Some(letter) = Letter::of(&text[word.span.clone()]) else {
            break;
        };
        if !run.is_empty() && !letter.lead.is_empty() {
            break;
        }
        let closes = !letter.trail.is_empty();
        run.push(letter);
        if closes {
            break;
        }
    }
    run
}

/// A word that is one capital letter, maybe inside marks: `(T`, `R.`.
struct Letter<'t> {
    lead: &'t str,
    capital: char,
    trail: &'t str,
}

impl<'t> Letter<'t> {
    fn of(word: &'t str) -> Option<Self> {
        let start = word.find(char::is_alphanumeric)?;
        let mut rest = word[start..].chars();
        let capital = rest.next().filter(|c| c.is_uppercase())?;
        let trail = rest.as_str();
        if trail.contains(char::is_alphanumeric) {
            return None;
        }
        Some(Self {
            lead: &word[..start],
            capital,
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
