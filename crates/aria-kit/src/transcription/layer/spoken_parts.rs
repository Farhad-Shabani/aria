use super::super::sentences::ends_sentence;
use super::{is_capital, number_words, symbol_words};

pub(super) const OPEN_MARKS: [char; 8] = ['"', '\'', '(', '[', '{', '“', '‘', '«'];
pub(super) const CLOSE_MARKS: [char; 16] = [
    ',', ';', ':', '!', '?', '"', '\'', ')', ']', '}', '”', '’', '،', '؛', '؟', '»',
];
/// Persian writes it between the parts of one word, as in «می‌روم». Nobody
/// says it, and a recognizer may write a space there instead.
pub(in crate::transcription) const ZERO_WIDTH_NON_JOINER: char = '\u{200c}';

/// A written word cut into the parts a speaker says: `QA2-step` is "qa",
/// "2", "-", "step". A number word up to twenty is its digits and a
/// symbol's name is its symbol, so "one" is `1` and "dash" is `-`.
///
/// Ordinary words never split into parts: "cannot" is one. Only
/// [`Self::joined_from`] matches it with "can" and "not". After
/// trimming punctuation, a symbol without a spoken name rules out the word.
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

    fn is_joiner(&self) -> bool {
        self.text.chars().all(symbol_words::is_symbol)
    }

    fn says(&self, parts: &[Self], at: usize) -> bool {
        let target = parts[at].text.as_str();
        self.text == target
            || at > 0
                && at + 1 < parts.len()
                && symbol_words::same_decimal_point(
                    target,
                    &self.text,
                    &parts[at - 1].text,
                    &parts[at + 1].text,
                )
    }

    fn named(run: &str, end: usize) -> Option<Self> {
        if run.is_empty() {
            return None;
        }
        // Letter by letter, so a final sigma matches a sigma said alone.
        let mut text: String = run.chars().flat_map(char::to_lowercase).collect();
        if let Some(value) = number_words::value_up_to_twenty(&text) {
            text = value.to_string();
        } else if let Some(symbol) = symbol_words::named_by(&text) {
            text.clear();
            text.push(symbol);
        }
        Some(Self { text, end })
    }

    fn split(word: &str) -> Vec<Self> {
        let opened = word.trim_start_matches(OPEN_MARKS);
        let start = word.len() - opened.len();
        let said = opened.trim_end_matches(|c| c == '.' || CLOSE_MARKS.contains(&c));
        let mut parts = Vec::new();
        let mut from = 0;
        for (at, character) in said.char_indices() {
            if character == ZERO_WIDTH_NON_JOINER {
                let end = at + character.len_utf8();
                parts.extend(Self::named(&said[from..at], start + end));
                from = end;
                continue;
            }
            let symbol = !character.is_alphanumeric();
            if symbol && !symbol_words::has_spoken_name(character) {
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
        Self {
            parts: Part::split(word),
            word: word.to_owned(),
            blocks_join: ends_sentence(word),
        }
    }

    /// How many of `words`, two or more, this word joins without a gap, as
    /// `mymail.example.com` does "my" and `mail.example.com`.
    pub(in crate::transcription) fn joined_from(&self, words: &[Self]) -> Option<usize> {
        let mut whole = self.texts().flat_map(str::chars).peekable();
        for (at, word) in words.iter().enumerate() {
            if word.parts.is_empty() {
                return None;
            }
            for character in word.texts().flat_map(str::chars) {
                if whole.next() != Some(character) {
                    return None;
                }
            }
            if whole.peek().is_none() {
                return (at > 0).then_some(at + 1);
            }
        }
        None
    }

    /// How many of `words`, from the first, spell the end of this word, as "one"
    /// and "zero" do for `HD-4410`. Several runs can, as "five" and "five five" do
    /// for `1555`: then the longest within the first `sure` words, or else the
    /// shortest.
    pub(in crate::transcription) fn end_said_in(&self, words: &[Self], sure: usize) -> usize {
        let whole: String = self.texts().collect();
        let mut said = String::new();
        let mut count = 0;
        for (at, word) in words.iter().enumerate() {
            said.extend(word.texts());
            if word.parts.is_empty() || said.len() > whole.len() {
                break;
            }
            if whole.ends_with(&said) && (count == 0 || at < sure) {
                count = at + 1;
            }
        }
        count
    }

    pub(super) fn texts(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().map(|part| part.text.as_str())
    }

    /// Whether `word` alone says this word, as "one" says `1` or "1point5" says `1.5`.
    pub(in crate::transcription) fn said_by(&self, word: &Self) -> bool {
        if self.parts.is_empty() || word.parts.is_empty() {
            return false;
        }
        if self.parts.len() == 1 && word.parts.len() == 1 {
            return self.parts[0].text == word.parts[0].text;
        }
        self.match_prefix(std::slice::from_ref(word), false)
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

    pub(in crate::transcription) fn said_without_separators(&self, words: &[Self]) -> bool {
        let mut at = 0;
        for (index, word) in words.iter().enumerate() {
            if word.parts.is_empty() || index > 0 && words[index - 1].blocks_join {
                return false;
            }
            for (offset, part) in word.parts.iter().enumerate() {
                if at == self.parts.len() {
                    return false;
                }
                if !part.says(&self.parts, at) {
                    if offset != 0 || !self.separates_parts(at) || !part.says(&self.parts, at + 1) {
                        return false;
                    }
                    at += 1;
                }
                at += 1;
            }
        }
        at != 0 && at == self.parts.len()
    }

    fn separates_parts(&self, at: usize) -> bool {
        at > 0
            && at + 1 < self.parts.len()
            && self.parts[at].is_joiner()
            && self.parts[at - 1].text.starts_with(char::is_alphanumeric)
            && self.parts[at + 1].text.starts_with(char::is_alphanumeric)
    }

    /// How many of `words`, from the first, say this word: three for
    /// `2-step` before "two", "dash", "step". `None` when none do, or when
    /// a sentence ends inside the run.
    ///
    /// Letters said one by one spell a part made of letters, in either
    /// case. A recognizer writes them as "R S" or "r s", and both say `rs`.
    pub(in crate::transcription) fn said_in(&self, words: &[Self]) -> Option<usize> {
        self.initials_in(words, false).or_else(|| {
            let (count, matched) = self.match_prefix(words, false)?;
            (matched.len() == self.parts.len()).then_some(count)
        })
    }

    pub(in crate::transcription) fn said_in_window(
        &self,
        words: &[Self],
        shares_audio: impl FnOnce(usize) -> bool,
    ) -> Option<usize> {
        if let Some(count) = self.initials_in(words, true) {
            return shares_audio(count).then_some(count);
        }
        // A window-end period can fall inside a spelling. Only the whole
        // spelling on the same audio can contradict that sentence boundary.
        let (count, matched) = self.match_prefix(words, true)?;
        (matched.len() == self.parts.len()
            && (!words[..count - 1].iter().any(|word| word.blocks_join) || shares_audio(count)))
        .then_some(count)
    }

    fn interrupts_spelling(&self, allow_periods: bool) -> bool {
        self.blocks_join && !(allow_periods && self.word.ends_with('.'))
    }

    pub(in crate::transcription) fn is_dotted_initials(&self) -> bool {
        self.dotted_initials().is_some()
    }

    fn dotted_initials(&self) -> Option<impl Iterator<Item = &str>> {
        let name = self
            .word
            .trim_end_matches(CLOSE_MARKS)
            .strip_suffix('.')?
            .trim_start_matches(OPEN_MARKS);
        let letters = name.split('.');
        (name.contains('.') && letters.clone().all(is_capital)).then_some(letters)
    }

    fn initials_in(&self, words: &[Self], allow_periods: bool) -> Option<usize> {
        let mut count = 0_usize;
        for initial in self.dotted_initials()? {
            if count > 0 && words[count - 1].interrupts_spelling(allow_periods) {
                return None;
            }
            let [part] = words.get(count)?.parts.as_slice() else {
                return None;
            };
            if !part
                .text
                .chars()
                .eq(initial.chars().flat_map(char::to_lowercase))
            {
                return None;
            }
            count += 1;
        }
        Some(count)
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
        let (count, matched) = self.match_prefix(words, false)?;
        if count != words.len() || matched.len() == self.parts.len() {
            return None;
        }
        Some(&self.word[matched.last()?.end..])
    }

    // Fragments can locate a word in the audio but can't confirm missing parts.
    pub(in crate::transcription) fn fragments<'a>(
        &self,
        words: impl Iterator<Item = &'a str>,
    ) -> usize {
        let mut remaining = self.parts.iter().enumerate();
        let mut digits = "";
        let mut matched = 0;
        for text in words {
            let piece = Part::split(text);
            let [part] = piece.as_slice() else {
                break;
            };
            loop {
                // One reading can skip digits between words, never inside a word.
                if let Some((_, rest)) = digits.split_once(part.text.as_str()) {
                    digits = rest;
                    break;
                }
                let Some((at, next)) = remaining.next() else {
                    return matched;
                };
                digits = "";
                if part.says(&self.parts, at) {
                    break;
                }
                if next.text.bytes().all(|b| b.is_ascii_digit()) {
                    digits = &next.text;
                }
            }
            matched += 1;
        }
        matched
    }

    fn match_prefix(&self, words: &[Self], allow_periods: bool) -> Option<(usize, &[Part])> {
        let mut unsaid = Unsaid {
            parts: &self.parts,
            at: 0,
            spelling: "",
        };
        let mut count = 0;
        while count < words.len() {
            if count > 0 && words[count - 1].interrupts_spelling(allow_periods) {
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
        let symbols_next =
            self.spelling.is_empty() && self.parts.get(self.at).is_some_and(Part::is_joiner);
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
            if part.says(self.parts, at) {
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
    #[case::dotted_initials("A.B.C.", &["A", "B", "C,"])]
    #[case::wrapped_initials("(A.B.C.)", &["A", "B", "C"])]
    #[case::repeated_symbols("C++17", &["C", "plus", "plus", "seventeen"])]
    #[case::explicit_dots("A.B.C.", &["A", "dot", "B", "dot", "C"])]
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
    #[case::a_half_space("تقسیم\u{200c}کننده،", &["تقسیم", "کننده"])]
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
    #[case::no_final_period("(A.B)?", &["A", "B"])]
    #[case::not_initials("A.BC.", &["A", "B", "C"])]
    #[case::a_literal_dot("a.b.", &["a", "b"])]
    #[case::point_after_letters("press.rs", &["press", "point", "rs"])]
    #[case::point_before_letters("v1.rs", &["v", "one", "point", "rs"])]
    #[case::a_sentence_end_inside("B2", &["B.", "Two"])]
    #[case::one_missing_symbol("C++17", &["C", "plus", "seventeen"])]
    #[case::extra_symbol("C17", &["C#", "seventeen"])]
    #[case::letters_in_pairs("TLDR", &["TL", "DR"])]
    #[case::digits_one_by_one("12", &["one", "two"])]
    #[case::too_few_words("2-step", &["two", "dash"])]
    #[case::a_word_of_marks("TLDR", &["T", "...", "L", "D", "R"])]
    fn a_word_is_not_said_in_other_words(#[case] word: &str, #[case] run: &[&str]) {
        assert_eq!(SpokenParts::of(word).said_in(&parts(run)), None);
    }

    #[test]
    fn initials_cross_only_a_window_period_on_shared_audio() {
        let initials = SpokenParts::of("(U.S.)");
        let run = parts(&["U.", "S", "again"]);
        assert_eq!(initials.said_in(&run), None);
        assert_eq!(initials.said_in_window(&run, |count| count == 2), Some(2));
        assert_eq!(initials.said_in_window(&run, |_| false), None);
        assert_eq!(
            initials.said_in_window(&parts(&["U?", "S"]), |_| true),
            None
        );
        assert_eq!(
            initials.said_in_window(&parts(&["U", "S"]), |_| false),
            None
        );
    }

    #[rstest]
    #[case::decimal("2.5", &["two", "five"], true)]
    #[case::explicit_and_omitted("v10.5-beta", &["v10", "point", "five", "beta"], true)]
    #[case::missing_digit("2.51", &["two", "five"], false)]
    #[case::repeated_digit("2.5.5", &["two", "five"], false)]
    #[case::other_symbol("a+b", &["a", "b"], false)]
    #[case::leading_separator("/a/b", &["a", "b"], false)]
    #[case::repeated_separator("a//b", &["a", "b"], false)]
    #[case::inside_one_word("a-1", &["a1"], false)]
    #[case::sentence_break("a-b", &["a?", "b"], false)]
    #[case::extra_word("main.rs", &["main", "rs", "rs"], false)]
    #[case::unknown_part("main.rs", &["main", "...", "rs"], false)]
    fn only_internal_separators_can_be_omitted_between_whole_parts(
        #[case] written: &str,
        #[case] words: &[&str],
        #[case] expected: bool,
    ) {
        assert_eq!(
            SpokenParts::of(written).said_without_separators(&parts(words)),
            expected
        );
    }

    #[rstest]
    #[case::missing_decimal_point("2.5%", &["two", "five", "percent"], 3)]
    #[case::missing_whole("($10.50),", &["point", "50", "now"], 2)]
    #[case::wrong_symbol("#15", &["dollar", "15"], 0)]
    #[case::repeated_numbers("15.15", &["15", "fifteen", "15"], 2)]
    #[case::partial_digits("209", &["two", "nine"], 2)]
    #[case::reused_digit("15", &["one", "fifteen"], 1)]
    #[case::reused_whole("v15", &["v", "15", "five"], 2)]
    #[case::interrupted_number("v105", &["v", "15"], 1)]
    #[case::ordinary_word("file-name", &["file", "me"], 1)]
    fn fragments_consume_each_part_once_in_order(
        #[case] written: &str,
        #[case] words: &[&str],
        #[case] matched: usize,
    ) {
        assert_eq!(
            SpokenParts::of(written).fragments(words.iter().copied()),
            matched
        );
    }

    #[test]
    fn a_suffix_requires_a_whole_spoken_part() {
        let ends = |word, last| SpokenParts::of(word).ends_in(&SpokenParts::of(last));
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
        let halves = SpokenParts::of("می\u{200c}روم");
        assert_eq!(halves.rest_after(&parts(&["می"])), Some("روم"));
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
    #[case::empty_left("C@17", "C@17", false)]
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
