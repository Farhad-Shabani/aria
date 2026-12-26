use super::*;

fn loud_frames(count: usize) -> Vec<f32> {
    frames_at(0.5, count)
}

fn frames_at(level: f32, count: usize) -> Vec<f32> {
    vec![level; count * TRIM_FRAME_SAMPLES]
}

/// A word's text, level, and start and end in seconds.
type Spoken = (&'static str, i16, f32, f32);

const fn across_pause(
    first: &'static str,
    second: &'static str,
    start: f32,
    end: f32,
) -> [Spoken; 2] {
    [(first, 8_000, 0.0, 0.4), (second, 7_000, start, end)]
}

fn sample_at(seconds: f32) -> usize {
    (seconds * CANONICAL_SAMPLE_RATE as f32) as usize
}

fn seconds_at(sample: usize) -> f32 {
    sample as f32 / CANONICAL_SAMPLE_RATE as f32
}

/// `seconds` of silence with each word at its level.
fn spoken_audio(spoken: &[Spoken], seconds: f32) -> Vec<i16> {
    let mut audio = vec![0_i16; sample_at(seconds)];
    for &(_, level, start, end) in spoken {
        audio[sample_at(start)..sample_at(end)].fill(level);
    }
    audio
}

fn whole_hypothesis(spoken: &[Spoken], window: &[f32]) -> Hypothesis {
    let (words, timings) = whole_words(spoken, window);
    Hypothesis::with_words(words.join(" "), timings)
}

/// A paced run over `seconds` of `spoken`: each decode hears one
/// stride more.
fn replay(
    cadence: Cadence,
    spoken: &[Spoken],
    seconds: f32,
    decode: impl FnMut(&[f32]) -> Hypothesis,
) -> Run {
    let audio = spoken_audio(spoken, seconds);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));
    run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        decode,
        |_| {},
    )
}

fn replay_finished(audio: &[i16], decode: impl FnMut(&[f32]) -> Hypothesis) -> Run {
    let samples: Vec<f32> = audio
        .iter()
        .map(|&sample| f32::from(sample) / crate::audio::PCM_SCALE)
        .collect();
    let mut recording = RecordingReader::from_samples(&samples);
    run(
        AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
        &mut recording,
        None,
        decode,
        |_| {},
    )
}

fn drop_word(words: &mut Vec<&str>, timings: &mut Vec<TimedWord>, target: &str) {
    if let Some(index) = words.iter().position(|&word| word == target) {
        words.remove(index);
        timings.remove(index);
    }
}

fn strides(audio: &[i16]) -> Vec<Vec<i16>> {
    audio.chunks(STRIDE).map(<[i16]>::to_vec).collect()
}

fn strides_of(cadence: Cadence, audio: &[i16]) -> Vec<Vec<i16>> {
    audio
        .chunks(cadence.stride_samples())
        .map(<[i16]>::to_vec)
        .collect()
}

/// The words whose audio lies whole inside `window`, timed from its
/// opening.
fn whole_words(spoken: &[Spoken], window: &[f32]) -> (Vec<&'static str>, Vec<TimedWord>) {
    let mut words = Vec::new();
    let mut timings = Vec::new();
    for &(text, level, start, end) in spoken {
        let level = f32::from(level) / crate::audio::PCM_SCALE;
        let Some(opens) = window.iter().position(|&sample| sample == level) else {
            continue;
        };
        let length = window[opens..]
            .iter()
            .take_while(|&&sample| sample == level)
            .count();
        if length == sample_at(end) - sample_at(start) && opens + length < window.len() {
            words.push(text);
            timings.push(TimedWord {
                start: seconds_at(opens),
                end: seconds_at(opens + length),
            });
        }
    }
    (words, timings)
}

fn unheard_speech(loudness: &Loudness, words: &[Word]) -> Option<u64> {
    skipped::unheard_speech(loudness, FrameGrid::new(0), words, 0, None).map(|span| span.start)
}

fn timed_word(first_frame: usize, frames: usize) -> Word {
    let start = (first_frame * TRIM_FRAME_SAMPLES) as u64;
    Word::new(
        "word",
        Some(start..start + (frames * TRIM_FRAME_SAMPLES) as u64),
    )
}

#[test]
fn a_pause_no_stride_ends_in_is_cut_and_keeps_the_words_heard_past_it() {
    // At a 500 ms stride, the decode that confirms "one" already hears
    // "two", so no settled decode ends inside the pause between them.
    const SPOKEN: [Spoken; 3] = [
        ("alpha", 8_000, 0.2, 0.5),
        ("beta", 7_000, 1.0, 1.2),
        ("gamma", 6_000, 1.3, 1.5),
    ];
    let cadence = Cadence::from_millis(500, 20_000);
    let audio = spoken_audio(&SPOKEN, 2.5);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));
    let mut delivered = Vec::new();
    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| whole_hypothesis(&SPOKEN, window),
        |state| delivered.push((state.decoded_end, state.transcript.len())),
    );

    // The pause runs from frame 16, past the frame "alpha" ends in, to
    // frame 31, where "beta" begins. The cut lands at its midpoint.
    let cut = (16 + 15 / 2) * TRIM_FRAME_SAMPLES;
    assert_eq!(run.windows, [8_000, 16_000, 24_000, 32_000, 40_000 - cut]);
    assert_eq!(run.segments, ["alpha", "beta", "gamma"]);
    assert!(
        delivered.contains(&(32_000, 2)),
        "the decode after the cut confirms the word heard past the pause"
    );
}

#[test]
fn softer_speech_after_a_pause_is_preserved() {
    let mut batches = vec![loud_batch(); 3];
    batches.extend(vec![quiet_batch(); 6]);
    batches.extend(vec![vec![1_500; STRIDE]; 6]);
    let run = drive(
        20_000,
        batches,
        &[
            "a", "a b", "a b c", "a b c", "a b c", "a b c", "a b c", "a b c", "a b c", "d", "d e",
            "d e f", "d e f", "d e f", "d e f",
        ],
    );

    assert_eq!(run.transcript(), "a b c d e f");
    assert_eq!(run.segments.join(" "), run.transcript());
}

#[test]
fn a_buffer_after_a_cut_hears_its_lookback_and_reads_the_boundary() {
    // Alone, the second buffer is a sentence: "Two." With "one"
    // before it, the model hears the sentence go on. The words
    // before the cut are not delivered again.
    const SPOKEN: [Spoken; 2] = across_pause("one", "two", 1.5, 1.9);
    let run = replay(cadence(20_000), &SPOKEN, 3.0, |window| {
        let (words, timings) = whole_words(&SPOKEN, window);
        let text = match words.as_slice() {
            ["one"] => "one.",
            ["one", "two"] => "one two",
            ["two"] => "Two.",
            _ => "",
        };
        Hypothesis::with_words(text, timings)
    });

    // Only a decode that heard "one" too writes "two" that way.
    assert_eq!(run.segments, ["one.", "two"]);
    assert_eq!(
        run.ended_before,
        [HeardBoundary::Unknown, HeardBoundary::GoesOn]
    );
}

#[test]
fn a_stream_that_opens_on_a_lead_in_opens_its_lookback_after_the_last_pause() {
    // "two" outlasts a lookback's least length, so a lookback that short
    // would open inside the word.
    const SPOKEN: [Spoken; 3] = [
        ("one", 8_000, 0.2, 0.6),
        ("two", 7_000, 1.0, 5.0),
        ("three", 6_000, 5.8, 6.2),
    ];
    let cadence = Cadence::from_millis(500, 20_000);
    let audio = spoken_audio(&SPOKEN, 7.5);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));
    let run = run(
        AgreementState::new(cadence, ON_LEAD_IN),
        &mut recording,
        Some(&pace),
        |window| whole_hypothesis(&SPOKEN, window),
        |_| {},
    );

    // The decode at 6.0 s cuts in the pause after "two". The next two
    // decodes open on the lead-in to "two", which begins in frame 31 after
    // the pause that follows "one".
    let lead_in = 31 * TRIM_FRAME_SAMPLES - LEAD_IN_SAMPLES as usize;
    assert_eq!(run.windows[12..14], [104_000 - lead_in, 112_000 - lead_in]);
    assert_eq!(run.segments, ["one", "two", "three"]);
}

#[test]
fn a_buffer_decodes_alone_once_its_engine_times_no_words() {
    const SPOKEN: [Spoken; 1] = [("one", 8_000, 0.2, 0.6)];
    let audio = spoken_audio(&SPOKEN, 3.0);
    let (mut recording, pace) = paced(strides(&audio));
    let mut decodes = 0;
    let mut cut = None;
    let run = run(
        AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        // The engine stops timing its words well past the cut.
        |window| {
            decodes += 1;
            if decodes < 20 {
                whole_hypothesis(&SPOKEN, window)
            } else {
                Hypothesis::new("one")
            }
        },
        |state| {
            if state.buffer.agreement.lookback.is_some() {
                cut = Some(state.buffer.start() as usize);
            }
        },
    );

    // The first untimed decode still opened on the lookback. No later one
    // does.
    let cut = cut.expect("the pause is cut, and its lookback stands");
    assert_eq!(run.windows[19], 20 * STRIDE);
    assert_eq!(
        run.windows[20..],
        (21..=30)
            .map(|heard| heard * STRIDE - cut)
            .collect::<Vec<_>>()
    );
}

#[rstest::rstest]
#[case::plain("cargo", 3.0)]
#[case::deferred_period("cargo.", 3.0)]
#[case::unconfirmed_tail("cargo.", 2.0)]
fn a_joined_filename_across_a_pause_keeps_the_extension_once(
    #[case] stem: &'static str,
    #[case] seconds: f32,
) {
    let spoken = across_pause(stem, ".toml", 1.5, 1.9);
    let audio = spoken_audio(&spoken, seconds);
    let (mut recording, pace) = paced(strides(&audio));
    let decode = |window: &[f32]| {
        let (words, timings) = whole_words(&spoken, window);
        if words.len() == 2 {
            let joined = TimedWord {
                start: timings[0].start,
                end: timings[1].end,
            };
            Hypothesis::with_words("cargo.toml", vec![joined])
        } else {
            Hypothesis::with_words(words.join(" "), timings)
        }
    };
    let run = run(
        AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        decode,
        |state| {
            if state.finished {
                let delivered = state.buffer.agreement.delivered.words();
                assert_eq!(
                    delivered
                        .iter()
                        .map(|word| word.text.as_str())
                        .collect::<Vec<_>>(),
                    ["cargo", ".toml"]
                );
            }
        },
    );
    assert_eq!(run.segments, [stem, ".toml"]);
    assert_eq!(run.ended_before[1], HeardBoundary::GoesOn);
}

#[test]
fn a_compound_in_the_closing_lookback_keeps_the_waiting_word_and_its_new_mark() {
    const SPOKEN: [Spoken; 2] = across_pause("Main", "Hall", 1.5, 1.9);
    let run = replay(cadence(20_000), &SPOKEN, 2.05, |window| {
        if window.len() == sample_at(2.05) {
            Hypothesis::with_words(
                "Mainhall.",
                vec![TimedWord {
                    start: 0.0,
                    end: 1.9,
                }],
            )
        } else {
            whole_hypothesis(&SPOKEN, window)
        }
    });

    assert_eq!(run.segments, ["Main", "Hall."]);
    assert_eq!(run.ended_before[1], HeardBoundary::GoesOn);
    assert_eq!(run.transcript(), "Main Hall.");
}

#[rstest::rstest]
#[case::covers_tail("tree.", 1.95, "tree")]
#[case::partial_overlap("tree.", 1.6, "tree with")]
#[case::different_word("three.", 1.95, "tree with")]
fn only_a_closing_repeat_covering_the_waiting_audio_retracts_the_tail(
    #[case] last: &str,
    #[case] end: f32,
    #[case] expected: &str,
) {
    const SPOKEN: [Spoken; 2] = across_pause("tree", "with", 1.5, 1.9);
    let run = replay(cadence(20_000), &SPOKEN, 2.05, |window| {
        if window.len() == sample_at(2.05) {
            Hypothesis::with_words(last, vec![TimedWord { start: 0.0, end }])
        } else {
            whole_hypothesis(&SPOKEN, window)
        }
    });
    assert_eq!(run.transcript(), expected);
}

#[rstest::rstest]
#[case::continues("one", HeardBoundary::GoesOn)]
#[case::continues_after_a_comma("one,", HeardBoundary::GoesOnAfterComma)]
#[case::ends("one.", HeardBoundary::Ended)]
#[case::unknown("", HeardBoundary::Unknown)]
fn a_waiting_tail_uses_the_last_lookback_even_when_it_adds_no_words(
    #[case] last: &str,
    #[case] heard: HeardBoundary,
) {
    const SPOKEN: [Spoken; 2] = across_pause("one.", "two", 1.5, 1.9);
    let run = replay(cadence(20_000), &SPOKEN, 2.1, |window| {
        let (words, mut timings) = whole_words(&SPOKEN, window);
        if window.len() == sample_at(2.1) {
            timings.truncate(usize::from(!last.is_empty()));
            Hypothesis::with_words(last, timings)
        } else {
            Hypothesis::with_words(words.join(" "), timings)
        }
    });
    assert_eq!(run.segments, ["one.", "two"]);
    assert_eq!(run.ended_before, [HeardBoundary::Unknown, heard]);
}

#[test]
fn a_buffer_word_the_lookback_decode_times_across_the_cut_goes_out() {
    // Engines time the first word after a pause early. The decode
    // that hears "one" again opens "two" where "one" ends, before
    // the cut. "two" follows the delivered word, so it is new.
    const SPOKEN: [Spoken; 2] = across_pause("one", "two", 1.5, 1.9);
    let run = replay(cadence(20_000), &SPOKEN, 3.0, |window| {
        let (words, mut timings) = whole_words(&SPOKEN, window);
        if words == ["one", "two"] {
            timings[1].start = timings[0].end;
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.segments, ["one", "two"]);
}

#[test]
fn a_delivered_word_the_lookback_decode_rewords_across_the_cut_stays_out() {
    // The decode that hears "two" writes "one" as "won" and runs
    // its end on to "two", past the cut. Nothing tells "won" from a
    // new word but its start, which lies before the cut.
    const SPOKEN: [Spoken; 2] = across_pause("one", "two", 1.5, 1.9);
    let run = replay(cadence(20_000), &SPOKEN, 3.0, |window| {
        let (mut words, mut timings) = whole_words(&SPOKEN, window);
        if words == ["one", "two"] {
            words[0] = "won";
            timings[0].end = timings[1].start;
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.segments, ["one", "two"]);
}

#[test]
fn a_word_said_again_after_the_pause_is_new_when_the_decode_drops_the_first() {
    // The speaker says "yes", pauses, and says "yes please". Once it
    // hears both, the decode writes one "yes", timed where the
    // second sounds, past the cut.
    const SPOKEN: [Spoken; 3] = [
        ("yes", 8_000, 0.2, 0.5),
        ("yes", 7_000, 1.5, 1.8),
        ("please", 6_000, 1.9, 2.3),
    ];
    let run = replay(cadence(20_000), &SPOKEN, 3.5, |window| {
        let (mut words, mut timings) = whole_words(&SPOKEN, window);
        if words.len() > 1 {
            words.remove(0);
            timings.remove(0);
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "yes yes please");
}

#[test]
fn a_second_cap_lookback_keeps_its_waiting_word() {
    const SPOKEN: [Spoken; 2] = [("one", 8_000, 0.10, 0.95), ("two", 7_000, 1.01, 1.08)];
    let audio = spoken_audio(&SPOKEN, 1.6);
    let (mut recording, pace) = paced(strides(&audio));
    let mut cut = None;
    let run = run(
        AgreementState::new(cadence(1_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let (words, mut timings) = whole_words(&SPOKEN, window);
            if words == ["one", "two"] && window.len() >= sample_at(1.15) {
                timings[0] = TimedWord {
                    start: 0.96,
                    end: 1.0,
                };
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |state| {
            if state.buffer.start() > 0 && cut.is_none() {
                cut = Some((state.buffer.start(), state.buffer.pause_level));
            }
        },
    );
    assert_eq!(
        cut,
        Some((sample_at(0.95) as u64 - CUT_OVERLAP_SAMPLES, None))
    );
    assert_eq!(run.transcript(), "one two");
}

#[test]
fn a_recovered_repeat_before_a_waiting_word_goes_out() {
    const SPOKEN: [Spoken; 3] = [
        ("yes", 8_000, 0.2, 0.5),
        ("yes", 7_000, 1.5, 1.68),
        ("please", 6_000, 1.7, 1.88),
    ];
    let cadence = Cadence::from_millis(500, 20_000);
    let run = replay(cadence, &SPOKEN, 3.5, |window| {
        let (words, timings) = whole_words(&SPOKEN, window);
        // The first decode after "please" misses both copies of "yes".
        // The next one recovers the second, where it was spoken.
        let first = match words.len() {
            3 if window.len() == sample_at(2.0) => 2,
            3 => 1,
            _ => 0,
        };
        Hypothesis::with_words(words[first..].join(" "), timings[first..].to_vec())
    });

    assert_eq!(run.transcript(), "yes yes please");
}

#[test]
fn a_delivered_word_timed_in_the_pause_stays_out_with_no_word_waiting() {
    const SPOKEN: [Spoken; 2] = [("one", 8_000, 0.55, 0.78), ("two", 7_000, 1.3, 1.64)];
    let cadence = Cadence::from_millis(500, 20_000);
    let run = replay(cadence, &SPOKEN, 3.5, |window| {
        let (words, mut timings) = whole_words(&SPOKEN, window);
        // "two" was unfinished at the cut. Once it is heard, the
        // decode times the delivered "one" in the remaining silence.
        if words == ["one", "two"] {
            timings[0] = TimedWord {
                start: 1.1,
                end: 1.25,
            };
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "one two");
}

#[test]
fn a_delivered_word_the_lookback_decode_times_past_the_cut_stays_out() {
    // "two" is heard past the pause. The next decode times "one"
    // in the silence after the cut, before "two".
    const SPOKEN: [Spoken; 2] = [("one", 8_000, 0.2, 0.5), ("two", 7_000, 1.5, 1.8)];
    let run = replay(cadence(20_000), &SPOKEN, 3.0, |window| {
        let (words, mut timings) = whole_words(&SPOKEN, window);
        if words == ["one", "two"] && window.len() > sample_at(1.95) {
            timings[0] = TimedWord {
                start: 1.2,
                end: 1.4,
            };
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "one two");
}

#[test]
fn a_reworded_word_timed_just_after_it_sounded_stays_out() {
    // No pause cuts the buffer. The decode that hears "two" writes
    // "one" as "won", timed just after "one" sounded.
    const SPOKEN: [Spoken; 2] = [("one", 8_000, 0.2, 0.5), ("two", 7_000, 0.7, 1.0)];
    let run = replay(cadence(20_000), &SPOKEN, 3.0, |window| {
        let (mut words, mut timings) = whole_words(&SPOKEN, window);
        if words == ["one", "two"] {
            words[0] = "won";
            timings[0] = TimedWord {
                start: 0.51,
                end: 0.65,
            };
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "one two");
}

#[test]
fn a_reworded_word_timed_before_the_cut_stays_out_wherever_it_is_timed() {
    // The decode that hears "two" writes "one" as "won", and times
    // it after "one" sounded, still before the cut.
    const SPOKEN: [Spoken; 2] = [("one", 8_000, 0.2, 0.5), ("two", 7_000, 1.5, 1.8)];
    let run = replay(cadence(20_000), &SPOKEN, 3.0, |window| {
        let (mut words, mut timings) = whole_words(&SPOKEN, window);
        if words == ["one", "two"] {
            words[0] = "won";
            timings[0] = TimedWord {
                start: 0.55,
                end: 0.7,
            };
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "one two");
}

#[test]
fn words_carried_past_the_pause_go_out_when_the_lookback_decode_times_them_early() {
    // "at most" is heard past the pause before the cut. The decode
    // after it hears both again, timed before the cut.
    const SPOKEN: [Spoken; 5] = [
        ("one", 8_000, 0.1, 0.4),
        ("at", 7_000, 1.3, 1.5),
        ("most", 6_000, 1.6, 1.9),
        ("we", 5_000, 2.4, 2.6),
        ("know", 4_000, 2.7, 2.95),
    ];
    let cadence = Cadence::from_millis(1_000, 20_000);
    let run = replay(cadence, &SPOKEN, 5.0, |window| {
        let (words, mut timings) = whole_words(&SPOKEN, window);
        if words.first() == Some(&"one") && words.len() > 3 {
            timings[1] = TimedWord {
                start: 0.45,
                end: 0.6,
            };
            timings[2] = TimedWord {
                start: 0.6,
                end: 0.8,
            };
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "one at most we know");
}

#[test]
fn a_carried_word_from_before_the_lookback_need_not_be_heard_again() {
    // The lookback opens past "a". The decode repeats "b c d", all
    // it could hear of the carried words, and times "e" from where
    // "d" ends.
    const SPOKEN: [Spoken; 6] = [
        ("a", 8_000, 0.2, 0.5),
        ("b", 7_000, 1.3, 1.6),
        ("c", 6_000, 2.4, 2.7),
        ("d", 5_000, 3.5, 3.8),
        ("e", 4_000, 5.0, 5.3),
        ("f", 3_000, 5.4, 5.6),
    ];
    let cadence = Cadence::from_millis(500, 20_000);
    let run = replay(cadence, &SPOKEN, 7.5, |window| {
        let (words, mut timings) = whole_words(&SPOKEN, window);
        if let Some(e) = words.iter().position(|word| *word == "e")
            && e > 0
        {
            timings[e].start = timings[e - 1].end;
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "a b c d e f");
}

#[test]
fn a_reworded_last_delivered_phrase_does_not_split_at_an_earlier_copy() {
    // Once "new" is heard, the decode merges the second "that was"
    // into "that's". The first "that was" reads the same as the
    // delivered one, and sounds earlier.
    const SPOKEN: [Spoken; 7] = [
        ("that", 8_000, 0.0, 0.3),
        ("was", 7_900, 0.4, 0.7),
        ("there", 7_800, 0.8, 1.1),
        ("that", 7_600, 1.5, 1.7),
        ("was", 7_500, 1.8, 2.1),
        ("new", 7_400, 3.0, 3.3),
        ("words", 7_300, 3.4, 3.7),
    ];
    let run = replay(cadence(20_000), &SPOKEN, 5.0, |window| {
        let (mut words, mut timings) = whole_words(&SPOKEN, window);
        if let Some(that) = words.iter().rposition(|word| *word == "that")
            && words.contains(&"new")
        {
            words[that] = "that's";
            words.remove(that + 1);
            timings[that].end = timings.remove(that + 1).end;
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "that was there that was new words");
}

#[test]
fn speech_the_model_skipped_after_a_cut_holds_the_words_after_it() {
    // The cut comes when 140 ms of "missing" has arrived, too little
    // to count as skipped. The buffer it opens must still notice
    // the word, or "two" goes out ahead of it.
    const SPOKEN: [Spoken; 4] = [
        ("one", 8_000, 0.2, 0.5),
        ("missing", 7_000, 1.36, 1.9),
        ("two", 6_000, 2.05, 2.25),
        ("three", 5_000, 2.35, 2.55),
    ];
    let cadence = Cadence::from_millis(500, 20_000);
    let audio = spoken_audio(&SPOKEN, 5.0);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));
    let mut heard_to = 0;
    let mut cut_at = None;
    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            heard_to += cadence.stride_samples();
            let (mut words, mut timings) = whole_words(&SPOKEN, window);
            if heard_to < sample_at(3.5)
                && let Some(skipped) = words.iter().position(|word| *word == "missing")
            {
                words.remove(skipped);
                timings.remove(skipped);
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |state| {
            if state.buffer.start() > 0 {
                cut_at.get_or_insert(state.decoded_end);
            }
        },
    );

    assert_eq!(cut_at, Some(sample_at(1.5) as u64));
    assert_eq!(run.transcript(), "one missing two three");
}

#[test]
fn a_word_waiting_from_before_the_buffer_keeps_its_audio() {
    // The lookback decode times "two" where "one" ends, before the
    // cut. The next decode is untimed, and capture ends with no
    // more audio, so "two" goes out as the timed decode heard it.
    const SPOKEN: [Spoken; 2] = across_pause("one", "two", 1.5, 1.9);
    let mut batches = strides(&spoken_audio(&SPOKEN, 2.1));
    batches.push(Vec::new());
    let (mut recording, pace) = paced(batches);
    let mut state = AgreementState::new(cadence(20_000), WindowOpening::Anywhere);
    let mut heard_two = false;
    let mut untimed = false;
    let mut released_to = 0;
    let mut segments = Vec::new();
    while let Some(step) = state
        .next_with(&mut recording, &CancelToken::never(), true, |window| {
            let (words, mut timings) = whole_words(&SPOKEN, window);
            if words == ["one", "two"] {
                if std::mem::replace(&mut heard_two, true) {
                    untimed = true;
                    return Ok(Hypothesis::new("one two"));
                }
                timings[1].start = timings[0].end;
            }
            pace.advance();
            Ok(Hypothesis::with_words(words.join(" "), timings))
        })
        .unwrap()
    {
        if let Some(TranscriptUpdate::Finalized(segment)) = step.update {
            let span = segment.span().expect("both words are timed");
            assert!(
                released_to <= span.start,
                "segment {span:?} opens in audio released through {released_to}"
            );
            segments.push(segment.into_text());
        }
        // A reader may release audio after every update.
        released_to = state.retained_from();
        if std::mem::take(&mut untimed) {
            pace.advance();
        }
    }

    assert_eq!(segments, ["one", "two"]);
}

#[test]
fn a_later_copy_of_the_last_delivered_word_is_not_taken_for_it() {
    // The delivered "now" is timed on into the pause. The lookback
    // decode times the later "now" back into it, and writes "go" as
    // "leave". The delivered words still line up with the opening,
    // one reworded.
    const SPOKEN: [Spoken; 9] = [
        ("we", 8_000, 0.1, 0.3),
        ("should", 7_900, 0.4, 0.7),
        ("go", 7_800, 0.8, 1.0),
        ("now", 7_700, 1.2, 1.4),
        ("yes", 7_600, 3.1, 3.3),
        ("I", 7_500, 3.35, 3.45),
        ("think", 7_400, 3.5, 3.7),
        ("now", 7_300, 3.8, 4.0),
        ("works", 7_200, 4.1, 4.4),
    ];
    let cadence = Cadence::from_millis(1_000, 20_000);
    let run = replay(cadence, &SPOKEN, 6.0, |window| {
        let (mut words, mut timings) = whole_words(&SPOKEN, window);
        if words == ["we", "should", "go", "now"] {
            timings[3].end += 0.8;
        }
        if words.first() == Some(&"we") && words.len() > 7 {
            words[2] = "leave";
            timings[7].start = 2.1;
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "we should go now yes I think now works");
}

#[test]
fn the_first_of_two_copies_of_a_delivered_word_is_the_delivered_one() {
    // Only "now" has gone out, timed on into the pause. The decode
    // after the cut times the later "now" back into it. Both copies
    // read as the delivered word, and "yes I think" lies between.
    const SPOKEN: [Spoken; 6] = [
        ("now", 7_700, 0.2, 0.4),
        ("yes", 7_600, 2.1, 2.3),
        ("I", 7_500, 2.35, 2.45),
        ("think", 7_400, 2.5, 2.7),
        ("now", 7_300, 2.8, 3.0),
        ("works", 7_200, 3.1, 3.4),
    ];
    let cadence = Cadence::from_millis(1_000, 20_000);
    let run = replay(cadence, &SPOKEN, 5.0, |window| {
        let (words, mut timings) = whole_words(&SPOKEN, window);
        if words == ["now"] {
            timings[0].end += 0.8;
        }
        if words.first() == Some(&"now") && words.len() > 4 {
            timings[4].start = 1.1;
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "now yes I think now works");
}

#[test]
fn a_run_that_opens_past_the_delivered_end_is_new_speech() {
    // The speaker says "one two" again after the pause. The decode
    // after the cut rewords the delivered copy, so the new copy is
    // the only one that reads as the delivered words.
    const SPOKEN: [Spoken; 5] = [
        ("one", 8_000, 0.1, 0.4),
        ("two", 7_000, 0.5, 0.8),
        ("one", 6_000, 2.1, 2.4),
        ("two", 5_000, 2.5, 2.8),
        ("three", 4_000, 2.9, 3.2),
    ];
    let cadence = Cadence::from_millis(1_000, 20_000);
    let run = replay(cadence, &SPOKEN, 5.0, |window| {
        let (mut words, timings) = whole_words(&SPOKEN, window);
        if words.len() > 2 {
            words[0] = "won";
            words[1] = "too";
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "one two one two three");
}

#[test]
fn a_pause_inside_the_last_delivered_words_timing_is_not_cut() {
    // "two" is timed from where "one" ends, across the silence
    // before its sound, to the frame its sound begins in. A cut in
    // that silence leaves the sound in the next buffer, whose
    // decode hears it as "too".
    const SPOKEN: [Spoken; 5] = [
        ("one", 8_000, 0.1, 0.4),
        ("two", 7_000, 1.155, 1.35),
        ("three", 6_000, 3.3, 3.5),
        ("four", 5_000, 3.6, 3.8),
        ("five", 4_000, 3.9, 4.1),
    ];
    let cadence = Cadence::from_millis(1_000, 20_000);
    let run = replay(cadence, &SPOKEN, 6.0, |window| {
        let (mut words, mut timings) = whole_words(&SPOKEN, window);
        if words.contains(&"three") {
            if let Some(two) = words.iter().position(|word| *word == "two") {
                words[two] = "too";
            }
        } else if words.len() == 2 {
            timings[1] = TimedWord {
                start: timings[0].end,
                end: 1.18,
            };
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "one two three four five");
}

#[test]
fn a_pause_is_cut_when_the_delivered_words_timing_runs_into_the_next_words() {
    // The engine times the end of "weary" a second late, past the
    // pause and into "the". The words after it are timed later still.
    const SPOKEN: [Spoken; 3] = [
        ("weary", 8_000, 0.2, 0.6),
        ("the", 7_000, 1.3, 1.5),
        ("dull", 6_000, 1.55, 1.8),
    ];
    let cadence = Cadence::from_millis(500, 20_000);
    let audio = spoken_audio(&SPOKEN, 3.0);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));
    let mut cuts = Vec::new();
    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let (words, mut timings) = whole_words(&SPOKEN, window);
            let mut late = 0.0_f32;
            for (index, timing) in timings.iter_mut().enumerate() {
                if index == 0 {
                    timing.end = (timing.end + 1.0).min(seconds_at(window.len()));
                }
                timing.start = timing.start.max(late);
                timing.end = timing.end.max(timing.start);
                late = timing.end;
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |state| {
            if cuts.last() != Some(&state.buffer.start()) {
                cuts.push(state.buffer.start());
            }
        },
    );

    // The pause runs from frame 19, past the frame "weary" ends in,
    // to frame 40, where "the" begins.
    let pause = ((19 + 21 / 2) * TRIM_FRAME_SAMPLES) as u64;
    assert_eq!(cuts.first(), Some(&pause));
    assert_eq!(run.transcript(), "weary the dull");
}

#[test]
fn a_pause_is_found_once_a_later_decode_times_the_delivered_word_where_it_sounds() {
    // The engine first writes "one" late, at its window's edge, with
    // a stray word after it. It times "one" where it sounds only
    // once it hears "two".
    const SPOKEN: [Spoken; 2] = [("one", 8_000, 0.2, 0.5), ("two", 7_000, 1.4, 1.7)];
    let cadence = cadence(20_000);
    let audio = spoken_audio(&SPOKEN, 3.0);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));
    let mut cuts = Vec::new();
    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let (words, timings) = whole_words(&SPOKEN, window);
            let end = seconds_at(window.len());
            match words.as_slice() {
                ["one"] if end < 1.2 => Hypothesis::new(""),
                ["one"] => Hypothesis::with_words(
                    format!("one stray{}", window.len()),
                    vec![
                        TimedWord {
                            start: end - 0.45,
                            end: end - 0.15,
                        },
                        TimedWord {
                            start: end - 0.15,
                            end: end - 0.01,
                        },
                    ],
                ),
                _ => Hypothesis::with_words(words.join(" "), timings),
            }
        },
        |state| {
            if cuts.last() != Some(&state.buffer.start()) {
                cuts.push(state.buffer.start());
            }
        },
    );

    // The pause runs from frame 16, past the frame "one" ends in,
    // to frame 43, where "two" begins.
    let pause = ((16 + 27 / 2) * TRIM_FRAME_SAMPLES) as u64;
    assert_eq!(cuts.iter().find(|&&cut| cut > 0), Some(&pause));
    assert_eq!(run.transcript(), "one two");
}

/// Which gap between words each pause cut lands in, and the
/// transcript. Decode `late` runs while two strides arrive.
fn pauses_cut(spoken: &[Spoken], late: Option<usize>) -> (Vec<usize>, String) {
    let cadence = Cadence::from_millis(500, 20_000);
    let audio = spoken_audio(spoken, 9.0);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));
    let mut step = 0;
    let mut gaps = Vec::new();
    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            if late == Some(step) {
                pace.advance();
            }
            step += 1;
            whole_hypothesis(spoken, window)
        },
        |state| {
            let gap = spoken
                .iter()
                .take_while(|word| sample_at(word.3) as u64 <= state.buffer.start())
                .count();
            if state.buffer.start() > 0 && gaps.last() != Some(&gap) {
                gaps.push(gap);
            }
        },
    );
    (gaps, run.transcript().to_owned())
}

#[test]
fn a_delayed_decode_cuts_the_same_pauses_when_words_go_out_one_at_a_time() {
    // Each pause runs longer than a cut needs, and the last one
    // runs to the end of the recording. A late decode may move a
    // cut within its pause.
    const SPOKEN: [Spoken; 6] = [
        ("a", 8_000, 0.2, 0.5),
        ("b", 7_000, 1.2, 1.5),
        ("c", 6_000, 2.25, 2.55),
        ("d", 5_000, 3.3, 3.6),
        ("e", 4_000, 4.35, 4.65),
        ("f", 3_000, 5.4, 5.7),
    ];

    let steady = pauses_cut(&SPOKEN, None);
    assert_eq!(steady.0, [1, 2, 3, 4, 5, 6]);
    for late in 0..18 {
        assert_eq!(
            pauses_cut(&SPOKEN, Some(late)),
            steady,
            "decode {late} late"
        );
    }
}

#[test]
fn a_delayed_decode_that_delivers_two_words_together_cuts_no_pause_between_them() {
    // The first decode runs late, so one decode confirms "a" and
    // "b" together. The pause between them then lies before the
    // last delivered word, where a cut would replay "b".
    const SPOKEN: [Spoken; 6] = [
        ("a", 8_000, 0.3, 0.6),
        ("b", 7_000, 1.1, 1.3),
        ("c", 6_000, 2.25, 2.55),
        ("d", 5_000, 3.3, 3.6),
        ("e", 4_000, 4.35, 4.65),
        ("f", 3_000, 5.4, 5.7),
    ];

    let steady = pauses_cut(&SPOKEN, None);
    let late = pauses_cut(&SPOKEN, Some(0));
    assert_eq!(steady.0, [1, 2, 3, 4, 5, 6]);
    assert_eq!(late.0, [2, 3, 4, 5, 6]);
    assert_eq!(late.1, steady.1);
}

#[test]
fn impossible_lookback_times_do_not_lose_the_last_buffer_or_a_full_one() {
    const SPOKEN: [Spoken; 3] = [
        ("one", 8_000, 0.1, 0.95),
        ("two", 7_000, 1.01, 1.55),
        ("three", 6_000, 1.8, 2.2),
    ];
    for (words, seconds, expected) in [(2, 1.6, "one two"), (3, 2.3, "one two three")] {
        let mut recording = recorded(&spoken_audio(&SPOKEN[..words], seconds));
        recording.fill().unwrap();
        let run = run(
            AgreementState::new(cadence(1_000), WindowOpening::Anywhere),
            &mut recording,
            None,
            |window| {
                let (words, mut timings) = whole_words(&SPOKEN, window);
                if words == ["one", "two"] {
                    timings[0] = TimedWord {
                        start: 0.76,
                        end: 0.23,
                    };
                }
                Hypothesis::with_words(words.join(" "), timings)
            },
            |_| {},
        );
        assert_eq!(run.transcript(), expected);
    }
}

#[test]
fn an_untimed_lookback_decode_makes_the_buffers_decode_alone() {
    // The decode that opens on the lookback comes back without
    // timings, so its words can't be split at the cut. Nothing is
    // lost: the buffer decodes alone from then on.
    const SPOKEN: [Spoken; 2] = across_pause("one", "two", 1.5, 1.9);
    let run = replay(cadence(20_000), &SPOKEN, 3.0, |window| {
        let (words, timings) = whole_words(&SPOKEN, window);
        match words.as_slice() {
            ["one", "two"] => Hypothesis::new("one two"),
            ["one"] => Hypothesis::with_words("one.", timings),
            ["two"] => Hypothesis::with_words("Two.", timings),
            _ => Hypothesis::new(""),
        }
    });

    assert_eq!(run.segments, ["one.", "Two."]);
    assert_eq!(
        run.ended_before,
        [HeardBoundary::Unknown, HeardBoundary::Unknown]
    );
}

/// Loud speech, a pause, then `after`, with a decode that hears a
/// word only in the loud speech.
fn transcript_after_a_pause(pause: i16, after: Vec<Vec<i16>>, max_ms: usize) -> String {
    let mut batches = vec![loud_batch(); 3];
    batches.extend(vec![vec![pause; STRIDE]; 8]);
    batches.extend(after);
    let (mut recording, pace) = paced(batches);
    let run = run(
        AgreementState::new(cadence(max_ms), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let loud = window.iter().any(|sample| sample.abs() > 0.01);
            Hypothesis::new(if loud { "one" } else { "thank you" })
        },
        |_| {},
    );
    run.transcript().to_owned()
}

/// What a 20 s cadence types of `batches`, with a decode that names
/// a window's word by its loudest sample.
fn transcript_by_peak(batches: Vec<Vec<i16>>, word: impl Fn(f32) -> &'static str) -> String {
    let (mut recording, pace) = paced(batches);
    let run = run(
        AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let peak = window
                .iter()
                .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
            Hypothesis::new(word(peak))
        },
        |_| {},
    );
    run.transcript().to_owned()
}

/// Each decode's window over speech, a pause whose last `breath` strides
/// are faint sound, then speech again.
fn windows_across_a_long_pause(
    opening: WindowOpening,
    horizon: Horizon,
    breath: usize,
) -> Vec<usize> {
    let mut batches = vec![loud_batch(); 3];
    batches.extend(vec![quiet_batch(); 20 - breath]);
    batches.extend(vec![faint_batch(); breath]);
    batches.extend(vec![loud_batch(); 3]);
    let (mut recording, pace) = paced(batches);
    let run = run_within(
        horizon,
        AgreementState::new(cadence(20_000), opening),
        &mut recording,
        Some(&pace),
        |window| {
            let loud = window.iter().any(|sample| sample.abs() > 0.01);
            Hypothesis::new(if loud { "one" } else { "" })
        },
        |_| {},
    );
    run.windows
}

fn windows_on_the_lead_in() -> [usize; 3] {
    // The speech begins in the frame that holds its first sample.
    let speech = 23 * STRIDE / TRIM_FRAME_SAMPLES * TRIM_FRAME_SAMPLES;
    let lead_in = speech - LEAD_IN_SAMPLES as usize;
    [
        24 * STRIDE - lead_in,
        25 * STRIDE - lead_in,
        // The closing decode opens on the pad.
        26 * STRIDE - lead_in + CLOSING_PAD_SAMPLES as usize,
    ]
}

#[test]
fn a_bounded_stream_that_opens_on_a_lead_in_decodes_a_buffer_from_just_before_its_speech() {
    let windows = windows_across_a_long_pause(ON_LEAD_IN, BOUNDED, 0);

    assert_eq!(windows[23..], windows_on_the_lead_in());
}

#[test]
fn a_breath_in_the_pause_is_not_the_speech_a_buffer_opens_before() {
    let windows = windows_across_a_long_pause(ON_LEAD_IN, BOUNDED, 5);

    assert_eq!(windows[23..], windows_on_the_lead_in());
}

#[test]
fn an_unbounded_stream_decodes_a_buffer_from_its_cut_whatever_the_engine_asks() {
    let anywhere = windows_across_a_long_pause(WindowOpening::Anywhere, BOUNDED, 0);
    let unbounded = |opening| windows_across_a_long_pause(opening, Horizon::Unbounded, 0);

    assert_eq!(unbounded(WindowOpening::Anywhere), anywhere);
    // Only the closing decode opens on the pad.
    let (last, during) = anywhere.split_last().unwrap();
    let on_lead_in = unbounded(ON_LEAD_IN);
    assert_eq!(on_lead_in[..during.len()], *during);
    assert_eq!(
        on_lead_in[during.len()..],
        [last + CLOSING_PAD_SAMPLES as usize]
    );
}

#[test]
fn a_stream_that_opens_on_a_lead_in_types_no_word_past_its_speech_however_it_ends() {
    for horizon in [Horizon::Unbounded, BOUNDED] {
        for live in [true, false] {
            // Six words, each a batch at its own level.
            let mut batches = vec![quiet_batch(); 2];
            batches.extend((1..=6).map(|word| vec![word * 4_096; STRIDE]));
            let (mut recording, pace) = if live {
                // Capture ends after the last decode, with no audio left.
                batches.push(Vec::new());
                let (recording, pace) = paced(batches);
                (recording, Some(pace))
            } else {
                (recorded(&batches.concat()), None)
            };
            let run = run_within(
                horizon,
                AgreementState::new(cadence(20_000), ON_LEAD_IN),
                &mut recording,
                pace.as_ref(),
                // Like a model that opens on a lead-in, it adds a word past
                // the speech unless half a second of quiet comes first.
                |window| {
                    let quiet = window
                        .iter()
                        .take_while(|sample| sample.abs() < 0.01)
                        .count();
                    let mut words: Vec<String> = window[quiet..]
                        .chunk_by(|a, b| a == b)
                        .map(|run| format!("w{}", (run[0] * 8.0).round()))
                        .collect();
                    if quiet < 8_000 && !words.is_empty() {
                        words.push("said".into());
                    }
                    Hypothesis::new(words.join(" "))
                },
                |_| {},
            );

            assert_eq!(
                run.transcript(),
                "w1 w2 w3 w4 w5 w6",
                "{horizon:?}, live: {live}"
            );
        }
    }
}

#[test]
fn a_stream_that_opens_anywhere_decodes_a_buffer_from_inside_its_pause() {
    let windows = windows_across_a_long_pause(WindowOpening::Anywhere, BOUNDED, 0);

    // The pause was cut when it was found, more than a second before the
    // speech.
    let opens = 24 * STRIDE - windows[23];
    let second = CANONICAL_SAMPLE_RATE as usize;
    assert!(opens + second < 23 * STRIDE, "{opens}");
}

#[test]
fn a_pause_that_outlives_the_cap_is_still_a_pause() {
    // A pause cut, then nothing but silence past the cap: the cap
    // cut must not make the next buffer hear the hallucination.
    let after = vec![faint_batch(); 32];
    assert_eq!(transcript_after_a_pause(225, after, 2_000), "one");
}

#[test]
fn soft_speech_after_louder_speech_and_a_pause_is_heard() {
    // Speech at -25 dBFS, a faint pause, then speech 16 dB softer:
    // under TRIM_QUIET_FRACTION of the first, over SILENCE_FLOOR and
    // over the pause. The decode names what it hears by level.
    let mut batches = vec![vec![1_900_i16; STRIDE]; 3];
    batches.extend(vec![faint_batch(); 8]);
    batches.extend(vec![vec![300_i16; STRIDE]; 3]);
    batches.extend(vec![faint_batch(); 8]);
    let transcript = transcript_by_peak(batches, |peak| {
        if peak > 0.03 {
            "one"
        } else if peak > 0.008 {
            "two"
        } else {
            ""
        }
    });

    assert_eq!(transcript, "one two");
}

#[test]
fn quiet_speech_after_a_quieter_pause_is_heard() {
    // A distant voice: both spans of speech stay under
    // SILENCE_FLOOR, and the second rises well over the pause
    // between them.
    let mut batches = vec![vec![220_i16; STRIDE]; 3];
    batches.extend(vec![vec![40_i16; STRIDE]; 8]);
    batches.extend(vec![vec![150_i16; STRIDE]; 3]);
    batches.extend(vec![vec![40_i16; STRIDE]; 8]);
    let transcript = transcript_by_peak(batches, |peak| {
        if peak > 0.0055 {
            "one"
        } else if peak > 0.003 {
            "two"
        } else {
            ""
        }
    });

    assert_eq!(transcript, "one two");
}

#[test]
fn noise_a_little_over_the_pause_stays_the_pause() {
    // Room noise that drifts under 6 dB over the pause it follows
    // still holds no words, so its decode is ignored.
    let after = vec![vec![70_i16; STRIDE]; 8];
    assert_eq!(transcript_after_a_pause(40, after, 20_000), "one");
}

#[test]
fn faint_sound_after_a_near_silent_pause_stays_the_pause() {
    // A pause one bit over silence: sound 20 dB over it is still
    // under any voice.
    let after = vec![vec![10_i16; STRIDE]; 8];
    assert_eq!(transcript_after_a_pause(1, after, 20_000), "one");
}

#[test]
fn a_click_does_not_break_the_pause() {
    let mut click = vec![40_i16; STRIDE];
    click[..TRIM_FRAME_SAMPLES].fill(150);
    let mut after = vec![click];
    after.extend(vec![vec![40_i16; STRIDE]; 6]);
    assert_eq!(transcript_after_a_pause(40, after, 20_000), "one");
}

#[test]
fn noise_creeping_up_over_many_caps_stays_the_pause() {
    // Each second 1.5 to 2 dB louder, until the noise sits 6.5 dB
    // over the pause it opened in.
    let after = [45_i16, 55, 65, 85]
        .into_iter()
        .flat_map(|level| vec![vec![level; STRIDE]; 10])
        .collect();
    assert_eq!(transcript_after_a_pause(40, after, 2_000), "one");
}

#[test]
fn the_last_words_fade_does_not_raise_the_pause() {
    // The fade is quiet beside the loud word, so it opens the pause,
    // yet it sits over the floor.
    let mut batches = vec![loud_batch(); 3];
    batches.push(vec![1_000_i16; STRIDE]);
    batches.extend(vec![vec![40_i16; STRIDE]; 8]);
    batches.extend(vec![vec![150_i16; STRIDE]; 3]);
    batches.extend(vec![vec![40_i16; STRIDE]; 8]);
    let transcript = transcript_by_peak(batches, |peak| {
        if peak > 0.1 {
            "one"
        } else if peak > 0.003 && peak < 0.006 {
            "two"
        } else {
            ""
        }
    });

    assert_eq!(transcript, "one two");
}

#[test]
fn skipped_speech_is_a_run_of_speech_frames_no_word_covers() {
    // Ten words of ten frames, eight frames apart: the margins leave
    // two uncovered frames in every gap, never a run long enough to
    // count as skipped speech.
    let scattered: Vec<Word> = (0..10).map(|word| timed_word(word * 18, 10)).collect();
    assert_eq!(
        unheard_speech(&Loudness::of(&loud_frames(180)), &scattered),
        None
    );

    // The same words with a thirty-frame gap after the third one.
    let skipped: Vec<Word> = (0..10)
        .map(|word| timed_word(word * 18 + if word >= 3 { 30 } else { 0 }, 10))
        .collect();
    let gap_opens = (3 * 18 - 8 + HEARD_MARGIN_FRAMES) * TRIM_FRAME_SAMPLES;
    assert_eq!(
        unheard_speech(&Loudness::of(&loud_frames(210)), &skipped),
        Some(gap_opens as u64)
    );
}

#[test]
fn steady_room_noise_is_not_skipped_speech() {
    let mut buffer = frames_at(0.02, 20);
    buffer.extend(loud_frames(2));
    buffer.extend(frames_at(0.02, 30));
    let loudness = Loudness::of(&buffer);
    assert!(
        loudness.squares[0] > SILENCE_FLOOR,
        "the room noise sits over the silence floor"
    );

    assert_eq!(unheard_speech(&loudness, &[timed_word(20, 2)]), None);
}

#[test]
fn soft_speech_the_model_hears_late_survives_the_pause() {
    // Each soft stride opens on a syllable that breaks the quiet run,
    // as real speech does, so only the silence after reads as a
    // pause. The decode hears the soft speech only once the window
    // grows past where that pause would cut.
    let mut soft_stride = vec![400_i16; STRIDE];
    soft_stride[..TRIM_FRAME_SAMPLES].fill(4_000);
    let mut batches = vec![quiet_batch(); 5];
    batches.push(loud_batch());
    batches.extend(vec![soft_stride; 8]);
    batches.extend(vec![quiet_batch(); 20]);
    let (mut recording, pace) = paced(batches);
    let loud = f32::from(loud_batch()[0]) / crate::audio::PCM_SCALE;
    // The silence after the soft speech is long enough to cut by
    // stride 19.
    let hears_soft_speech_from = 22 * STRIDE;
    let one = TimedWord {
        start: 0.5,
        end: 0.6,
    };
    let two = TimedWord {
        start: 0.6,
        end: 1.4,
    };
    let run = run(
        AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            if !window.contains(&loud) {
                Hypothesis::new("")
            } else if window.len() < hears_soft_speech_from {
                Hypothesis::with_words("one", vec![one])
            } else {
                Hypothesis::with_words("one two", vec![one, two])
            }
        },
        |_| {},
    );

    assert_eq!(run.transcript(), "one two");
}

#[test]
fn a_word_heard_after_soft_background_goes_out_at_once() {
    // Background 16 dB under "a" sits between the words. "b" must
    // not wait for the cap.
    const SPOKEN: [Spoken; 2] = [("a", 8_000, 0.0, 0.4), ("b", 7_000, 2.0, 2.4)];
    let mut audio = spoken_audio(&SPOKEN, 8.0);
    audio[sample_at(0.6)..sample_at(1.6)].fill(1_200);
    let (mut recording, pace) = paced(strides(&audio));
    let mut b_delivered_at = None;
    run(
        AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| whole_hypothesis(&SPOKEN, window),
        |state| {
            if state.transcript.len() == 2 && b_delivered_at.is_none() {
                b_delivered_at = Some(state.decoded_end);
            }
        },
    );

    let b_delivered_at = b_delivered_at.expect("\"b\" is delivered");
    assert!(
        b_delivered_at <= sample_at(3.0) as u64,
        "\"b\" waited until {b_delivered_at}"
    );
}

#[test]
fn a_cap_keeps_a_provisional_phrase_for_the_closing_decode() {
    let edges = [0.0, 4.0, 4.2, 4.4, 4.6, 4.8, 5.0];
    for (duration, expected) in [(1.2, "rho-index.js"), (0.1, "row dash index dot jay")] {
        let mut recording = recorded(&vec![8_192; sample_at(5.2)]);
        let mut first = Some(
            Hypothesis::with_words(
                "open row dash index dot jay",
                edges
                    .windows(2)
                    .map(|pair| TimedWord {
                        start: pair[0],
                        end: pair[1],
                    })
                    .collect(),
            )
            .with_provisional_from(1),
        );
        let result = run(
            AgreementState::new(cadence(5_000), WindowOpening::Anywhere),
            &mut recording,
            None,
            |window| {
                if let Some(phrase) = first.take() {
                    return phrase;
                }
                let end = seconds_at(window.len());
                assert!(end >= 1.2, "the next decode must hear the whole phrase");
                Hypothesis::with_words(
                    "rho-index.js",
                    vec![TimedWord {
                        start: end - duration,
                        end,
                    }],
                )
            },
            |_| {},
        );
        assert_eq!(result.segments, ["open", expected]);
        assert_eq!(result.transcript(), format!("open {expected}"));
    }
}

#[test]
fn an_untimed_provisional_phrase_at_the_cap_leaves_room_for_new_speech() {
    let mut recording = recorded(&vec![8_192; 3 * STRIDE]);
    let mut answers = VecDeque::from([
        Hypothesis::new("open row").with_provisional_from(1),
        Hypothesis::new("now"),
    ]);
    let result = run(
        AgreementState::new(cadence(200), WindowOpening::Anywhere),
        &mut recording,
        None,
        |_| answers.pop_front().unwrap(),
        |_| {},
    );
    assert_eq!(result.windows, [2 * STRIDE, STRIDE]);
    assert_eq!(result.transcript(), "open row now");
}

#[test]
fn a_cap_cut_keeps_a_missed_word_before_skipped_speech() {
    // The first buffer hears only "a": "b" is too short to count as
    // skipped speech, "c" long enough. A cut at "c" would throw "b"
    // away.
    const SPOKEN: [Spoken; 3] = [
        ("a", 8_000, 0.0, 0.4),
        ("b", 6_000, 0.5, 0.8),
        ("c", 7_000, 0.9, 1.6),
    ];
    let audio = spoken_audio(&SPOKEN, 3.0);
    let (mut recording, pace) = paced(strides(&audio));
    // Only the first buffer misses the words after "a". The cap
    // bounds its windows; the windows after the cut open on the
    // lookback and are longer.
    let cap = sample_at(2.0);
    let run = run(
        AgreementState::new(cadence(2_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let (mut words, mut timings) = whole_words(&SPOKEN, window);
            if window.len() <= cap && words.first() == Some(&"a") {
                words.truncate(1);
                timings.truncate(1);
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |_| {},
    );

    assert_eq!(run.transcript(), "a b c");
}

#[test]
fn a_cap_cut_keeps_words_heard_after_skipped_speech_at_its_opening() {
    // A later buffer opens just before the chatter, too near to cut
    // before it. "b", heard after the chatter, must still go out at
    // the cap.
    const SPOKEN: [Spoken; 2] = [("a", 8_000, 0.0, 0.4), ("b", 7_000, 2.0, 2.4)];
    let mut audio = spoken_audio(&SPOKEN, 8.0);
    audio[sample_at(0.6)..sample_at(1.6)].fill(3_000);
    let (mut recording, pace) = paced(strides(&audio));
    let run = run(
        AgreementState::new(cadence(4_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| whole_hypothesis(&SPOKEN, window),
        |_| {},
    );

    assert_eq!(run.transcript(), "a b");
}

#[test]
fn a_word_heard_after_sound_no_decode_names_does_not_wait_for_the_cap() {
    // A laugh as loud as speech runs between the words. Every decode
    // hears "b" past it and names no word in it.
    const SPOKEN: [Spoken; 2] = [("a", 8_000, 0.0, 0.4), ("b", 7_000, 3.2, 3.6)];
    let mut audio = spoken_audio(&SPOKEN, 8.0);
    audio[sample_at(0.6)..sample_at(3.0)].fill(3_000);
    let (mut recording, pace) = paced(strides(&audio));
    let mut b_delivered_at = None;
    run(
        AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| whole_hypothesis(&SPOKEN, window),
        |state| {
            if state.transcript.len() == 2 && b_delivered_at.is_none() {
                b_delivered_at = Some(state.decoded_end);
            }
        },
    );

    let b_delivered_at = b_delivered_at.expect("\"b\" is delivered");
    assert!(
        b_delivered_at <= sample_at(4.5) as u64,
        "\"b\" waited until {b_delivered_at}"
    );
}

#[test]
fn a_word_past_skipped_sound_goes_out_when_the_speech_ends() {
    // The decode that agrees on "b" is the last before the speech ends,
    // so the cut to hear the laugh again is all that follows it.
    const SPOKEN: [Spoken; 2] = [("a", 8_000, 0.0, 0.4), ("b", 7_000, 3.2, 3.6)];
    let mut audio = spoken_audio(&SPOKEN, 8.0);
    audio[sample_at(0.6)..sample_at(3.0)].fill(3_000);
    let (mut recording, pace) = paced(strides(&audio));

    let run = run_within(
        Horizon::EndsAt(sample_at(3.8) as u64),
        AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| whole_hypothesis(&SPOKEN, window),
        |_| {},
    );

    assert_eq!(run.segments, ["a", "b"]);
}

#[test]
fn sound_no_decode_names_is_heard_again_once_however_it_falls() {
    const B: Spoken = ("b", 7_000, 3.2, 3.6);
    // Where "a" ends, then the laughs between the words.
    type Layout = (&'static str, f32, &'static [(f32, f32)]);
    let layouts: [Layout; 3] = [
        ("one laugh", 0.4, &[(0.6, 3.0)]),
        ("two laughs", 0.4, &[(0.6, 1.6), (2.0, 3.0)]),
        // The cut before it opens frames that straddle the laugh's start.
        ("a laugh opening off the frames", 0.404, &[(0.608, 3.0)]),
    ];
    let delivered: Vec<u64> = layouts
        .iter()
        .map(|&(_, a_ends, laughs)| {
            let spoken = [("a", 8_000, 0.0, a_ends), B];
            let mut audio = spoken_audio(&spoken, 8.0);
            for &(from, to) in laughs {
                audio[sample_at(from)..sample_at(to)].fill(3_000);
            }
            let (mut recording, pace) = paced(strides(&audio));
            let mut b_delivered_at = None;
            run(
                AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
                &mut recording,
                Some(&pace),
                |window| whole_hypothesis(&spoken, window),
                |state| {
                    if state.transcript.len() == 2 && b_delivered_at.is_none() {
                        b_delivered_at = Some(state.decoded_end);
                    }
                },
            );
            b_delivered_at.expect("\"b\" is delivered")
        })
        .collect();

    for ((layout, ..), at) in layouts.iter().zip(&delivered) {
        assert_eq!(*at, delivered[0], "\"b\" waited longer after {layout}");
    }
}

#[test]
fn rehearing_skipped_speech_keeps_the_word_waiting_for_a_third_match_before_it() {
    // All three words fit in one stride, so "before" has no head start.
    // The opening silence outlasts the lookback: only a cut lets the
    // decoder hear "missing" in a window shorter than the recording so far.
    const SPOKEN: [Spoken; 3] = [
        ("before", 8_000, 4.5, 4.8),
        ("missing", 7_000, 4.96, 5.6),
        ("after", 6_000, 5.75, 5.95),
    ];
    let cadence = cadence(20_000).with_agreement(1_500, 3).unwrap();
    let audio = spoken_audio(&SPOKEN, 9.0);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));
    let mut heard_to = 0;
    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            heard_to += cadence.stride_samples();
            if window.len() == heard_to {
                whole_hypothesis(&[SPOKEN[0], SPOKEN[2]], window)
            } else {
                whole_hypothesis(&SPOKEN, window)
            }
        },
        |state| {
            if state.decoded_end <= sample_at(7.5) as u64 {
                assert!(state.transcript.is_empty(), "only two predictions agree");
            }
        },
    );

    assert_eq!(run.segments.join(" "), "before missing after");
    assert_eq!(run.transcript(), "before missing after");
}

#[test]
fn speech_a_long_window_skipped_is_heard_by_the_buffer_cut_before_it() {
    // In a long window the model skips "missing" and hears "after". The
    // cut before "missing" opens shorter windows, which hear it, so
    // "after" does not go out ahead of it.
    const SPOKEN: [Spoken; 12] = [
        ("zero", 8_000, 0.0, 0.4),
        ("one", 7_800, 0.5, 0.9),
        ("two", 7_600, 1.0, 1.4),
        ("three", 7_400, 1.5, 1.9),
        ("four", 7_200, 2.0, 2.4),
        ("five", 7_000, 2.5, 2.9),
        ("six", 6_800, 3.0, 3.4),
        ("seven", 6_600, 3.5, 3.9),
        ("eight", 6_400, 4.0, 4.4),
        ("nine", 6_200, 4.5, 4.9),
        ("missing", 5_600, 5.0, 5.7),
        ("after", 5_200, 5.9, 6.3),
    ];
    let audio = spoken_audio(&SPOKEN, 9.0);
    let (mut recording, pace) = paced(strides(&audio));
    let mut after_delivered_at = None;
    let run = run(
        AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let (mut words, mut timings) = whole_words(&SPOKEN, window);
            if window.len() > sample_at(5.5)
                && let Some(skipped) = words.iter().position(|word| *word == "missing")
            {
                words.remove(skipped);
                timings.remove(skipped);
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |state| {
            if state
                .transcript
                .iter()
                .any(|segment| segment.contains("after"))
            {
                after_delivered_at.get_or_insert(state.decoded_end);
            }
        },
    );

    assert_eq!(
        run.transcript(),
        "zero one two three four five six seven eight nine missing after"
    );
    let after_delivered_at = after_delivered_at.expect("\"after\" is delivered");
    assert!(
        after_delivered_at <= sample_at(7.5) as u64,
        "\"after\" waited until {after_delivered_at}"
    );
}

#[test]
fn a_pause_opens_after_the_last_delivered_words_sound() {
    // A word timed from frame 0 into frame 3, whose sound runs on
    // to frame `loud`, then silence.
    let after = |loud: usize, quiet: usize| {
        let mut buffer = loud_frames(loud);
        buffer.extend(frames_at(0.0, quiet));
        Loudness::of(&buffer)
    };
    let word = 0..4;

    let cut = after(6, 16)
        .pause_after(word.clone(), 22)
        .expect("the pause opens inside the word's edge");
    assert_eq!(cut.at, (6 + 16 / 2) * TRIM_FRAME_SAMPLES);
    assert!(
        after(7, 16).pause_after(word.clone(), 23).is_none(),
        "no word accounts for sound past the edge"
    );
    assert!(after(3, 13).pause_after(word.clone(), 16).is_some());
    assert!(
        after(3, 13).pause_after(word, 15).is_none(),
        "the next word arrives before the pause runs long enough"
    );

    // The word's timing ran on into the silence after it.
    let late = 0..11;
    let cut = after(3, 16)
        .pause_after(late, 19)
        .expect("a late timed end still finds the pause");
    assert_eq!(cut.at, (3 + 16 / 2) * TRIM_FRAME_SAMPLES);
    assert!(
        after(3, 16).pause_after(0..20, 19).is_some(),
        "a timing may end past the last whole frame decoded"
    );
}

#[test]
fn speech_before_a_pause_is_the_words_own_past_a_neighbours_last_frames() {
    // Speech, a pause, then speech again, all inside one word's
    // timing. Only the length of the first speech tells which side
    // of the pause the word sounds on.
    let pause_after = |speech: usize| {
        let mut buffer = loud_frames(speech);
        buffer.extend(frames_at(0.0, 16));
        buffer.extend(loud_frames(8));
        Loudness::of(&buffer).pause_after(0..speech + 20, speech + 24)
    };

    assert!(pause_after(HEARD_MARGIN_FRAMES).is_none());
    let cut = pause_after(HEARD_MARGIN_FRAMES + 1).expect("the word sounds before the pause");
    assert_eq!(
        cut.at,
        (HEARD_MARGIN_FRAMES + 1 + 16 / 2) * TRIM_FRAME_SAMPLES
    );
}

#[test]
fn a_pause_cut_needs_a_real_pause_at_the_tail() {
    let speech = [0.5_f32; TRIM_FRAME_SAMPLES];
    let silence = [0.0_f32; TRIM_FRAME_SAMPLES];

    let mut buffer = Vec::new();
    buffer.extend_from_slice(&speech);
    buffer.extend_from_slice(&speech);
    buffer.extend_from_slice(&speech);
    buffer.extend_from_slice(&silence.repeat(16)[..]);

    let cut = Loudness::of(&buffer)
        .trailing_pause()
        .expect("five hundred ms of silence is a pause");
    assert_eq!(cut.at, (3 + 16 / 2) * TRIM_FRAME_SAMPLES);

    let mut short = Vec::new();
    short.extend_from_slice(&speech);
    short.extend_from_slice(&silence.repeat(12)[..]);
    assert!(
        Loudness::of(&short).trailing_pause().is_none(),
        "300 ms is not a pause"
    );

    // A pause with speech after it is a dip inside a sentence, and
    // cutting there would re-deliver words the trim forgot.
    let mut mid = Vec::new();
    mid.extend_from_slice(&speech);
    mid.extend_from_slice(&silence.repeat(16)[..]);
    mid.extend_from_slice(&speech);
    assert!(
        Loudness::of(&mid).trailing_pause().is_none(),
        "a pause that does not reach the tail is not a stop"
    );

    assert!(
        Loudness::of(&speech).trailing_pause().is_none(),
        "constant speech has no pause"
    );
}

#[test]
fn a_mark_read_at_a_cut_never_reaches_the_words_after_it() {
    // After the cut, one decode hears "file" go on from "the". A later
    // one loses "file" and ends the sentence on "the". "the" went out
    // before the cut, so that period may not follow it.
    const SPOKEN: [Spoken; 3] = [
        ("open", 8_000, 0.0, 0.4),
        ("the", 7_000, 0.5, 0.8),
        ("file", 6_000, 2.3, 2.7),
    ];
    let mut heard_file = 0;
    let run = replay(cadence(20_000), &SPOKEN, 4.0, |window| {
        let (words, timings) = whole_words(&SPOKEN, window);
        let text = match words.as_slice() {
            ["open"] => "open",
            ["open", "the"] => "open the",
            ["open", "the", "file"] | ["the", "file"] => {
                heard_file += 1;
                if heard_file == 1 {
                    return Hypothesis::with_words(words.join(" "), timings);
                }
                let kept = timings[..timings.len() - 1].to_vec();
                let mut text = words[..words.len() - 1].join(" ");
                text.push('.');
                return Hypothesis::with_words(text, kept);
            }
            ["file"] => "File.",
            _ => "",
        };
        Hypothesis::with_words(text, timings)
    });

    assert_eq!(run.segments, ["open", "the", "file"]);
    assert_eq!(
        run.ended_before,
        [
            HeardBoundary::Unknown,
            HeardBoundary::GoesOn,
            HeardBoundary::Ended
        ]
    );
}

#[test]
fn a_final_buffer_whose_speech_has_no_words_is_redecoded() {
    const SPOKEN: [Spoken; 2] = [("hello", 8_000, 1.0, 1.4), ("world", 7_000, 1.5, 2.1)];
    let audio = spoken_audio(&SPOKEN, 2.5);
    let mut calls = 0;

    let run = replay_finished(&audio, |window| {
        calls += 1;
        if window.len() >= sample_at(2.4) {
            Hypothesis::new("")
        } else {
            whole_hypothesis(&SPOKEN, window)
        }
    });

    assert_eq!(calls, 2);
    assert_eq!(run.transcript(), "hello world");
}

#[test]
fn a_final_decode_that_skips_speech_between_words_redecodes_the_gap() {
    const SPOKEN: [Spoken; 3] = [
        ("before", 8_000, 0.0, 0.4),
        ("missing", 7_000, 0.6, 1.3),
        ("after", 6_000, 1.5, 1.9),
    ];
    let audio = spoken_audio(&SPOKEN, 2.2);

    let run = replay_finished(&audio, |window| {
        let (mut words, mut timings) = whole_words(&SPOKEN, window);
        if window.len() >= sample_at(2.1) {
            drop_word(&mut words, &mut timings, "missing");
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.segments, ["before", "missing after"]);
    assert_eq!(run.transcript(), "before missing after");
}

#[test]
fn a_final_redecode_starts_before_a_short_missed_word_ahead_of_skipped_speech() {
    const SPOKEN: [Spoken; 3] = [
        ("a", 8_000, 0.0, 0.4),
        ("b", 6_000, 0.5, 0.8),
        ("c", 7_000, 0.9, 1.6),
    ];
    let audio = spoken_audio(&SPOKEN, 2.0);

    let run = replay_finished(&audio, |window| {
        let (mut words, mut timings) = whole_words(&SPOKEN, window);
        if words.first() == Some(&"a") {
            words.truncate(1);
            timings.truncate(1);
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.transcript(), "a b c");
}

#[test]
fn unrecovered_skipped_speech_at_finish_still_delivers_trailing_words_once() {
    const SPOKEN: [Spoken; 2] = [("before", 8_000, 0.0, 0.4), ("after", 6_000, 1.8, 2.2)];
    let mut audio = spoken_audio(&SPOKEN, 2.5);
    audio[sample_at(0.6)..sample_at(1.5)].fill(3_000);
    let mut calls = 0;

    let run = replay_finished(&audio, |window| {
        calls += 1;
        if calls == 1 {
            whole_hypothesis(&SPOKEN, window)
        } else {
            Hypothesis::new("")
        }
    });

    assert_eq!(calls, 2);
    assert_eq!(run.segments, ["before", "after"]);
    assert_eq!(run.transcript(), "before after");
}

#[test]
fn skipped_speech_before_horizon_end_is_redecoded() {
    const SPOKEN: [Spoken; 3] = [
        ("before", 8_000, 0.0, 0.4),
        ("missing", 7_000, 0.6, 1.3),
        ("after", 6_000, 1.5, 1.9),
    ];
    let cadence = Cadence::from_millis(500, 20_000);
    let audio = spoken_audio(&SPOKEN, 3.0);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));

    let run = run_within(
        Horizon::EndsAt(sample_at(2.4) as u64),
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let (mut words, mut timings) = whole_words(&SPOKEN, window);
            if window.len() >= sample_at(2.0) {
                drop_word(&mut words, &mut timings, "missing");
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |_| {},
    );

    assert_eq!(run.segments.join(" "), "before missing after");
}

#[test]
fn cap_cut_followed_by_tail_decodes_the_new_buffer() {
    const SPOKEN: [Spoken; 3] = [
        ("before", 8_000, 0.0, 0.4),
        ("missing", 7_000, 0.6, 1.3),
        ("after", 6_000, 1.5, 1.9),
    ];
    let cadence = Cadence::from_millis(500, 2_000);
    let audio = spoken_audio(&SPOKEN, 2.0);
    let mut batches = strides_of(cadence, &audio);
    batches.push(Vec::new());
    let (mut recording, pace) = paced(batches);

    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let (mut words, mut timings) = whole_words(&SPOKEN, window);
            if window.len() >= sample_at(1.4)
                && window.len() <= sample_at(2.0)
                && words.first() == Some(&"before")
            {
                drop_word(&mut words, &mut timings, "missing");
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |_| {},
    );

    assert_eq!(run.transcript(), "before missing after");
}

#[test]
fn rehear_skipped_followed_by_tail_decodes_the_new_buffer() {
    const SPOKEN: [Spoken; 3] = [
        ("before", 8_000, 0.0, 0.4),
        ("missing", 7_000, 0.6, 1.3),
        ("after", 6_000, 1.5, 1.9),
    ];
    let audio = spoken_audio(&SPOKEN, 2.0);
    let batches = vec![
        audio[..sample_at(1.95)].to_vec(),
        audio[sample_at(1.95)..].to_vec(),
        Vec::new(),
    ];
    let cadence = Cadence::from_millis(50, 20_000);
    let (mut recording, pace) = paced(batches);
    let mut calls = 0;

    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            calls += 1;
            let (mut words, mut timings) = whole_words(&SPOKEN, window);
            if calls <= 2 {
                drop_word(&mut words, &mut timings, "missing");
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |_| {},
    );

    assert_eq!(run.transcript(), "before missing after");
}

#[test]
fn a_final_redecode_does_not_repeat_a_delivered_word_whose_audio_trails() {
    const SPOKEN: [Spoken; 2] = [("before", 8_000, 0.0, 0.48), ("world", 7_000, 0.7, 1.4)];
    let audio = spoken_audio(&SPOKEN, 1.6);
    let mut calls = 0;

    let run = replay_finished(&audio, |_window| {
        calls += 1;
        if calls == 1 {
            Hypothesis::with_words(
                "before",
                vec![TimedWord {
                    start: 0.0,
                    end: 0.4,
                }],
            )
        } else {
            Hypothesis::with_words(
                "before world",
                vec![
                    TimedWord {
                        start: 0.0,
                        end: 0.08,
                    },
                    TimedWord {
                        start: 0.2,
                        end: 0.9,
                    },
                ],
            )
        }
    });

    assert_eq!(calls, 2);
    assert_eq!(run.transcript(), "before world");
}

#[test]
fn a_shorter_final_redecode_keeps_already_heard_trailing_words() {
    const SPOKEN: [Spoken; 4] = [
        ("before", 8_000, 0.0, 0.4),
        ("missing", 7_000, 0.6, 1.3),
        ("after1", 6_000, 1.8, 2.0),
        ("after2", 5_000, 2.05, 2.25),
    ];
    let audio = spoken_audio(&SPOKEN, 2.5);
    let mut calls = 0;

    let run = replay_finished(&audio, |window| {
        calls += 1;
        let (mut words, mut timings) = whole_words(&SPOKEN, window);
        if calls == 1 {
            drop_word(&mut words, &mut timings, "missing");
        } else {
            words.retain(|word| *word == "missing");
            timings.truncate(words.len());
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(calls, 2);
    assert_eq!(run.transcript(), "before missing after1 after2");
}

#[test]
fn a_final_redecode_preserves_the_sentence_boundary_before_it() {
    const SPOKEN: [Spoken; 3] = [
        ("We", 8_000, 0.0, 0.2),
        ("should", 7_000, 0.25, 0.45),
        ("after", 6_000, 1.6, 2.0),
    ];
    let cadence = Cadence::from_millis(800, 20_000);
    let mut audio = spoken_audio(&SPOKEN, 2.4);
    audio[sample_at(0.6)..sample_at(1.4)].fill(3_000);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));

    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let (words, timings) = whole_words(&SPOKEN, window);
            match words.as_slice() {
                ["We", "should"] => Hypothesis::with_words("We should.", timings),
                ["We", "should", "after"] => Hypothesis::with_words("We should after.", timings),
                _ => Hypothesis::new(""),
            }
        },
        |_| {},
    );

    assert_eq!(run.segments, ["We should.", "after."]);
    assert_eq!(
        run.ended_before,
        [HeardBoundary::Unknown, HeardBoundary::GoesOn]
    );
}

#[test]
fn an_untimed_final_redecode_keeps_words_that_match_earlier_delivered_text() {
    const SPOKEN: [Spoken; 5] = [
        ("I", 8_000, 0.0, 0.15),
        ("want", 7_500, 0.2, 0.35),
        ("to", 7_000, 0.4, 0.55),
        ("go", 6_500, 0.6, 0.75),
        ("home", 6_000, 1.0, 1.7),
    ];
    let audio = spoken_audio(&SPOKEN, 2.0);
    let mut calls = 0;

    let run = replay_finished(&audio, |window| {
        calls += 1;
        if calls == 1 {
            let (mut words, mut timings) = whole_words(&SPOKEN, window);
            words.truncate(4);
            timings.truncate(4);
            Hypothesis::with_words(words.join(" "), timings)
        } else {
            Hypothesis::new("go home")
        }
    });

    assert_eq!(calls, 2);
    assert_eq!(run.transcript(), "I want to go go home");
}

#[test]
fn sub_floor_silence_does_not_trigger_a_final_redecode() {
    let mut samples = vec![0.0_f32; sample_at(0.5)];
    samples.extend(vec![0.0001_f32; sample_at(1.0)]);
    let mut recording = RecordingReader::from_samples(&samples);
    let mut calls = 0;

    let run = run(
        AgreementState::new(Cadence::from_millis(100, 20_000), WindowOpening::Anywhere),
        &mut recording,
        None,
        |_| {
            calls += 1;
            Hypothesis::new("")
        },
        |_| {},
    );

    assert_eq!(calls, 1);
    assert_eq!(run.final_transcript, None);
}

#[test]
fn quiet_speech_in_a_quiet_room_triggers_a_final_redecode() {
    let mut samples = vec![0.0_f32; sample_at(0.5)];
    samples.extend(vec![0.001_f32; sample_at(1.0)]);
    let mut recording = RecordingReader::from_samples(&samples);
    let mut calls = 0;

    let _ = run(
        AgreementState::new(Cadence::from_millis(100, 20_000), WindowOpening::Anywhere),
        &mut recording,
        None,
        |_| {
            calls += 1;
            Hypothesis::new("")
        },
        |_| {},
    );

    assert_eq!(calls, 2);
}

#[test]
fn a_short_empty_on_lead_in_press_gets_the_closing_pad_on_tail() {
    const SPOKEN: [Spoken; 1] = [("hello", 8_000, 0.2, 0.95)];
    let audio = spoken_audio(&SPOKEN, 1.0);
    let cadence = Cadence::from_millis(500, 20_000);
    let mut batches = strides_of(cadence, &audio);
    batches.push(Vec::new());
    let (mut recording, pace) = paced(batches);
    let mut saw_pad = false;

    let run = run(
        AgreementState::new(cadence, ON_LEAD_IN),
        &mut recording,
        Some(&pace),
        |window| {
            if window.len() > sample_at(1.5) {
                saw_pad = true;
                whole_hypothesis(&SPOKEN, window)
            } else {
                Hypothesis::new("")
            }
        },
        |_| {},
    );

    assert!(saw_pad);
    assert_eq!(run.transcript(), "hello");
}

#[test]
fn a_stretched_discarded_prefix_does_not_hide_skipped_speech() {
    const SPOKEN: [Spoken; 5] = [
        ("see", 8_000, 0.5, 0.8),
        ("said", 7_500, 0.9, 1.3),
        ("uncas", 7_000, 1.3, 1.9),
        ("pointing", 6_500, 2.0, 2.4),
        ("north", 6_000, 2.4, 2.8),
    ];
    let mut collapsed = 0;

    let run = replay(Cadence::from_millis(500, 20_000), &SPOKEN, 4.5, |window| {
        let (words, timings) = whole_words(&SPOKEN, window);
        if window.len() <= sample_at(1.5) && words.first() == Some(&"see") {
            return Hypothesis::with_words("see", vec![timings[0]]);
        }
        if window.len() < sample_at(3.0) {
            return Hypothesis::new("");
        }
        if words.as_slice() == ["see", "said", "uncas", "pointing", "north"]
            && timings[0].start == 0.5
            && collapsed < 2
        {
            collapsed += 1;
            return Hypothesis::with_words(
                "'s pointing north",
                vec![
                    TimedWord {
                        start: timings[0].start,
                        end: timings[2].end,
                    },
                    timings[3],
                    timings[4],
                ],
            );
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(collapsed, 2);
    assert_eq!(run.transcript(), "see said uncas pointing north");
}

#[test]
fn a_retimed_delivered_word_is_not_treated_as_skipped_speech() {
    const SPOKEN: [Spoken; 2] = [("hello", 8_000, 0.5, 1.6), ("world", 7_000, 1.7, 2.1)];
    let audio = spoken_audio(&SPOKEN, 3.0);
    let cadence = Cadence::from_millis(500, 20_000);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));
    let mut narrowed = 0;
    let mut cuts = 0;

    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            if window.len() >= sample_at(1.0) && window.len() < sample_at(2.0) {
                narrowed += 1;
                Hypothesis::with_words(
                    "hello",
                    vec![TimedWord {
                        start: 0.5,
                        end: 0.8,
                    }],
                )
            } else {
                whole_hypothesis(&SPOKEN, window)
            }
        },
        |state| {
            if state.buffer.start() > 0 {
                cuts += 1;
            }
        },
    );

    assert!(narrowed >= 2);
    assert_eq!(cuts, 0);
    assert_eq!(run.transcript(), "hello world");
}

#[test]
fn an_untimed_repeat_of_delivered_words_does_not_report_skipped_speech() {
    const SPOKEN: [Spoken; 1] = [("hello", 8_000, 0.2, 1.2)];
    let mut calls = 0;

    let run = replay(Cadence::from_millis(500, 20_000), &SPOKEN, 2.0, |_| {
        calls += 1;
        Hypothesis::new("hello")
    });

    assert_eq!(calls, 4);
    assert_eq!(run.transcript(), "hello");
}

#[test]
fn delivering_past_reheard_skipped_does_not_mask_later_skipped_speech() {
    const SPOKEN: [Spoken; 4] = [
        ("start", 8_000, 0.0, 0.4),
        ("noise", 7_500, 0.6, 1.3),
        ("middle", 7_000, 1.5, 1.9),
        ("ending", 6_500, 2.3, 3.0),
    ];
    let mut final_retry = false;

    let run = replay(Cadence::from_millis(500, 20_000), &SPOKEN, 3.5, |window| {
        let (mut words, mut timings) = whole_words(&SPOKEN, window);
        drop_word(&mut words, &mut timings, "noise");
        if words.last() == Some(&"ending") {
            if window.len() < sample_at(2.0) {
                final_retry = true;
            } else {
                drop_word(&mut words, &mut timings, "ending");
            }
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert!(final_retry);
    assert_eq!(run.transcript(), "start middle ending");
}

#[test]
fn trailing_decay_within_heard_margin_of_delivered_word_is_not_skipped() {
    const SPOKEN: [Spoken; 1] = [("hello", 8_000, 0.5, 0.8)];
    let mut audio = spoken_audio(&SPOKEN, 1.5);
    audio[sample_at(0.8)..sample_at(0.8) + 17 * TRIM_FRAME_SAMPLES].fill(6_000);
    let cadence = Cadence::from_millis(500, 20_000);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));
    let mut calls = 0;

    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            calls += 1;
            whole_hypothesis(&SPOKEN, window)
        },
        |_| {},
    );

    assert_eq!(calls, 3);
    assert_eq!(run.transcript(), "hello");
}

#[test]
fn a_spelling_equivalent_delivered_word_retimes_without_triggering_skipped_speech() {
    const SPOKEN: [Spoken; 2] = [("one", 8_000, 0.5, 1.6), ("world", 7_000, 1.7, 2.1)];
    let audio = spoken_audio(&SPOKEN, 3.0);
    let cadence = Cadence::from_millis(500, 20_000);
    let (mut recording, pace) = paced(strides_of(cadence, &audio));
    let mut cuts = 0;

    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            if window.len() >= sample_at(1.0) && window.len() < sample_at(2.0) {
                Hypothesis::with_words(
                    "1",
                    vec![TimedWord {
                        start: 0.5,
                        end: 0.8,
                    }],
                )
            } else {
                whole_hypothesis(&SPOKEN, window)
            }
        },
        |state| {
            if state.buffer.start() > 0 {
                cuts += 1;
            }
        },
    );

    assert_eq!(cuts, 0);
    assert_eq!(run.transcript(), "1 world");
}

const CAP_CADENCE: Cadence = Cadence::from_millis(500, 2_000);

fn replay_at_cap(
    spoken: &[Spoken],
    seconds: f32,
    revise: impl FnOnce(&mut Vec<&'static str>, &mut Vec<TimedWord>),
    mut inspect: impl FnMut(&AgreementState),
) -> Run {
    let audio = spoken_audio(spoken, seconds);
    let (mut recording, pace) = paced(strides_of(CAP_CADENCE, &audio));
    let cap = CAP_CADENCE.max_buffer_samples();
    let mut first_cap = Some(revise);
    run(
        AgreementState::new(CAP_CADENCE, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let (mut words, mut timings) = whole_words(spoken, window);
            if window.len() == cap
                && let Some(revise) = first_cap.take()
            {
                revise(&mut words, &mut timings);
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |state| {
            if state.decoded_end == cap as u64 {
                inspect(state);
            }
        },
    )
}

#[test]
fn a_cap_cut_defers_unconfirmed_edge_words_when_buffer_has_delivered() {
    const SPOKEN: [Spoken; 6] = [
        ("is", 8_000, 0.0, 0.4),
        ("sunny", 7_500, 0.45, 0.9),
        ("with", 7_000, 0.95, 1.35),
        ("a", 6_800, 1.4, 1.65),
        ("light", 6_500, 1.7, 2.1),
        ("breeze", 6_000, 2.15, 2.6),
    ];
    let mut cap_cut_seen = false;

    let run = replay_at_cap(
        &SPOKEN,
        3.2,
        |words, timings| {
            words.push("afternoon.");
            timings.push(TimedWord {
                start: 1.7,
                end: 1.98,
            });
        },
        |state| cap_cut_seen |= state.buffer.start() > 0,
    );

    assert!(cap_cut_seen);
    assert_eq!(run.transcript(), "is sunny with a light breeze");
}

#[test]
fn a_finished_recording_revises_clipped_words_timed_before_the_last_stride() {
    const SPOKEN: [Spoken; 4] = [
        ("calls", 8_000, 0.0, 0.65),
        ("for", 7_000, 0.7, 1.35),
        ("rain", 6_000, 1.7, 2.15),
        ("tomorrow", 5_000, 2.2, 2.6),
    ];
    let mut recording = recorded(&spoken_audio(&SPOKEN, 3.0));
    let run = run(
        AgreementState::new(Cadence::from_millis(100, 2_000), WindowOpening::Anywhere),
        &mut recording,
        None,
        |window| {
            let (mut words, mut timings) = whole_words(&SPOKEN, window);
            if window.len() == sample_at(2.0) {
                words.extend(["the", "water"]);
                timings.extend(
                    [TimedWord {
                        start: 1.8,
                        end: 1.8,
                    }; 2],
                );
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |_| {},
    );

    assert_eq!(run.segments, ["calls for", "rain tomorrow"]);
    assert_eq!(run.transcript(), "calls for rain tomorrow");
}

#[test]
fn a_forced_prefix_cannot_confirm_the_next_word_in_its_place() {
    const SPOKEN: [Spoken; 2] = [("turn", 8_000, 0.9, 1.4), ("left", 7_000, 1.6, 1.9)];
    let cadence = cadence(2_000).with_agreement(500, 3).unwrap();
    let run = replay(cadence, &SPOKEN, 3.0, |window| {
        let (mut words, timings) = whole_words(&SPOKEN, window);
        if window.len() <= sample_at(2.5) && words == ["turn", "left"] {
            words[1] = "right";
        }
        Hypothesis::with_words(words.join(" "), timings)
    });

    assert_eq!(run.segments, ["turn", "left"]);
    assert_eq!(run.transcript(), "turn left");
}

#[test]
fn a_cap_cut_flushes_when_nothing_delivered_in_buffer_even_if_carried_word_retimes() {
    const SPOKEN: [Spoken; 7] = [
        ("alpha", 8_000, 0.0, 0.5),
        ("beta", 7_500, 0.6, 1.1),
        ("gamma", 7_000, 1.2, 1.8),
        ("delta", 6_500, 2.0, 2.5),
        ("epsilon", 6_000, 2.6, 3.1),
        ("zeta", 5_500, 3.2, 3.7),
        ("eta", 5_000, 3.8, 4.3),
    ];
    let mut recording = recorded(&spoken_audio(&SPOKEN, 4.5));
    let mut calls = 0;

    let run = run(
        AgreementState::new(CAP_CADENCE, WindowOpening::Anywhere),
        &mut recording,
        None,
        |window| {
            calls += 1;
            let (words, mut timings) = whole_words(&SPOKEN, window);
            if calls == 2
                && let Some(index) = words.iter().position(|&word| word == "gamma")
            {
                timings[index].end += 0.15;
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |_| {},
    );

    assert_eq!(calls, 3);
    assert_eq!(run.transcript(), "alpha beta gamma delta epsilon zeta eta");
}

const ALPHA: Spoken = ("alpha", 8_000, 0.0, 0.4);
const BETA: Spoken = ("beta", 7_500, 0.45, 0.85);
const GAMMA: Spoken = ("gamma", 7_000, 0.9, 1.3);
const EPSILON: Spoken = ("epsilon", 6_000, 1.95, 2.4);

#[test]
fn a_cap_cut_clamps_before_a_waiting_word_when_last_delivered_word_is_timed_late() {
    let delta = ("delta", 6_500, 1.4, 1.85);
    let mut cut_at_cap = None;

    let run = replay_at_cap(
        &[ALPHA, BETA, GAMMA, delta, EPSILON],
        3.0,
        |_, timings| timings[2].end = 1.9,
        |state| cut_at_cap = Some(state.buffer.start()),
    );

    let cut = cut_at_cap.expect("buffer hits cap at 2.0 s");
    assert_eq!(cut, sample_at(1.4) as u64);
    assert_eq!(run.transcript(), "alpha beta gamma delta epsilon");
}

#[test]
fn an_ignored_cap_decode_still_drops_unrepeated_waiting_words_at_horizon_end() {
    const SPOKEN: [Spoken; 2] = [ALPHA, BETA];
    let audio = spoken_audio(&SPOKEN, 3.0);
    let (mut recording, pace) = paced(strides_of(CAP_CADENCE, &audio));
    let mut calls = 0;

    let run = run_within(
        Horizon::EndsAt(sample_at(2.0) as u64),
        AgreementState::new(CAP_CADENCE, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            calls += 1;
            match calls {
                1 | 2 => whole_hypothesis(&SPOKEN, window),
                3 => Hypothesis::with_words("alpha ghost", whole_words(&SPOKEN, window).1),
                _ => Hypothesis::new(""),
            }
        },
        |_| {},
    );

    assert_eq!(calls, 4);
    assert_eq!(run.segments, ["alpha"]);
}

#[test]
fn a_cap_cut_keeps_carried_waiting_words_that_repeat_delivered_text() {
    const SPOKEN: [Spoken; 5] = [
        ALPHA,
        BETA,
        GAMMA,
        ("delta", 6_500, 1.4, 1.6),
        ("gamma", 6_000, 1.65, 1.85),
    ];
    let audio = spoken_audio(&SPOKEN, 2.0);
    let mut batches = strides_of(CAP_CADENCE, &audio);
    batches.push(Vec::new());
    let (mut recording, pace) = paced(batches);

    let run = run(
        AgreementState::new(CAP_CADENCE, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |window| {
            let (words, mut timings) = whole_words(&SPOKEN, window);
            if window.len() == sample_at(2.0) {
                timings[2].end = 1.9;
            }
            Hypothesis::with_words(words.join(" "), timings)
        },
        |_| {},
    );

    assert_eq!(run.transcript(), "alpha beta gamma delta gamma");
}

#[test]
fn a_cap_cut_flushes_when_first_waiting_word_loses_timing() {
    let delta = ("delta", 6_500, 1.4, 1.85);
    let mut flushed_at_cap = false;

    let run = replay_at_cap(
        &[ALPHA, BETA, GAMMA, delta, EPSILON],
        3.0,
        |words, timings| {
            // Changing "gamma" keeps the untimed decode from confirming it.
            words[2] = "gammer";
            timings[2] = TimedWord {
                start: 1.85,
                end: 1.4,
            };
        },
        |state| {
            flushed_at_cap |= state
                .transcript
                .iter()
                .any(|segment| segment.contains("delta"));
        },
    );

    assert!(flushed_at_cap);
    assert_eq!(run.transcript(), "alpha beta gammer delta epsilon");
}

#[test]
fn a_closing_pad_decode_retracts_phantom_words_and_revises_partial_tails() {
    let retract = {
        const SPOKEN: [Spoken; 2] = [("yes", 8_000, 0.1, 0.4), ("suppressed", 7_500, 0.5, 1.1)];
        let audio = spoken_audio(&SPOKEN, 1.5);
        let cadence = Cadence::from_millis(500, 20_000);
        let mut batches = strides_of(cadence, &audio);
        batches.push(Vec::new());
        let (mut recording, pace) = paced(batches);
        run(
            AgreementState::new(cadence, ON_LEAD_IN),
            &mut recording,
            Some(&pace),
            |window| {
                if window.len() > sample_at(2.0) {
                    Hypothesis::with_words(
                        "Yes, suppressed.",
                        vec![
                            TimedWord {
                                start: 1.0,
                                end: 1.4,
                            },
                            TimedWord {
                                start: 1.5,
                                end: 2.2,
                            },
                        ],
                    )
                } else if window.len() >= sample_at(1.5) {
                    Hypothesis::with_words(
                        "Yes, suppressed, yes.",
                        vec![
                            TimedWord {
                                start: 0.1,
                                end: 0.4,
                            },
                            TimedWord {
                                start: 0.5,
                                end: 1.1,
                            },
                            TimedWord {
                                start: 1.2,
                                end: 1.4,
                            },
                        ],
                    )
                } else {
                    Hypothesis::with_words(
                        "Yes, suppressed",
                        vec![
                            TimedWord {
                                start: 0.1,
                                end: 0.4,
                            },
                            TimedWord {
                                start: 0.5,
                                end: 1.1,
                            },
                        ],
                    )
                }
            },
            |_| {},
        )
    };
    assert_eq!(retract.transcript(), "Yes, suppressed");

    let revise = {
        const SPOKEN: [Spoken; 2] = [("is", 8_000, 0.1, 0.4), ("nothing", 7_500, 0.5, 1.4)];
        let audio = spoken_audio(&SPOKEN, 1.5);
        let cadence = Cadence::from_millis(500, 20_000);
        let mut batches = strides_of(cadence, &audio);
        batches.push(Vec::new());
        let (mut recording, pace) = paced(batches);
        run(
            AgreementState::new(cadence, ON_LEAD_IN),
            &mut recording,
            Some(&pace),
            |window| {
                if window.len() > sample_at(2.0) {
                    Hypothesis::with_words(
                        "is nothing.",
                        vec![
                            TimedWord {
                                start: 1.0,
                                end: 1.4,
                            },
                            TimedWord {
                                start: 1.6,
                                end: 2.5,
                            },
                        ],
                    )
                } else if window.len() >= sample_at(1.5) {
                    Hypothesis::with_words(
                        "is not necessary.",
                        vec![
                            TimedWord {
                                start: 0.1,
                                end: 0.4,
                            },
                            TimedWord {
                                start: 0.5,
                                end: 0.8,
                            },
                            TimedWord {
                                start: 0.9,
                                end: 1.3,
                            },
                        ],
                    )
                } else {
                    Hypothesis::with_words(
                        "is",
                        vec![TimedWord {
                            start: 0.1,
                            end: 0.4,
                        }],
                    )
                }
            },
            |_| {},
        )
    };
    assert_eq!(revise.transcript(), "is nothing.");
}
