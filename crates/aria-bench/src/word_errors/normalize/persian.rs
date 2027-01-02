//! Persian text normalization for scoring.
//!
//! Persian writers and models agree on the words far more often than on how to
//! write them. This folds the choices that change no word: Arabic letter and
//! digit forms, vowel marks, punctuation, and numbers in digits or words.
//!
//! Spacing stays a word boundary. A zero-width non-joiner sits inside a word,
//! so it is dropped, and the scorer's compound rule matches «می‌روم» with
//! «می روم» as it matches "website" with "web site".

use std::sync::LazyLock;

use regex::Regex;

use super::pattern;

/// Annotations such as {نامفهوم} name sounds nobody said.
static ANNOTATIONS: LazyLock<Regex> = LazyLock::new(|| pattern(r"[{\[<][^}\]>]*[}\]>]"));

/// Reduces text to the words a transcript and its reference can be compared on.
pub(super) fn words(text: &str) -> Vec<String> {
    let text = ANNOTATIONS.replace_all(text, " ");
    let mut folded = String::with_capacity(text.len());
    let mut previous = ' ';
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            // A separator between digits belongs to the number.
            ',' | '،' | '٬' | '\'' | '.' | '٫' | '/'
                if digit(previous).is_some()
                    && characters.peek().is_some_and(|&next| digit(next).is_some()) =>
            {
                if matches!(character, '.' | '٫' | '/') {
                    folded.push('.');
                }
            }
            _ => push_folded(&mut folded, character),
        }
        previous = character;
    }
    numbers(folded.split_whitespace())
}

fn push_folded(folded: &mut String, character: char) {
    let character = match character {
        'ي' | 'ى' | 'ئ' => 'ی',
        'ك' => 'ک',
        'ة' | 'ۀ' | 'ە' => 'ه',
        'أ' | 'إ' | 'ٱ' => 'ا',
        'ؤ' => 'و',
        other => other,
    };
    // A digit and a letter written together are two words: ۲۰متر or متر۲۰.
    let parts_from = |last: char| match digit(character) {
        Some(_) => last.is_alphabetic(),
        None => character.is_alphabetic() && last.is_ascii_digit(),
    };
    if folded.ends_with(parts_from) {
        folded.push(' ');
    }
    if let Some(digit) = digit(character) {
        folded.push(char::from(b'0' + digit));
        return;
    }
    match character {
        // Joiners, the stretching kashida, a lone hamza, and vowel marks.
        '\u{200b}'..='\u{200f}'
        | '\u{feff}'
        | '\u{ad}'
        | 'ـ'
        | 'ء'
        | '\u{610}'..='\u{61a}'
        | '\u{64b}'..='\u{65f}'
        | '\u{670}'
        | '\u{300}'..='\u{36f}' => {}
        '%' | '٪' => folded.push_str(" درصد "),
        _ if character.is_alphabetic() => folded.extend(character.to_lowercase()),
        _ => folded.push(' '),
    }
}

fn digit(character: char) -> Option<u8> {
    let zero = match character {
        '0'..='9' => '0',
        '۰'..='۹' => '۰',
        '٠'..='٩' => '٠',
        _ => return None,
    };
    u8::try_from(u32::from(character) - u32::from(zero)).ok()
}

/// A single number can span several words, as in «هزار و سیصد» (1300).
fn numbers<'a>(words: impl Iterator<Item = &'a str>) -> Vec<String> {
    let words: Vec<&str> = words.collect();
    let mut out = Vec::with_capacity(words.len());
    let mut at = 0;
    while at < words.len() {
        let (value, used) = number(&words[at..]);
        if used == 0 {
            out.push(words[at].to_owned());
            at += 1;
        } else {
            out.push(value.to_string());
            at += used;
        }
    }
    out
}

/// The number the words open with, and how many words it takes. Parts join
/// with «و» and only get smaller, so «دو و سه» stays two numbers.
fn number(words: &[&str]) -> (u64, usize) {
    let (mut total, mut group, mut used) = (0_u64, 0_u64, 0);
    let (mut scale_limit, mut part_limit) = (u64::MAX, u64::MAX);
    let mut spelled = false;
    loop {
        let joined = used > 0 && words.get(used) == Some(&"و");
        let next = used + usize::from(joined);
        let Some(&word) = words.get(next) else { break };
        // «هزار» multiplies what stands right before it.
        if let Some(scale) = scale(word).filter(|scale| *scale < scale_limit) {
            if joined && group > 0 {
                break;
            }
            total += group.max(1) * scale;
            (group, scale_limit, part_limit) = (0, scale, u64::MAX);
            (used, spelled) = (next + 1, true);
            continue;
        }
        // Alone, «نه» says "no" far more often than nine.
        if word == "نه" && !joined {
            break;
        }
        let part = match cardinal(word) {
            Some(part) => {
                spelled = true;
                part
            }
            None => match word.parse::<u64>() {
                Ok(part) if part < 1_000 && (used == 0 || joined) => part,
                _ => break,
            },
        };
        if used > 0 && !joined || part >= part_limit {
            break;
        }
        group += part;
        part_limit = match part {
            100.. => 100,
            20.. => 10,
            _ => 0,
        };
        used = next + 1;
    }
    if spelled {
        (total + group, used)
    } else {
        (0, 0)
    }
}

fn scale(word: &str) -> Option<u64> {
    Some(match word {
        "هزار" => 1_000,
        "میلیون" | "ملیون" => 1_000_000,
        "میلیارد" | "ملیارد" => 1_000_000_000,
        _ => return None,
    })
}

fn cardinal(word: &str) -> Option<u64> {
    Some(match word {
        "صفر" => 0,
        "یک" | "یه" => 1,
        "دو" => 2,
        "سه" => 3,
        "چهار" | "چار" => 4,
        "پنج" => 5,
        "شش" | "شیش" => 6,
        "هفت" => 7,
        "هشت" => 8,
        "نه" => 9,
        "ده" => 10,
        "یازده" => 11,
        "دوازده" => 12,
        "سیزده" => 13,
        "چهارده" => 14,
        "پانزده" | "پونزده" => 15,
        "شانزده" | "شونزده" => 16,
        "هفده" | "هیفده" => 17,
        "هجده" | "هیجده" => 18,
        "نوزده" => 19,
        "بیست" => 20,
        "سی" => 30,
        "چهل" => 40,
        "پنجاه" => 50,
        "شصت" => 60,
        "هفتاد" => 70,
        "هشتاد" => 80,
        "نود" => 90,
        "صد" | "یکصد" => 100,
        "دویست" => 200,
        "سیصد" => 300,
        "چهارصد" => 400,
        "پانصد" | "پونصد" => 500,
        "ششصد" | "شیشصد" => 600,
        "هفتصد" => 700,
        "هشتصد" => 800,
        "نهصد" => 900,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use crate::word_errors::words_in;

    #[test]
    fn letter_forms_marks_and_punctuation_change_no_word() {
        assert_eq!(
            words_in("fa", "كتابِ عليّ، خوب؟"),
            words_in("fa", "کتاب علی خوب")
        );
        assert_eq!(words_in("fa", "«می\u{200c}روم»"), ["میروم"]);
    }

    #[test]
    fn numbers_read_the_same_in_digits_and_in_words() {
        for (written, spoken) in [
            ("۱۷۸۹", "هزار و هفتصد و هشتاد و نه"),
            ("۱۹،۵۰۰", "نوزده هزار و پانصد"),
            ("2,300,000", "دو میلیون و سیصد هزار"),
            ("۴۰۰۰", "۴ هزار"),
            ("۲۵٪", "بیست و پنج درصد"),
            ("۱۱۱", "صد و یازده"),
            ("۳۱", "سی و یک"),
        ] {
            assert_eq!(words_in("fa", written), words_in("fa", spoken), "{written}");
        }
    }

    #[test]
    fn numbers_units_and_words_around_annotations_stay_separate() {
        let cases: &[(&str, &[&str])] = &[
            ("دو و سه", &["2", "و", "3"]),
            ("بیست و یازده", &["20", "و", "11"]),
            ("بیست و ۱۰", &["20", "و", "10"]),
            ("دو و صفر", &["2", "و", "0"]),
            ("دو سه نفر", &["2", "3", "نفر"]),
            ("ساعت ۲ و ۳", &["ساعت", "2", "و", "3"]),
            ("نه نمیام", &["نه", "نمیام"]),
            ("خب {نامفهوم} بعد", &["خب", "بعد"]),
            ("خب [ بعد", &["خب", "بعد"]),
            ("۲۰كيلو", &["20", "کیلو"]),
        ];
        for &(text, expected) in cases {
            assert_eq!(words_in("fa-IR", text), expected, "{text}");
        }
    }

    #[test]
    fn decimals_stay_whole_even_when_the_unit_touches_the_number() {
        for text in ["۲.۴ متر.", "۲٫۴متر"] {
            assert_eq!(words_in("fa", text), ["2.4", "متر"], "{text}");
        }
    }
}
