use std::time::Duration;

use aria_kit::audio::{canonical_duration, canonical_samples};
use aria_kit::transcription::{
    Hypothesis, TimedWord, TranscriptionError, WindowOpening, decode_after_silence, unspaced_script,
};

/// Parakeet leaves out whole phrases when its encoder attends across a longer
/// recording. Live decodes stay under this length. Cohere's bindings split at
/// a similar length, but a cancel would then wait for the whole recording.
const MAX_WINDOW_SAMPLES: usize = canonical_samples(Duration::from_secs(30)) as usize;
/// Parakeet names words in a second or two of room noise, but almost never in
/// ten seconds of it.
const MIN_WINDOW_SAMPLES: usize = canonical_samples(Duration::from_secs(10)) as usize;
const STEP_SAMPLES: usize = canonical_samples(Duration::from_millis(20)) as usize;
const QUIET_STEPS: usize = 10;
const ACTIVE_PAD_SAMPLES: usize = canonical_samples(Duration::from_millis(1500)) as usize;
const MERGE_GAP_SAMPLES: usize = canonical_samples(Duration::from_secs(2)) as usize;
const DEAD_ZONE_DYNAMIC_RANGE_DB: f32 = 14.0;
const MAX_DEAD_NOISE_DB: f32 = -38.0;
const ACTIVE_MARGIN_DB: f32 = 6.0;
const POWER_FLOOR: f32 = 1e-12;

pub(crate) fn recognize(
    samples: &[f32],
    opening: WindowOpening,
    mut decode: impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
) -> Result<Hypothesis, TranscriptionError> {
    let spans = active_spans(samples);
    if spans.len() == 1 && spans[0] == (0..samples.len()) && samples.len() <= MAX_WINDOW_SAMPLES {
        return decode(samples);
    }
    let mut text = String::new();
    let mut words: Vec<TimedWord> = Vec::new();
    let mut all_timed = true;
    let mut provisional_from = None;
    for span in spans {
        let mut from = span.start;
        while from < span.end {
            let rest = &samples[from..span.end];
            let silence = if from == 0 { 0 } else { opening.closing_pad() };
            let window = &rest[..window_length(rest, MAX_WINDOW_SAMPLES - silence)];
            let hypothesis = decode_after_silence(window, silence, &mut decode)?;
            if !hypothesis.as_str().is_empty() {
                let needs_space = spaced(&text, hypothesis.as_str());
                let merge_boundary = !text.is_empty()
                    && !needs_space
                    && !text.ends_with(char::is_whitespace)
                    && !hypothesis.as_str().starts_with(char::is_whitespace);
                let existing_words = text.split_whitespace().count();
                if provisional_from.is_none() {
                    provisional_from = hypothesis.provisional_from().map(|index| {
                        existing_words.saturating_sub(usize::from(merge_boundary)) + index
                    });
                }
                if hypothesis.words().is_empty() {
                    all_timed = false;
                }
                if needs_space {
                    text.push(' ');
                }
                text.push_str(hypothesis.as_str());
                let offset = canonical_duration(from as u64).as_secs_f32();
                let mut incoming = hypothesis.words().iter().map(|word| TimedWord {
                    start: word.start + offset,
                    end: word.end + offset,
                });
                if merge_boundary
                    && let (Some(prev), Some(first)) = (words.last_mut(), incoming.next())
                {
                    prev.end = prev.end.max(first.end);
                }
                words.extend(incoming);
            }
            from += window.len();
        }
    }
    let joined = if all_timed {
        Hypothesis::with_words(text, words)
    } else {
        Hypothesis::new(text)
    };
    Ok(match provisional_from {
        Some(index) => joined.with_provisional_from(index),
        None => joined,
    })
}

fn active_spans(samples: &[f32]) -> Vec<std::ops::Range<usize>> {
    let whole = || std::iter::once(0..samples.len()).collect();
    let min_trimmable = 2 * ACTIVE_PAD_SAMPLES + MERGE_GAP_SAMPLES;
    if samples.len() < min_trimmable {
        return whole();
    }
    let frames = samples.len() / STEP_SAMPLES;
    let frame_db: Vec<f32> = samples
        .chunks_exact(STEP_SAMPLES)
        .map(|step| {
            let power = step.iter().map(|&s| s * s).sum::<f32>() / STEP_SAMPLES as f32;
            10.0 * power.max(POWER_FLOOR).log10()
        })
        .collect();
    let mut scratch = frame_db.clone();
    let p15 = (frames * 15) / 100;
    let p95 = (frames * 95) / 100;
    let noise_db = *scratch.select_nth_unstable_by(p15, f32::total_cmp).1;
    let peak_db = *scratch[p15 + 1..]
        .select_nth_unstable_by(p95 - p15 - 1, f32::total_cmp)
        .1;
    if noise_db > MAX_DEAD_NOISE_DB || peak_db - noise_db < DEAD_ZONE_DYNAMIC_RANGE_DB {
        return whole();
    }
    let threshold = noise_db + ACTIVE_MARGIN_DB;
    let mut spans: Vec<std::ops::Range<usize>> = Vec::new();
    for (idx, &db) in frame_db.iter().enumerate() {
        if db <= threshold {
            continue;
        }
        let start = (idx * STEP_SAMPLES).saturating_sub(ACTIVE_PAD_SAMPLES);
        let end = ((idx + 1) * STEP_SAMPLES + ACTIVE_PAD_SAMPLES).min(samples.len());
        match spans.last_mut() {
            Some(prev) if start <= prev.end + MERGE_GAP_SAMPLES => {
                prev.end = prev.end.max(end);
            }
            _ => spans.push(start..end),
        }
    }
    if spans.is_empty() {
        return whole();
    }
    if spans[0].start < MERGE_GAP_SAMPLES {
        spans[0].start = 0;
    }
    if let Some(last) = spans.last_mut()
        && samples.len().saturating_sub(last.end) < MERGE_GAP_SAMPLES
    {
        last.end = samples.len();
    }
    spans
}

fn window_length(rest: &[f32], max: usize) -> usize {
    if rest.len() <= max {
        return rest.len();
    }
    let earliest = max / 2;
    let latest = max.min(rest.len() - MIN_WINDOW_SAMPLES);
    let energies: Vec<f32> = rest[earliest..latest]
        .chunks_exact(STEP_SAMPLES)
        .map(|step| step.iter().map(|sample| sample * sample).sum())
        .collect();
    let quietest = energies
        .windows(QUIET_STEPS)
        .map(|steps| steps.iter().sum::<f32>())
        .enumerate()
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
        .map_or(0, |(index, _)| index);
    earliest + (quietest + QUIET_STEPS / 2) * STEP_SAMPLES
}

fn spaced(before: &str, after: &str) -> bool {
    match (before.chars().next_back(), after.chars().next()) {
        (Some(last), Some(first)) => !unspaced_script(last) && !unspaced_script(first),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use aria_kit::audio::CANONICAL_SAMPLE_RATE;

    use super::*;

    const SECOND: usize = CANONICAL_SAMPLE_RATE as usize;

    fn recording(seconds: usize, pauses: &[usize]) -> Vec<f32> {
        let mut samples: Vec<f32> = (0..seconds * SECOND)
            .map(|at| if at % 2 == 0 { 0.3 } else { -0.3 })
            .collect();
        for pause in pauses {
            let center = pause * SECOND;
            samples[center - SECOND / 5..center + SECOND / 5].fill(0.001);
        }
        samples
    }

    fn word_at(text: &str, start: f32, end: f32) -> Hypothesis {
        Hypothesis::with_words(text, vec![TimedWord { start, end }])
    }

    #[test]
    fn a_long_recording_is_decoded_in_short_windows_that_meet_in_its_pauses() {
        let samples = recording(70, &[8, 21, 26, 47]);
        let mut windows = Vec::new();

        recognize(&samples, WindowOpening::Anywhere, |window| {
            windows.push(window.len());
            Ok(Hypothesis::new("word"))
        })
        .unwrap();

        assert_eq!(windows.iter().sum::<usize>(), samples.len());
        assert!(windows.iter().all(|&length| length <= MAX_WINDOW_SAMPLES));
        let mut cut = 0;
        for length in &windows[..windows.len() - 1] {
            cut += length;
            assert!(samples[cut].abs() < 0.01, "cut in speech at sample {cut}");
        }
    }

    #[test]
    fn a_window_after_a_cut_opens_on_silence_for_a_model_that_needs_it() {
        let samples = recording(70, &[20, 45]);
        let mut windows = Vec::new();

        recognize(
            &samples,
            WindowOpening::OnLeadIn {
                first_word_tolerance: Duration::ZERO,
            },
            |window| {
                let quiet = window.iter().take_while(|&&sample| sample == 0.0).count();
                windows.push((quiet >= SECOND, window.len() <= MAX_WINDOW_SAMPLES));
                Ok(Hypothesis::new("word"))
            },
        )
        .unwrap();

        assert_eq!(windows, [(false, true), (true, true), (true, true)]);
    }

    #[test]
    fn the_last_window_is_never_a_short_tail_of_noise() {
        let mut samples = recording(31, &[17, 29]);
        samples[29 * SECOND - 3_200..29 * SECOND + 3_200].fill(0.0);
        let mut windows = Vec::new();

        recognize(&samples, WindowOpening::Anywhere, |window| {
            windows.push(window.len());
            Ok(Hypothesis::new("word"))
        })
        .unwrap();

        assert_eq!(windows.len(), 2);
        assert!(windows[1] >= MIN_WINDOW_SAMPLES, "{windows:?}");
    }

    #[test]
    fn a_recording_that_fits_one_window_is_decoded_as_it_is() {
        let samples = recording(30, &[20]);
        let mut windows = Vec::new();

        recognize(&samples, WindowOpening::Anywhere, |window| {
            windows.push(window.len());
            Ok(Hypothesis::new("word"))
        })
        .unwrap();

        assert_eq!(windows, [samples.len()]);
    }

    #[test]
    fn joined_words_keep_their_place_in_the_recording() {
        let samples = recording(45, &[20]);
        let mut decodes = [
            word_at("first", 1.0, 2.0),
            word_at("second", 3.0, 4.0).with_provisional_from(0),
        ]
        .into_iter();

        let joined = recognize(&samples, WindowOpening::Anywhere, |_| {
            Ok(decodes.next().unwrap())
        })
        .unwrap();

        assert_eq!(joined.as_str(), "first second");
        let starts: Vec<f32> = joined.words().iter().map(|word| word.start).collect();
        assert_eq!(starts[0], 1.0);
        assert!(
            (starts[1] - 23.0).abs() < 0.2,
            "second starts at {starts:?}"
        );
        assert_eq!(joined.provisional_from(), Some(1));
    }

    #[test]
    fn a_silent_window_adds_nothing_and_an_untimed_one_leaves_the_whole_untimed() {
        let samples = recording(70, &[20, 42]);
        let mut silent = [
            word_at("first", 1.0, 2.0),
            Hypothesis::new(""),
            word_at("last", 1.0, 2.0),
        ]
        .into_iter();
        let mut untimed = [
            word_at("first", 1.0, 2.0),
            Hypothesis::new("untimed"),
            word_at("last", 1.0, 2.0),
        ]
        .into_iter();

        let silent = recognize(&samples, WindowOpening::Anywhere, |_| {
            Ok(silent.next().unwrap())
        })
        .unwrap();
        let untimed = recognize(&samples, WindowOpening::Anywhere, |_| {
            Ok(untimed.next().unwrap())
        })
        .unwrap();

        assert_eq!(silent.as_str(), "first last");
        assert_eq!(silent.words().len(), 2);
        assert_eq!(untimed.as_str(), "first untimed last");
        assert!(untimed.words().is_empty());
    }

    #[test]
    fn a_failed_window_fails_the_recording() {
        let samples = recording(45, &[20]);
        let mut decodes = 0;

        let outcome = recognize(&samples, WindowOpening::Anywhere, |_| {
            decodes += 1;
            Err(TranscriptionError::Cancelled)
        });

        assert!(matches!(outcome, Err(TranscriptionError::Cancelled)));
        assert_eq!(decodes, 1);
    }

    #[test]
    fn long_noise_gap_is_skipped_while_preserving_word_offsets() {
        let mut samples = vec![0.0016f32; 56 * SECOND];
        for sample in &mut samples[5 * SECOND..8 * SECOND] {
            *sample = 0.06;
        }
        for sample in &mut samples[48 * SECOND..51 * SECOND] {
            *sample = 0.06;
        }
        let mut window_lens = Vec::new();
        let mut decodes = [word_at("first", 1.5, 4.5), word_at("second", 1.5, 4.5)].into_iter();

        let joined = recognize(&samples, WindowOpening::Anywhere, |window| {
            window_lens.push(window.len());
            Ok(decodes.next().unwrap())
        })
        .unwrap();

        assert_eq!(joined.as_str(), "first second");
        assert_eq!(window_lens.len(), 2);
        assert!(
            window_lens.iter().all(|&len| len <= 8 * SECOND),
            "{window_lens:?}"
        );
        let starts: Vec<f32> = joined.words().iter().map(|w| w.start).collect();
        assert!((starts[0] - 5.0).abs() < 0.1, "{starts:?}");
        assert!((starts[1] - 48.0).abs() < 0.1, "{starts:?}");
    }

    #[test]
    fn dead_zone_trimming_preserves_soft_speech_and_loud_openings() {
        let mut soft_after_gap = vec![0.00025_f32; 16 * SECOND];
        soft_after_gap[0..3 * SECOND].fill(0.06);
        soft_after_gap[9 * SECOND..12 * SECOND].fill(0.006);
        let mut saw_soft = false;
        recognize(&soft_after_gap, WindowOpening::Anywhere, |window| {
            if window.iter().any(|&s| (s - 0.006).abs() < 1e-6) {
                saw_soft = true;
            }
            Ok(Hypothesis::new("word"))
        })
        .unwrap();
        assert!(saw_soft, "soft speech must remain inside decoded windows");

        let mut loud_opening = vec![0.056_f32; 8 * SECOND + (SECOND * 6) / 10];
        loud_opening[..(SECOND * 6) / 10].fill(0.316);
        let mut lens = Vec::new();
        recognize(&loud_opening, WindowOpening::Anywhere, |window| {
            lens.push(window.len());
            Ok(Hypothesis::new("word"))
        })
        .unwrap();
        assert_eq!(lens, [loud_opening.len()]);
    }

    #[test]
    fn unspaced_timed_windows_merge_boundary_word_timing_and_provisional_index() {
        let samples = recording(45, &[20]);
        let mut decodes = [
            word_at("今日は。", 1.0, 2.0),
            Hypothesis::with_words(
                "明日も です",
                vec![
                    TimedWord {
                        start: 0.5,
                        end: 1.0,
                    },
                    TimedWord {
                        start: 1.1,
                        end: 1.5,
                    },
                ],
            )
            .with_provisional_from(1),
        ]
        .into_iter();

        let joined = recognize(&samples, WindowOpening::Anywhere, |_| {
            Ok(decodes.next().unwrap())
        })
        .unwrap();

        assert_eq!(joined.as_str(), "今日は。明日も です");
        assert_eq!(joined.words().len(), 2);
        assert_eq!(joined.words()[0].start, 1.0);
        assert!(joined.words()[0].end > 20.0);
        assert_eq!(joined.provisional_from(), Some(1));
    }
}
