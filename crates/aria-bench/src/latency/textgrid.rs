//! Word times from a Montreal Forced Aligner TextGrid.
//!
//! MFA writes one long-format TextGrid per recording. Its `words` tier holds
//! one interval per transcript word, with empty intervals for silence. This
//! reads that tier and checks it against the transcript the aligner was given,
//! so a word the aligner dropped or split never shifts later words' times.

use std::ops::Range;

use aria_kit::audio::CANONICAL_SAMPLE_RATE;

use super::edits::words;

/// Labels MFA writes for a transcript word it aligned without knowing it.
const UNKNOWN: &[&str] = &["<unk>", "spn"];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TextGridError {
    #[error("it has no `words` tier")]
    NoWordsTier,
    #[error("interval {interval} of the `words` tier is malformed")]
    Malformed { interval: usize },
    #[error("the aligner placed {aligned} words but the transcript has {expected}")]
    WordCount { expected: usize, aligned: usize },
    #[error("the aligner placed {aligned:?} where the transcript has {expected:?}")]
    WordDiffers { expected: String, aligned: String },
}

/// Each transcript word of `spoken` with its sample range on the canonical
/// 16 kHz timeline.
pub fn word_samples(
    textgrid: &str,
    spoken: &str,
) -> Result<Vec<(String, Range<u64>)>, TextGridError> {
    let aligned = words_tier(textgrid)?;
    let expected = words(spoken);
    if aligned.len() != expected.len() {
        return Err(TextGridError::WordCount {
            expected: expected.len(),
            aligned: aligned.len(),
        });
    }
    expected
        .into_iter()
        .zip(aligned)
        .map(|(word, (label, seconds))| {
            if !label.eq_ignore_ascii_case(&word) && !UNKNOWN.contains(&label.as_str()) {
                return Err(TextGridError::WordDiffers {
                    expected: word,
                    aligned: label,
                });
            }
            Ok((word, sample(seconds.start)..sample(seconds.end)))
        })
        .collect()
}

fn sample(seconds: f64) -> u64 {
    (seconds * f64::from(CANONICAL_SAMPLE_RATE)).round() as u64
}

/// The labelled intervals of the `words` tier, in order.
fn words_tier(textgrid: &str) -> Result<Vec<(String, Range<f64>)>, TextGridError> {
    let mut lines = textgrid.lines().map(str::trim);
    lines
        .by_ref()
        .find(|line| *line == r#"name = "words""#)
        .ok_or(TextGridError::NoWordsTier)?;
    let mut intervals = Vec::new();
    let mut index = 0;
    while let Some(line) = lines.next() {
        if line.starts_with("item [") {
            break;
        }
        if !line.starts_with("intervals [") {
            continue;
        }
        let malformed = TextGridError::Malformed { interval: index };
        let mut field = |name: &str| {
            lines
                .next()
                .and_then(|line| line.strip_prefix(name))
                .and_then(|rest| rest.strip_prefix(" = "))
                .ok_or_else(|| malformed.clone())
        };
        let start: f64 = field("xmin")?.parse().map_err(|_| malformed.clone())?;
        let end: f64 = field("xmax")?.parse().map_err(|_| malformed.clone())?;
        let text = field("text")?
            .strip_prefix('"')
            .and_then(|text| text.strip_suffix('"'))
            .ok_or_else(|| malformed.clone())?;
        if !(0.0..end).contains(&start) {
            return Err(malformed);
        }
        if !text.trim().is_empty() {
            intervals.push((text.to_owned(), start..end));
        }
        index += 1;
    }
    Ok(intervals)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXTGRID: &str = r#"File type = "ooTextFile"
Object class = "TextGrid"

xmin = 0
xmax = 1.2
tiers? <exists>
size = 2
item []:
    item [1]:
        class = "IntervalTier"
        name = "words"
        xmin = 0
        xmax = 1.2
        intervals: size = 4
        intervals [1]:
            xmin = 0
            xmax = 0.1
            text = ""
        intervals [2]:
            xmin = 0.1
            xmax = 0.42
            text = "hello"
        intervals [3]:
            xmin = 0.42
            xmax = 0.9
            text = "<unk>"
        intervals [4]:
            xmin = 0.9
            xmax = 1.2
            text = ""
    item [2]:
        class = "IntervalTier"
        name = "phones"
        xmin = 0
        xmax = 1.2
        intervals: size = 1
        intervals [1]:
            xmin = 0
            xmax = 1.2
            text = "HH"
"#;

    #[test]
    fn each_transcript_word_gets_its_interval_in_samples() {
        assert_eq!(
            word_samples(TEXTGRID, "Hello, Zyxwv!"),
            Ok(vec![
                ("Hello".to_owned(), 1_600..6_720),
                ("Zyxwv".to_owned(), 6_720..14_400),
            ])
        );
    }

    #[test]
    fn a_tier_that_disagrees_with_the_transcript_is_refused() {
        assert_eq!(
            word_samples(TEXTGRID, "hello"),
            Err(TextGridError::WordCount {
                expected: 1,
                aligned: 2
            })
        );
        assert_eq!(
            word_samples(TEXTGRID, "goodbye there"),
            Err(TextGridError::WordDiffers {
                expected: "goodbye".to_owned(),
                aligned: "hello".to_owned()
            })
        );
        assert_eq!(
            word_samples(&TEXTGRID.replace("\"words\"", "\"other\""), "hello there"),
            Err(TextGridError::NoWordsTier)
        );
        assert_eq!(
            word_samples(
                &TEXTGRID.replace("xmax = 0.42", "xmax = soon"),
                "hello there"
            ),
            Err(TextGridError::Malformed { interval: 1 })
        );
    }
}
