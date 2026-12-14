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
    ends_sentence: bool,
}

struct Part {
    /// In lowercase.
    text: String,
    /// Where the part ends in the written word, in bytes.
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

    /// The part a run of letters or digits says: "one" → `1`, "dash" →
    /// `-`. The run ends at byte `end` of the written word.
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
}

impl Part {
    /// The parts `said` is said in, where `said` opens at byte `start` of
    /// the written word. None when it holds a character that is neither a
    /// letter, a digit, nor a spoken symbol.
    fn split(said: &str, start: usize) -> Vec<Self> {
        let mut parts = Vec::new();
        let mut run = String::new();
        for (at, character) in said.char_indices() {
            let symbol = symbol_words::is_symbol(character);
            if !symbol && !character.is_alphanumeric() {
                return Vec::new();
            }
            let other_kind = run
                .chars()
                .next_back()
                .is_some_and(|last| last.is_numeric() != character.is_numeric());
            if symbol || other_kind {
                parts.extend(Self::named(&std::mem::take(&mut run), start + at));
            }
            if symbol {
                parts.push(Self {
                    text: character.to_string(),
                    end: start + at + character.len_utf8(),
                });
            } else {
                run.push(character);
            }
        }
        parts.extend(Self::named(&run, start + said.len()));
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
            ends_sentence: ends_sentence(word),
        }
    }

    /// How many of `words`, from the first, say this word: three for
    /// `2-step` before "two", "dash", "step". `None` when none do, or when
    /// a sentence ends inside the run.
    ///
    /// Letters said one by one spell a part made of letters, in either
    /// case. A recognizer writes them as "R S" or "r s", and both say `rs`.
    pub(in crate::transcription) fn said_in(&self, words: &[Self]) -> Option<usize> {
        let mut unsaid = self.unsaid();
        let mut count = 0;
        while count < words.len() {
            if count > 0 && words[count - 1].ends_sentence {
                return None;
            }
            count += unsaid.say_next(&words[count..])?;
            if unsaid.is_done() {
                return Some(count);
            }
        }
        None
    }

    /// What this word writes past the parts `words` say, all of them, from
    /// its first: `.toml` of `cargo.toml` after "cargo", `toml` after
    /// "cargo", "dot". `None` when they don't, or say all of it, or end
    /// inside a part.
    pub(in crate::transcription) fn rest_after(&self, words: &[Self]) -> Option<&str> {
        let mut unsaid = self.unsaid();
        let mut count = 0;
        while count < words.len() {
            if count > 0 && words[count - 1].ends_sentence {
                return None;
            }
            count += unsaid.say_next(&words[count..])?;
        }
        let left = unsaid.parts.as_slice().len();
        if !unsaid.spelling.is_empty() || left == 0 {
            return None;
        }
        let said = self.parts.len() - left;
        Some(&self.word[self.parts[said.checked_sub(1)?].end..])
    }

    fn unsaid(&self) -> Unsaid<'_> {
        Unsaid {
            parts: self.parts.iter(),
            spelling: "",
        }
    }
}

/// The parts of a word that the words so far have not said.
struct Unsaid<'a> {
    parts: std::slice::Iter<'a, Part>,
    /// What is left of a part that letters are spelling.
    spelling: &'a str,
}

impl<'a> Unsaid<'a> {
    fn is_done(&self) -> bool {
        self.spelling.is_empty() && self.parts.as_slice().is_empty()
    }

    /// Says the parts the first of `words` says, or the first few when
    /// they name a symbol together. Returns how many words it took.
    fn say_next(&mut self, words: &[SpokenParts]) -> Option<usize> {
        if let Some(name) = self.symbol_name(words) {
            self.say_symbols(name.typed)?;
            return Some(name.word_count);
        }
        self.say_word(words.first()?)?;
        Some(1)
    }

    /// The name `words` open with for the symbols said next, when it takes
    /// several words, as "forward slash" does.
    fn symbol_name(&self, words: &[SpokenParts]) -> Option<symbol_words::SymbolName> {
        let symbols_next = self.spelling.is_empty()
            && self
                .parts
                .as_slice()
                .first()
                .is_some_and(|next| next.text.chars().all(symbol_words::is_symbol));
        if !symbols_next {
            return None;
        }
        symbol_words::leading_name(words.iter().map(|word| word.word.as_str()))
            .filter(|name| name.word_count > 1)
    }

    fn say_symbols(&mut self, typed: &str) -> Option<()> {
        for symbol in typed.chars() {
            self.parts.next().filter(|part| part.is_symbol(symbol))?;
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
        self.spelling = if !self.spelling.is_empty() {
            self.spelling
                .strip_prefix(part.text.as_str())
                .filter(|_| part.is_one_letter())?
        } else {
            let whole: &'a Part = self.parts.next()?;
            if whole.text == part.text {
                ""
            } else {
                whole
                    .text
                    .strip_prefix(part.text.as_str())
                    .filter(|_| part.is_one_letter())?
            }
        };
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
    #[case::a_sentence_end_inside("B2", &["B.", "Two"])]
    #[case::a_symbol_with_no_name("C++17", &["C", "seventeen"])]
    #[case::another_symbol_with_no_name("C17", &["C#", "seventeen"])]
    #[case::letters_in_pairs("TLDR", &["TL", "DR"])]
    #[case::digits_one_by_one("12", &["one", "two"])]
    #[case::too_few_words("2-step", &["two", "dash"])]
    #[case::a_word_of_marks("TLDR", &["T", "...", "L", "D", "R"])]
    fn a_word_is_not_said_in_other_words(#[case] word: &str, #[case] run: &[&str]) {
        assert_eq!(SpokenParts::of(word).said_in(&parts(run)), None);
    }
}
