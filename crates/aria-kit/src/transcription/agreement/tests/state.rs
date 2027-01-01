use super::*;

#[test]
fn a_live_edge_written_number_waits_to_revise_into_a_larger_amount() {
    let stride = 8_000;
    let (mut recording, pace) = paced(vec![vec![8_192; stride]; 7]);
    let state = AgreementState::new(Cadence::from_millis(500, 20_000), WindowOpening::Anywhere);
    let rated = TimedWord {
        start: 0.0,
        end: 0.2,
    };
    let at = TimedWord {
        start: 0.2,
        end: 0.4,
    };
    let mut step = 0;
    let run = run(
        state,
        &mut recording,
        Some(&pace),
        |_| {
            step += 1;
            match step {
                1 | 2 => Hypothesis::with_words(
                    "rated at 200.",
                    vec![
                        rated,
                        at,
                        TimedWord {
                            start: 0.4,
                            end: 0.7,
                        },
                    ],
                ),
                3 => Hypothesis::with_words(
                    "rated at 250.",
                    vec![
                        rated,
                        at,
                        TimedWord {
                            start: 0.5,
                            end: 1.2,
                        },
                    ],
                ),
                4 => Hypothesis::with_words(
                    "rated at 250,000.",
                    vec![
                        rated,
                        at,
                        TimedWord {
                            start: 0.6,
                            end: 1.8,
                        },
                    ],
                ),
                5 => Hypothesis::with_words(
                    "rated at $250,000.",
                    vec![
                        rated,
                        at,
                        TimedWord {
                            start: 0.6,
                            end: 2.1,
                        },
                    ],
                ),
                _ => Hypothesis::with_words(
                    "rated at $250,000, some others too.",
                    vec![
                        rated,
                        at,
                        TimedWord {
                            start: 0.6,
                            end: 2.2,
                        },
                        TimedWord {
                            start: 2.5,
                            end: 2.7,
                        },
                        TimedWord {
                            start: 2.7,
                            end: 3.0,
                        },
                        TimedWord {
                            start: 3.0,
                            end: 3.3,
                        },
                    ],
                ),
            }
        },
        |_| {},
    );
    assert_eq!(run.transcript(), "rated at $250,000, some others too.");
    assert!(!run.segments.iter().any(|s| s.contains("200")));
}

#[test]
fn a_trailing_number_releases_once_a_pause_follows_it() {
    let mut batches = vec![loud_batch(); 4];
    batches.extend(vec![quiet_batch(); 6]);
    batches.extend(vec![loud_batch(); 2]);
    let (mut recording, pace) = paced(batches);
    let state = AgreementState::new(cadence(5_000), WindowOpening::Anywhere);
    let step = std::cell::Cell::new(0);
    let mut delivered_during_speech = false;
    let mut delivered_after_pause = false;
    let run = run(
        state,
        &mut recording,
        Some(&pace),
        |_| {
            let next = step.get() + 1;
            step.set(next);
            if next <= 10 {
                Hypothesis::with_words(
                    "rated at 200.",
                    vec![
                        TimedWord {
                            start: 0.0,
                            end: 0.12,
                        },
                        TimedWord {
                            start: 0.12,
                            end: 0.22,
                        },
                        TimedWord {
                            start: 0.22,
                            end: 0.38,
                        },
                    ],
                )
            } else {
                Hypothesis::with_words(
                    "rated at 200. next.",
                    vec![
                        TimedWord {
                            start: 0.0,
                            end: 0.12,
                        },
                        TimedWord {
                            start: 0.12,
                            end: 0.22,
                        },
                        TimedWord {
                            start: 0.22,
                            end: 0.38,
                        },
                        TimedWord {
                            start: 1.0,
                            end: 1.18,
                        },
                    ],
                )
            }
        },
        |state| {
            if state.transcript.iter().any(|word| word.contains("200")) {
                if step.get() <= 4 {
                    delivered_during_speech = true;
                } else if step.get() <= 10 {
                    delivered_after_pause = true;
                }
            }
        },
    );
    assert!(!delivered_during_speech);
    assert!(delivered_after_pause);
    assert_eq!(run.transcript(), "rated at 200. next.");
}

#[test]
fn a_closing_pad_preserves_an_agreed_number_allows_revision_and_drops_a_guess() {
    let run_case = |closing: &'static str, guess_only: bool| {
        let batches = if guess_only {
            vec![loud_batch(), loud_batch(), loud_batch(), Vec::new()]
        } else {
            vec![loud_batch(), loud_batch(), Vec::new()]
        };
        let (mut recording, pace) = paced(batches);
        let state = AgreementState::new(cadence(5_000), ON_LEAD_IN);
        let mut step = 0;
        run(
            state,
            &mut recording,
            Some(&pace),
            |audio| {
                if audio.starts_with(&[0.0]) {
                    return Hypothesis::new(closing);
                }
                step += 1;
                if guess_only && step <= 2 {
                    Hypothesis::new("rated at")
                } else {
                    Hypothesis::new("rated at 200")
                }
            },
            |_| {},
        )
        .transcript()
        .to_owned()
    };

    assert_eq!(run_case("rated at", false), "rated at 200");
    assert_eq!(run_case("rated at 250", false), "rated at 250");
    assert_eq!(run_case("rated at", true), "rated at");
}

#[test]
fn a_direct_written_number_revision_requires_overlapping_audio() {
    let replay = |replacement_start: f32| {
        let batches = vec![vec![8_192; 8_000], vec![8_192; 8_000], vec![8_192; 3_200]];
        let (mut recording, pace) = paced(batches);
        let state = AgreementState::new(Cadence::from_millis(500, 20_000), WindowOpening::Anywhere);
        let rated = TimedWord {
            start: 0.0,
            end: 0.2,
        };
        let at = TimedWord {
            start: 0.2,
            end: 0.4,
        };
        let mut step = 0;
        run(
            state,
            &mut recording,
            Some(&pace),
            |_| {
                step += 1;
                if step <= 2 {
                    Hypothesis::with_words(
                        "rated at 200",
                        vec![
                            rated,
                            at,
                            TimedWord {
                                start: 0.4,
                                end: 0.7,
                            },
                        ],
                    )
                } else {
                    Hypothesis::with_words(
                        "rated at $250,000",
                        vec![
                            rated,
                            at,
                            TimedWord {
                                start: replacement_start,
                                end: 1.2,
                            },
                        ],
                    )
                }
            },
            |_| {},
        )
        .transcript()
        .to_owned()
    };

    assert_eq!(replay(0.60), "rated at $250,000");
    assert_eq!(replay(0.80), "rated at 200");
}

#[test]
fn a_pause_inside_a_numbers_span_does_not_finalize_it_early() {
    let mut audio = vec![8_192i16; 6 * TRIM_FRAME_SAMPLES];
    audio.extend(vec![0i16; 16 * TRIM_FRAME_SAMPLES]);
    audio.extend(vec![8_192i16; 16_000 - 22 * TRIM_FRAME_SAMPLES]);
    audio.extend(vec![8_192i16; 8_000]);
    let stride = 8_000;
    let batches: Vec<Vec<i16>> = audio.chunks(stride).map(|c| c.to_vec()).collect();
    let (mut recording, pace) = paced(batches);
    let state = AgreementState::new(Cadence::from_millis(500, 20_000), WindowOpening::Anywhere);
    let mut step = 0;
    let run = run(
        state,
        &mut recording,
        Some(&pace),
        |_| {
            step += 1;
            if step <= 2 {
                Hypothesis::with_words(
                    "200",
                    vec![TimedWord {
                        start: 0.0,
                        end: 1.0,
                    }],
                )
            } else {
                Hypothesis::with_words(
                    "250",
                    vec![TimedWord {
                        start: 0.0,
                        end: 1.2,
                    }],
                )
            }
        },
        |_| {},
    );
    assert_eq!(run.transcript(), "250");
}

#[test]
fn an_early_number_timestamp_releases_on_sustained_silence_but_not_across_missed_speech() {
    let releases_by_step_2 = |audio: Vec<i16>| {
        let (mut recording, pace) = paced(audio.chunks(8_000).map(|c| c.to_vec()).collect());
        let state = AgreementState::new(Cadence::from_millis(500, 20_000), WindowOpening::Anywhere);
        let step = std::cell::Cell::new(0);
        let mut released = false;
        let finished = run(
            state,
            &mut recording,
            Some(&pace),
            |_| {
                step.set(step.get() + 1);
                Hypothesis::with_words(
                    "200",
                    vec![TimedWord {
                        start: 0.0,
                        end: 0.128,
                    }],
                )
            },
            |state| {
                if step.get() <= 2 && state.transcript.iter().any(|word| word == "200") {
                    released = true;
                }
            },
        );
        (released, finished.transcript().to_owned())
    };

    let mut sustained = vec![8_192i16; 7 * TRIM_FRAME_SAMPLES];
    sustained.extend(vec![0i16; 24_000 - 7 * TRIM_FRAME_SAMPLES]);
    assert_eq!(releases_by_step_2(sustained), (true, "200".to_owned()));

    let mut missed = vec![8_192i16; 7 * TRIM_FRAME_SAMPLES];
    missed.extend(vec![0i16; 3 * TRIM_FRAME_SAMPLES]);
    missed.extend(vec![8_192i16; 18 * TRIM_FRAME_SAMPLES]);
    missed.extend(vec![0i16; 24_000 - 28 * TRIM_FRAME_SAMPLES]);
    assert!(!releases_by_step_2(missed).0);
}

#[test]
fn open_written_number_prefixes_stay_held_until_complete() {
    for (readings, expected) in [
        (&["2", "2", "2 point", "2.5"][..], "2.5"),
        (
            &[
                "200 thousand",
                "200 thousand",
                "200 thousand and",
                "200,050",
            ][..],
            "200,050",
        ),
        (&["02", "02", "02139"][..], "02139"),
    ] {
        let (mut recording, pace) = paced(vec![loud_batch(); readings.len()]);
        let state = AgreementState::new(cadence(20_000), WindowOpening::Anywhere);
        let mut step = 0;
        let finished = run(
            state,
            &mut recording,
            Some(&pace),
            |_| {
                let text = readings[step.min(readings.len() - 1)];
                step += 1;
                Hypothesis::new(text)
            },
            |_| {},
        );
        assert_eq!(finished.segments, [expected], "{readings:?}");
        assert_eq!(finished.transcript(), expected, "{readings:?}");
    }
}

#[test]
fn an_untimed_shorter_prefix_at_close_never_drops_an_agreed_scale_or_cents() {
    let cases = [
        (
            "rated at 200 thousand",
            "rated at 200",
            "rated at 200 thousand",
        ),
        (
            "rated at 200 thousand",
            "rated at 250",
            "rated at 200 thousand",
        ),
        (
            "send 20 dollars and 50",
            "send 20 dollars",
            "send 20 dollars and 50",
        ),
        (
            "send 20 dollars and 50",
            "send 25 dollars",
            "send 20 dollars and 50",
        ),
        ("send 20 dollars and 50", "send $20.50", "send $20.50"),
        (
            "send 20 dollars and 50",
            "send $99.50",
            "send 20 dollars and 50",
        ),
        ("rated at 200 thousand", "rated at", "rated at 200 thousand"),
        (
            "rated at 200 thousand",
            "rated at 199,999",
            "rated at 200 thousand",
        ),
        (
            "rated at 200 thousand",
            "rated at 999,999",
            "rated at 200 thousand",
        ),
        (
            "rated at 200 thousand",
            "rated at 200,000",
            "rated at 200,000",
        ),
        (
            "rated at 200 thousand",
            "rated at 200,001",
            "rated at 200,001",
        ),
        (
            "rated at 200 thousand",
            "rated at 200 today",
            "rated at 200 thousand",
        ),
        (
            "rated at 200 thousand",
            "rated at 999,999 today",
            "rated at 200 thousand",
        ),
        (
            "rated at 200 thousand",
            "rated at 199,999 today",
            "rated at 200 thousand",
        ),
        (
            "rated at 200 thousand",
            "rated at 200,000 today",
            "rated at 200,000 today",
        ),
        (
            "rated at 200 thousand",
            "rated at 200,001 today",
            "rated at 200,001 today",
        ),
        (
            "rated at 200 thousand",
            "rated at 200 thousand today",
            "rated at 200 thousand today",
        ),
        ("200 thousand", "200 today", "200 thousand"),
        ("200 thousand", "999,999 today", "200 thousand"),
        ("200 thousand", "200,000 today", "200,000 today"),
        (
            "send 20 dollars and 50",
            "send 20 dollars today",
            "send 20 dollars and 50",
        ),
        (
            "send 20 dollars and 50",
            "send $99.50 today",
            "send 20 dollars and 50",
        ),
        (
            "send 20 dollars and 50",
            "send $20.50 today",
            "send $20.50 today",
        ),
        ("raised 2 million", "raised $2 million", "raised $2 million"),
        ("cost $2 million", "cost $2,000,000", "cost $2,000,000"),
        ("rated at 200", "rated at about 200", "rated at about 200"),
        ("rated at 200", "rated at 250", "rated at 250"),
        ("200", "200 300", "200 300"),
    ];
    for opening in [WindowOpening::Anywhere, ON_LEAD_IN] {
        for (agreed, closing, expected) in cases {
            let batches = vec![vec![8_192i16; 8_000], vec![0i16; 1_600], vec![0i16; 1_600]];
            let (mut recording, pace) = paced(batches);
            let state = AgreementState::new(Cadence::from_millis(100, 20_000), opening);
            let mut step = 0;
            let result = run(
                state,
                &mut recording,
                Some(&pace),
                |_| {
                    step += 1;
                    if step <= 2 {
                        Hypothesis::new(agreed)
                    } else {
                        Hypothesis::new(closing)
                    }
                },
                |_| {},
            );
            assert_eq!(
                result.transcript(),
                expected,
                "opening={opening:?} agreed={agreed:?} closing={closing:?}"
            );
        }
    }
}

#[test]
fn an_agreed_number_survives_expansion_and_repeated_truncated_closes() {
    for (steps, closing, expected) in [
        (
            &["rated at 200", "rated at 200", "rated at 250"][..],
            "rated at",
            "rated at 250",
        ),
        (
            &[
                "rated at 200 thousand",
                "rated at 200 thousand",
                "rated at 200",
            ][..],
            "rated at 200",
            "rated at 200 thousand",
        ),
        (
            &["rated at 200", "rated at 200", "rated at"][..],
            "rated at",
            "rated at 200",
        ),
    ] {
        let mut batches = vec![loud_batch(); steps.len()];
        batches.push(Vec::new());
        let (mut recording, pace) = paced(batches);
        let mut step = 0;
        let result = run(
            AgreementState::new(cadence(5_000), ON_LEAD_IN),
            &mut recording,
            Some(&pace),
            |audio| {
                if audio.starts_with(&[0.0]) {
                    return Hypothesis::new(closing);
                }
                let text = steps[step.min(steps.len() - 1)];
                step += 1;
                Hypothesis::new(text)
            },
            |_| {},
        );
        assert_eq!(result.transcript(), expected, "{steps:?} -> {closing:?}");
    }
}

#[test]
fn a_zero_duration_open_number_releases_on_trailing_pause() {
    let mut batches = vec![loud_batch(); 2];
    batches.extend(vec![quiet_batch(); 6]);
    batches.push(loud_batch());
    let (mut recording, pace) = paced(batches);
    let step = std::cell::Cell::new(0);
    let mut released_during_pause = false;
    let result = run(
        AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        |_| {
            step.set(step.get() + 1);
            if step.get() <= 8 {
                Hypothesis::with_words(
                    "200",
                    vec![TimedWord {
                        start: 0.0,
                        end: 0.0,
                    }],
                )
            } else {
                Hypothesis::with_words(
                    "200 next",
                    vec![
                        TimedWord {
                            start: 0.0,
                            end: 0.0,
                        },
                        TimedWord {
                            start: 0.8,
                            end: 0.88,
                        },
                    ],
                )
            }
        },
        |state| {
            if step.get() <= 8 && state.transcript.iter().any(|word| word == "200") {
                released_during_pause = true;
            }
        },
    );
    assert!(released_during_pause);
    assert_eq!(result.transcript(), "200 next");
}

#[test]
fn an_empty_padded_read_at_eof_preserves_the_last_untimed_reading() {
    let (mut recording, pace) = paced(vec![loud_batch(), Vec::new()]);
    let mut padded = false;
    let result = run(
        AgreementState::new(cadence(5_000), ON_LEAD_IN),
        &mut recording,
        Some(&pace),
        |audio| {
            if audio.starts_with(&[0.0]) {
                padded = true;
                Hypothesis::new("")
            } else {
                Hypothesis::new("send the report")
            }
        },
        |_| {},
    );
    assert!(padded);
    assert_eq!(result.transcript(), "send the report");
}

#[test]
fn a_revision_restarts_only_the_changed_suffix_and_stop_flushes_the_tail() {
    let answers = [
        "turn right",
        "turn right",
        "turn left",
        "turn left now",
        "turn left soon",
    ];
    let (mut recording, pace) = paced(vec![loud_batch(); answers.len()]);
    let cadence = cadence(5_000).with_agreement(100, 3).unwrap();
    let run = run(
        AgreementState::new(cadence, WindowOpening::Anywhere),
        &mut recording,
        Some(&pace),
        scripted(&answers),
        |_| {},
    );
    assert_eq!(run.segments, ["turn", "left", "soon"]);
    assert_eq!(run.transcript(), "turn left soon");
}

#[test]
fn an_untimed_phrase_repeated_in_the_tail_is_kept() {
    let run = drive(
        20_000,
        vec![loud_batch(); 3],
        &["a b c d", "a b c d", "a b c d a b c d"],
    );

    assert_eq!(run.transcript(), "a b c d a b c d");
}

#[test]
fn agreement_commits_only_the_shared_prefix() {
    let run = drive(
        5_000,
        vec![loud_batch(); 3],
        &[
            "alpha beta gamma",
            "alpha beta delta epsilon",
            "alpha beta delta epsilon zeta",
        ],
    );

    // The third word of the first decode was revised away, so only the
    // two words both decodes heard are committed; the rest waits for a
    // second opinion or for the end.
    assert_eq!(run.segments, ["alpha beta", "delta epsilon", "zeta"]);
    assert_eq!(run.transcript(), "alpha beta delta epsilon zeta");
    assert_eq!(run.windows, [STRIDE, 2 * STRIDE, 3 * STRIDE]);
}

#[test]
fn decodes_sharing_nothing_publish_nothing_until_the_end() {
    let run = drive(
        5_000,
        vec![loud_batch(); 3],
        &["one two", "three four", "five six"],
    );

    assert_eq!(run.segments, ["five six"]);
    assert_eq!(run.transcript(), "five six");
}

#[test]
fn a_revision_inside_the_delivered_prefix_emits_nothing_and_does_not_panic() {
    let run = drive(
        5_000,
        vec![loud_batch(); 3],
        &["a b c", "a b c d", "a x y z"],
    );

    // After the revision the buffer's indices sit behind what was
    // delivered, so the tail commit loses one word.
    assert_eq!(run.segments, ["a b c", "z"]);
    assert_eq!(run.transcript(), "a b c z");
}

#[test]
fn a_word_inserted_before_the_delivered_words_does_not_repeat_them() {
    let run = drive(
        5_000,
        vec![loud_batch(); 4],
        &[
            "the quick brown fox jumps",
            "the quick brown fox jumps",
            "the quick brown red fox jumps over",
            "the quick brown red fox jumps over",
        ],
    );

    assert_eq!(run.segments, ["the quick brown fox jumps", "over"]);
    assert_eq!(run.transcript(), "the quick brown fox jumps over");
}

#[test]
fn a_word_dropped_before_the_delivered_words_does_not_hide_the_next() {
    let run = drive(
        5_000,
        vec![loud_batch(); 4],
        &[
            "the quick brown fox jumps",
            "the quick brown fox jumps",
            "the quick brown jumps over",
            "the quick brown jumps over",
        ],
    );

    assert_eq!(run.segments, ["the quick brown fox jumps", "over"]);
    assert_eq!(run.transcript(), "the quick brown fox jumps over");
}

#[test]
fn a_decode_that_drops_most_of_its_window_is_ignored() {
    let run = drive(
        400,
        vec![loud_batch(), loud_batch(), loud_batch(), loud_batch()],
        &[
            "alpha beta",
            "alpha beta gamma",
            "alpha beta gamma delta",
            "zeta",
        ],
    );
    assert_eq!(run.segments, ["alpha beta", "gamma", "delta"]);
}

#[test]
fn an_empty_decode_does_not_poison_the_next_step() {
    let run = drive(
        5_000,
        vec![loud_batch(); 3],
        &["alpha beta", "", "alpha beta gamma"],
    );

    assert_eq!(run.segments, ["alpha beta", "gamma"]);
    assert_eq!(run.transcript(), "alpha beta gamma");
}

#[test]
fn the_end_commits_a_tail_that_never_got_a_second_decode() {
    let run = drive(5_000, vec![loud_batch()], &["never confirmed"]);

    assert_eq!(run.segments, ["never confirmed"]);
    assert_eq!(run.transcript(), "never confirmed");
    assert_eq!(run.windows, [STRIDE]);
}

#[test]
fn a_silent_recording_finishes_without_a_transcript_instead_of_failing() {
    let mut recording = recorded(&vec![0; STRIDE * 4]);
    let run = run(
        AgreementState::new(cadence(20_000), WindowOpening::Anywhere),
        &mut recording,
        None,
        |_| Hypothesis::new(""),
        |_| {},
    );

    assert_eq!(run.steps, 1, "the finishing step is delivered once");
    assert!(run.segments.is_empty(), "silence yields no segment");
    assert_eq!(run.final_transcript, None, "silence yields no transcript");
}

#[test]
fn a_settled_trim_opens_the_next_buffer_at_the_pause() {
    let mut batches = vec![loud_batch()];
    batches.extend(vec![quiet_batch(); 5]);
    batches.push(loud_batch());
    batches.push(quiet_batch());
    let run = drive(
        5_000,
        batches,
        &[
            "alpha",
            "alpha beta",
            "alpha beta gamma",
            "alpha beta gamma delta",
            "alpha beta gamma delta echo",
            "alpha beta gamma delta echo",
            "foxtrot golf",
            "foxtrot golf",
        ],
    );

    // The pause behind "echo" spans fourteen full frames, so the settled
    // trim cuts at its midpoint: (4 + 14 / 2) * 512. The next decode then
    // reads from there instead of the buffer's start, and no word repeats.
    let cut = (4 + 7) * 512;
    assert_eq!(
        run.windows,
        [
            STRIDE,
            2 * STRIDE,
            3 * STRIDE,
            4 * STRIDE,
            5 * STRIDE,
            6 * STRIDE,
            7 * STRIDE - cut,
            8 * STRIDE - cut,
        ]
    );
    assert_eq!(
        run.segments,
        ["alpha", "beta", "gamma", "delta", "echo", "foxtrot golf"]
    );
    assert_eq!(run.transcript(), "alpha beta gamma delta echo foxtrot golf");
}

#[test]
fn a_decode_that_comes_back_short_does_not_reopen_delivered_words() {
    // The third decode drops "c", which the second had already
    // delivered. Following it down would leave the fifth decode
    // offering "c" again.
    let mut batches = vec![quiet_batch(); 5];
    batches.push(loud_batch());
    let run = drive(
        20_000,
        batches,
        &["a b c", "a b c x", "a b", "a b c d", "a b c d", "e f"],
    );

    // The fifth decode settles and cuts the buffer; "e f" is the next
    // one, which is why it arrives whole.
    assert_eq!(run.segments, ["a b c", "d", "e f"]);
    assert!(
        !run.transcript().contains("c c"),
        "transcript repeated a word: {:?}",
        run.transcript()
    );
}

#[test]
fn a_cap_forced_cut_commits_every_word_exactly_once() {
    let run = drive_whole(4 * STRIDE, 300, &["p q r s t", ""]);

    assert_eq!(run.segments, ["p q r s t"]);
    assert_eq!(run.transcript(), "p q r s t");
    assert_eq!(run.windows, [3 * STRIDE, STRIDE]);
}

#[test]
fn a_cut_retains_the_sources_still_carried_into_the_next_reading() {
    let mut state = AgreementState::new(cadence(5_000), ON_LEAD_IN);
    let cut = 160_000;
    let from = state.lookback_reach(cut);
    let spelling = Word::new("A-B", Some(from - 1_000..from + 2_000));
    let letter = spelling.inferred("B", from..from + 2_000);
    state
        .buffer
        .agreement
        .delivered
        .push(std::slice::from_ref(&letter), &HeardBoundary::Unknown);
    state.buffer.agreement = state.buffer.agreement.next_buffer(cut, from);
    let retained = state.retained_from();
    assert_eq!(retained, from - 1_000);
    state.skip_before(cut);
    assert_eq!(state.retained_from(), cut);
}

#[test]
fn a_mixed_timing_segment_keeps_every_source_across_a_cut() {
    let mut state = AgreementState::new(cadence(5_000), ON_LEAD_IN);
    state.buffer.agreement.start = 8_000;
    state.decoded_end = 16_000;
    let source = Word::new("joined", Some(3_000..10_000));
    let words = [
        source.inferred("tail", 8_000..10_000),
        Word::new("now", None),
    ];
    let segment = state
        .commit(&mut Ordinals::default(), segment_of(&words))
        .unwrap();
    assert_eq!(segment.source_window(), Some(3_000..16_000));
}

#[test]
fn a_pending_segment_keeps_its_audio_from_being_released() {
    let mut state = AgreementState::new(cadence(5_000), WindowOpening::Anywhere);
    // What a cap-forced trim leaves behind: the buffer has moved past a
    // segment nobody has been handed yet.
    state.buffer.agreement.start = 10 * STRIDE as u64;
    let mut pending = TranscriptSegment::spanned(
        &["alpha".to_owned()],
        Some(STRIDE as u64..2 * STRIDE as u64),
    )
    .unwrap();
    pending.source_window = Some(STRIDE as u64..2 * STRIDE as u64);
    state.pending_segments.push_back(pending);
    state.untimed = true;
    assert_eq!(state.retained_from(), STRIDE as u64);

    state.pending_segments.clear();
    assert_eq!(state.retained_from(), 10 * STRIDE as u64);
}

fn heard_with_pauses(
    samples: u64,
    pauses: impl IntoIterator<Item = std::ops::Range<u64>>,
) -> (RecordingReader, Loudness) {
    let mut audio = vec![8_192_i16; samples as usize];
    for pause in pauses {
        audio[pause.start as usize..pause.end as usize].fill(0);
    }
    let mut recording = recorded(&audio);
    recording.fill().expect("the recording is whole");
    let loudness = Loudness::of(recording.samples());
    (recording, loudness)
}

#[test]
fn a_lookback_opens_on_the_lead_in_after_the_last_pause_only_when_the_stream_asks() {
    let frame = TRIM_FRAME_SAMPLES as u64;
    let reach = 10 * frame;
    let cut = reach + LOOKBACK_MAX_SAMPLES;
    // Two pauses in reach, and one nearer the cut than a lookback's least
    // length.
    let pauses = [
        reach + 10 * frame..reach + 20 * frame,
        reach + 40 * frame..reach + 50 * frame,
        cut - 40 * frame..cut - 30 * frame,
    ];
    let (recording, loudness) = heard_with_pauses(cut + LOOKBACK_MIN_SAMPLES, pauses);
    let opens = |opening| {
        AgreementState::new(cadence(20_000), opening).lookback_before(cut, &recording, &loudness)
    };

    assert_eq!(opens(ON_LEAD_IN), reach + 50 * frame - LEAD_IN_SAMPLES);
    assert_eq!(opens(WindowOpening::Anywhere), cut - LOOKBACK_MIN_SAMPLES);
}

#[test]
fn a_lookback_with_no_pause_in_reach_opens_its_least_length_back() {
    let state = AgreementState::new(cadence(20_000), ON_LEAD_IN);
    let frame = TRIM_FRAME_SAMPLES as u64;
    let cut = 3 * LOOKBACK_MIN_SAMPLES;
    // The one pause is nearer the cut than a lookback's least length.
    let pause = cut - 40 * frame..cut - 30 * frame;
    let (recording, loudness) = heard_with_pauses(cut + LOOKBACK_MIN_SAMPLES, Some(pause));

    assert_eq!(
        state.lookback_before(cut, &recording, &loudness),
        cut - LOOKBACK_MIN_SAMPLES
    );
}

#[test]
fn a_lookback_never_reaches_into_skipped_audio() {
    let mut state = AgreementState::new(cadence(5_000), ON_LEAD_IN);
    let start = 2 * LOOKBACK_MIN_SAMPLES;
    let pause = start - 4 * STRIDE as u64..start - STRIDE as u64;
    let (recording, loudness) = heard_with_pauses(5 * LOOKBACK_MIN_SAMPLES, Some(pause));
    state.skip_before(start);

    assert_eq!(state.retained_from(), start);
    let near = start + LOOKBACK_MIN_SAMPLES / 2;
    assert_eq!(state.lookback_before(near, &recording, &loudness), start);
    let far = start + LOOKBACK_MIN_SAMPLES + LOOKBACK_MIN_SAMPLES / 2;
    assert_eq!(
        state.lookback_before(far, &recording, &loudness),
        far - LOOKBACK_MIN_SAMPLES
    );
}

#[test]
fn an_untimed_cap_tail_keeps_the_decode_window_after_trim() {
    let mut state = AgreementState::new(cadence(5_000), WindowOpening::Anywhere);
    state.untimed = true;
    state.buffer.agreement.start = STRIDE as u64;
    state.decoded_end = 10 * STRIDE as u64;
    let mut ordinals = Ordinals::default();
    let confirmed = state.commit(
        &mut ordinals,
        TranscriptSegment::spanned(&["owner".into()], None),
    );
    let tail = state.commit(
        &mut ordinals,
        TranscriptSegment::spanned(&["guest".into()], None),
    );
    state.buffer.agreement = state
        .buffer
        .agreement
        .next_buffer(state.decoded_end, state.decoded_end);
    let first = state
        .release_segments(confirmed.into_iter().chain(tail))
        .unwrap();
    assert_eq!(first.span(), None);
    assert_eq!(
        first.source_window(),
        Some(STRIDE as u64..10 * STRIDE as u64)
    );
    assert_eq!(state.retained_from(), STRIDE as u64);
    let pending = state.pending_segments.front().unwrap();
    assert_eq!(pending.source_window(), first.source_window());
    assert_eq!(pending.span(), None);
}

#[test]
fn a_decode_behind_its_producer_queues_no_backlog() {
    let whole = 2 * CANONICAL_SAMPLE_RATE as usize;
    let run = drive_whole(whole, 20_000, &["whole buffer"]);

    // The first decode jumps straight to everything captured, so no
    // second pass over stale audio can queue.
    assert_eq!(run.windows, [whole]);
    assert_eq!(run.segments, ["whole buffer"]);
    assert_eq!(run.transcript(), "whole buffer");
}

#[test]
fn a_finished_recording_longer_than_the_cap_decodes_in_capped_windows() {
    let max_buffer_ms = 5_000;
    let max_window = canonical_samples(Duration::from_millis(max_buffer_ms as u64)) as usize;
    let whole = 3 * max_window;
    let run = drive_whole(whole, max_buffer_ms, &["one", "two", "three"]);

    assert_eq!(run.windows, [max_window, max_window, max_window]);
    assert_eq!(run.segments, ["one", "two", "three"]);
    assert_eq!(run.transcript(), "one two three");
}

#[test]
fn segments_carry_absolute_sample_spans_from_word_timings() {
    let mut recording = recorded(&vec![0_i16; 16_000]);
    let mut state = AgreementState::new(cadence(5_000), WindowOpening::Anywhere);
    let cancel = CancelToken::new();
    let decode = |_window: &[f32]| {
        Ok(Hypothesis::with_words(
            "alpha beta",
            vec![
                TimedWord {
                    start: 0.0,
                    end: 0.4,
                },
                TimedWord {
                    start: 0.5,
                    end: 0.9,
                },
            ],
        ))
    };

    let step = state
        .next_finalized_with(&mut recording, &cancel, decode)
        .expect("the step succeeds")
        .expect("a closed recording finishes in one step");
    let Some(TranscriptUpdate::Finalized(segment)) = step.update else {
        panic!("the tail is delivered");
    };

    assert_eq!(segment.as_str(), "alpha beta");
    let span = segment.span.expect("timed words produce a span");
    assert_eq!(span.start, 0);
    // 0.9 s at 16 kHz.
    assert_eq!(span.end, 14_400);
}

#[test]
fn a_decode_with_impossible_timings_is_heard_untimed() {
    for opening in [WindowOpening::Anywhere, ON_LEAD_IN] {
        let mut recording = RecordingReader::from_samples(&[0.5; 16_000]);
        let mut state = AgreementState::new(cadence(5_000), opening);

        let step = state
            .next_finalized_with(&mut recording, &CancelToken::never(), |_| {
                Ok(Hypothesis::with_words(
                    "hello",
                    vec![TimedWord {
                        start: f32::NAN,
                        end: 0.5,
                    }],
                ))
            })
            .expect("an impossible timing does not fail the decode")
            .expect("the tail is delivered");
        let Some(TranscriptUpdate::Finalized(segment)) = step.update else {
            panic!("the tail is delivered");
        };
        assert_eq!(segment.as_str(), "hello", "{opening:?}");
        assert!(segment.word_spans().is_none(), "{opening:?}");
    }
}

#[test]
fn final_word_timings_stay_inside_the_decoded_audio() {
    let timing = TimedWord {
        start: 0.8,
        end: 1.1,
    };
    let mut recording = RecordingReader::from_samples(&vec![0.5; 16_000]);
    let mut state = AgreementState::new(cadence(5_000), WindowOpening::Anywhere);
    let step = state
        .next_finalized_with(&mut recording, &CancelToken::never(), |_| {
            Ok(Hypothesis::with_words("tail", vec![timing]))
        })
        .unwrap()
        .unwrap();
    let Some(TranscriptUpdate::Finalized(segment)) = step.update else {
        panic!("the tail is delivered");
    };
    let span = segment.word_spans().unwrap()[0].clone();
    assert!(span.start < 16_000 && span.end <= 16_000, "{span:?}");
}

#[test]
fn a_hypothesis_without_timings_yields_spanless_segments() {
    let mut recording = recorded(&vec![0_i16; 2 * STRIDE]);
    let mut state = AgreementState::new(cadence(5_000), WindowOpening::Anywhere);
    let cancel = CancelToken::new();
    let decode = |_window: &[f32]| Ok(Hypothesis::new("no timings here"));

    let step = state
        .next_finalized_with(&mut recording, &cancel, decode)
        .expect("the step succeeds")
        .expect("a closed recording finishes in one step");
    let Some(TranscriptUpdate::Finalized(segment)) = step.update else {
        panic!("the tail is delivered");
    };

    assert_eq!(segment.as_str(), "no timings here");
    assert!(segment.span().is_none(), "untimed words carry no span");
}

#[test]
fn delivered_segments_concatenate_into_the_final_transcript_across_both_trims() {
    // Six growing decodes settle onto the pause behind "five" and trim
    // without a forced commit. Twelve more grow across fresh buffers
    // until the cap cuts mid-sentence, committing the unconfirmed tail
    // "nineteen". Either way, delivery is the record.
    let mut answers: Vec<String> = vec![
        "one".into(),
        "one two".into(),
        "one two three".into(),
        "one two three four".into(),
        "one two three four five".into(),
        "one two three four five".into(),
    ];
    let mut running = String::new();
    for word in [
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
    ] {
        running.push_str(if running.is_empty() { "" } else { " " });
        running.push_str(word);
        answers.push(running.clone());
    }
    answers.push(format!("{running} eighteen nineteen"));
    // The audio after the cap's cut decodes as its own window.
    answers.push(String::new());
    let answers: Vec<&str> = answers.iter().map(String::as_str).collect();

    let mut batches = vec![loud_batch()];
    batches.extend(vec![quiet_batch(); 5]);
    batches.push(loud_batch());
    batches.extend(vec![loud_batch(); 12]);
    let run = drive(1_500, batches, &answers);

    let delivered = run.segments.join(" ");
    assert_eq!(delivered, run.transcript());
    assert_eq!(
        delivered,
        "one two three four five six seven eight nine ten eleven twelve thirteen \
         fourteen fifteen sixteen seventeen eighteen nineteen"
    );
}

#[test]
fn a_first_word_timed_just_before_the_audio_is_kept() {
    let mut decode = |_: &[f32]| {
        Ok(Hypothesis::with_words(
            "the captain",
            vec![
                TimedWord {
                    start: 0.88,
                    end: 0.96,
                },
                TimedWord {
                    start: 1.04,
                    end: 1.5,
                },
            ],
        ))
    };

    let hypothesis =
        decode_after_silence(&[0.5; 8_000], CLOSING_PAD_SAMPLES as usize, &mut decode).unwrap();

    assert_eq!(hypothesis.as_str(), "the captain");
    assert_eq!(hypothesis.words()[0].start, 0.0);
}

#[test]
fn a_decode_after_silence_times_its_words_in_the_audio_and_drops_those_in_the_silence() {
    let silence = CLOSING_PAD_SAMPLES as usize;
    let mut decode = |window: &[f32]| {
        assert_eq!(window.len(), silence + 8_000);
        Ok(Hypothesis::with_words(
            "hm one",
            vec![
                TimedWord {
                    start: 0.25,
                    end: 0.5,
                },
                TimedWord {
                    start: 1.25,
                    end: 1.5,
                },
            ],
        ))
    };

    let hypothesis =
        decode_after_silence_with_tolerance(&[0.5; 8_000], silence, Duration::ZERO, &mut decode)
            .unwrap();

    assert_eq!(hypothesis.as_str(), "one");
    assert_eq!(
        hypothesis.words(),
        [TimedWord {
            start: 0.25,
            end: 0.5
        }]
    );
}

#[test]
fn a_late_utterance_end_pads_once_even_when_the_unpadded_window_was_empty() {
    let at = 8_000;
    for already_heard in [false, true] {
        let mut state = AgreementState::new(cadence(5_000), ON_LEAD_IN);
        let mut recording = RecordingReader::from_samples(&[0.5; 16_000]);
        let mut ordinals = Ordinals::default();
        let mut padded = 0;
        let mut pull = |horizon| {
            let pull = Pull {
                previews: false,
                horizon,
            };
            let mut segments = Vec::new();
            while let Some(Pulled::Update(step)) = state
                .next_within(
                    &mut recording,
                    &mut ordinals,
                    &CancelToken::never(),
                    pull,
                    |window| {
                        if window.starts_with(&[0.0]) {
                            padded += 1;
                            Ok(Hypothesis::new("hello"))
                        } else {
                            Ok(Hypothesis::new(""))
                        }
                    },
                )
                .unwrap()
            {
                if let Some(TranscriptUpdate::Finalized(segment)) = step.update {
                    segments.push(segment.into_text());
                }
            }
            segments
        };
        if already_heard {
            assert!(pull(Horizon::Before(at)).is_empty());
        }
        assert!(pull(Horizon::MayEndAt(at)).is_empty());
        assert!(pull(Horizon::MayEndAt(at)).is_empty());
        assert_eq!(pull(Horizon::EndsAt(at)), ["hello"]);
        assert!(pull(Horizon::EndsAt(at)).is_empty());
        assert_eq!(padded, 1);
    }
}

#[test]
fn a_first_word_timed_in_the_pad_belongs_to_the_start_of_real_audio() {
    let tolerant = WindowOpening::OnLeadIn {
        first_word_tolerance: Duration::from_millis(200),
    };
    for (opening, expected) in [(ON_LEAD_IN, "usual"), (tolerant, "As usual")] {
        let mut recording = RecordingReader::from_samples(&[0.5; 24_000]);
        let mut state = AgreementState::new(cadence(5_000), opening);
        state.skip_before(8_000);
        let step = state
            .next_finalized_with(&mut recording, &CancelToken::never(), |_| {
                Ok(Hypothesis::with_words(
                    "As usual",
                    vec![
                        TimedWord {
                            start: 0.64,
                            end: 0.96,
                        },
                        TimedWord {
                            start: 1.125,
                            end: 2.0,
                        },
                    ],
                ))
            })
            .unwrap()
            .unwrap();
        let Some(TranscriptUpdate::Finalized(segment)) = step.update else {
            panic!("the closing decode delivers its words");
        };
        assert_eq!(segment.as_str(), expected);
        let spans = segment.word_spans().unwrap();
        if opening == tolerant {
            assert_eq!(spans[0], 8_000..8_000);
        }
        assert_eq!(spans.last(), Some(&(10_000..24_000)));
    }
}

#[test]
fn only_the_first_word_can_end_inside_the_models_timing_margin() {
    for (end, expected, provisional) in [(0.79, "on", 0), (0.80, "go on", 1)] {
        let hypothesis = decode_after_silence_with_tolerance(
            &[0.5; 8_000],
            CLOSING_PAD_SAMPLES as usize,
            Duration::from_millis(200),
            &mut |_| {
                Ok(Hypothesis::with_words(
                    "go hm on",
                    vec![
                        TimedWord { start: 0.64, end },
                        TimedWord {
                            start: 0.96,
                            end: 1.0,
                        },
                        TimedWord {
                            start: 1.25,
                            end: 1.5,
                        },
                    ],
                )
                .with_provisional_from(1))
            },
        )
        .unwrap();
        assert_eq!(hypothesis.as_str(), expected);
        assert_eq!(hypothesis.provisional_from(), Some(provisional));
        assert_eq!(hypothesis.words()[provisional].start, 0.25);
    }
}

type Said<'a> = &'a [(&'a str, f32, f32)];

/// What each pull types, given what a decode it makes would say. Words are
/// timed in seconds from the start of the audio decoded, and the count is how
/// many of them the engine stands by.
fn typed_by(
    cadence: Cadence,
    opening: WindowOpening,
    samples: &[f32],
    pulls: &[(Horizon, Said<'_>, usize)],
) -> Vec<Option<String>> {
    let mut state = AgreementState::new(cadence, opening);
    let mut recording = RecordingReader::from_samples(samples);
    let mut ordinals = Ordinals::default();
    let mut typed = |&(horizon, said, sure): &(Horizon, Said<'_>, usize)| {
        let pull = Pull {
            previews: false,
            horizon,
        };
        let step = state.next_within(
            &mut recording,
            &mut ordinals,
            &CancelToken::never(),
            pull,
            |_| {
                let text: Vec<_> = said.iter().map(|&(text, ..)| text).collect();
                let times = said.iter().map(|&(_, start, end)| TimedWord { start, end });
                Ok(Hypothesis::with_words(text.join(" "), times.collect())
                    .with_provisional_from(sure))
            },
        );
        match step.unwrap() {
            Some(Pulled::Update(ChunkStep {
                update: Some(TranscriptUpdate::Finalized(segment)),
                ..
            })) => Some(segment.into_text()),
            _ => None,
        }
    };
    pulls.iter().map(&mut typed).collect()
}

fn tailed() -> Cadence {
    cadence(20_000).with_unsettled_tail(600)
}

const TOLERANT: WindowOpening = WindowOpening::OnLeadIn {
    first_word_tolerance: Duration::from_millis(200),
};

fn loud_but_for(quiet: std::ops::Range<usize>) -> Vec<f32> {
    let mut samples = vec![0.5; 49_152];
    samples[quiet].fill(0.0);
    samples
}

#[test]
fn a_word_near_the_edge_waits_until_the_speech_ends() {
    let hello = Some("hello".to_owned());
    let typed = |(start, end): (f32, f32), horizons: &[Horizon]| {
        let said = [("hello", start, end)];
        let pulls: Vec<_> = horizons.iter().map(|&at| (at, &said[..], 1)).collect();
        typed_by(tailed(), WindowOpening::Anywhere, &[0.5; 48_000], &pulls)
    };
    let (first, second) = (Horizon::Before(8_000), Horizon::Before(16_000));

    for (span, end, expected) in [
        ((0.0, 0.1), second, hello.clone()),
        // Exactly 600 ms from the edge, and just inside.
        ((0.1, 0.4), second, None),
        ((0.2, 0.5), second, None),
        ((0.2, 0.5), Horizon::MayEndAt(8_100), hello.clone()),
    ] {
        assert_eq!(
            typed(span, &[first, end]),
            [None, expected],
            "{span:?} {end:?}"
        );
    }

    // The detector finds the end only after a decode already reached it.
    assert_eq!(
        typed((0.2, 0.5), &[first, second, Horizon::MayEndAt(16_000)]),
        [None, None, hello]
    );
    assert_eq!(
        typed((0.2, 0.5), &[second, Horizon::MayEndAt(16_000)]),
        [None, None],
        "one decode agrees with nothing"
    );
}

#[test]
fn the_end_of_speech_settles_no_word_the_engine_doubts() {
    let said = [("hello", 0.1, 0.4), ("world", 0.4, 0.5)];
    let typed = typed_by(
        tailed(),
        WindowOpening::Anywhere,
        &[0.5; 48_000],
        &[
            (Horizon::Before(8_000), &said, 1),
            (Horizon::Before(16_000), &said, 1),
            (Horizon::MayEndAt(16_000), &said, 1),
        ],
    );

    assert_eq!(typed, [None, None, Some("hello".to_owned())]);
}

#[test]
fn the_end_of_speech_settles_no_word_only_one_decode_said() {
    let whole = [
        ("sad", 0.12, 0.24),
        ("we", 0.24, 0.36),
        ("met", 0.36, 0.48),
        ("this", 0.48, 0.6),
        ("is", 0.6, 0.72),
        ("a", 0.72, 0.84),
        ("test", 0.84, 0.96),
    ];
    let typed = typed_by(
        tailed(),
        TOLERANT,
        &loud_but_for(20_992..33_000),
        &[
            (Horizon::Before(15_872), &whole, 7),
            (Horizon::Before(24_064), &whole[3..], 4),
            (Horizon::Before(32_256), &whole[3..], 4),
            (Horizon::MayEndAt(32_256), &whole[3..], 4),
            // Shifted by the second of silence the closing decode opens on.
            (
                Horizon::EndsAt(32_256),
                &[("a", 1.72, 1.84), ("test", 1.84, 1.96)],
                2,
            ),
        ],
    );

    assert_eq!(typed[..4], [None, None, Some("sad we".to_owned()), None]);
    assert!(!typed[4].as_deref().unwrap_or_default().contains("met"));
}

#[test]
fn a_joined_word_in_the_tail_waits_by_the_time_the_model_gave() {
    let typed = typed_by(
        tailed(),
        TOLERANT,
        &loud_but_for(6_144..15_872),
        &[
            (Horizon::Before(12_800), &[("Main", 0.0, 0.36)], 1),
            (
                Horizon::Before(22_400),
                &[("Main", 0.0, 0.36), ("Hall", 1.0, 1.24)],
                2,
            ),
            (Horizon::Before(30_400), &[("Mainhall", 0.0, 1.56)], 1),
        ],
    );

    assert_eq!(typed, [None, Some("Main".to_owned()), None]);
}

#[test]
fn the_closing_audio_is_not_heard_twice() {
    // A word with no length sits past loud audio no word covers.
    let typed = typed_by(
        cadence(20_000),
        WindowOpening::Anywhere,
        &[0.5; 32_000],
        &[(Horizon::EndsAt(16_000), &[("hello", 0.8, 0.8)], 1)],
    );

    assert_eq!(typed, [Some("hello".to_owned())]);
}

#[test]
fn a_number_still_growing_in_the_tail_waits_for_a_second_decode() {
    let two = [("2", 0.64, 0.88)];
    let twenty = [("20", 0.64, 1.44), ("people", 1.44, 1.68)];
    let two_hundred = [("200", 0.64, 1.44), ("people", 1.44, 1.68)];
    let typed = typed_by(
        tailed(),
        TOLERANT,
        &loud_but_for(20_992..35_000),
        &[
            (Horizon::Before(15_872), &two, 1),
            (Horizon::Before(24_064), &two, 1),
            (Horizon::Before(32_256), &twenty, 2),
            (Horizon::MayEndAt(32_256), &twenty, 2),
            (Horizon::Before(40_448), &two_hundred, 2),
            (Horizon::Before(48_640), &two_hundred, 2),
        ],
    );

    let typed: Vec<_> = typed.into_iter().flatten().collect();
    assert_eq!(typed.join(" "), "200 people");
}

#[test]
fn a_pause_releases_no_word_that_only_waits_beside_an_agreed_one() {
    let whole = [
        ("we", 0.24, 0.48),
        ("met", 0.48, 0.56),
        ("them", 0.56, 0.64),
        ("here", 0.64, 0.72),
        ("this", 0.72, 0.8),
        ("is", 0.8, 0.88),
        ("a", 0.88, 0.96),
        ("test", 0.96, 1.0),
    ];
    let mut corrected = whole;
    for (word, said) in corrected[1..4].iter_mut().zip(["told", "her", "that"]) {
        word.0 = said;
    }
    let typed = typed_by(
        tailed(),
        TOLERANT,
        &loud_but_for(5_120..18_944),
        &[
            (Horizon::Before(8_192), &whole[..1], 1),
            (Horizon::Before(16_384), &whole, 8),
            (Horizon::MayEndAt(16_384), &whole, 8),
            (Horizon::Before(24_576), &whole[4..], 4),
            (Horizon::Before(32_768), &whole[4..], 4),
            (Horizon::Before(40_960), &corrected, 8),
            (Horizon::Before(49_152), &corrected, 8),
        ],
    );

    let typed: Vec<_> = typed.into_iter().flatten().collect();
    assert_eq!(typed.join(" "), "we told her that this is a test");
}
