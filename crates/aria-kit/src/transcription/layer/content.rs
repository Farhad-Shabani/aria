//! How much a run of written words says, to tell a changed reading from one
//! that leaves something out.

use super::number_words::NumberWord;
use super::spoken_parts::CLOSE_MARKS;
use super::symbol_words::named_by;

#[derive(Debug, Default)]
pub(in crate::transcription) struct Content {
    digits: usize,
    letters: usize,
    /// Points, percent signs and the like, but no dash, comma, colon or dollar
    /// sign: a reading often adds or drops those.
    marks: usize,
}

impl Content {
    pub(in crate::transcription) fn of<'a>(words: impl IntoIterator<Item = &'a str>) -> Self {
        let mut content = Self::default();
        // The zeros of a "hundred" or a "thousand", which what follows fills.
        let mut zeros = 0;
        let mut after_tens = false;
        for word in words {
            let word = word.trim_end_matches(|c| c == '.' || CLOSE_MARKS.contains(&c));
            let word = word.to_lowercase();
            let number = NumberWord::parse(&word);
            let is_written = !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_digit());
            let digits = match number {
                Some(NumberWord::Digit(_)) => usize::from(!after_tens),
                Some(NumberWord::Teen(_) | NumberWord::Tens(_) | NumberWord::Hundred) => 2,
                Some(NumberWord::Scale(scale)) => scale.value.ilog10() as usize,
                None if is_written => word.len(),
                None if word == "and" && zeros > 0 => 0,
                None => {
                    zeros = 0;
                    match named_by(&word) {
                        Some(symbol) => content.add(symbol),
                        None => word.chars().for_each(|character| content.add(character)),
                    }
                    0
                }
            };
            after_tens = matches!(number, Some(NumberWord::Tens(_)));
            if digits > zeros {
                content.digits += digits;
                if matches!(number, Some(NumberWord::Hundred | NumberWord::Scale(_))) {
                    zeros += digits;
                }
            }
        }
        content
    }

    /// Whether this says at least as much as `other`. More digits can stand for
    /// letters, since a number cut short is often heard as a letter.
    pub(in crate::transcription) fn holds(&self, other: &Self) -> bool {
        self.digits >= other.digits
            && self.digits + self.letters >= other.digits + other.letters
            && self.marks >= other.marks
    }

    fn add(&mut self, character: char) {
        match character {
            '-' | ',' | ':' | '$' => {}
            c if c.is_numeric() => self.digits += 1,
            c if c.is_alphabetic() => self.letters += 1,
            _ => self.marks += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::number_still_being_spoken(&["630553."], &["630-555-0124"], true)]
    #[case::digit_changed(&["491"], &["451"], true)]
    #[case::same_code_in_pieces(&["K-I-R-A-B-E-X"], &["K-I-R-A.", "B-E-X"], true)]
    #[case::same_code_as_spoken(&["ART-305."], &["ART", "dash", "three", "zero", "five"], true)]
    #[case::number_in_words(&["26"], &["twenty", "six"], true)]
    #[case::number_cut_to_a_letter(&["CPT-o."], &["CPT", "dash", "99213."], true)]
    #[case::place_missing(&["1205"], &["two", "hundred", "and", "five"], false)]
    #[case::scale_of_a_hundred(&["2", "hundred", "thousand"], &["200"], false)]
    #[case::written_place_missing(&["1205"], &["two", "hundred", "5"], false)]
    #[case::every_place_said(&["1205"], &["one", "thousand", "two", "hundred", "and", "five"], true)]
    #[case::digit_missing(&["678"], &["six", "eight"], false)]
    #[case::scale_missing(&["200", "thousand"], &["250"], false)]
    #[case::grouped_scale_missing(&["200,000"], &["two", "hundred"], false)]
    #[case::point_missing(&["2.5"], &["25ms"], false)]
    #[case::percent_missing(&["49%"], &["four", "nine"], false)]
    #[case::letter_missing(&["ABC"], &["A", "C"], false)]
    #[case::unit_for_a_digit(&["25"], &["2ms"], false)]
    fn a_reading_that_says_as_much_leaves_nothing_out(
        #[case] heard: &[&str],
        #[case] typed: &[&str],
        #[case] holds: bool,
    ) {
        let of = |words: &[&str]| Content::of(words.iter().copied());
        assert_eq!(of(typed).holds(&of(heard)), holds);
    }
}
