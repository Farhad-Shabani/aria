use super::*;

#[test]
fn an_unresolved_join_never_completes_a_partial_command() {
    let (mut recording, pace) = paced(vec![vec![8_192; 6_400]; 4]);
    let mut state = AgreementState::new(Cadence::from_millis(400, 5_000), WindowOpening::Anywhere);
    let (run, result) = try_run_within(
        Horizon::Unbounded,
        &mut state,
        &mut recording,
        Some(&pace),
        |audio| {
            let code = TimedWord {
                start: 0.,
                end: 0.2,
            };
            let four = TimedWord {
                start: 0.2,
                end: 0.4,
            };
            match audio.len() {
                6_400 | 12_800 => Hypothesis::with_words("code four", vec![code, four]),
                19_200 => Hypothesis::with_words(
                    "code four five",
                    vec![
                        code,
                        four,
                        TimedWord {
                            start: 0.4,
                            end: 1.2,
                        },
                    ],
                ),
                _ => Hypothesis::with_words(
                    "code 49%",
                    vec![
                        code,
                        TimedWord {
                            start: 0.2,
                            end: 1.6,
                        },
                    ],
                ),
            }
        },
        |_| {},
    );
    let error = result.unwrap_err();
    assert_eq!(unresolved_review(&error), "49%");
    assert_eq!(run.segments, ["code four"]);
    assert!(run.final_transcript.is_none());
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

#[test]
fn agreement_stats_track_decode_transitions() {
    // 1. Pause cut on silence after confirmed speech.
    let mut batches = vec![loud_batch(); 3];
    batches.extend(vec![quiet_batch(); 6]);
    let (mut recording, pace) = paced(batches);
    let mut state = AgreementState::new(cadence(5_000), WindowOpening::Anywhere);
    let mut calls = 0usize;
    let (_, result) = try_run_within(
        Horizon::Unbounded,
        &mut state,
        &mut recording,
        Some(&pace),
        |_| {
            calls += 1;
            Hypothesis::with_words(
                "hello world",
                vec![
                    TimedWord {
                        start: 0.0,
                        end: 0.1,
                    },
                    TimedWord {
                        start: 0.1,
                        end: 0.2,
                    },
                ],
            )
        },
        |_| {},
    );
    result.unwrap();
    let stats = state.stats();
    assert_eq!(stats.decodes, calls);
    assert!(stats.pause_cuts >= 1, "{stats:?}");
    assert_eq!(stats.cap_cuts, 0, "{stats:?}");

    // 2. Cap cut and ignored dropped decode on continuous speech.
    let (mut recording, pace) = paced(vec![loud_batch(); 5]);
    let mut state = AgreementState::new(cadence(300), WindowOpening::Anywhere);
    let mut calls = 0usize;
    let (_, result) = try_run_within(
        Horizon::Unbounded,
        &mut state,
        &mut recording,
        Some(&pace),
        |_| {
            calls += 1;
            match calls {
                2 => Hypothesis::new("one"),
                _ => Hypothesis::new("one two three four"),
            }
        },
        |_| {},
    );
    result.unwrap();
    let stats = state.stats();
    assert!(stats.ignored >= 1, "{stats:?}");
    assert!(stats.cap_cuts >= 1, "{stats:?}");

    // 3. Conflict opened and resolved on a disputed word.
    let (mut recording, pace) = paced(vec![vec![8_192; 6_400]; 5]);
    let mut state = AgreementState::new(Cadence::from_millis(400, 5_000), WindowOpening::Anywhere);
    let mut calls = 0usize;
    let (_, result) = try_run_within(
        Horizon::Unbounded,
        &mut state,
        &mut recording,
        Some(&pace),
        |_| {
            calls += 1;
            let code = TimedWord {
                start: 0.0,
                end: 0.2,
            };
            let four = TimedWord {
                start: 0.2,
                end: 0.4,
            };
            match calls {
                1 | 2 => Hypothesis::with_words("code four", vec![code, four]),
                3 => Hypothesis::with_words(
                    "code four five",
                    vec![
                        code,
                        four,
                        TimedWord {
                            start: 0.4,
                            end: 0.8,
                        },
                    ],
                ),
                4 => Hypothesis::with_words(
                    "code 49%",
                    vec![
                        code,
                        TimedWord {
                            start: 0.2,
                            end: 1.0,
                        },
                    ],
                ),
                _ => Hypothesis::with_words(
                    "code four five",
                    vec![
                        code,
                        four,
                        TimedWord {
                            start: 0.4,
                            end: 1.0,
                        },
                    ],
                ),
            }
        },
        |_| {},
    );
    result.unwrap();
    let stats = state.stats();
    assert_eq!(stats.conflicts_opened, 1, "{stats:?}");
    assert_eq!(stats.conflicts_resolved, 1, "{stats:?}");

    // 4. Timing-recovery placement when a later decode rewrites the delivered prefix.
    let (mut recording, pace) = paced(vec![vec![8_192; 6_400]; 3]);
    let mut state = AgreementState::new(Cadence::from_millis(400, 5_000), WindowOpening::Anywhere);
    let mut calls = 0usize;
    let (_, result) = try_run_within(
        Horizon::Unbounded,
        &mut state,
        &mut recording,
        Some(&pace),
        |_| {
            calls += 1;
            match calls {
                1 | 2 => Hypothesis::with_words(
                    "alpha beta gamma",
                    vec![
                        TimedWord {
                            start: 0.0,
                            end: 0.1,
                        },
                        TimedWord {
                            start: 0.1,
                            end: 0.2,
                        },
                        TimedWord {
                            start: 0.2,
                            end: 0.3,
                        },
                    ],
                ),
                _ => Hypothesis::with_words(
                    "delta epsilon zeta eta",
                    vec![
                        TimedWord {
                            start: 0.0,
                            end: 0.1,
                        },
                        TimedWord {
                            start: 0.1,
                            end: 0.2,
                        },
                        TimedWord {
                            start: 0.2,
                            end: 0.3,
                        },
                        TimedWord {
                            start: 0.4,
                            end: 0.6,
                        },
                    ],
                ),
            }
        },
        |_| {},
    );
    result.unwrap();
    let stats = state.stats();
    assert!(stats.by_timing >= 1, "{stats:?}");
}
