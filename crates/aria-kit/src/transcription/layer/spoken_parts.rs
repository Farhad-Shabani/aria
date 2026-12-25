use super::super::sentences::ends_sentence;
use super::{number_words, symbol_words};

/// A written word cut into the parts a speaker says: `QA2-step` is "qa",
/// "2", "-", "step". A number word up to twenty is its digits and a
/// symbol's name is its symbol, so "one" is `1` and "dash" is `-`.
///
/// Ordinary words never split: "cannot" is not "can" and "not". A word
/// with a symbol that has no spoken name, as `C++17`, has no parts.
pub(in crate::transcription) struct SpokenParts {
    parts: Vec<Part>,
    word: String,
    blocks_join: bool,
}

struct Part {
    /// In lowercase.
    text: String,
    /// Byte offset in the original word, before lowercasing or symbol replacement.
    end: usize,
}

impl Part {
    fn is_one_letter(&self) -> bool {
        let mut characters = self.text.chars();
        characters.next().is_some_and(char::is_alphabetic) && characters.next().is_none()
    }

    fn is_symbol(&self, symbol: char) -> bool {
        self.text.chars().eq([symbol])
    }

    fn named(run: &str, end: usize) -> Option<Self> {
        if run.is_empty() {
            return None;
        }
        // Letter by letter, so a final sigma matches a sigma said alone.
        let text: String = run.chars().flat_map(char::to_lowercase).collect();
        let digits = number_words::value_up_to_twenty(&text);
        let renamed = match (digits, symbol_words::named_by(&text)) {
            (Some(value), _) => Some(value.to_string()),
            (None, symbol) => symbol.map(String::from),
        };
        Some(Self {
            text: renamed.unwrap_or(text),
            end,
        })
    }

    /// `start` counts the bytes of opening punctuation removed from the original word.
    fn split(said: &str, start: usize) -> Vec<Self> {
        let mut parts = Vec::new();
        let mut from = 0;
        for (at, character) in said.char_indices() {
            let symbol = symbol_words::is_symbol(character);
            if !symbol && !character.is_alphanumeric() {
                return Vec::new();
            }
            let run = &said[from..at];
            let other_kind = run
                .chars()
                .next_back()
                .is_some_and(|last| last.is_numeric() != character.is_numeric());
            if symbol || other_kind {
                parts.extend(Self::named(run, start + at));
                from = at;
            }
            if symbol {
                from = at + character.len_utf8();
                parts.push(Self {
                    text: character.to_string(),
                    end: start + from,
                });
            }
        }
        parts.extend(Self::named(&said[from..], start + said.len()));
        parts
    }
}

impl SpokenParts {
    pub(in crate::transcription) fn of(word: &str) -> Self {
        let opened = word.trim_start_matches(['"', '\'', '(', '[', '{']);
        // A closing dot ends a sentence far more often than it is said.
        let said =
            opened.trim_end_matches(['.', ',', ';', ':', '!', '?', '"', '\'', ')', ']', '}']);
        Self {
            parts: Part::split(said, word.len() - opened.len()),
            word: word.to_owned(),
            blocks_join: ends_sentence(word),
        }
    }

    /// Whether `word` alone says this word, as "one" says `1` or "1point5" says `1.5`.
    pub(in crate::transcription) fn said_by(&self, word: &Self) -> bool {
        if self.parts.is_empty() || word.parts.is_empty() {
            return false;
        }
        if self.parts.len() == 1 && word.parts.len() == 1 {
            return self.parts[0].text == word.parts[0].text;
        }
        self.match_prefix(std::slice::from_ref(word))
            .is_some_and(|(_, matched)| matched.len() == self.parts.len())
    }

    pub(in crate::transcription) fn ends_in(&self, word: &Self) -> bool {
        let Some(start) = self.parts.len().checked_sub(word.parts.len()) else {
            return false;
        };
        !word.parts.is_empty()
            && self.parts[start..]
                .iter()
                .zip(&word.parts)
                .all(|(part, suffix)| part.text == suffix.text)
    }

    /// How many of `words`, from the first, say this word: three for
    /// `2-step` before "two", "dash", "step". `None` when none do, or when
    /// a sentence ends inside the run.
    ///
    /// Letters said one by one spell a part made of letters, in either
    /// case. A recognizer writes them as "R S" or "r s", and both say `rs`.
    pub(in crate::transcription) fn said_in(&self, words: &[Self]) -> Option<usize> {
        let (count, matched) = self.match_prefix(words)?;
        (matched.len() == self.parts.len()).then_some(count)
    }

    // Stop at the first shared word boundary. Anything after it may be new speech.
    pub(in crate::transcription) fn regrouped_name(
        left: &[Self],
        right: &[Self],
    ) -> Option<(usize, usize, bool)> {
        if left.first()?.parts.len() == right.first()?.parts.len() {
            return None;
        }
        let mut before = "";
        let mut dotted = false;
        let mut aligned = Self::across(left).zip(Self::across(right)).peekable();
        while let Some(((i, a, end_a), (j, b, end_b))) = aligned.next() {
            let end = end_a && end_b;
            if a == b {
                before = a;
            } else if end {
                return (before == "."
                    && a.starts_with(char::is_alphanumeric)
                    && b.starts_with(char::is_alphanumeric))
                .then_some((i + 1, j + 1, true));
            } else {
                let ((_, next_a, _), (_, next_b, _)) = aligned.peek()?;
                if !symbol_words::same_decimal_point(a, b, before, next_a)
                    || !symbol_words::same_decimal_point(a, b, before, next_b)
                {
                    return None;
                }
                before = ".";
            }
            dotted |= before == ".";
            if end {
                return dotted.then_some((i + 1, j + 1, false));
            }
        }
        None
    }

    fn across(words: &[Self]) -> impl Iterator<Item = (usize, &str, bool)> {
        words
            .iter()
            .enumerate()
            .take_while(|(at, word)| {
                !word.parts.is_empty() && (*at == 0 || !words[at - 1].blocks_join)
            })
            .flat_map(|(at, word)| {
                word.parts
                    .iter()
                    .enumerate()
                    .map(move |(i, part)| (at, part.text.as_str(), i + 1 == word.parts.len()))
            })
    }

    /// Only complete parts can end a prefix. In `cargo.toml`, “cargo” leaves
    /// `.toml`, while “cargo dot” leaves `toml`.
    pub(in crate::transcription) fn rest_after(&self, words: &[Self]) -> Option<&str> {
        let (count, matched) = self.match_prefix(words)?;
        if count != words.len() || matched.len() == self.parts.len() {
            return None;
        }
        Some(&self.word[matched.last()?.end..])
    }

    fn match_prefix(&self, words: &[Self]) -> Option<(usize, &[Part])> {
        let mut unsaid = Unsaid {
            parts: &self.parts,
            at: 0,
            spelling: "",
        };
        let mut count = 0;
        while count < words.len() {
            if count > 0 && words[count - 1].blocks_join {
                return None;
            }
            if let Some(name) = unsaid.symbol_name(&words[count..]) {
                unsaid.say_symbols(name.typed)?;
                count += name.word_count;
            } else {
                unsaid.say_word(&words[count])?;
                count += 1;
            }
            if unsaid.is_done() {
                break;
            }
        }
        (count > 0 && unsaid.spelling.is_empty()).then_some((count, &self.parts[..unsaid.at]))
    }
}

/// The parts of a word that the words so far have not said.
struct Unsaid<'a> {
    parts: &'a [Part],
    at: usize,
    /// What is left of a part that letters are spelling.
    spelling: &'a str,
}

impl Unsaid<'_> {
    fn is_done(&self) -> bool {
        self.spelling.is_empty() && self.at == self.parts.len()
    }

    /// The name `words` open with for the symbols said next, when it takes
    /// several words, as "forward slash" does.
    fn symbol_name(&self, words: &[SpokenParts]) -> Option<symbol_words::SymbolName> {
        let symbols_next = self.spelling.is_empty()
            && self
                .parts
                .get(self.at)
                .is_some_and(|next| next.text.chars().all(symbol_words::is_symbol));
        if !symbols_next {
            return None;
        }
        symbol_words::leading_name(words.iter().map(|word| word.word.as_str()))
            .filter(|name| name.word_count > 1)
    }

    fn say_symbols(&mut self, typed: &str) -> Option<()> {
        for symbol in typed.chars() {
            self.parts
                .get(self.at)
                .filter(|part| part.is_symbol(symbol))?;
            self.at += 1;
        }
        Some(())
    }

    fn say_word(&mut self, word: &SpokenParts) -> Option<()> {
        if word.parts.is_empty() {
            return None;
        }
        word.parts.iter().try_for_each(|part| self.say(part))
    }

    fn say(&mut self, part: &Part) -> Option<()> {
        if self.spelling.is_empty() {
            let at = self.at;
            let whole = self.parts.get(at)?.text.as_str();
            self.at += 1;
            if whole == part.text
                || (at > 0
                    && at + 1 < self.parts.len()
                    && symbol_words::same_decimal_point(
                        whole,
                        &part.text,
                        &self.parts[at - 1].text,
                        &self.parts[at + 1].text,
                    ))
            {
                return Some(());
            }
            self.spelling = whole;
        }
        self.spelling = self
            .spelling
            .strip_prefix(part.text.as_str())
            .filter(|_| part.is_one_letter())?;
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::SpokenParts;

    fn parts(words: &[&str]) -> Vec<SpokenParts> {
        words.iter().map(|word| SpokenParts::of(word)).collect()
    }

    #[rstest]
    #[case::a_named_symbol_and_digit("2-step.", &["two", "dash", "step"])]
    #[case::a_symbol_by_its_other_name("2-step", &["2", "hyphen", "step."])]
    #[case::letters_one_by_one("TLDR", &["T", "L", "D", "R"])]
    #[case::the_letters_of_a_word_in_small_letters("rs", &["R", "S,"])]
    #[case::small_letters_after_a_symbol("press.rs", &["press", "dot", "r", "s"])]
    #[case::letters_before_a_symbol("QA2-step", &["Q", "A", "two", "dash", "step"])]
    #[case::letters_opening_a_longer_word("QA2-step", &["Q", "A2-step"])]
    #[case::a_digit_inside("i18n", &["i", "eighteen", "n"])]
    #[case::decimal_parts("v1.5.12", &["v", "one", "point", "five", "point", "twelve"])]
    #[case::decimal_with_joined_parts("v1.5", &["v", "1point5"])]
    #[case::pause_after_a_decimal("2.5-inch", &["2.5.", "hyphen", "inch"])]
    #[case::a_name_of_two_words("src/main", &["src", "forward", "slash", "main"])]
    #[case::marks_around_it("(2-step),", &["two", "dash", "step"])]
    #[case::a_final_sigma("ΑΣ", &["Α", "Σ"])]
    fn a_word_is_said_in_the_words_that_spell_it_out(#[case] word: &str, #[case] run: &[&str]) {
        let followed: Vec<&str> = run.iter().copied().chain(["next"]).collect();

        assert_eq!(
            SpokenParts::of(word).said_in(&parts(&followed)),
            Some(run.len())
        );
    }

    #[rstest]
    #[case::a_symbol_the_word_lacks("src", &["src", "forward", "slash"])]
    #[case::a_closing_dot_named("end.", &["end.", "Dot"])]
    #[case::a_digit_named("1", &["one", "more"])]
    fn a_word_said_whole_takes_no_word_after_it(#[case] word: &str, #[case] run: &[&str]) {
        assert_eq!(SpokenParts::of(word).said_in(&parts(run)), Some(1));
    }

    #[rstest]
    #[case::words_run_together("cannot", &["can", "not"])]
    #[case::a_symbol_never_said("e-mail", &["e", "mail"])]
    #[case::point_after_letters("press.rs", &["press", "point", "rs"])]
    #[case::point_before_letters("v1.rs", &["v", "one", "point", "rs"])]
    #[case::a_sentence_end_inside("B2", &["B.", "Two"])]
    #[case::question_after_a_decimal("2.5-inch", &["2.5?", "hyphen", "inch"])]
    #[case::a_symbol_with_no_name("C++17", &["C", "seventeen"])]
    #[case::another_symbol_with_no_name("C17", &["C#", "seventeen"])]
    #[case::letters_in_pairs("TLDR", &["TL", "DR"])]
    #[case::digits_one_by_one("12", &["one", "two"])]
    #[case::too_few_words("2-step", &["two", "dash"])]
    #[case::a_word_of_marks("TLDR", &["T", "...", "L", "D", "R"])]
    fn a_word_is_not_said_in_other_words(#[case] word: &str, #[case] run: &[&str]) {
        assert_eq!(SpokenParts::of(word).said_in(&parts(run)), None);
    }

    #[test]
    fn a_suffix_requires_a_whole_spoken_part() {
        let ends = |word, last| SpokenParts::of(word).ends_in(&SpokenParts::of(last));
        assert!(!ends("15", "five"));
        assert!(!ends("ABC-456", "six"));
        assert!(ends("ABC-6", "six"));
        assert!(ends("check-in", "in"));
        assert!(!ends("train", "in"));
    }

    #[test]
    fn a_spoken_decimal_leaves_the_original_suffix_after_the_last_part() {
        let word = SpokenParts::of("(İ1.5.RS),");
        assert_eq!(
            word.rest_after(&parts(&["İ", "one", "point"])),
            Some("5.RS),")
        );
        assert_eq!(word.rest_after(&parts(&["İ", "1point5"])), Some(".RS),"));
    }

    #[rstest]
    #[case::unchanged("1point5", false)]
    #[case::revised("1point6", true)]
    fn a_decimal_can_cross_word_boundaries_in_either_direction(
        #[case] number: &str,
        #[case] revised: bool,
    ) {
        let written = parts(&["v1", ".5", "then"]);
        let spoken = parts(&["v", number, "now"]);
        for (a, b) in [(&written, &spoken), (&spoken, &written)] {
            assert_eq!(SpokenParts::regrouped_name(a, b), Some((2, 2, revised)));
        }
    }

    #[rstest]
    #[case::after_letters("v.5", &["v", "point", "six"])]
    #[case::before_letters("v1.rs", &["v", "one", "point", "six"])]
    #[case::new_word("v1.5", &["v", "one", "point", "now"])]
    #[case::new_sentence("v1.5", &["v", "one", "point.", "six"])]
    fn point_does_not_join_unrelated_words(#[case] name: &str, #[case] words: &[&str]) {
        let written = parts(&[name]);
        let spoken = parts(words);
        for (a, b) in [(&written, &spoken), (&spoken, &written)] {
            assert_eq!(SpokenParts::regrouped_name(a, b), None);
        }
    }

    #[rstest]
    #[case::digit_and_word("1", "one", true)]
    #[case::decimal_point_name("1.5", "1point5", true)]
    #[case::empty_left("C++17", "C++17", false)]
    #[case::empty_right("hello", "...", false)]
    #[case::different_words("hello", "world", false)]
    fn said_by_checks_single_word_parts(
        #[case] left: &str,
        #[case] right: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(
            SpokenParts::of(left).said_by(&SpokenParts::of(right)),
            expected
        );
    }
}
