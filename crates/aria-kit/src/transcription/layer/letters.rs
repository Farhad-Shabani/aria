use std::borrow::Cow;

use super::claim::{Claimed, Word};

// Only listed acronyms join, since capitals said one by one also pick
// options: "pick A B or C". None is spelled by one-letter words alone, as
// "A I" is in "plan A I guess".
const ACRONYMS: [&str; 32] = [
    "TLDR", "FAQ", "FYI", "ASAP", "ETA", "DIY", "RSVP", "CEO", "CTO", "CFO", "HR", "PDF", "URL",
    "API", "CPU", "GPU", "USB", "HTML", "CSS", "SQL", "AWS", "LLM", "UI", "UX", "IDE", "CLI",
    "SDK", "DNS", "VPN", "SSH", "HTTP", "HTTPS",
];

/// Claims each run of capitals said one by one that spells a listed
/// acronym: "T L D R" → `TLDR`. The run must be whole, so "T L D R S"
/// stays words, and a mark inside it ends it, as in "T. L D R".
///
/// A run the text ends on is deferred while more letters may finish an
/// acronym, as "T L D" may.
pub(super) fn claim(text: &str, claimed: &mut Claimed<'_>) {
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
        if ACRONYMS.contains(&spelled.as_str()) {
            let typed = format!("{}{spelled}{}", first.lead, last.trail);
            claimed.push(Word::claimed(span, Cow::Owned(typed)));
        } else {
            let may_go_on = end == words.len()
                && last.trail.is_empty()
                && ACRONYMS.iter().any(|acronym| {
                    acronym.len() > spelled.len() && acronym.starts_with(spelled.as_str())
                });
            if may_go_on {
                claimed.defer_at(span.start);
            }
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

    use super::super::{Vocabulary, Writing};
    use super::ACRONYMS;

    fn corrected(heard: &str) -> String {
        Vocabulary::default()
            .correct_spoken(heard, Writing::Commands)
            .map_or_else(|| heard.to_owned(), |corrected| corrected.text)
    }

    #[rstest]
    #[case::between_words("say T L D R now", "say TLDR now")]
    #[case::before_a_sentence_end("T L D R.", "TLDR.")]
    #[case::inside_marks("(F A Q)", "(FAQ)")]
    fn letters_that_spell_an_acronym_join(#[case] heard: &str, #[case] typed: &str) {
        assert_eq!(corrected(heard), typed);
    }

    #[rstest]
    #[case::one_letter_words("plan A I guess")]
    #[case::options("pick A B or C")]
    #[case::a_longer_run("T L D R S")]
    #[case::a_mark_inside("T. L D R")]
    #[case::small_letters("t l d r")]
    #[case::a_plain_word("F A R")]
    fn other_letters_stay_words(#[case] heard: &str) {
        assert_eq!(corrected(heard), heard);
    }

    #[test]
    fn no_acronym_is_spelled_by_one_letter_words_alone() {
        for acronym in ACRONYMS {
            assert!(!acronym.chars().all(|c| "AIO".contains(c)), "{acronym}");
        }
    }
}
