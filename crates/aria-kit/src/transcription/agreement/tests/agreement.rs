use super::*;
use crate::transcription::{ClosingMark, MarkedWord, SegmentCorrector, VocabularyMatcher};

mod boundary;

fn heard(list: &[&str]) -> Vec<Word> {
    list.iter().map(|word| Word::new(*word, None)).collect()
}

/// Agrees `words` twice, so the second decode confirms them.
fn confirmed(agreement: &mut Agreement, words: Vec<Word>) -> Option<TranscriptSegment> {
    agreement.agree(words.clone(), None);
    agreement.agree(words, None).0
}

fn text_of(segment: Option<TranscriptSegment>) -> Option<String> {
    segment.map(TranscriptSegment::into_text)
}

#[test]
fn four_matches_count_only_accepted_decodes_across_a_cut() {
    let mut agreement = Agreement {
        confirmation: Confirmation::new(4),
        ..Agreement::default()
    };
    for words in [&["go"][..], &["go", "home"], &[], &["go", "home"]] {
        assert!(agreement.agree(heard(words), None).0.is_none());
    }
    let mut next = agreement.next_buffer_keeping_waiting(100, 0);
    assert_eq!(
        text_of(next.agree(heard(&["go", "home"]), None).0).as_deref(),
        Some("go")
    );
    assert_eq!(
        text_of(next.agree(heard(&["go", "home"]), None).0).as_deref(),
        Some("home")
    );
}

/// Words with their start and end in seconds.
fn spoken_at(list: &[(&str, f32, f32)]) -> Vec<Word> {
    let sample = |seconds: f32| (seconds * CANONICAL_SAMPLE_RATE as f32) as u64;
    list.iter()
        .map(|&(word, start, end)| Word::new(word, Some(sample(start)..sample(end))))
        .collect()
}

#[test]
fn a_delivered_word_timed_late_does_not_hide_the_words_after_it() {
    // The decode that delivers "curve" hears it at its window's
    // edge and times it a second late. The next one times it where
    // it sounds, and runs "to find" together.
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        spoken_at(&[
            ("gray", 0.0, 0.3),
            ("to", 0.3, 0.4),
            ("find", 0.4, 0.7),
            ("the", 0.7, 0.8),
            ("outer", 0.8, 1.2),
            ("curve", 1.9, 2.5),
        ]),
    );
    let later = spoken_at(&[
        ("gray", 0.0, 0.3),
        ("define", 0.3, 0.7),
        ("the", 0.7, 0.8),
        ("outer", 0.8, 1.2),
        ("curve", 1.2, 1.5),
        ("and", 1.6, 1.8),
        ("one", 1.8, 2.0),
        ("little", 2.1, 2.4),
    ]);

    assert_eq!(
        text_of(confirmed(&mut agreement, later)).as_deref(),
        Some("and one little")
    );
}

#[test]
fn a_reworded_last_delivered_word_is_told_by_the_words_that_followed_it() {
    // "read" is out, and "and of a" was heard after it. The next
    // decode runs "cock robin" together and writes "read" as "red".
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        timed(&["cock", "robin", "is", "to", "be", "read"]),
    );
    agreement.agree(
        timed(&["cock", "robin", "is", "to", "be", "read", "and", "of", "a"]),
        None,
    );
    let (confirmed, _) = agreement.agree(
        timed(&[
            "cock-robin",
            "is",
            "to",
            "be",
            "red",
            "and",
            "of",
            "a",
            "grass",
        ]),
        None,
    );

    assert_eq!(text_of(confirmed).as_deref(), Some("and of a"));
}

#[test]
fn a_reworded_delivered_phrase_is_not_found_again_in_a_later_copy() {
    // "we can" went out before a cut. The lookback decode writes it
    // as "we can't", and the speaker says "we can" again later.
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        spoken_at(&[("we", 0.0, 0.2), ("can", 0.2, 0.5)]),
    );
    let agreement = agreement.next_buffer(8_000, 0);
    let decode = spoken_at(&[
        ("we", 0.0, 0.2),
        ("can't", 0.2, 0.5),
        ("yes", 0.6, 0.8),
        ("I", 0.8, 0.9),
        ("think", 0.9, 1.1),
        ("we", 1.1, 1.3),
        ("can", 1.3, 1.5),
        ("help", 1.5, 1.8),
    ]);

    let again = agreement.delivered_again(
        &decode,
        Some(LookbackWindow {
            from: 0,
            pause_end: None,
        }),
    );
    assert_eq!(again.map(|again| again.words), Some(2));
}

#[test]
fn words_share_audio_and_lie_apart_only_beyond_drift() {
    let [pdf, f, brushing, instant, later] = [
        ("PDF.", 4.28, 5.16),
        ("F", 5.16, 5.48),
        ("A", 5.1, 5.6),
        ("A", 4.5, 4.5),
        ("A", 5.4, 5.6),
    ]
    .map(|word| spoken_at(&[word]).remove(0));

    assert!(!pdf.overlaps_past_drift(&f) && !pdf.lies_apart_from(&f));
    assert!(!pdf.overlaps_past_drift(&brushing) && !pdf.overlaps_past_drift(&instant));
    assert!(pdf.lies_apart_from(&later));
}

#[rstest::rstest]
#[case::a_stale_mark_dropped("C", "I.", "CI", "I")]
#[case::a_new_mark("C", "I,", "CI?", "I?")]
#[case::a_comma_kept("C", "I", "CI,", "I,")]
#[case::no_symbol_said_twice("src", "slash", "src/", "slash")]
#[case::compound("Main", "Hall", "Mainhall,", "Hall,")]
fn a_waiting_word_merged_into_a_delivered_one_goes_out_as_the_decode_marks_it(
    #[case] delivered: &str,
    #[case] waiting: &str,
    #[case] merged: &str,
    #[case] typed: &str,
) {
    let mut agreement = Agreement::default();
    let delivered = (delivered, 19.99, 20.15);
    agreement.agree(spoken_at(&[delivered]), None);
    agreement.agree(spoken_at(&[delivered, (waiting, 20.55, 20.71)]), None);

    let (out, _) = agreement.agree(
        spoken_at(&[(merged, 20.03, 20.83), ("continues", 20.9, 21.4)]),
        None,
    );

    assert_eq!(text_of(out).as_deref(), Some(typed));
}

#[test]
fn a_compound_before_the_delivery_boundary_stays_whole() {
    let joined = [("today", 0.0, 0.4), ("to", 0.4, 0.6)];
    let split = [("to", 0.0, 0.2), ("day", 0.2, 0.4), ("to", 0.4, 0.6)];
    let closing = [joined[0], joined[1], ("Americans.", 0.6, 1.2)];
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(&joined));
    agreement.agree(spoken_at(&split), None);
    let (out, _) = agreement.agree(spoken_at(&closing), None);
    assert!(out.is_none());
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("Americans.")
    );
}

#[test]
fn a_compound_does_not_take_its_suffix_from_later_speech() {
    let main = ("Main", 0.0, 0.4);
    let later = [("Mainhall", 0.0, 0.4), ("liked", 0.8, 1.1)];
    assert_eq!(
        typed_through(&[&[main], &[main, ("hall", 0.8, 1.1)], &later, &later]),
        "Main liked"
    );
}

#[test]
fn letters_heard_in_a_lookback_spell_a_delivered_word_in_mixed_case() {
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        spoken_at(&[("about", 12.39, 12.71), ("Gcp?", 13.03, 13.83)]),
    );
    let agreement = agreement.next_buffer(225_792, 192_000);
    let window = Some(LookbackWindow {
        from: 192_000,
        pause_end: None,
    });
    let letters = spoken_at(&[
        ("about", 12.39, 12.71),
        ("G", 13.03, 13.3),
        ("C", 13.3, 13.55),
        ("P", 13.55, 13.83),
        ("C", 14.3, 14.5),
    ]);

    let again = agreement.delivered_again(&letters, window);

    assert_eq!(again.map(|again| again.words), Some(4));
}

#[test]
fn a_word_is_not_taken_for_the_two_words_it_runs_together() {
    // "we cannot not go": the second "not" overlaps the end of
    // "cannot", so only the words tell them apart.
    let not = ("not", 0.5, 0.7);
    let go = ("go", 0.7, 0.9);
    assert_eq!(
        typed_through(&[
            &[("we", 0.0, 0.2), ("cannot", 0.2, 0.6)],
            &[("we", 0.0, 0.2), ("cannot", 0.2, 0.6), not],
            &[("we", 0.0, 0.2), ("can", 0.2, 0.6), not, go],
            &[("we", 0.0, 0.2), ("can", 0.2, 0.6), not, go],
        ]),
        "we cannot not go"
    );
}

fn typed_through(decodes: &[&[(&str, f32, f32)]]) -> String {
    let mut agreement = Agreement::default();
    let typed: Vec<String> = decodes
        .iter()
        .filter_map(|decode| text_of(agreement.agree(spoken_at(decode), None).0))
        .collect();
    typed.join(" ")
}

/// Each word lasts 0.3 s with no gap, and "word*3" three times that.
fn typed_from(first: &str, later: &str) -> String {
    let mut agreement = Agreement::default();
    let mut typed = Vec::new();
    for decode in [first, first, later, later] {
        let mut start = 0.0;
        let words: Vec<(&str, f32, f32)> = decode
            .split(' ')
            .map(|word| {
                let (word, slots) = word.split_once('*').unwrap_or((word, "1"));
                let from = start;
                start += 0.3 * slots.parse::<f32>().unwrap();
                (word, from, start)
            })
            .collect();
        typed.extend(text_of(agreement.agree(spoken_at(&words), None).0));
    }
    typed.extend(text_of(agreement.take_tail(None)));
    typed.join(" ")
}

#[test]
fn a_digit_typed_early_is_not_typed_again_as_its_word() {
    // "Q A two dash step": a decode ends on a short "2." and
    // types it, then later decodes time "two" past it.
    let letters = [("Q", 0.0, 0.25), ("A", 0.25, 0.5)];
    let early = [("QA", 0.0, 0.5), ("2.", 0.5, 0.6)];
    let later = [
        ("Q", 0.0, 0.25),
        ("A", 0.25, 0.5),
        ("two", 0.75, 1.0),
        ("dash", 1.0, 1.2),
        ("step.", 1.2, 1.6),
    ];

    assert_eq!(
        typed_through(&[&letters, &letters, &early, &early, &later, &later]),
        "Q A 2. dash step."
    );
}

#[test]
fn a_word_said_again_after_itself_is_not_its_spelling() {
    // "use QA QA more": the second "Q" waits, 550 ms after the
    // first "QA", and the decodes then hear only the second.
    let more = [
        ("use", 0.0, 0.3),
        ("Q", 1.15, 1.35),
        ("A", 1.35, 1.55),
        ("more", 1.6, 1.9),
    ];

    assert_eq!(
        typed_through(&[
            &[("use", 0.0, 0.3), ("QA", 0.3, 0.6)],
            &[("use", 0.0, 0.3), ("QA", 0.3, 0.6), ("Q", 1.15, 1.35)],
            &more,
            &more,
        ]),
        "use QA Q A more"
    );
}

#[rstest::rstest]
#[case::a_named_symbol_and_digit(
    "use 2-step.*3 Then",
    "use two dash step. Then it worked",
    "use 2-step. Then it worked"
)]
#[case::letters_one_by_one("say TLDR*4", "say T L D R now", "say TLDR now")]
#[case::small_letters_after_a_symbol(
    "open press.rs*4 now",
    "open press dot r s now then",
    "open press.rs now then"
)]
#[case::the_letters_of_the_last_word(
    "open press dot rs*2",
    "open press dot r s, now",
    "open press dot rs now"
)]
#[case::a_symbol_with_two_names("run /review*3", "run forward slash review now", "run /review now")]
#[case::a_decimal_point("v1.5*4", "v one point five now", "v1.5 now")]
fn a_word_said_again_in_the_words_that_spell_it_out_is_not_typed_again(
    #[case] first: &str,
    #[case] later: &str,
    #[case] typed: &str,
) {
    assert_eq!(typed_from(first, later), typed);
}

#[rstest::rstest]
#[case::split("cargo.toml*3", "cargo dot tomo now", "cargo.toml now")]
#[case::joined("cargo dot toml", "cargo.lock*3 now", "cargo dot toml now")]
#[case::separate_extension("cargo .toml", "cargo.lock*2 now", "cargo .toml now")]
#[case::spoken_decimal("v1.5*4", "v one point six now", "v1.5 now")]
#[case::written_decimal("v one point five", "v1.6*4 now", "v one point five now")]
#[case::crossed_decimal("v 1.5*3", "v1*2 point six now", "v 1.5 now")]
fn regrouping_a_revised_suffix_keeps_the_next_word(
    #[case] first: &str,
    #[case] later: &str,
    #[case] typed: &str,
) {
    assert_eq!(typed_from(first, later), typed);
}

#[test]
fn a_merged_run_followed_by_old_audio_does_not_place_the_decode() {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, timed(&["use", "the", "A", "I"]));
    let later = timed(&["use", "the", "AI", "again", "now"]);
    assert_eq!(agreement.repeated(&later, 2), Some(0));
}

#[test]
fn delivered_words_said_again_place_a_decode_by_text_under_timing_recovery() {
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        spoken_at(&[("one", 0.0, 0.4), ("two", 0.5, 1.0)]),
    );
    agreement.timing_recovery = true;
    // "two" is timed apart from its delivered audio and "still" lies inside
    // that audio, so recovery advances past "still" while keeping ByText.
    let later = spoken_at(&[
        ("one", 0.0, 0.4),
        ("two", 0.1, 0.3),
        ("still", 0.5, 0.8),
        ("three", 1.1, 1.4),
    ]);
    assert!(matches!(
        agreement.placement(&later),
        Some(Placement::ByText {
            first_new: 3,
            retiming: Some(_),
        })
    ));
}

#[test]
fn pushing_no_words_leaves_the_last_delivered_mark_intact() {
    let mut delivered = Delivered::default();
    delivered.push(&spoken_at(&[("done.", 0.0, 0.4)]), &HeardBoundary::Unknown);
    delivered.push(&[], &HeardBoundary::GoesOn);
    assert_eq!(
        delivered.last().map(|word| word.text.as_str()),
        Some("done.")
    );
}

#[rstest::rstest]
#[case::untimed_revision(".new", None)]
#[case::later_revision(".new", Some(16_000..21_000))]
#[case::later_repeat(".toml", Some(16_000..21_000))]
fn an_untimed_stem_does_not_hide_a_new_extension(
    #[case] extension: &str,
    #[case] span: Option<std::ops::Range<u64>>,
) {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(JOINED));
    let later = vec![Word::new("cargo", None), Word::new(extension, span)];
    assert_eq!(
        text_of(confirmed(&mut agreement, later)).as_deref(),
        Some(extension)
    );
}

#[test]
fn a_word_after_the_filename_is_not_a_revision_of_its_extension() {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(JOINED));
    let later = spoken_at(&[("cargo", 0.0, 0.4), (".new", 0.97, 1.3)]);
    assert_eq!(
        text_of(confirmed(&mut agreement, later)).as_deref(),
        Some(".new")
    );
}

#[rstest::rstest]
#[case::starting_inside_the_word(
    &[("I", 0.61, 0.8)],
    &[("I", 0.59, 0.8), ("think", 0.8, 1.1)],
    "plan ai I think"
)]
#[case::shorter_than_its_edges_drift(
    &[("I", 0.61, 0.69)],
    &[("I", 0.59, 0.8), ("think", 0.8, 1.1)],
    "plan ai I think"
)]
#[case::after_a_word_the_later_decode_drops(
    &[("uh", 0.61, 0.7), ("I", 0.7, 0.925)],
    &[("I", 0.59, 0.925), ("think", 0.925, 1.2)],
    "plan ai I think"
)]
#[case::before_a_second_one_timed_over_both(
    &[("I", 0.61, 0.8), ("I", 0.8, 1.0)],
    &[("I", 0.59, 0.8), ("I", 0.79, 1.0), ("think", 1.0, 1.3)],
    "plan ai I I think"
)]
fn a_waiting_word_said_again_is_not_a_letter_of_the_word_before_it(
    #[case] waiting: &[(&str, f32, f32)],
    #[case] again: &[(&str, f32, f32)],
    #[case] typed: &str,
) {
    // "plan AI, I think": the later decodes time "I" from inside the
    // typed word.
    let delivered = [("plan", 0.0, 0.3), ("ai", 0.3, 0.6)];
    let reworded = [("plan", 0.0, 0.3), ("a", 0.3, 0.45)];
    let before = [&delivered[..], waiting].concat();
    let later = [&reworded[..], again].concat();

    assert_eq!(typed_through(&[&delivered, &before, &later, &later]), typed);
}

#[test]
fn a_word_spelled_out_after_it_is_said_is_typed() {
    assert_eq!(
        typed_from("it is JSON*5", "it is Jason J S O N right"),
        "it is JSON J S O N right"
    );
}

#[test]
fn a_lookback_decode_is_not_held_to_words_from_before_it() {
    // Only "four" sounds inside the lookback, and the decode
    // rewords it. The three words before it are not missing.
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, timed(&["one", "two", "three", "four"]));
    let four = agreement.delivered.words()[3].span.clone().unwrap();
    let agreement = agreement.next_buffer(four.end, four.start);
    let mut decode = timed(&["for", "five"]);
    decode[0].span = Some(four.clone());
    decode[1].span = Some(four.end..2 * four.end);

    let again = agreement.delivered_again(
        &decode,
        Some(LookbackWindow {
            from: four.start,
            pause_end: None,
        }),
    );
    assert_eq!(again.map(|again| again.words), Some(1));
}

#[test]
fn the_delivered_end_follows_the_latest_timing_of_the_last_delivered_word() {
    // "two" goes out timed at its window's edge. The next decode
    // times it where it sounds.
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        spoken_at(&[("one", 0.0, 0.3), ("two", 1.0, 1.6)]),
    );
    let later = spoken_at(&[("one", 0.0, 0.3), ("two", 0.3, 0.6), ("three", 0.7, 1.0)]);
    agreement.agree(later.clone(), None);

    assert_eq!(
        agreement.delivered.through(),
        later[1].span.as_ref().map(|span| span.end)
    );
}

#[test]
fn a_decode_unlike_the_delivered_words_is_not_placed_by_them() {
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        heard(&["one", "two", "three", "four", "five"]),
    );
    let kept = heard(&["one", "too", "tree", "four", "five", "six"]);
    let lost = heard(&["won", "too", "tree", "for", "five", "six"]);

    assert_eq!(
        agreement
            .delivered_again(&kept, None)
            .map(|again| again.words),
        Some(5)
    );
    assert!(agreement.delivered_again(&lost, None).is_none());
}

#[test]
fn the_next_buffer_keeps_every_delivered_word_its_lookback_may_hear() {
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        timed(&[
            "one", "two", "three", "four", "five", "six", "seven", "eight",
        ]),
    );
    let word = agreement.delivered.words()[1].span.clone().unwrap();

    let reaching = agreement.next_buffer(8 * word.end, word.start);
    assert_eq!(reaching.delivered.words().len(), 7);

    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        timed(&[
            "one", "two", "three", "four", "five", "six", "seven", "eight",
        ]),
    );
    let short = agreement.next_buffer(8 * word.end, 8 * word.end);
    assert_eq!(short.delivered.words().len(), CARRIED_WORDS);
}

mod opening {
    use super::*;

    fn words_again(expected: &[Word], next: &[Word], decode: &[Word]) -> usize {
        Opening::of(expected, false, next, decode, None).words
    }

    #[rstest::rstest]
    #[case::a_named_symbol(&["two", "dash", "step"], "2-step.")]
    #[case::letters_one_by_one(&["T", "L", "D", "R"], "TLDR")]
    fn several_words_said_again_as_one_word_are_not_new(
        #[case] typed: &[&str],
        #[case] again: &str,
    ) {
        // "if", then `words` sharing one second of audio, then "came".
        let in_one_second = |words: &[&str]| {
            let each = 1.0 / words.len() as f32;
            let mut timed = vec![("if", 0.0, 0.3)];
            timed.extend((0u8..).zip(words).map(|(index, word)| {
                let start = 0.3 + f32::from(index) * each;
                (*word, start, start + each)
            }));
            timed.push(("came", 1.3, 1.6));
            spoken_at(&timed)
        };
        let expected = in_one_second(typed);
        let expected = &expected[..expected.len() - 1];

        let opening = Opening::of(expected, false, &[], &in_one_second(&[again]), None);

        assert_eq!((opening.words, opening.revised), (2, 0));
    }

    #[rstest::rstest]
    #[case::said_again_after_the_letters(
        &[("I", 0.61, 0.8)],
        &[("a", 0.3, 0.45), ("I", 0.45, 0.62), ("I", 0.62, 0.8)]
    )]
    #[case::timed_apart_from_the_letters(
        &[("PDF", 0.7, 1.0), ("I", 1.0, 1.2)],
        &[("a", 0.3, 0.45), ("I", 0.45, 0.62), ("think", 0.7, 1.0)]
    )]
    fn letters_spell_the_last_word_before_a_waiting_word_like_one_of_them(
        #[case] waiting: &[(&str, f32, f32)],
        #[case] decode: &[(&str, f32, f32)],
    ) {
        let expected = spoken_at(&[("ai", 0.3, 0.6)]);

        assert_eq!(
            words_again(&expected, &spoken_at(waiting), &spoken_at(decode)),
            2
        );
    }

    #[test]
    fn decode_words_past_the_last_expected_word_are_new() {
        let expected = heard(&["one", "two"]);

        assert_eq!(
            words_again(&expected, &[], &heard(&["one", "two", "three"])),
            2
        );
        assert_eq!(
            words_again(&expected, &[], &heard(&["uh", "one", "two", "three"])),
            3
        );
        assert_eq!(words_again(&expected, &[], &heard(&["one", "three"])), 2);
    }

    #[test]
    fn a_word_said_again_as_it_was_outranks_a_rewording() {
        // Either "junk" rewords "two" and both "two" are new, or it
        // is an extra word before "two".
        let decode = heard(&["one", "junk", "two", "two"]);

        assert_eq!(words_again(&heard(&["one", "two"]), &[], &decode), 3);
    }

    #[test]
    fn a_rewording_shares_the_audio_of_the_word_it_replaces() {
        // "that's" covers "that was". "new" sounds later than either.
        let expected = spoken_at(&[("that", 1.5, 1.7), ("was", 1.8, 2.1)]);
        let decode = spoken_at(&[("that's", 1.5, 2.1), ("new", 3.0, 3.3)]);

        assert_eq!(words_again(&expected, &[], &decode), 1);
        let untimed = heard(&["that's", "new"]);
        assert_eq!(words_again(&expected, &[], &untimed), 2);
    }

    #[test]
    fn the_words_that_should_follow_tell_a_reworded_word_from_a_new_one() {
        let (expected, next) = (heard(&["be", "read"]), heard(&["and", "of"]));

        assert_eq!(
            words_again(&expected, &next, &heard(&["be", "red", "and", "of"])),
            2
        );
        assert_eq!(
            words_again(&expected, &next, &heard(&["be", "and", "of"])),
            1
        );
    }

    #[test]
    fn the_words_that_should_follow_never_outweigh_a_word_said_again() {
        // "men" went out timed at its window's edge, and the words
        // heard after it were a stutter of it. The next decode
        // times "men" where it sounds and drops the stutter.
        let expected = spoken_at(&[("four", 2.6, 3.0), ("men", 3.4, 4.0)]);
        let next = spoken_at(&[("two", 4.0, 4.0), ("men", 4.0, 4.0)]);
        let decode = spoken_at(&[("four", 2.5, 2.7), ("men", 2.7, 2.9), ("Titian", 3.3, 4.4)]);

        assert_eq!(words_again(&expected, &next, &decode), 2);
    }

    #[test]
    fn the_words_that_should_follow_outrank_the_cut() {
        // "and" was heard after "read". The lookback decode drops
        // "read" and times "and" early, before the cut.
        let (expected, next) = (heard(&["be", "read"]), heard(&["and"]));
        let decode = spoken_at(&[("be", 0.1, 0.3), ("and", 0.4, 0.6), ("of", 1.2, 1.4)]);
        let cut = Some(u64::from(CANONICAL_SAMPLE_RATE));

        assert_eq!(Opening::of(&expected, false, &next, &decode, cut).words, 1);
    }

    #[test]
    fn a_clipped_first_word_may_be_missing() {
        let expected = heard(&["one", "two", "three"]);
        let decode = heard(&["two", "three", "four"]);

        assert_eq!(Opening::of(&expected, true, &[], &decode, None).revised, 0);
        assert_eq!(Opening::of(&expected, false, &[], &decode, None).revised, 1);
    }

    #[test]
    fn confirmed_waiting_words_are_not_taken_for_a_clipped_word() {
        // "yes please right now" waits, and the decode times its
        // "now" early, over the delivered "now".
        let expected = spoken_at(&[("old", 0.0, 0.4), ("now", 0.5, 0.8)]);
        let next = spoken_at(&[
            ("yes", 1.2, 1.4),
            ("please", 1.4, 1.7),
            ("right", 1.7, 2.0),
            ("now", 2.0, 2.3),
        ]);
        let decode = spoken_at(&[
            ("yes", 1.2, 1.4),
            ("please", 1.4, 1.7),
            ("right", 1.7, 2.0),
            ("now", 0.7, 2.3),
            ("works", 2.4, 2.7),
        ]);

        let opening = Opening::of(&expected, true, &next, &decode, Some(16_000));

        assert_eq!(opening.words, 0);
    }

    /// "PDF." then "ASAP", delivered before a lookback that clips "PDF.".
    fn typed_pdf_then_asap() -> Vec<Word> {
        spoken_at(&[("PDF.", 4.28, 5.16), ("ASAP", 6.17, 7.29)])
    }

    #[test]
    fn letters_timed_at_instants_are_no_evidence_for_a_clipped_word() {
        let expected = typed_pdf_then_asap();
        let decode = spoken_at(&[
            ("E", 4.84, 4.92),
            ("F", 5.16, 5.48),
            ("A", 6.3, 6.3),
            ("S", 6.6, 6.6),
            ("A", 6.8, 6.8),
            ("P", 7.0, 7.0),
            ("Let's", 11.0, 11.48),
        ]);

        let opening = Opening::of(&expected, true, &[], &decode, None);

        assert_eq!(opening.words, 0);
    }

    #[test]
    fn a_waiting_repeat_timed_over_the_word_it_repeats_stays_new() {
        // "PDF 2" went out and "two works" waits. The decode times
        // "two" well inside the delivered "2".
        let expected = spoken_at(&[("PDF", 0.0, 0.6), ("2", 0.6, 0.9)]);
        let next = spoken_at(&[("two", 0.75, 1.2), ("works", 1.2, 1.5)]);
        let decode = spoken_at(&[("F", 0.4, 0.6), ("two", 0.75, 1.2), ("works", 1.2, 1.5)]);

        let opening = Opening::of(&expected, true, &next, &decode, Some(12_800));

        assert_eq!(opening.words, 1);
    }

    #[test]
    fn a_waiting_number_heard_as_a_word_is_no_clipped_word() {
        // "PDF 1" went out and "1 more" waits. The decode writes
        // "one more", with "one" timed inside the delivered "1".
        let expected = spoken_at(&[("PDF", 0.0, 0.6), ("1", 0.6, 0.9)]);
        let next = spoken_at(&[("1", 0.75, 1.1), ("more", 1.1, 1.4)]);
        let decode = spoken_at(&[("F", 0.4, 0.6), ("one", 0.75, 1.1), ("more", 1.1, 1.4)]);

        let opening = Opening::of(&expected, true, &next, &decode, Some(12_800));

        // The fragment isn't free, but "one" still belongs to "one more".
        assert_eq!((opening.words, opening.revised), (1, 1));
    }

    #[test]
    fn two_runs_to_one_end_leave_no_word_new() {
        // "forward slash" and "slash" both say the delivered "slash".
        let expected = spoken_at(&[("PDF.", 4.28, 5.16), ("slash", 6.0, 7.0)]);
        let decode = spoken_at(&[
            ("E", 4.84, 4.92),
            ("F", 5.16, 5.48),
            ("forward", 6.0, 6.5),
            ("slash", 6.5, 7.0),
            ("next", 8.0, 8.5),
        ]);

        let opening = Opening::of(&expected, true, &[], &decode, None);

        assert_eq!((opening.words, opening.revised), (4, 0));
    }

    #[test]
    fn a_word_timed_at_an_instant_is_no_evidence_for_a_clipped_word() {
        let expected = typed_pdf_then_asap();
        let decode = spoken_at(&[
            ("E", 4.84, 4.92),
            ("F", 5.16, 5.48),
            ("ASAP", 6.5, 6.5),
            ("Let's", 11.0, 11.48),
        ]);

        let opening = Opening::of(&expected, true, &[], &decode, None);

        assert_eq!(opening.words, 0);
    }

    #[test]
    fn the_heard_end_of_a_clipped_word_is_not_new() {
        // The lookback opens inside "PDF" and hears its end as "E F".
        let expected = typed_pdf_then_asap();
        let decode = spoken_at(&[
            ("E", 4.84, 4.92),
            ("F", 5.16, 5.48),
            ("A", 6.2, 6.36),
            ("S", 6.6, 6.84),
            ("A", 6.84, 7.0),
            ("P.", 7.16, 7.4),
            ("Let's", 11.0, 11.48),
        ]);

        let opening = Opening::of(&expected, true, &[], &decode, None);

        assert_eq!((opening.words, opening.revised), (6, 0));
    }

    #[test]
    fn a_clipped_word_keeps_its_cost_when_the_rest_fits_twice() {
        // "ASAP" said again, then spelled out over the same audio.
        // Either "F" alone or "F ASAP" may be the end of "PDF".
        let expected = spoken_at(&[("PDF.", 4.28, 5.16), ("ASAP", 5.1, 6.0)]);
        let decode = spoken_at(&[
            ("F", 4.9, 5.1),
            ("ASAP", 5.1, 5.2),
            ("A", 5.5, 5.6),
            ("S", 5.6, 5.7),
            ("A", 5.7, 5.8),
            ("P", 5.8, 6.0),
        ]);

        let opening = Opening::of(&expected, true, &[], &decode, None);

        assert_eq!((opening.words, opening.revised), (2, 1));
    }
}

fn opening_loss() -> [Vec<Word>; 2] {
    let decodes: [Vec<(String, std::ops::Range<u64>)>; 2] =
        serde_json::from_str(include_str!("../../opening-loss.json")).unwrap();
    decodes.map(|words| {
        words
            .into_iter()
            .map(|(text, span)| Word::new(text, Some(span)))
            .collect()
    })
}

#[test]
fn an_omitted_opening_and_new_final_words_both_survive() {
    let [previous, current] = opening_loss();
    let suffix = text_of(segment_of(&current)).unwrap();
    let expected = format!("And to spread abroad its widening tale. {suffix}");
    for repetitions in [1, 2] {
        let mut agreement = Agreement::default();
        agreement.agree(previous.clone(), None);
        for _ in 0..repetitions {
            let (segment, standing) = agreement.agree(current.clone(), None);
            assert!(
                segment.is_none(),
                "restored words are not a second observation"
            );
            assert_ne!(standing, Standing::Settled);
        }
        assert_eq!(
            text_of(agreement.take_tail(None)).as_deref(),
            Some(expected.as_str())
        );
    }
}

#[test]
fn a_later_complete_decode_can_correct_the_retained_opening() {
    let [previous, current] = opening_loss();
    let mut recovered = previous[..7].to_vec();
    recovered[6].text = "tail.".to_owned();
    recovered.extend(current.clone());
    let expected = text_of(segment_of(&recovered)).unwrap();
    let mut agreement = Agreement::default();
    agreement.agree(previous, None);
    agreement.agree(current, None);
    let (confirmed, _) = agreement.agree(recovered, None);
    let actual = format!(
        "{} {}",
        text_of(confirmed).unwrap(),
        text_of(agreement.take_tail(None)).unwrap()
    );
    assert_eq!(actual, expected);
}

#[test]
fn a_revision_covering_the_earlier_audio_replaces_the_opening() {
    let [previous, mut current] = opening_loss();
    let shift = current[0].span.as_ref().unwrap().start - previous[0].span.as_ref().unwrap().start;
    for word in &mut current {
        let span = word.span.as_mut().unwrap();
        span.start -= shift;
        span.end -= shift;
    }
    let expected = text_of(segment_of(&current));
    let mut agreement = Agreement::default();
    agreement.agree(previous, None);
    agreement.agree(current.clone(), None);
    let (confirmed, standing) = agreement.agree(current, None);
    assert_eq!(text_of(confirmed), expected);
    assert_eq!(standing, Standing::Settled);
}

#[test]
fn an_untimed_revision_does_not_restore_an_opening() {
    for previous_untimed in [false, true] {
        let [mut previous, mut current] = opening_loss();
        for word in if previous_untimed {
            &mut previous
        } else {
            &mut current
        } {
            word.span = None;
        }
        let expected = text_of(segment_of(&current));
        let mut agreement = Agreement::default();
        agreement.agree(previous, None);
        agreement.agree(current.clone(), None);
        let (confirmed, _) = agreement.agree(current, None);
        assert_eq!(text_of(confirmed), expected);
    }
}

#[test]
fn a_delivered_opening_is_not_repeated() {
    let [previous, current] = opening_loss();
    let suffix = text_of(segment_of(&current)).unwrap();
    let expected = format!("And to spread abroad its widening tale. {suffix}");
    let mut agreement = Agreement::default();
    agreement.agree(previous.clone(), None);
    let (first, _) = agreement.agree(previous, None);
    agreement.agree(current.clone(), None);
    let (second, _) = agreement.agree(current, None);
    assert_eq!(
        format!("{} {}", text_of(first).unwrap(), text_of(second).unwrap()),
        expected
    );
}

/// Back-to-back words, each longer than a timing's blur.
fn timed(list: &[&str]) -> Vec<Word> {
    let word_samples = 10 * TRIM_FRAME_SAMPLES as u64;
    list.iter()
        .zip(0u64..)
        .map(|(word, index)| {
            Word::new(
                *word,
                Some(index * word_samples..(index + 1) * word_samples),
            )
        })
        .collect()
}

/// "call the A P I", then "call the API now".
fn letters_run_together(with_timings: bool) -> (Vec<Word>, Vec<Word>) {
    let mut said = timed(&["call", "the", "A", "P", "I", "now"]);
    let (start, end) = (
        said[2].span.clone().unwrap().start,
        said[4].span.clone().unwrap().end,
    );
    let mut merged = vec![
        said[0].clone(),
        said[1].clone(),
        Word::new("API", Some(start..end)),
        said[5].clone(),
    ];
    said.truncate(5);
    if !with_timings {
        for word in said.iter_mut().chain(&mut merged) {
            word.span = None;
        }
    }
    (said, merged)
}

#[rstest::rstest]
fn a_tail_after_typed_letters_run_together_keeps_its_new_words(
    #[values(true, false)] with_timings: bool,
) {
    let (letters, merged) = letters_run_together(with_timings);
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, letters);
    agreement.agree(merged, None);
    assert_eq!(text_of(agreement.take_tail(None)).as_deref(), Some("now"));
}

#[rstest::rstest]
#[case::split(&["read", "U.S."], &["read", "U", "S", "now"], "now")]
#[case::joined(&["read", "A", "B", "C"], &["read", "A.B.C.", "now"], "now")]
#[case::sentence_end(&["read", "U.S."], &["read", "U.", "S", "now"], "S now")]
fn untimed_initials_match_only_within_a_sentence(
    #[case] delivered: &[&str],
    #[case] later: &[&str],
    #[case] expected: &str,
) {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, heard(delivered));
    agreement.agree(heard(later), None);
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some(expected)
    );
}

#[rstest::rstest]
#[case::one_occurrence(&["read", "U", "S", "again"])]
#[case::two_occurrences(&["read", "U", "S", "S", "again"])]
fn untimed_initials_leave_a_waiting_letter_to_be_confirmed(#[case] later: &[&str]) {
    let mut agreement = Agreement::default();
    agreement.agree(heard(&["read", "U.S."]), None);
    agreement.agree(heard(&["read", "U.S.", "S", "again"]), None);

    let (confirmed, _) = agreement.agree(heard(later), None);
    assert_eq!(text_of(confirmed).as_deref(), Some("S again"));
    assert!(agreement.take_tail(None).is_none());
}

#[test]
fn a_revised_word_in_a_delivered_slot_is_not_taken_for_a_dropped_one() {
    let mut agreement = Agreement::default();
    agreement.agree(timed(&["jumps", "over", "the", "the"]), None);
    let (first, _) = agreement.agree(timed(&["jumps", "over", "the", "the"]), None);
    agreement.agree(timed(&["jumps", "over", "the", "lazy", "dog"]), None);
    let (second, _) = agreement.agree(timed(&["jumps", "over", "the", "lazy", "dog"]), None);

    assert_eq!(text_of(first).as_deref(), Some("jumps over the the"));
    assert_eq!(text_of(second).as_deref(), Some("dog"));
}

#[test]
fn a_timed_revision_at_eof_drains_only_audio_past_the_delivered_end() {
    let mut agreement = Agreement::default();
    let opening = timed(&["one", "two", "three", "four"]);
    confirmed(&mut agreement, opening);
    let mut revised = timed(&["different", "words", "replace", "the", "opening", "later"]);
    let through = agreement.delivered.through().unwrap();
    let early = (HEARD_MARGIN_FRAMES * TRIM_FRAME_SAMPLES) as u64 + 100;
    revised[4].span = Some(through - early..through + 100);
    agreement.agree(revised, None);
    assert_eq!(text_of(agreement.take_tail(None)).as_deref(), Some("later"));
}

#[test]
fn a_recovered_word_that_drifted_early_is_still_new_speech() {
    let mut agreement = Agreement::default();
    let opening = timed(&["one", "two", "three", "four"]);
    confirmed(&mut agreement, opening);
    let mut revised = timed(&["different", "words", "replace", "the", "opening", "later"]);
    let through = agreement.delivered.through().unwrap();
    revised[4].span = Some(through - 100..through + 100);
    agreement.agree(revised, None);
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("opening later")
    );
}

#[test]
fn a_timed_recovery_does_not_reopen_audio_when_the_prefix_returns() {
    let mut agreement = Agreement::default();
    let opening = timed(&["one", "two", "three", "four"]);
    confirmed(&mut agreement, opening);
    let mut revised = timed(&[
        "a",
        "completely",
        "different",
        "opening",
        "new",
        "speech",
        "is",
        "here",
    ]);
    let early = (HEARD_MARGIN_FRAMES * TRIM_FRAME_SAMPLES) as u64 + 100;
    revised[3].span.as_mut().unwrap().start = agreement.delivered.through().unwrap() - early;
    assert!(agreement.agree(revised[4..].to_vec(), None).0.is_none());
    let (confirmed, _) = agreement.agree(revised.clone(), None);
    assert_eq!(text_of(confirmed).as_deref(), Some("new speech is here"));
    assert!(agreement.agree(revised, None).0.is_none());
    assert!(agreement.take_tail(None).is_none());
}

#[test]
fn unplaceable_untimed_speech_does_not_repeat_delivered_audio() {
    let mut agreement = Agreement::default();
    let opening = heard(&["one", "two", "three", "four"]);
    confirmed(&mut agreement, opening);
    let revised = heard(&["a", "completely", "different", "opening", "new", "speech"]);
    for _ in 0..2 {
        assert!(agreement.agree(revised.clone(), None).0.is_none());
    }
    assert!(agreement.take_tail(None).is_none());
}

#[test]
fn a_stable_delivered_prefix_survives_timing_drift() {
    // One frame of drift sits inside the timing margin; four lie beyond it.
    for drift in [TRIM_FRAME_SAMPLES as u64, 4 * TRIM_FRAME_SAMPLES as u64] {
        for finish_at_eof in [false, true] {
            let mut agreement = Agreement::default();
            let opening = timed(&["one", "two", "three", "four"]);
            confirmed(&mut agreement, opening);
            let mut continued = timed(&["one", "two", "three", "four", "five"]);
            let boundary = continued[4].span.as_ref().unwrap().start - drift;
            continued[3].span.as_mut().unwrap().end = boundary;
            continued[4].span.as_mut().unwrap().start = boundary;
            agreement.agree(continued.clone(), None);
            let confirmed = if finish_at_eof {
                agreement.take_tail(None)
            } else {
                agreement.agree(continued, None).0
            };
            assert_eq!(text_of(confirmed).as_deref(), Some("five"));
            assert!(agreement.take_tail(None).is_none());
        }
    }
}

#[test]
fn delivering_a_short_recovered_tail_does_not_reopen_the_discarded_prefix() {
    let mut agreement = Agreement::default();
    let opening = timed(&["one", "two", "three", "four"]);
    confirmed(&mut agreement, opening);
    let revised = timed(&[
        "new",
        "completely",
        "different",
        "opening",
        "new",
        "speech",
        "here",
    ]);
    agreement.agree(revised[4..].to_vec(), None);
    let (confirmed, _) = agreement.agree(revised[4..].to_vec(), None);
    assert_eq!(text_of(confirmed).as_deref(), Some("new speech here"));
    for _ in 0..2 {
        assert!(agreement.agree(revised.clone(), None).0.is_none());
    }
    assert!(agreement.take_tail(None).is_none());
}

#[test]
fn a_short_timed_recovery_does_not_lower_the_delivered_audio_boundary() {
    let mut agreement = Agreement::default();
    let opening = timed(&["one", "two", "three", "four", "five", "six"]);
    confirmed(&mut agreement, opening);
    let revised = timed(&[
        "a",
        "different",
        "revised",
        "opening",
        "five",
        "six",
        "seven",
    ]);
    for length in [4, 5, 6, 7] {
        assert!(
            agreement
                .agree(revised[..length].to_vec(), None)
                .0
                .is_none()
        );
    }
    let (confirmed, _) = agreement.agree(revised, None);
    assert_eq!(text_of(confirmed).as_deref(), Some("seven"));
    assert!(agreement.take_tail(None).is_none());
}

#[test]
fn a_delivered_anchor_after_recovery_allows_timing_drift() {
    let mut agreement = Agreement::default();
    let opening = timed(&["one", "two", "three", "four"]);
    confirmed(&mut agreement, opening);
    let revised = timed(&["a", "completely", "different", "opening", "new", "speech"]);
    confirmed(&mut agreement, revised);
    let mut continued = timed(&[
        "a",
        "completely",
        "different",
        "opening",
        "new",
        "speech",
        "continues",
    ]);
    let drifted_end = agreement.delivered.through().unwrap() - 2_048;
    continued[5].span.as_mut().unwrap().end = drifted_end;
    continued[6].span.as_mut().unwrap().start = drifted_end;
    agreement.agree(continued.clone(), None);
    let (confirmed, _) = agreement.agree(continued, None);
    assert_eq!(text_of(confirmed).as_deref(), Some("continues"));
    assert!(agreement.take_tail(None).is_none());
}

#[test]
fn a_recovered_delivered_anchor_survives_loss_and_return_of_timings() {
    let mut agreement = Agreement::default();
    let opening = timed(&["one", "two", "three", "four"]);
    confirmed(&mut agreement, opening);
    let revised = timed(&["a", "completely", "different", "opening", "new", "speech"]);
    let (first, standing) = agreement.agree(revised.clone(), None);
    assert!(first.is_none());
    assert_ne!(standing, Standing::Settled);
    assert_eq!(agreement.preview(), "new speech");
    let (confirmed, _) = agreement.agree(revised, None);
    assert_eq!(text_of(confirmed).as_deref(), Some("new speech"));

    let untimed = heard(&[
        "a",
        "completely",
        "different",
        "opening",
        "new",
        "speech",
        "continues",
    ]);
    agreement.agree(untimed.clone(), None);
    let (confirmed, _) = agreement.agree(untimed, None);
    assert_eq!(text_of(confirmed).as_deref(), Some("continues"));

    let timed = timed(&[
        "a",
        "completely",
        "different",
        "opening",
        "new",
        "speech",
        "continues",
        "later",
    ]);
    agreement.agree(timed.clone(), None);
    let (confirmed, _) = agreement.agree(timed, None);
    assert_eq!(text_of(confirmed).as_deref(), Some("later"));
    assert!(agreement.take_tail(None).is_none());
}

#[test]
fn an_untimed_candidate_cannot_anchor_a_discarded_prefix() {
    let mut agreement = Agreement::default();
    let opening = timed(&["one", "two", "three", "four"]);
    confirmed(&mut agreement, opening);
    agreement.agree(
        timed(&["a", "completely", "different", "opening", "new", "speech"]),
        None,
    );
    let untimed = heard(&[
        "a",
        "completely",
        "different",
        "opening",
        "new",
        "speech",
        "continues",
    ]);
    for _ in 0..2 {
        assert!(agreement.agree(untimed.clone(), None).0.is_none());
    }
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("new speech")
    );
}

#[test]
fn a_phrase_said_again_in_a_fresh_buffer_is_new_speech() {
    let mut agreement = Agreement::default();
    agreement.agree(timed(&["a", "b", "c", "d"]), None);
    agreement.agree(timed(&["a", "b", "c", "d"]), None);
    let mut agreement = agreement.next_buffer(0, u64::MAX);

    // The fresh buffer starts after "d" and hears the phrase again.
    let later = timed(&["a", "b", "c", "d", "e", "f", "g", "a", "b", "c", "d", "h"]);
    let later = later[4..].to_vec();
    agreement.agree(later.clone(), None);
    let (confirmed, _) = agreement.agree(later, None);

    assert_eq!(text_of(confirmed).as_deref(), Some("e f g a b c d h"));
}

#[test]
fn agreement_delivers_a_confirmed_prefix_once() {
    let mut agreement = Agreement::default();
    let (first, standing) = agreement.agree(heard(&["alpha", "beta"]), None);
    assert_eq!(text_of(first), None, "one decode confirms nothing");
    assert_ne!(standing, Standing::Settled);

    let (second, standing) = agreement.agree(heard(&["alpha", "beta", "gamma"]), None);
    assert_eq!(text_of(second).as_deref(), Some("alpha beta"));
    assert_ne!(
        standing,
        Standing::Settled,
        "a decode that grew has not settled"
    );

    let (third, standing) = agreement.agree(heard(&["alpha", "beta", "gamma"]), None);
    assert_eq!(text_of(third).as_deref(), Some("gamma"));
    assert_eq!(standing, Standing::Settled, "two identical decodes settle");
    assert_eq!(text_of(agreement.take_tail(None)), None);
}

#[rstest::rstest]
#[case::filename(&["cargo"], "cargo.toml", ".toml now?")]
#[case::spoken_dot(&["cargo", "dot"], "cargo.toml", "toml now?")]
#[case::multiple_dots(&["two"], "two.0.2.27", ".0.2.27 now?")]
#[case::dotted_initials(&["A"], "A.B.C.,", ".B.C., now?")]
fn a_joined_word_delivers_only_the_confirmed_extension(
    #[case] delivered: &[&str],
    #[case] joined: &str,
    #[case] rest: &str,
) {
    let mut agreement = Agreement::default();
    let mut said = said_after_open(delivered);
    agreement.agree(spoken_at(&said), None);
    said.push(("so", 1.3, 1.4));
    let (out, _) = agreement.agree(spoken_at(&said), None);
    assert_eq!(text_of(out), Some(format!("open {}", delivered.join(" "))));
    let later = spoken_at(&[("open", 0.0, 0.4), (joined, 0.5, 1.6), ("now?", 1.7, 2.0)]);
    let (out, _) = agreement.agree(later.clone(), None);
    assert_eq!(text_of(out), None, "one decode confirms nothing");
    let (out, _) = agreement.agree(later, None);
    assert_eq!(text_of(out).as_deref(), Some(rest), "{joined}");
}

#[test]
fn a_pending_extension_survives_an_ignored_decode_and_a_cut() {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(&[("cargo", 0.0, 0.4)]));
    agreement.agree(spoken_at(&[("cargo.toml", 0.0, 1.0)]), None);
    agreement.agree(Vec::new(), None);
    let mut agreement = agreement.next_buffer_keeping_waiting(6_400, 0);
    assert!(agreement.preview().is_empty());
    let tail = agreement.take_tail(None).unwrap();
    assert_eq!(tail.as_str(), ".toml");
    assert_eq!(tail.span(), Some(0..16_000));
    assert!(tail.word_spans().is_none());

    let revised = spoken_at(&[("cargo.lock", 0.0, 1.0), ("now", 1.0, 1.3)]);
    assert_eq!(
        text_of(confirmed(&mut agreement, revised)).as_deref(),
        Some("now")
    );
}

#[rstest::rstest]
#[case::joined(JOINED, JOINED)]
#[case::split_confirmation(JOINED, SPLIT)]
#[case::joined_confirmation(SPLIT, JOINED)]
fn revising_a_delivered_extension_leaves_the_next_word_alone(
    #[case] first: &[(&str, f32, f32)],
    #[case] confirmation: &[(&str, f32, f32)],
) {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(&[("cargo", 0.0, 0.4)]));
    agreement.agree(spoken_at(first), None);
    let (out, _) = agreement.agree(spoken_at(confirmation), None);
    assert_eq!(text_of(out).as_deref(), Some(".toml"));

    let revised = spoken_at(&[("cargo.lock", 0.0, 1.0), ("now", 1.0, 1.3)]);
    assert_eq!(
        text_of(confirmed(&mut agreement, revised)).as_deref(),
        Some("now")
    );
}

const JOINED: &[(&str, f32, f32)] = &[("cargo.toml", 0.0, 1.0)];
const SPLIT: &[(&str, f32, f32)] = &[("cargo", 0.0, 0.4), (".toml", 0.4, 1.0)];

#[rstest::rstest]
#[case::bare_stem("cargo")]
#[case::deferred_mark("cargo.")]
fn restoring_the_dot_keeps_the_filename_together(#[case] stem: &str) {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(&[(stem, 0.0, 0.4)]));
    agreement.agree(spoken_at(JOINED), None);
    let bare = spoken_at(&[("cargo", 0.0, 0.4), ("toml", 0.4, 1.0)]);
    assert_eq!(text_of(agreement.agree(bare, None).0), None);
    assert_eq!(
        text_of(confirmed(&mut agreement, spoken_at(SPLIT))).as_deref(),
        Some(".toml")
    );
    let revised = spoken_at(&[("cargo.lock", 0.0, 1.0), ("now", 1.0, 1.3)]);
    assert_eq!(
        text_of(confirmed(&mut agreement, revised)).as_deref(),
        Some("now")
    );
}

#[test]
fn two_bare_words_do_not_restore_a_retracted_dot() {
    let stem = &[("cargo", 0.0, 0.4)];
    let bare = &[("cargo", 0.0, 0.4), ("toml", 0.4, 1.0)];
    assert_eq!(
        typed_through(&[stem, stem, JOINED, bare, bare]),
        "cargo toml"
    );
}

#[rstest::rstest]
#[case::period("cargo.")]
#[case::question("cargo?")]
#[case::exclamation("cargo!")]
fn a_joined_filename_continues_past_a_deferred_mark(#[case] stem: &str) {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(&[(stem, 0.0, 0.4)]));
    let joined = spoken_at(&[("cargo.toml", 0.0, 1.0), ("now", 1.0, 1.3)]);
    let out = confirmed(&mut agreement, joined).unwrap();
    assert_eq!(out.as_str(), ".toml now");
    assert_eq!(out.sentence_ended_before(), Some(false));
}

#[test]
fn regrouping_a_delivered_domain_does_not_repeat_its_suffix() {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(&[("example", 0.0, 0.3)]));
    let out = confirmed(&mut agreement, spoken_at(&[("example.co.uk", 0.0, 1.5)]));
    assert_eq!(text_of(out).as_deref(), Some(".co.uk"));

    let regrouped = spoken_at(&[
        ("example.co", 0.0, 0.9),
        ("dot", 0.9, 1.2),
        ("uk", 1.2, 1.5),
    ]);
    assert_eq!(text_of(confirmed(&mut agreement, regrouped)), None);
    assert_eq!(text_of(agreement.take_tail(None)), None);
}

#[test]
fn a_waiting_filename_after_the_same_word_keeps_its_stem() {
    let mut agreement = Agreement::default();
    agreement.agree(spoken_at(&[("cargo", 0.0, 0.5)]), None);
    let both = spoken_at(&[("cargo", 0.0, 0.5), ("cargo.toml", 0.5, 1.2)]);
    assert_eq!(
        text_of(agreement.agree(both, None).0).as_deref(),
        Some("cargo")
    );
    let next = spoken_at(&[("cargo.toml", 0.49, 1.2)]);
    assert_eq!(
        text_of(agreement.agree(next, None).0).as_deref(),
        Some("cargo.toml")
    );
}

#[test]
fn a_second_filename_brushing_the_first_keeps_its_stem() {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(&said_after_open(&["cargo"])));
    let later = spoken_at(&[
        ("open", 0.0, 0.4),
        ("cargo", 0.5, 0.72),
        ("cargo.toml", 0.72, 1.6),
        ("now", 1.7, 2.0),
    ]);
    assert_eq!(
        text_of(confirmed(&mut agreement, later)).as_deref(),
        Some("cargo.toml now")
    );
}

#[rstest::rstest]
#[case::same_audio(&["cargo"], "cargo.toml", 0.75)]
#[case::longer_word(&["the"], "these", 1.6)]
fn a_revision_of_delivered_words_adds_no_extension(
    #[case] delivered: &[&str],
    #[case] joined: &str,
    #[case] end: f32,
) {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(&said_after_open(delivered)));
    let later = spoken_at(&[("open", 0.0, 0.4), (joined, 0.5, end), ("now", 1.7, 2.0)]);
    assert_eq!(
        text_of(confirmed(&mut agreement, later)).as_deref(),
        Some("now")
    );
}

#[rstest::rstest]
#[case::hyphen(&["double"], "double-dash")]
#[case::opening_on_an_earlier_word(&["e", "z", "e"], "e.z.e.n")]
fn an_ambiguous_extension_blocks_completion_instead_of_silently_skipping_to_now(
    #[case] delivered: &[&str],
    #[case] joined: &str,
) {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(&said_after_open(delivered)));
    let later = spoken_at(&[("open", 0.0, 0.4), (joined, 0.5, 1.6), ("now", 1.7, 2.0)]);
    assert!(confirmed(&mut agreement, later).is_none());
    assert!(agreement.take_tail(None).is_none());
    let error = agreement.check_resolved().unwrap_err();
    assert_eq!(
        error.unresolved().unwrap().review().unwrap().as_str(),
        format!("{joined} now")
    );
}

fn said_after_open<'a>(delivered: &[&'a str]) -> Vec<(&'a str, f32, f32)> {
    let mut said = vec![("open", 0.0, 0.4)];
    said.extend(delivered.iter().zip(0..).map(|(word, at)| {
        let start = 0.5 + 0.3 * at as f32;
        (*word, start, start + 0.25)
    }));
    said
}

#[test]
fn an_empty_decode_keeps_the_last_one_in_force() {
    let mut agreement = Agreement::default();
    agreement.agree(heard(&["one", "two"]), None);
    let (confirmed, standing) = agreement.agree(heard(&[]), None);
    assert_eq!(text_of(confirmed), None);
    assert_ne!(standing, Standing::Settled);
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("one two")
    );
}

#[test]
fn lcp_stops_at_the_first_disagreement_ignoring_case_and_punctuation() {
    assert_eq!(lcp(&[], &heard(&["any"])), 0);
    assert_eq!(lcp(&heard(&["Hello,"]), &heard(&["hello"])), 1);
    assert_eq!(
        lcp(
            &heard(&["one", "two", "three"]),
            &heard(&["one", "too", "three"])
        ),
        1
    );
    assert_eq!(
        lcp(&heard(&["one", "two"]), &heard(&["one", "two", "three"])),
        2
    );
}

#[test]
fn a_word_goes_out_though_decodes_dispute_its_closing_mark() {
    let mut agreement = Agreement::default();
    agreement.agree(heard(&["the", "end."]), None);

    let confirmed = agreement.agree(heard(&["the", "end"]), None).0;

    assert_eq!(text_of(confirmed).as_deref(), Some("the end"));
}

#[test]
fn an_opening_needs_more_than_its_edges_to_omit_words() {
    let first = spoken_from(0., &["hello", "important", "secret", "world"]);
    let mut agreement = Agreement::default();
    agreement.agree(spoken_at(&first), None);
    assert!(
        agreement
            .agree(spoken_at(&[first[0], first[3]]), None)
            .0
            .is_none()
    );
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("hello important secret world")
    );
}

#[test]
fn an_untimed_suffix_is_not_a_replacement_for_the_opening() {
    let mut agreement = Agreement::default();
    agreement.agree(heard(&["one", "two", "three", "four"]), None);
    agreement.agree(heard(&["four"]), None);
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("one two three four")
    );
}

#[test]
fn a_shorter_decode_said_twice_running_replaces_the_one_in_force() {
    let mut agreement = Agreement::default();
    agreement.agree(
        heard(&["it", "rained,", "but", "only", "a", "little."]),
        None,
    );
    agreement.agree(heard(&["it", "snowed."]), None);

    agreement.agree(heard(&["it", "snowed."]), None);

    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("snowed.")
    );
}

#[test]
fn eight_words_are_invented_only_when_faster_than_anyone_speaks() {
    let said = |length: f32| -> Vec<Word> {
        let words: Vec<(&str, f32, f32)> = (0..8)
            .map(|word| ("word", word as f32 * length, (word + 1) as f32 * length))
            .collect();
        spoken_at(&words)
    };

    assert!(!crammed(&said(0.12)), "a fast phrase is speech");
    assert!(crammed(&said(0.05)));
}

#[test]
fn a_streamed_time_keeps_only_the_period_the_formatter_would_keep() {
    let vocabulary = VocabularyMatcher::default();
    for (first, again, next, expected) in [
        ("p.m.", "p.m.", "We", "at 3 PM. We left."),
        ("a.m.", "a.m.", "we", "at 3 AM we left."),
        ("p.m.", "p.m", "We", "at 3 PM We left."),
        ("p.m", "p.m.", "We", "at 3 PM We left."),
    ] {
        let mut agreement = Agreement::default();
        let mut corrector = SegmentCorrector::new(&vocabulary);
        let first = confirmed(&mut agreement, heard(&["at", "three", first])).unwrap();
        let _ = corrector.push_sourced(&first, first.as_str());
        let _ = corrector.release_paused_sourced();
        let rest = confirmed(
            &mut agreement,
            heard(&["at", "three", again, next, "left."]),
        )
        .unwrap();
        let _ = corrector.push_sourced(&rest, rest.as_str());
        assert_eq!(corrector.finish_sourced().text, expected);
    }
}

#[test]
fn a_mark_written_after_its_word_went_out_comes_with_the_next_words() {
    // "works" went out with no mark. A later decode ends the sentence
    // there, so the words after it carry the mark it wrote.
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, heard(&["it", "works"]));
    let next = confirmed(&mut agreement, heard(&["it", "works?", "But", "why"])).unwrap();

    assert_eq!(next.as_str(), "But why");
    assert_eq!(
        next.boundary_before(),
        &HeardBoundary::Marked(MarkedWord::new("works", ClosingMark::Question))
    );
}

#[test]
fn a_mark_after_a_reworded_delivered_word_stays_behind() {
    // The decode says the delivered words again, but not as they went
    // out, so it is not known to be reading the words that were typed.
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, heard(&["we", "should", "go", "now"]));
    let next = confirmed(
        &mut agreement,
        heard(&["we", "should", "leave", "now.", "Yes"]),
    );
    assert_eq!(
        next.map(|next| (next.as_str().to_owned(), next.boundary_before().clone())),
        Some(("Yes".to_owned(), HeardBoundary::Ended))
    );
}

#[test]
fn a_mark_written_on_a_word_other_than_the_last_delivered_stays_behind() {
    // "the" went out. The next decode drops it and ends the sentence on
    // "finished", which is not where the typed text stops.
    let mut agreement = Agreement::default();
    agreement.agree(heard(&["We", "finished", "the"]), None);
    agreement.agree(heard(&["We", "finished", "the", "report"]), None);
    let (next, _) = agreement.agree(heard(&["We", "finished.", "report"]), None);
    let next = next.expect("the decode delivers the word after the drop");

    assert_eq!(next.as_str(), "report");
    assert_eq!(next.boundary_before(), &HeardBoundary::Ended);
}

#[test]
fn a_late_mark_on_the_last_delivered_word_in_another_case_comes_through() {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, heard(&["It", "works"]));
    let next = confirmed(&mut agreement, heard(&["it", "WORKS!", "Then"])).unwrap();
    assert_eq!(
        next.boundary_before(),
        &HeardBoundary::Marked(MarkedWord::new("WORKS", ClosingMark::Exclamation))
    );
}

#[test]
fn a_mark_on_an_earlier_copy_of_the_last_delivered_word_stays_behind() {
    // "to" ends the delivered words twice over. The next decode drops
    // "talk to" and ends the sentence on the first "to".
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        spoken_at(&[
            ("I", 0.0, 0.2),
            ("wanted", 0.2, 0.5),
            ("to", 0.5, 0.6),
            ("talk", 0.6, 0.9),
            ("to", 0.9, 1.0),
        ]),
    );
    let later = spoken_at(&[
        ("I", 0.0, 0.2),
        ("wanted", 0.2, 0.5),
        ("to.", 0.5, 0.6),
        ("Sam", 1.1, 1.4),
    ]);
    let next = confirmed(&mut agreement, later).expect("the decode delivers the name");

    assert_eq!(next.as_str(), "Sam");
    assert_eq!(next.boundary_before(), &HeardBoundary::Ended);
}

#[rstest::rstest]
#[case::year_to_words(
    "we met in 2025*3",
    "we met in twenty twenty five and left",
    "we met in 2025 and left"
)]
#[case::words_to_year(
    "we met in twenty twenty five",
    "we met in 2025*3 and left",
    "we met in twenty twenty five and left"
)]
#[case::words_to_dollars(
    "rent is two thousand four hundred dollars",
    "rent is $2,400*5 now",
    "rent is two thousand four hundred dollars now"
)]
#[case::ordinal_to_word("by the 15th", "by the fifteenth of May", "by the 15th of May")]
#[case::word_to_ordinal("by the fifteenth", "by the 15th of May", "by the fifteenth of May")]
fn a_delivered_number_respelled_between_digits_and_words_does_not_repeat(
    #[case] first: &str,
    #[case] later: &str,
    #[case] typed: &str,
) {
    assert_eq!(typed_from(first, later), typed);
}

#[test]
fn an_untimed_respelled_year_does_not_repeat() {
    let mut agreement = Agreement::default();
    let first = heard(&["we", "met", "in", "2025"]);
    let later = heard(&["we", "met", "in", "twenty", "twenty", "five", "and", "left"]);
    assert_eq!(
        text_of(confirmed(&mut agreement, first)).as_deref(),
        Some("we met in 2025")
    );
    assert_eq!(
        text_of(confirmed(&mut agreement, later)).as_deref(),
        Some("and left")
    );
}

#[test]
fn a_respelled_decimal_within_timing_drift_does_not_duplicate_the_next_word() {
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        spoken_at(&[
            ("The", 0.24, 0.32),
            ("population", 0.32, 0.80),
            ("reached", 0.80, 1.12),
            ("one", 1.12, 1.36),
            ("point", 1.36, 1.60),
            ("two", 1.60, 1.68),
            ("million", 1.76, 2.00),
        ]),
    );
    let respelled = spoken_at(&[
        ("The", 0.00, 0.32),
        ("population", 0.32, 0.80),
        ("reached", 0.80, 1.20),
        ("1.2", 1.36, 1.92),
        ("million", 1.92, 2.24),
        ("in", 2.24, 2.40),
        ("2010.", 2.48, 2.88),
    ]);

    assert_eq!(
        text_of(confirmed(&mut agreement, respelled)).as_deref(),
        Some("in 2010.")
    );
}

#[test]
fn a_sentence_end_inside_a_respelled_number_keeps_the_next_word() {
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        spoken_at(&[("say", 0.0, 0.2), ("23", 0.2, 0.6)]),
    );
    let later = spoken_at(&[
        ("say", 0.0, 0.2),
        ("twenty.", 0.2, 0.5),
        ("Three", 0.6, 0.9),
        ("next", 0.9, 1.2),
    ]);

    assert_eq!(
        text_of(confirmed(&mut agreement, later)).as_deref(),
        Some("Three next")
    );
}

#[test]
fn a_plain_number_does_not_swallow_a_new_currency_word() {
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        spoken_at(&[("we", 0.0, 0.2), ("paid", 0.2, 0.4), ("20", 0.4, 0.7)]),
    );
    let later = spoken_at(&[
        ("we", 0.0, 0.2),
        ("paid", 0.2, 0.4),
        ("twenty", 0.4, 0.7),
        ("dollars", 0.7, 1.0),
    ]);

    assert_eq!(
        text_of(confirmed(&mut agreement, later)).as_deref(),
        Some("dollars")
    );
}

#[test]
fn a_genuinely_repeated_number_past_drift_survives() {
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        spoken_at(&[("say", 0.0, 0.3), ("2025", 0.3, 0.9)]),
    );
    let later = spoken_at(&[
        ("say", 0.0, 0.3),
        ("2025", 0.3, 0.9),
        ("twenty", 1.2, 1.5),
        ("twenty", 1.5, 1.8),
        ("five", 1.8, 2.1),
    ]);

    assert_eq!(
        text_of(confirmed(&mut agreement, later)).as_deref(),
        Some("twenty twenty five")
    );
}

#[test]
fn a_decode_collapsing_spelled_letters_is_not_dropped() {
    let mut agreement = Agreement::default();
    let spelled = spoken_at(&[
        ("use", 0.0, 0.2),
        ("H", 0.2, 0.35),
        ("T", 0.35, 0.5),
        ("T", 0.5, 0.65),
        ("P", 0.65, 0.8),
        ("S", 0.8, 0.95),
    ]);
    assert_eq!(
        text_of(confirmed(&mut agreement, spelled)).as_deref(),
        Some("use H T T P S")
    );
    let collapsed = spoken_at(&[("use", 0.0, 0.2), ("HTTPS", 0.2, 0.95), ("now", 1.0, 1.3)]);

    assert_eq!(
        text_of(confirmed(&mut agreement, collapsed)).as_deref(),
        Some("now")
    );
}

#[test]
fn a_decode_collapsing_a_spoken_phone_number_is_not_dropped() {
    let mut agreement = Agreement::default();
    agreement.agree(
        spoken_at(&[
            ("Call", 0.0, 0.2),
            ("me", 0.2, 0.3),
            ("at", 0.3, 0.4),
            ("five", 0.5, 0.7),
            ("five", 0.7, 0.9),
            ("five", 0.9, 1.1),
            ("one", 1.1, 1.3),
            ("two", 1.3, 1.5),
            ("three", 1.5, 1.7),
            ("four.", 1.7, 1.9),
        ]),
        None,
    );
    let (out, standing) = agreement.agree(
        spoken_at(&[
            ("Call", 0.0, 0.2),
            ("me", 0.2, 0.3),
            ("at", 0.3, 0.4),
            ("5551234", 0.55, 2.0),
            ("when", 2.0, 2.2),
            ("you", 2.2, 2.4),
            ("land.", 2.4, 2.6),
        ]),
        None,
    );

    assert_ne!(standing, Standing::Ignored);
    assert_eq!(text_of(out).as_deref(), Some("Call me at"));
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("5551234 when you land.")
    );
}

#[test]
fn a_collapsed_number_cannot_supply_missing_digits_but_keeps_the_words_for_review() {
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        spoken_at(&[
            ("Call", 0.0, 0.2),
            ("me", 0.2, 0.3),
            ("at", 0.3, 0.4),
            ("five", 0.56, 0.88),
            ("five", 0.88, 1.12),
        ]),
    );
    agreement.agree(
        spoken_at(&[
            ("Call", 0.0, 0.12),
            ("me", 0.12, 0.28),
            ("at", 0.28, 0.44),
            ("5551234", 0.60, 2.52),
            ("when", 2.52, 2.68),
            ("you", 2.68, 2.84),
            ("land.", 2.84, 3.00),
        ]),
        None,
    );

    assert!(agreement.take_tail(None).is_none());
    assert_eq!(
        agreement.conflict().unwrap().review.as_str(),
        "5551234 when you land."
    );
    let complete = spoken_at(&[
        ("Call", 0.0, 0.2),
        ("me", 0.2, 0.3),
        ("at", 0.3, 0.4),
        ("five", 0.56, 0.88),
        ("five", 0.88, 1.12),
        ("five", 1.12, 1.40),
        ("one", 1.4, 1.68),
        ("two", 1.68, 1.96),
        ("three", 1.96, 2.24),
        ("four", 2.24, 2.52),
        ("when", 2.52, 2.68),
        ("you", 2.68, 2.84),
        ("land.", 2.84, 3.),
    ]);
    agreement.agree(complete, None);
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("five one two three four when you land.")
    );
}

#[test]
fn an_open_number_phrase_waits_before_confirmation_and_survives_respelling() {
    let mut agreement = Agreement::default();
    let mut typed = Vec::new();
    let decodes: [&[(&str, f32, f32)]; 5] = [
        &[("In", 0.0, 0.16), ("2025", 0.24, 0.80)],
        &[
            ("In", 0.08, 0.24),
            ("twenty", 0.24, 0.40),
            ("twenty-four", 0.48, 0.80),
            ("we", 0.88, 1.04),
            ("hired.", 1.04, 1.20),
        ],
        &[
            ("In", 0.08, 0.24),
            ("twenty", 0.24, 0.48),
            ("twenty", 0.56, 0.72),
            ("four", 0.72, 0.88),
            ("we", 0.96, 1.04),
            ("hired", 1.04, 1.36),
            ("twelve", 1.36, 1.60),
            ("new", 1.60, 1.76),
        ],
        &[
            ("In", 0.0, 0.24),
            ("2024", 0.32, 1.04),
            ("we", 1.04, 1.20),
            ("hired", 1.20, 1.52),
            ("12", 1.60, 1.84),
            ("new", 1.84, 2.00),
            ("engines.", 2.00, 2.32),
        ],
        &[
            ("In", 0.0, 0.24),
            ("2024", 0.32, 1.04),
            ("we", 1.12, 1.28),
            ("hired", 1.28, 1.60),
            ("twelve", 1.60, 2.00),
            ("new", 2.00, 2.24),
            ("engineers.", 2.24, 2.80),
        ],
    ];
    for decode in decodes {
        typed.extend(text_of(agreement.agree(spoken_at(decode), None).0));
    }
    typed.extend(text_of(agreement.take_tail(None)));

    assert_eq!(typed.join(" "), "In 2024 we hired twelve new engineers.");
}

#[test]
fn an_open_currency_phrase_waits_for_its_unit_before_respelling() {
    let mut agreement = Agreement::default();
    let mut typed = Vec::new();
    let decodes: [&[(&str, f32, f32)]; 4] = [
        &[
            ("The", 0.08, 0.16),
            ("invoice", 0.16, 0.48),
            ("came", 0.48, 0.64),
            ("to", 0.64, 0.80),
            ("twenty", 0.80, 0.96),
            ("four.", 1.04, 1.12),
        ],
        &[
            ("The", 0.08, 0.16),
            ("invoice", 0.24, 0.56),
            ("came", 0.56, 0.72),
            ("to", 0.72, 0.88),
            ("twenty", 0.88, 1.04),
            ("four", 1.20, 1.36),
            ("dollars.", 1.36, 1.52),
        ],
        &[
            ("The", 0.08, 0.24),
            ("invoice", 0.24, 0.64),
            ("came", 0.64, 0.80),
            ("to", 0.80, 1.04),
            ("$24.50.", 1.12, 2.16),
        ],
        &[
            ("The", 0.0, 0.24),
            ("invoice", 0.24, 0.64),
            ("came", 0.64, 0.88),
            ("to", 0.88, 1.04),
            ("$24.50.", 1.12, 2.56),
        ],
    ];
    for decode in decodes {
        typed.extend(text_of(agreement.agree(spoken_at(decode), None).0));
    }
    typed.extend(text_of(agreement.take_tail(None)));

    assert_eq!(typed.join(" "), "The invoice came to $24.50.");
}

#[rstest::rstest]
#[case::dollars("$20", "20", "dollars")]
#[case::percent("5%", "5", "percent")]
fn a_delivered_symbol_number_respelled_to_two_words_keeps_its_span(
    #[case] delivered_token: &str,
    #[case] first_word: &str,
    #[case] unit_word: &str,
) {
    let mut agreement = Agreement::default();
    let initial = spoken_at(&[("paid", 0.0, 0.4), (delivered_token, 0.4, 1.4)]);
    let original_end = initial[1].span.as_ref().unwrap().end;
    assert_eq!(
        text_of(confirmed(&mut agreement, initial)).as_deref(),
        Some(format!("paid {delivered_token}").as_str())
    );
    assert_eq!(agreement.delivered.through(), Some(original_end));

    let respelled = spoken_at(&[
        ("paid", 0.0, 0.4),
        (first_word, 0.4, 0.7),
        (unit_word, 0.7, 1.4),
        ("now", 1.4, 1.8),
    ]);
    assert_eq!(
        text_of(confirmed(&mut agreement, respelled)).as_deref(),
        Some("now")
    );
    // Retiming must not shrink the delivered token's span to the first word alone.
    assert!(agreement.delivered.words()[1].span.as_ref().unwrap().end >= original_end);
}

#[test]
fn split_merged_expands_a_written_number_spanning_delivered_and_waiting_words() {
    let delivered = spoken_at(&[("four", 0.0, 0.3)]);
    let waiting = spoken_at(&[("fifty", 0.3, 0.6), ("later", 0.7, 1.0)]);
    let mut current = Decoded::new(spoken_at(&[("450", 0.0, 0.6), ("later", 0.7, 1.0)]), None);

    decode::split_merged(&mut current, &delivered, &waiting, 0);
    let texts: Vec<&str> = current
        .words()
        .iter()
        .map(|word| word.text.as_str())
        .collect();
    assert_eq!(texts, ["four", "fifty", "later"]);
}

#[test]
fn two_matches_trigger_recovery_even_when_delivery_needs_three() {
    let mut agreement = Agreement {
        confirmation: Confirmation::new(3),
        ..Agreement::default()
    };
    let words = spoken_at(&[("before", 0.0, 0.2), ("after", 1.0, 1.2)]);
    let skipped = words[0].span.as_ref().unwrap().end;
    agreement.agree(words.clone(), None);
    let (segment, standing) = agreement.agree(words.clone(), Some(skipped));

    assert_eq!(standing, Standing::PastSkipped(skipped));
    assert!(segment.is_none());
    let (segment, _) = agreement.agree(words, Some(skipped));
    assert_eq!(text_of(segment).as_deref(), Some("before"));
}

#[test]
fn skipped_speech_inside_an_agreed_number_holds_the_whole_phrase_and_reports_past_skipped() {
    let mut agreement = Agreement::default();
    let words = spoken_at(&[
        ("pay", 0.0, 0.2),
        ("four", 0.2, 0.4),
        ("hundred", 0.4, 0.6),
        ("fifty", 0.6, 0.8),
    ]);
    let skipped = words[2].span.as_ref().unwrap().start;
    agreement.agree(words.clone(), None);
    let (segment, standing) = agreement.agree(words, Some(skipped));

    assert_eq!(text_of(segment).as_deref(), Some("pay"));
    assert_eq!(standing, Standing::PastSkipped(skipped));
}

#[test]
fn number_holdback_alone_does_not_report_past_skipped() {
    let mut agreement = Agreement::default();
    let first = spoken_at(&[("pay", 0.0, 0.2), ("four", 0.2, 0.4), ("hundred", 0.4, 0.6)]);
    let second = spoken_at(&[
        ("pay", 0.0, 0.2),
        ("four", 0.2, 0.4),
        ("hundred", 0.4, 0.6),
        ("fifty", 0.7, 0.9),
    ]);
    let skipped = second[3].span.as_ref().unwrap().start;
    agreement.agree(first, None);
    let (segment, standing) = agreement.agree(second, Some(skipped));

    assert_eq!(text_of(segment).as_deref(), Some("pay"));
    assert_eq!(standing, Standing::Current);
}

#[test]
fn a_decode_completing_and_collapsing_a_partial_spoken_number_is_not_dropped() {
    let mut agreement = Agreement::default();
    agreement.agree(
        spoken_at(&[
            ("Call", 0.0, 0.2),
            ("me", 0.2, 0.3),
            ("at", 0.3, 0.4),
            ("five", 0.5, 0.7),
            ("five", 0.7, 0.9),
            ("five", 0.9, 1.1),
            ("one", 1.1, 1.3),
            ("two", 1.3, 1.5),
            ("three", 1.5, 1.7),
        ]),
        None,
    );
    let (out, standing) = agreement.agree(
        spoken_at(&[
            ("Call", 0.0, 0.2),
            ("me", 0.2, 0.3),
            ("at", 0.3, 0.4),
            ("5551234", 0.5, 2.0),
            ("when", 2.0, 2.2),
        ]),
        None,
    );

    assert_ne!(standing, Standing::Ignored);
    assert_eq!(text_of(out).as_deref(), Some("Call me at"));
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("5551234 when")
    );
}

#[test]
fn said_through_does_not_match_a_respelled_number_past_delivered_audio() {
    let delivered = spoken_at(&[("say", 0.68, 0.75), ("2025", 0.75, 0.90)]);
    let words = spoken_at(&[
        ("twenty", 1.20, 1.50),
        ("twenty", 1.50, 1.80),
        ("five", 1.80, 2.10),
        ("next", 2.10, 2.40),
    ]);

    // "2025" at 0.75..0.90 lies apart from "twenty twenty five" at 1.20..2.10,
    // so said_through must advance one word rather than consuming all three.
    assert_eq!(said_through(&delivered[1..], &words), Some(1));
}

#[test]
fn before_split_number_holds_across_short_gaps_and_releases_across_trim_pauses() {
    let short_gap = spoken_at(&[
        ("pay", 0.0, 0.2),
        ("four", 0.2, 0.4),
        ("hundred", 0.4, 0.6),
        ("fifty", 0.8, 1.0),
    ]);
    assert_eq!(before_split_number(&short_gap, 0, 3), 1);

    let pause_gap = spoken_at(&[
        ("pay", 0.0, 0.2),
        ("four", 0.2, 0.4),
        ("hundred", 0.4, 0.6),
        ("fifty", 1.2, 1.4),
    ]);
    assert_eq!(before_split_number(&pause_gap, 0, 3), 3);
}

#[test]
fn a_discarded_prefix_ending_past_skipped_does_not_block_earlier_waiting_words() {
    let mut agreement = Agreement::default();
    let see = spoken_at(&[("see", 0.5, 0.8)]);
    agreement.agree(see.clone(), None);
    assert_eq!(
        text_of(agreement.agree(see.clone(), None).0).as_deref(),
        Some("see")
    );

    let skipped = spoken_at(&[("gap", 1.2, 1.3)])[0]
        .span
        .as_ref()
        .unwrap()
        .start;
    let (out, standing) = agreement.agree(spoken_at(&[("'s", 0.5, 2.0)]), Some(skipped));
    assert!(out.is_none());
    assert_eq!(standing, Standing::Current);

    let words = spoken_at(&[("'s", 0.5, 2.0), ("before", 0.9, 1.1), ("after", 1.8, 2.0)]);
    agreement.agree(words.clone(), Some(skipped));
    let (out, standing) = agreement.agree(words.clone(), Some(skipped));
    assert_eq!(text_of(out).as_deref(), Some("before"));
    assert_eq!(standing, Standing::PastSkipped(skipped));

    let mut tail = Agreement::default();
    tail.agree(see.clone(), None);
    tail.agree(see, None);
    tail.agree(words, Some(skipped));
    assert_eq!(
        text_of(tail.take_tail(Some(skipped))).as_deref(),
        Some("before")
    );
    assert_eq!(text_of(tail.take_tail(None)).as_deref(), Some("after"));
}

type SpokenWord = (&'static str, f32, f32);

fn spoken_from(from: f32, words: &[&'static str]) -> Vec<SpokenWord> {
    words
        .iter()
        .zip(0_u8..)
        .map(|(&word, index)| {
            let start = from + 0.2 * f32::from(index);
            (word, start, start + 0.2)
        })
        .collect()
}

fn before_revision(out: &[SpokenWord], before: &[SpokenWord]) -> Agreement {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(out));
    agreement.agree(spoken_at(before), None);
    agreement
}

fn typed_after(out: &[SpokenWord], before: &[SpokenWord], after: &[&[SpokenWord]]) -> String {
    let mut agreement = before_revision(out, before);
    let mut typed: Vec<String> = after
        .iter()
        .filter_map(|decode| text_of(agreement.agree(spoken_at(decode), None).0))
        .collect();
    typed.extend(text_of(agreement.take_tail(None)));
    typed.join(" ")
}

#[test]
fn letters_written_with_hyphens_hold_back_no_word_after_them() {
    let letters = spoken_from(0.0, &["Copy", "B", "I", "L", "L", "I", "N", "G"]);
    let hyphened = |rest: &[&'static str]| {
        let mut words = vec![("Copy", 0.0, 0.2), ("B-I-L-L-I-N-G", 0.2, 1.6)];
        words.extend(spoken_from(1.7, rest));
        words
    };

    let typed = typed_after(
        &letters,
        &letters,
        &[
            &hyphened(&["dash"]),
            &hyphened(&["dash", "O"]),
            &hyphened(&["dash", "O", "P"]),
        ],
    );

    assert_eq!(typed, "dash O P");
}

#[test]
fn a_hyphenated_spelling_splits_into_letters_and_what_follows_them() {
    for (text, expected) in [
        ("R-I-N-A.", "R I N A."),
        ("S-Q-L-ops", "S Q L ops"),
        ("T-X", "T X"),
        ("x-y-z", "x-y-z"),
        ("T-shirt", "T-shirt"),
        ("R-I-N-A-", "R-I-N-A-"),
        ("U.-S.", "U.-S."),
        ("P-Q.-R", "P-Q.-R"),
    ] {
        let mut decoded = Decoded::new(spoken_at(&[(text, 0.0, 1.0), ("now", 1.0, 1.2)]), Some(1));
        let first_letter = spoken_at(&[(&text[..1], 0.0, 0.2)]);
        decode::split_spelled_letters(&mut decoded, &first_letter, &[]);
        let texts: Vec<_> = decoded
            .words()
            .iter()
            .map(|word| word.text.clone())
            .collect();
        let provisional = &texts[decoded.provisional_from.unwrap()..];
        assert_eq!(provisional, ["now"], "{text}");
        assert_eq!(texts[..texts.len() - 1].join(" "), expected, "{text}");
    }
}

#[test]
fn letters_only_ever_written_with_hyphens_keep_them() {
    let copied = [("Copy", 0.0, 0.2), ("U-S-A", 0.2, 0.8), ("now", 0.8, 1.0)];

    assert_eq!(typed_after(&copied[..1], &copied, &[&copied]), "U-S-A now");
}

#[test]
fn letters_still_waiting_at_an_utterance_end_go_out_once() {
    let letters = spoken_from(0.0, &["R", "I", "N", "A", "K", "E", "L", "L"]);
    let hyphened = [("R-I-N-A-K-E-L-L", 0.0, 1.6)];
    let mut agreement = before_revision(&letters[..4], &letters);

    let mut typed: Vec<_> = text_of(agreement.agree(spoken_at(&hyphened), None).0)
        .into_iter()
        .collect();
    typed.extend(text_of(agreement.take_end(25_600)));

    assert_eq!(typed.join(" "), "K E L L");
}

#[rstest::rstest]
#[case("R-I-N-A", "R I N A")]
#[case("S-Q-L-ops", "S Q L ops")]
fn letters_written_apart_then_with_hyphens_agree(
    #[case] spelling: &'static str,
    #[case] expected: &'static str,
) {
    let out = [("Copy", 0.0, 0.2)];
    let mut apart = out.to_vec();
    apart.extend(spoken_from(
        0.2,
        &expected.split_whitespace().collect::<Vec<_>>(),
    ));
    let hyphened = [out[0], (spelling, 0.2, 1.0)];
    let mut agreement = before_revision(&out, &apart);

    let (segment, _) = agreement.agree(spoken_at(&hyphened), None);

    assert_eq!(text_of(segment).as_deref(), Some(expected));
}

#[test]
fn a_joined_spelling_can_revise_a_waiting_letter_with_shared_timing() {
    let out = [("R", 0.0, 0.1), ("I", 0.1, 0.2)];
    let before = [("R-I-N-A", 0.0, 0.5)];
    let after = [("R-I-N-E", 0.0, 0.5)];
    assert_eq!(typed_after(&out, &before, &[&after, &after]), "N E");
}

#[test]
fn a_spelling_across_the_cut_is_not_decided_by_its_length() {
    let out = [("send", 0., 0.2), ("T", 0.2, 0.4)];
    let before = [out[0], out[1], ("A", 0.4, 0.6)];
    for text in ["TB", "T-B"] {
        let after = [out[0], (text, 0.2, 0.6), ("now", 0.6, 0.9)];
        assert_eq!(typed_after(&out, &before, &[&after, &after]), "B now");
    }
    let standalone = [out[0], ("TB", 0.2, 0.6)];
    assert_eq!(typed_after(&out[..1], &standalone, &[&standalone]), "TB");
}

#[test]
fn a_correction_depends_on_the_audio_it_replaces_not_the_length_of_the_tail() {
    let out = spoken_from(0., &["please", "tell", "the", "team", "to"]);
    for n in [2, 3] {
        let mut before = out.clone();
        before.extend(spoken_from(1., &["book", "Tuesday", "morning"][..n]));
        let after = spoken_from(1., &["book", "Thursday", "morning"][..n]);
        let expected = ["book", "Thursday", "morning"][..n].join(" ");
        assert_eq!(typed_after(&out, &before, &[&after]), expected);
        assert_eq!(typed_after(&out, &before, &[&after, &after]), expected);
    }
}

fn disputed_date() -> Agreement {
    let before = spoken_from(0., &["please", "book", "Tuesday", "morning"]);
    let mut agreement = before_revision(&before[..1], &before);
    let after = spoken_from(0., &["please", "book", "Thursday"]);
    agreement.agree(spoken_at(&after), None);
    agreement
}

#[rstest::rstest]
#[case("point.", "five")]
#[case("point", "five.")]
fn a_period_inside_a_delivered_amount_does_not_block_the_next_words(
    #[case] point: &'static str,
    #[case] five: &'static str,
) {
    let before = spoken_from(0., &["two", point, five, "percent", "today"]);
    let after = [("2.5%", 0., 0.82), before[4], ("only", 1., 1.2)];
    assert_eq!(typed_after(&before[..4], &before, &[&after]), "today only");
}

#[test]
fn a_joined_stem_can_confirm_a_separately_heard_suffix() {
    let before = spoken_from(0., &["open", "main", "dot", "rs", "old", "now"]);
    let after = [before[0], ("main.rs-old", 0.2, 1.), before[5]];
    assert_eq!(typed_after(&before[..4], &before, &[&after]), "old now");
}

#[rstest::rstest]
#[case("209", "two", "nine")]
#[case("209", "two", "zero")]
#[case("example.com", "example", "com")]
fn fragments_of_a_typed_word_do_not_repeat_on_the_same_audio(
    #[case] joined: &'static str,
    #[case] first: &'static str,
    #[case] second: &'static str,
) {
    let out = [("read", 0., 0.2), (joined, 0.2, 0.8)];
    let before = [out[0], out[1], ("now", 0.8, 1.0)];
    let later = [
        out[0],
        (first, 0.2, 0.4),
        (second, 0.4, 0.6),
        before[2],
        (second, 1.0, 1.2),
    ];
    assert_eq!(
        typed_after(&out, &before, &[&later]),
        format!("now {second}")
    );
}

#[test]
fn a_split_reading_can_resolve_a_join_without_a_word_at_its_midpoint() {
    let out = [("code", 0., 0.2), ("four", 0.2, 0.4)];
    let mut agreement = before_revision(&out, &out);
    let joined = [out[0], ("491", 0.2, 1.0)];
    agreement.agree(spoken_at(&joined), None);
    assert!(agreement.check_resolved().is_err());
    let apart = [out[0], out[1], ("nine", 0.4, 0.63), ("one", 0.78, 1.)];
    agreement.agree(spoken_at(&apart), None);
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("nine one")
    );
    agreement.check_resolved().unwrap();
}

#[test]
fn a_second_contradiction_retracts_support_even_when_the_old_dispute_is_missing() {
    let mut agreement = disputed_date();
    let sooner = spoken_from(0., &["please", "cancel"]);
    agreement.agree(spoken_at(&sooner), None);
    assert!(agreement.preview().is_empty());
    assert!(agreement.take_tail(None).is_none());
    let error = agreement.check_resolved().unwrap_err();
    assert_eq!(
        error.unresolved().unwrap().review().unwrap().as_str(),
        "cancel"
    );
}

#[test]
fn later_disputes_cannot_erase_or_settle_earlier_ones() {
    let mut agreement = disputed_date();
    let later = spoken_at(&[("evening", 0.6, 0.8)]);
    agreement.dispute(Dispute::Waiting(9_600..12_800), 2, &later);
    assert_eq!(agreement.preview(), "book");
    let correction = spoken_from(0., &["please", "book", "Thursday"]);
    let _ = confirmed(&mut agreement, spoken_at(&correction));
    assert_eq!(text_of(agreement.take_tail(None)).as_deref(), Some("book"));
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn continuing_past_a_dispute_delivers_later_speech_but_never_a_complete_transcript() {
    let mut state = AgreementState::new(cadence(5_000), WindowOpening::Anywhere);
    state.continue_after_conflicts();
    state.buffer.agreement = disputed_date();
    state.decoded_end = 12_800;
    let mut recording = recorded(&vec![8_192; 16_000]);
    let mut ordinals = Ordinals::default();
    let cancel = CancelToken::never();
    let mut delivered = Vec::new();
    let boundary = Pull {
        previews: false,
        horizon: Horizon::EndsAt(12_800),
    };
    let first = state
        .next_within(
            &mut recording,
            &mut ordinals,
            &cancel,
            boundary,
            |_| unreachable!(),
        )
        .unwrap();
    let Some(Pulled::Update(ChunkStep {
        update: Some(TranscriptUpdate::Finalized(prefix)),
        transcript: None,
    })) = first
    else {
        panic!("missing supported prefix")
    };
    assert_eq!(prefix.as_str(), "book");
    assert_eq!(prefix.source_window(), Some(0..12_800));
    let error = loop {
        let pull = Pull {
            previews: false,
            horizon: Horizon::Unbounded,
        };
        match state.next_within(&mut recording, &mut ordinals, &cancel, pull, |_| {
            Ok(Hypothesis::new("later"))
        }) {
            Ok(Some(Pulled::Update(step))) => {
                assert!(step.transcript.is_none());
                if let Some(TranscriptUpdate::Finalized(out)) = step.update {
                    delivered.push(out.into_text());
                }
            }
            Err(error) => break error,
            _ => panic!("completion without reporting the dispute"),
        }
    };
    assert_eq!(delivered, ["later"]);
    assert_eq!(
        error.unresolved().unwrap().review().unwrap().as_str(),
        "Thursday"
    );
}

#[test]
fn omitting_a_later_word_cannot_restore_a_contradicted_date() {
    let mut agreement = disputed_date();
    assert_eq!(text_of(agreement.take_tail(None)).as_deref(), Some("book"));
    assert!(agreement.preview().is_empty());
    let error = agreement.check_resolved().unwrap_err();
    assert_eq!(
        error.unresolved().unwrap().review().unwrap().as_str(),
        "Thursday"
    );
}

#[test]
fn a_closing_repeat_cannot_retract_the_supported_words_before_a_conflict() {
    let mut next = disputed_date().next_buffer_keeping_waiting(3_200, 0);
    let late = Decoded::new(spoken_at(&[("please", 0., 0.85)]), None);
    let rest = next
        .split_lookback(
            late,
            LookbackWindow {
                from: 0,
                pause_end: None,
            },
            true,
        )
        .unwrap_or_else(|_| panic!("timed lookback"));
    next.agree_decoded(rest, None);
    assert_eq!(next.preview(), "book");
    assert_eq!(text_of(next.take_tail(None)).as_deref(), Some("book"));
    assert!(next.check_resolved().is_err());
}

#[test]
fn punctuation_inside_a_hyphenated_spelling_is_not_a_letter_separator() {
    assert_eq!(pieces_said("P-Q.-R", ["P", "Q", "R"].into_iter()), None);
}

#[test]
fn touching_a_disputed_date_does_not_settle_it_even_on_repetition() {
    let mut agreement = disputed_date();
    let mut later = spoken_at(&[
        ("please", 0., 0.2),
        ("book", 0.2, 0.4),
        ("morning", 0.6, 0.8),
    ]);
    later[2].span.as_mut().unwrap().start -= 1;
    assert!(confirmed(&mut agreement, later).is_none());
    assert_eq!(text_of(agreement.take_tail(None)).as_deref(), Some("book"));
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn a_disputed_utterance_cannot_emit_supported_words_after_the_horizon() {
    let mut state = AgreementState::new(cadence(5_000), WindowOpening::Anywhere);
    state.buffer.agreement = disputed_date();
    state.decoded_end = 12_800;
    let mut recording = recorded(&[0; 12_800]);
    let error = state
        .next_within(
            &mut recording,
            &mut Ordinals::default(),
            &CancelToken::never(),
            Pull {
                previews: true,
                horizon: Horizon::EndsAt(3_200),
            },
            |_| unreachable!(),
        )
        .err()
        .expect("date remains disputed");
    assert_eq!(
        error.unresolved().unwrap().review().unwrap().as_str(),
        "Thursday"
    );
}

#[test]
fn a_word_on_different_audio_does_not_replace_a_date_before_a_matching_word() {
    let out = [("book", 0., 0.2)];
    let before = [out[0], ("Tuesday", 0.2, 0.4), ("morning", 1.2, 1.5)];
    let after = [out[0], ("Thursday", 0.7, 1.), before[2]];
    for length in [2, 3] {
        assert_eq!(
            typed_after(&out, &before[..length], &[&after[..length]]),
            ["Tuesday", "morning"][..length - 1].join(" ")
        );
    }
}

#[test]
fn an_inferred_suffix_waits_for_admission_before_appearing_in_a_preview() {
    let before = spoken_from(0., &["please", "log", "out"]);
    let mut agreement = before_revision(&before[..2], &before);
    let joined = [before[0], ("log-in", 0.2, 0.6), ("now", 0.6, 0.8)];
    agreement.agree(spoken_at(&joined), None);
    assert!(agreement.preview().is_empty());
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("in now")
    );
}

#[test]
fn a_join_can_cross_the_last_delivery_before_any_word_is_waiting() {
    for joined in ["49%", "4-9"] {
        let mut agreement = Agreement::default();
        let out = spoken_from(0., &["code", "four"]);
        confirmed(&mut agreement, spoken_at(&out));
        let after = [out[0], (joined, 0.2, 0.6), ("now", 0.6, 0.8)];
        for _ in 0..2 {
            assert!(agreement.agree(spoken_at(&after), None).0.is_none());
        }
        assert!(agreement.take_tail(None).is_none());
        let error = agreement.check_resolved().unwrap_err();
        assert_eq!(
            error.unresolved().unwrap().review().unwrap().as_str(),
            format!("{joined} now")
        );
    }
}

#[test]
fn a_later_fragment_cannot_confirm_an_earlier_disputed_digit() {
    let before = spoken_from(
        0.,
        &[
            "code", "four", "five", "please", "send", "it", "to", "the", "team",
        ],
    );
    let mut agreement = before_revision(&before[..2], &before);
    agreement.agree(spoken_at(&[before[0], ("49%", 0.2, 0.6)]), None);
    agreement.agree(spoken_at(&before[5..]), None);
    assert!(agreement.take_tail(None).is_none());
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn expanding_a_name_cannot_fill_a_gap_before_it() {
    let before = spoken_from(0., &["and", "to", "the", "R", "I", "N", "A", "ask"]);
    let after = [
        before[0],
        before[2],
        ("R-I-N-A", 0.6, 1.4),
        before[7],
        ("Friday", 1.6, 1.8),
    ];
    let mut agreement = before_revision(&before[..1], &before);
    assert!(agreement.agree(spoken_at(&after), None).0.is_none());
    let full = [
        before[0], before[1], before[2], after[2], before[7], after[4],
    ];
    let mut typed = text_of(agreement.agree(spoken_at(&full), None).0)
        .into_iter()
        .collect::<Vec<_>>();
    typed.extend(text_of(agreement.take_tail(None)));
    assert_eq!(typed.join(" "), "to the R I N A ask Friday");
}

#[test]
fn a_delayed_word_needs_a_distinct_occurrence_after_a_rewrite() {
    let out = spoken_from(0., &["read", "back", "the", "number", "five"]);
    for (spelling, at) in [("five", 1.095), ("five", 1.096), ("5", 1.096)] {
        let delayed = [(spelling, at, 1.6)];
        assert_eq!(typed_after(&out, &out, &[&delayed, &delayed]), "");
    }
    for prefix in ["digit", "15", "fifteen"] {
        let revised = [(prefix, 0.4, 0.97), ("five", 1.096, 1.6)];
        assert_eq!(
            typed_after(&out, &out, &[&revised, &revised]),
            "",
            "{prefix}"
        );
    }
}

fn split_spelling(spelling: &'static str, end: f32, apart: &[Word]) -> Decoded {
    let mut joined = Decoded::new(spoken_at(&[(spelling, 0., end)]), None);
    decode::split_spelled_letters(&mut joined, &[], apart);
    joined
}

#[test]
fn a_joined_spelling_preserves_the_letters_observed_across_a_speaker_change() {
    let apart = spoken_at(&[("P", 0.0, 0.8), ("Q", 1.0, 1.25)]);
    let joined = split_spelling("P-Q-R-S-T", 2.0, &apart);
    let (observed, rest) = joined.words().split_at(apart.len());
    for (now, was) in observed.iter().zip(&apart) {
        assert_eq!(now.span, was.span);
        assert_eq!(now.inferred_from, None);
    }
    let end = apart[1].span.as_ref().unwrap().end;
    assert!(rest.iter().all(|word| word.span == Some(end..32_000)));
    assert!(
        rest.iter()
            .all(|word| word.inferred_from == Some(0..32_000))
    );
}

#[rstest::rstest]
#[case::two_earlier_matches(&["P", "Q", "Q", "R"], "P-Q-S")]
#[case::two_later_matches_at_the_end(&["P", "Q"], "P-X-Q-Q")]
#[case::two_later_matches_at_the_start(&["P", "Q"], "P-Q-Q-R")]
#[case::two_earlier_matches_at_the_end(&["P", "X", "Q", "Q"], "P-Q")]
#[case::overlapping_edges(&["P", "Q"], "P-Q-Q")]
#[case::repeated_run(&["P", "Q", "R"], "P-Q-R-Q-R-S")]
fn a_repeated_letter_needs_a_unique_position_in_both_spellings(
    #[case] before: &[&'static str],
    #[case] spelling: &'static str,
) {
    let apart = spoken_at(&spoken_from(0., before));
    let joined = split_spelling(spelling, 1., &apart);
    let (first, rest) = joined.words().split_first().unwrap();
    assert_eq!(first.text, "P");
    assert_eq!(first.span, apart[0].span);
    assert_eq!(first.inferred_from, None);
    assert!(
        rest.iter()
            .map(|word| word.text.as_str())
            .eq(spelling.split('-').skip(1))
    );
    assert!(
        rest.iter()
            .all(|word| word.inferred_from == Some(0..16_000))
    );
}

#[test]
fn matching_letters_on_both_sides_of_a_gap_keep_their_measurements() {
    let apart = spoken_at(&spoken_from(0., &["P", "Q", "Q", "R", "S"]));
    let joined = split_spelling("P-Q-Q-R-X-Q-S", 1., &apart);
    let words = joined.words();
    for (now, was) in words[..4].iter().chain([&words[6]]).zip(&apart) {
        assert_eq!(now.span, was.span);
        assert_eq!(now.inferred_from, None);
    }
    assert_eq!(words[4].inferred_from, Some(0..16_000));
    assert_eq!(words[5].inferred_from, Some(0..16_000));
}

#[test]
fn a_joined_spelling_without_a_matching_prefix_needs_its_whole_source() {
    let mut agreement = Agreement::default();
    agreement.agree(
        spoken_at(&[
            ("P", 0., 0.5),
            ("Q", 0.5, 1.),
            ("R", 1., 1.5),
            ("S", 1.5, 2.),
        ]),
        None,
    );
    let joined = spoken_at(&[("X-Y-Z-S", 0., 2.)]);
    let segment = confirmed(&mut agreement, joined).unwrap();
    assert_eq!(segment.as_str(), "X-Y-Z-S");
    assert!(segment.inferred_sources().eq([(0, &(0..32_000))]));
}

#[test]
fn a_repeated_joined_spelling_keeps_both_source_ranges() {
    let mut agreement = Agreement::default();
    agreement.agree(
        spoken_at(&[("P", 0., 0.25), ("Q", 0.25, 0.5), ("R", 0.5, 1.)]),
        None,
    );
    let (first, _) = agreement.agree(spoken_at(&[("P-R-S", 0., 1.)]), None);
    let first = first.unwrap();
    assert_eq!(first.as_str(), "P");
    assert_eq!(first.word_spans().unwrap()[0], 0..4_000);
    let (rest, _) = agreement.agree(spoken_at(&[("P-R-S", 0.1, 1.5)]), None);
    let rest = rest.unwrap();
    assert_eq!(rest.as_str(), "R S");
    assert!(
        rest.inferred_sources()
            .eq([(0, &(0..24_000)), (1, &(0..24_000))])
    );
}

#[test]
fn a_merged_word_cannot_narrow_an_inferred_tail_to_its_first_source() {
    let delivered = spoken_at(&[("inbox", 0., 0.25), ("dash", 0.25, 0.5)]);
    let previous = Word::new("inbox-route", Some(0..16_000));
    let waiting = [previous.inferred("route", 8_000..16_000)];
    let mut joined = Decoded::new(spoken_at(&[("inbox-route", 0., 1.5)]), None);
    decode::split_merged(&mut joined, &delivered, &waiting, 0);
    let tail = joined.words().last().unwrap();
    assert_eq!(tail.text, "route");
    assert_eq!(tail.inferred_from, Some(0..24_000));
}

#[rstest::rstest]
#[case("R-I-N-A")]
#[case("RINA")]
fn a_letter_omitted_between_timed_letters_uses_the_gap(#[case] spelling: &'static str) {
    let out = [("name", 0.0, 0.2), ("R", 0.2, 0.5)];
    let before = [out[0], out[1], ("I", 0.5, 0.7), ("A", 0.9, 1.2)];
    let joined = [out[0], (spelling, 0.2, 1.2)];
    assert_eq!(typed_after(&out, &before, &[&joined]), "I N A");
}

#[test]
fn a_missing_last_letter_does_not_take_a_word_after_the_spelling() {
    let out = [("send", 0.0, 0.3), ("N", 0.3, 0.5), ("A", 0.5, 0.7)];
    let before = [out[0], out[1], out[2], ("ask", 1.2, 1.5)];
    let after = [out[0], out[1], ("and", 0.9, 1.1), before[3]];
    assert_eq!(typed_after(&out, &before, &[&after]), "and ask");
}

#[test]
fn a_name_merged_before_its_last_letter_keeps_the_untyped_letters() {
    let out = [("send", 0.0, 0.3), ("R", 0.3, 0.5)];
    let before = [out[0], out[1], ("I", 0.5, 0.7)];
    let joined = [out[0], ("RINA.", 0.3, 1.2)];
    assert_eq!(typed_after(&out, &before, &[&joined, &joined]), "I N A.");
}

#[rstest::rstest]
#[case::one_misheard(
    "415-555-0101.",
    "one five dash five five five dash or one zero one.",
    ""
)]
#[case::its_last_digit_runs_past_it(
    "4155550103.",
    "one five five five five O one zero three.",
    "one five five five five O one zero three. and ask"
)]
fn a_joined_number_never_revives_an_unsupported_digit(
    #[case] digits: &'static str,
    #[case] waiting: &'static str,
    #[case] expected: &'static str,
) {
    let out = spoken_from(0.0, &["use", "area", "code", "four"]);
    let waiting: Vec<&str> = waiting.split(' ').collect();
    let mut before = out.clone();
    before.extend(spoken_from(0.8, &waiting));
    let ends = before.last().unwrap().2;
    let number = [out[0], out[1], out[2], (digits, 0.6, ends - 0.15)];
    let mut after = number.to_vec();
    after.extend(spoken_from(ends + 0.1, &["and", "ask"]));

    let typed = typed_after(&out, &before, &[&after, &after]);

    assert_eq!(typed, expected);
}

#[test]
fn a_number_that_runs_into_the_next_word_does_not_type_it_twice() {
    let out = spoken_from(0.0, &["room", "is", "four", "oh", "four"]);
    let mut before = out.clone();
    before.extend(spoken_from(1.0, &["on", "the", "third."]));
    let mut after = vec![out[0], out[1], ("404", 0.4, 1.12)];
    after.extend(spoken_from(1.12, &["on", "the", "third", "floor."]));

    assert_eq!(
        typed_after(&out, &before, &[&after, &after]),
        "on the third floor."
    );
}

#[test]
fn a_joined_word_over_typed_and_waiting_words_loses_neither() {
    let out = spoken_from(0.0, &["at", "inbox", "dash"]);
    let mut before = out.clone();
    before.push(("route.example.org.", 0.6, 1.6));
    let after = [
        ("at", 0.0, 0.2),
        ("inbox-route.example.org.", 0.2, 1.6),
        ("I", 1.8, 1.9),
        ("don't", 1.9, 2.2),
    ];

    assert_eq!(
        typed_after(&out, &before, &[&after, &after]),
        "route.example.org. I don't"
    );
}

#[test]
fn an_unresolved_join_does_not_type_a_contradicted_suffix() {
    let out = spoken_from(0.0, &["to", "raf", "i", "q"]);
    let mut before = out.clone();
    before.extend(spoken_from(0.8, &["dot", "na", "ir"]));
    let after = [("to", 0.0, 0.2), ("rafiq.exe.", 0.2, 1.4)];

    assert_eq!(typed_after(&out, &before, &[&after]), "");
}

#[test]
fn a_contradiction_survives_empty_updates_but_a_fresh_reading_can_resolve_it() {
    let out = [("code", 0., 0.2), ("four", 0.2, 0.4)];
    let before = [out[0], out[1], ("five", 0.4, 0.6)];
    for token in ["4-9", "49%"] {
        let disputed = [out[0], (token, 0.2, 0.6), ("now", 0.6, 0.9)];
        let correction = [out[0], out[1], ("nine", 0.4, 0.6), disputed[2]];
        assert_eq!(typed_after(&out, &before, &[&disputed, &disputed, &[]]), "");
        assert_eq!(
            typed_after(&out, &before, &[&disputed, &correction, &correction]),
            "nine now"
        );
    }
}

#[test]
fn a_typed_word_timed_late_is_not_typed_again() {
    let out = spoken_from(0.0, &["is", "A", "B", "C", "four", "five", "six", "and"]);
    let mut before = out.clone();
    before.extend(spoken_from(1.6, &["it", "ships."]));
    let mut after = vec![("is", 0.0, 0.2), ("ABC-456", 0.2, 1.5)];
    after.extend(spoken_from(1.6, &["and", "it", "ships", "on", "Friday."]));

    assert_eq!(
        typed_after(&out, &before, &[&after, &after]),
        "it ships on Friday."
    );
}

#[rstest::rstest]
#[case::hyphenated("follow", "up", "follow-up", Some("up with them on Friday"))]
#[case::unsupported_symbol("log", "out", "log:in", None)]
#[case::percent("4", "5", "4-5%", None)]
#[case::option("dry", "run", "--dry-run", None)]
#[case::empty_part("dry", "run", "dry--run", None)]
#[case::trailing_dash("dry", "run", "dry-run-", None)]
#[case::mixed_suffix("log", "out", "log-in2", None)]
#[case::unresolved_digits("four", "five", "415-555-0101.", None)]
fn a_growing_decode_cannot_confirm_an_unresolved_join(
    #[case] last: &'static str,
    #[case] waiting: &'static str,
    #[case] joined: &'static str,
    #[case] expected: Option<&str>,
) {
    let out = [("please", 0.0, 0.3), (last, 0.3, 0.6)];
    let mut before = out.to_vec();
    before.push((waiting, 0.6, 0.8));
    let mut agreement = before_revision(&out, &before);

    let mut ignored = 0;
    let mut typed = Vec::new();
    for said in 0..=4 {
        let mut decode = vec![("please", 0.0, 0.3), (joined, 0.3, 1.4)];
        decode.extend(spoken_from(1.5, &["with", "them", "on", "Friday"][..said]));
        let (segment, standing) = agreement.agree(spoken_at(&decode), None);
        ignored += usize::from(standing == Standing::Ignored);
        typed.extend(text_of(segment));
    }
    typed.extend(text_of(agreement.take_tail(None)));

    if let Some(expected) = expected {
        assert_eq!(ignored, 0);
        assert_eq!(typed.join(" "), expected);
    } else {
        assert!(typed.is_empty());
        assert!(agreement.check_resolved().is_err());
    }
}

#[test]
fn a_lookback_keeps_the_waiting_part_of_a_joined_word() {
    let mut before = spoken_from(0.0, &["at", "inbox", "dash"]);
    before.push(("route.example.org.", 0.6, 1.6));
    let mut agreement =
        before_revision(&before[..3], &before).next_buffer_keeping_waiting(5_760, 0);
    let decode = spoken_at(&[
        ("at", 0.0, 0.2),
        ("inbox-route.example.org.", 0.2, 1.6),
        ("I", 1.8, 1.9),
        ("don't", 1.9, 2.2),
    ]);

    let window = LookbackWindow {
        from: 0,
        pause_end: None,
    };
    let Ok(own) = agreement.split_lookback(Decoded::new(decode, None), window, false) else {
        panic!("every word is timed");
    };
    let mut typed: Vec<_> = text_of(agreement.agree_decoded(own, None).0)
        .into_iter()
        .collect();
    typed.extend(text_of(agreement.take_tail(None)));

    assert_eq!(typed.join(" "), "route.example.org. I don't");
}

#[test]
fn a_short_decode_does_not_drop_the_only_words_waiting() {
    let out = spoken_from(
        0.0,
        &[
            "please", "copy", "the", "new", "billing", "team", "on", "this",
        ],
    );
    let mut before = out.clone();
    before.extend(spoken_from(1.6, &["thread", "today"]));

    assert_eq!(typed_after(&out, &before, &[&out[..6]]), "thread today");
}

#[test]
fn a_name_typed_with_hyphens_stays_whole_beside_one_of_its_letters() {
    let out = [("name", 0.0, 0.2), ("R-I-N-A.", 0.2, 1.0)];
    let before = [out[0], out[1], ("I", 1.0, 1.08)];
    let after = [
        ("name", 0.0, 0.2),
        ("R-I-N-A.", 0.2, 1.08),
        ("I", 1.08, 1.2),
        ("live", 1.2, 1.4),
    ];

    assert_eq!(typed_after(&out, &before, &[&after]), "I live");
}

#[rstest::rstest]
#[case::a_joined_word_timed_early_still_confirms_itself(
    &[("take", 0.0, 0.2), ("a", 0.2, 0.28)],
    &[("10-minute", 0.28, 0.9)],
    &[("take", 0.0, 0.12), ("a", 0.12, 0.2), ("10-minute", 0.2, 0.9), ("walk", 0.9, 1.1)],
    "10-minute walk"
)]
#[case::the_joined_word_says_only_typed_words(
    &[("room", 0.0, 0.2), ("four", 0.2, 0.4), ("oh", 0.4, 0.6), ("four", 0.6, 0.8)],
    &[("on", 0.8, 1.0), ("the", 1.0, 1.2)],
    &[("room", 0.0, 0.2), ("404", 0.2, 0.92), ("in", 0.92, 1.1), ("the", 1.1, 1.3), ("lobby", 1.3, 1.5)],
    "in the lobby"
)]
#[case::the_typed_number_comes_before_it_in_digits(
    &[("gate", 0.0, 0.2), ("four", 0.2, 0.4)],
    &[("ten", 0.4, 0.6), ("minute", 0.6, 0.9)],
    &[("gate", 0.0, 0.1), ("4", 0.1, 0.28), ("10-minute", 0.28, 0.9), ("walk", 0.9, 1.1)],
    "10-minute walk"
)]
#[case::the_last_typed_word_is_said_twice(
    &[("is", 0.0, 0.2), ("A", 0.2, 0.4), ("B", 0.4, 0.6), ("C", 0.6, 0.8), ("four", 0.8, 1.0), ("five", 1.0, 1.2), ("six", 1.2, 1.4)],
    &[("six", 1.4, 1.6), ("people", 1.6, 1.8)],
    &[("is", 0.0, 0.2), ("ABC-456", 0.2, 1.35), ("six", 1.42, 1.6), ("people", 1.6, 1.8)],
    "six people"
)]
fn a_joined_word_types_what_follows_it_once(
    #[case] out: &[SpokenWord],
    #[case] waiting: &[SpokenWord],
    #[case] after: &[SpokenWord],
    #[case] expected: &str,
) {
    let before = [out, waiting].concat();

    assert_eq!(typed_after(out, &before, &[after]), expected);
}

#[test]
fn an_utterance_ending_on_a_newly_joined_word_keeps_the_words_after_it() {
    let out = [("please", 0.0, 0.3), ("follow", 0.3, 0.6)];
    let before = [out[0], out[1], ("up", 0.6, 0.8)];
    let last = [
        ("please", 0.0, 0.3),
        ("follow-up", 0.3, 1.4),
        ("with", 1.5, 1.7),
        ("them", 1.7, 1.9),
    ];
    let mut agreement = before_revision(&out, &before);

    let mut typed: Vec<_> = text_of(agreement.agree(spoken_at(&last), None).0)
        .into_iter()
        .collect();
    typed.extend(text_of(agreement.take_end(48_000)));

    assert_eq!(typed.join(" "), "up with them");
}

#[rstest::rstest]
#[case::a_corrected_number(
    &[("take", 0.0, 0.2), ("a", 0.2, 0.28)],
    &[("10-minute", 0.28, 0.9)],
    &[("take", 0.0, 0.12), ("a", 0.12, 0.2), ("15-minute", 0.2, 0.9), ("walk", 0.9, 1.1)],
    "15-minute walk"
)]
#[case::a_longer_word(
    &[("take", 0.0, 0.2), ("a", 0.2, 0.28)],
    &[("follow", 0.28, 0.5)],
    &[("take", 0.0, 0.12), ("a", 0.12, 0.2), ("follow-up", 0.2, 0.9), ("call", 0.9, 1.1)],
    "follow-up call"
)]
#[case::a_word_after_a_hyphenated_word_timed_late(
    &[("please", 0.0, 0.2), ("follow", 0.2, 0.32), ("up", 0.32, 0.52)],
    &[("on", 0.52, 0.68)],
    &[("please", 0.0, 0.28), ("follow-up", 0.28, 0.64), ("in", 0.64, 0.88), ("March", 0.88, 1.2)],
    "in March"
)]
#[case::a_word_after_a_typed_word_written_as_two(
    &[("use", 0.0, 0.2), ("v1.5", 0.2, 0.9)],
    &[("the", 0.9, 1.0)],
    &[("use", 0.0, 0.2), ("v", 0.2, 0.3), ("1.5", 0.3, 1.0), ("then", 1.0, 1.2), ("left", 1.2, 1.5)],
    "then left"
)]
#[case::a_word_after_typed_letters_run_together(
    &[("the", 0.0, 0.2), ("P", 0.2, 0.4), ("R", 0.4, 0.5)],
    &[("follow", 0.5, 0.9)],
    &[("the", 0.0, 0.2), ("PR", 0.2, 0.43), ("follow-up", 0.43, 1.1), ("call", 1.1, 1.4)],
    "follow-up call"
)]
#[case::a_word_after_a_typed_word_it_also_corrects(
    &[("the", 0.0, 0.2), ("cap", 0.2, 0.3)],
    &[("follow", 0.3, 0.6)],
    &[("the", 0.0, 0.1), ("cat", 0.1, 0.22), ("follow-up", 0.22, 0.8), ("call", 0.8, 1.0)],
    "follow-up call"
)]
fn a_later_decode_corrects_a_waiting_word(
    #[case] out: &[SpokenWord],
    #[case] waiting: &[SpokenWord],
    #[case] after: &[SpokenWord],
    #[case] expected: &str,
) {
    let before = [out, waiting].concat();

    assert_eq!(typed_after(out, &before, &[after, after]), expected);
}

#[rstest::rstest]
#[case::by_an_ordinary_word("call me back at noon", &[("Okay.", 0.2, 1.2)])]
#[case::by_the_first_of_them("send it to them", &[("send", 0.2, 1.0)])]
#[case::by_a_number("at ten thirty in the new room", &[("at", 0.2, 0.4), ("10:30", 0.4, 1.5)])]
fn a_decode_timed_over_waiting_words_it_never_says_drops_none(
    #[case] waiting: &'static str,
    #[case] says: &[SpokenWord],
) {
    let out = [("please", 0.0, 0.2)];
    let words: Vec<&str> = waiting.split(' ').collect();
    let before = [&out[..], &spoken_from(0.2, &words)].concat();
    let last = [&out[..], says].concat();

    assert_eq!(typed_after(&out, &before, &[&last]), waiting);
}

#[test]
fn a_typed_word_said_twice_is_typed_twice() {
    let out = spoken_from(0.0, &["is", "A", "B", "C", "four", "five", "six"]);
    let after = [
        ("is", 0.0, 0.2),
        ("ABC-456", 0.2, 1.35),
        ("six", 1.42, 1.6),
        ("people", 1.6, 1.8),
    ];

    assert_eq!(typed_after(&out, &out, &[&after, &after]), "six people");
}

#[test]
fn a_dash_said_after_typed_letters_is_kept() {
    let out = spoken_from(0.0, &["S", "Q", "L"]);
    let before = [&out[..], &[("dash", 0.6, 0.8), ("ops", 0.8, 1.1)]].concat();

    assert_eq!(
        typed_after(&out, &before, &[&[("S-Q-L-ops", 0.0, 1.1)]]),
        "dash ops"
    );
}

#[test]
fn a_rewrite_of_typed_words_with_none_waiting_is_not_ignored() {
    let out = spoken_from(0.0, &["is", "D", "E", "V", "M", "O", "T", "O", "R"]);
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(&out));

    let rewrite = [("is", 0.0, 0.2), ("DEV-MOTOR", 0.2, 1.8)];
    let (_, standing) = agreement.agree(spoken_at(&rewrite), None);

    assert_ne!(standing, Standing::Ignored);
}

#[test]
fn a_lookback_decode_corrects_a_waiting_word() {
    let out = [("gate", 0.0, 0.2), ("four", 0.2, 0.4)];
    let before = [&out[..], &[("10-minute", 0.4, 0.9)]].concat();
    let mut agreement = before_revision(&out, &before).next_buffer_keeping_waiting(2_560, 0);
    let window = LookbackWindow {
        from: 0,
        pause_end: None,
    };

    let mut typed = Vec::new();
    for _ in 0..2 {
        let decode = spoken_at(&[
            ("gate", 0.0, 0.1),
            ("4", 0.1, 0.28),
            ("15-minute", 0.28, 0.9),
            ("walk", 0.9, 1.1),
        ]);
        let Ok(own) = agreement.split_lookback(Decoded::new(decode, None), window, false) else {
            panic!("every word is timed");
        };
        typed.extend(text_of(agreement.agree_decoded(own, None).0));
    }

    assert_eq!(typed.join(" "), "15-minute walk");
}

#[test]
fn an_article_before_hyphenated_letters_leaves_them_joined() {
    let out = [("A", 0.0, 0.1)];
    let after = [("A", 0.0, 0.04), ("U-S-A", 0.04, 0.7), ("flag", 0.7, 0.9)];

    assert_eq!(typed_after(&out, &out, &[&after, &after]), "U-S-A flag");
    assert_eq!(typed_after(&[], &out, &[&after, &after]), "A U-S-A flag");
}

#[test]
fn a_last_typed_word_timed_late_with_none_waiting_is_not_typed_again() {
    let out = spoken_from(0.0, &["is", "A", "B", "C", "four", "five", "six", "and"]);
    let last = [("is", 0.0, 0.2), ("ABC-456", 0.2, 1.5), ("and", 1.6, 1.8)];

    assert_eq!(typed_after(&out, &out, &[&last]), "");
}

#[test]
fn a_new_audio_window_keeps_a_repeated_final_digit() {
    let out = spoken_from(0.4, &["read", "my", "code", "five"]);
    let repeated = [("five", 1.3, 1.55)];
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, spoken_at(&out));
    let mut next = agreement.next_buffer(19_200, 19_200);
    assert_eq!(
        text_of(confirmed(&mut next, spoken_at(&repeated))).as_deref(),
        Some("five")
    );
}

#[test]
fn digits_a_joined_number_contradicts_wait_for_an_explicit_reading() {
    let out = [("call", 0.0, 0.2), ("four", 0.2, 0.4)];
    let before = [out[0], out[1], ("five", 0.4, 0.6), ("one", 0.6, 0.8)];
    let joined = [out[0], ("491", 0.2, 0.8)];
    let apart = [out[0], out[1], ("nine", 0.4, 0.6), ("one", 0.6, 0.8)];

    assert_eq!(typed_after(&out, &before, &[&joined, &apart]), "nine one");
    assert_eq!(
        typed_after(&out, &before, &[&joined, &joined, &apart]),
        "nine one"
    );
    let mut agreement = before_revision(&out, &before);
    assert!(confirmed(&mut agreement, spoken_at(&joined)).is_none());
    assert!(agreement.take_tail(None).is_none());
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn a_joined_word_corrects_the_untyped_part() {
    let out = [("the", 0.0, 0.2), ("log", 0.2, 0.6)];
    let before = [out[0], out[1], ("out", 0.6, 0.9)];
    let after = [out[0], ("log-in", 0.2, 0.9), ("now", 0.9, 1.35)];
    assert_eq!(typed_after(&out, &before, &[&after[..2], &after]), "in now");
}

#[test]
fn a_written_number_cannot_continue_as_a_separate_word() {
    let out = [("code", 0.0, 0.2), ("49", 0.2, 0.6)];
    let before = [out[0], out[1], ("two", 0.6, 0.9)];
    let joined = [out[0], ("491", 0.2, 0.9), ("now", 0.9, 1.35)];
    let apart = [out[0], out[1], ("1", 0.6, 0.9), joined[2]];

    assert_eq!(
        corrected_after(&out, &before, &[&joined[..2], &joined, &joined]),
        "code 49"
    );
    assert_eq!(
        corrected_after(&out, &before, &[&apart, &apart]),
        "code 49 1 now"
    );
}

#[test]
fn a_digit_missing_from_one_decode_needs_a_separate_reading() {
    let out = [("call", 0.0, 0.2), ("four", 0.2, 0.4)];
    let before = [out[0], out[1], ("five", 0.6, 0.8), ("now", 0.8, 1.0)];
    let after = [out[0], ("415", 0.2, 0.8), before[3]];
    let separate = [out[0], out[1], ("one", 0.4, 0.6), before[2], before[3]];
    assert_eq!(typed_after(&out, &before, &[&after]), "");
    assert_eq!(
        typed_after(&out, &before, &[&after, &separate]),
        "one five now"
    );
}

#[test]
fn a_short_decode_keeps_a_waiting_word_it_times_early() {
    let mut words = spoken_from(0.0, &["please", "send", "me", "the"]);
    words.extend([("new", 0.8, 1.12), ("report", 1.12, 1.44)]);
    let early = [("new", 0.68, 1.12), words[5]];

    assert_eq!(typed_after(&words[..4], &words, &[&early]), "new report");
}

#[test]
fn a_repeated_digit_after_a_code_that_ends_in_it_is_typed() {
    let out = spoken_from(0.0, &["is", "A", "B", "C", "six"]);
    let again = [("is", 0.0, 0.2), ("ABC-6", 0.2, 1.0), ("six", 1.08, 1.3)];

    assert_eq!(typed_after(&out, &out, &[&again]), "six");
}

#[rstest::rstest]
#[case::typed_together(
    &[("call", 0.0, 0.4), ("follow-up", 0.8, 1.2)],
    &[("call", 0.0, 0.4), ("follow", 0.8, 1.0), ("up", 1.0, 1.2), ("please", 1.2, 1.4)]
)]
#[case::typed_apart(
    &[("call", 0.0, 0.4), ("follow", 0.8, 1.0), ("up", 1.0, 1.2)],
    &[("call", 0.0, 0.4), ("follow-up", 0.8, 1.2), ("please", 1.2, 1.4)]
)]
fn a_hyphen_that_comes_or_goes_repeats_no_typed_word(
    #[case] out: &[SpokenWord],
    #[case] after: &[SpokenWord],
) {
    assert_eq!(typed_after(out, out, &[after, after]), "please");
}

#[test]
fn an_untimed_decode_repeats_no_part_of_a_typed_compound() {
    let mut agreement = Agreement::default();
    confirmed(
        &mut agreement,
        heard(&[
            "please",
            "thank",
            "them",
            "again",
            "for",
            "the",
            "follow-up",
        ]),
    );

    let (segment, _) = agreement.agree(heard(&["for", "the", "follow", "up"]), None);

    assert_eq!(
        text_of(segment).or(text_of(agreement.take_tail(None))),
        None
    );
}

#[test]
fn a_joined_number_that_grows_confirms_no_digit_it_newly_covers() {
    let out = [("call", 0.0, 0.2), ("four", 0.2, 0.4)];
    let before = [out[0], out[1], ("five", 0.4, 0.6)];
    let joined = [out[0], ("45", 0.2, 0.6), ("one", 0.6, 0.8)];
    let grown = [out[0], ("459", 0.2, 0.8)];
    let apart = [out[0], out[1], before[2], ("nine", 0.6, 0.8)];

    assert_eq!(
        typed_after(&out, &before, &[&joined, &grown, &apart]),
        "five nine"
    );
}

#[rstest::rstest]
#[case::the_last(&[2, 3, 4, 5])]
#[case::one_in_the_middle(&[2, 3, 4, 6])]
fn a_short_decode_that_loses_a_waiting_word_is_ignored(#[case] heard: &[usize]) {
    let words = spoken_from(0.0, &["please", "remind", "him", "to", "do", "not", "pay"]);
    let short: Vec<_> = heard.iter().map(|&at| words[at]).collect();

    assert_eq!(typed_after(&words[..4], &words, &[&short]), "do not pay");
}

#[rstest::rstest]
#[case::well_before_its_end(1.35)]
#[case::one_frame_before_its_end(1.42)]
fn a_short_decode_inside_typed_audio_adds_no_word(#[case] split: f32) {
    let mut out = spoken_from(0.0, &["please", "tell", "the", "team", "that", "we"]);
    out.push(("cannot", 1.2, 1.5));
    let short = [out[4], out[5], ("can", 1.2, split), ("not", split, 1.5)];

    assert_eq!(typed_after(&out, &out, &[&short]), "");
}

#[test]
fn a_compound_after_the_word_it_opens_with_keeps_its_own_audio() {
    let out = [("type", 0.0, 0.2), ("X", 0.2, 0.4)];
    let mut agreement = before_revision(&out, &[out[0], out[1], ("ray", 0.4, 0.8)]);
    agreement.agree(spoken_at(&[out[0], out[1], ("X-ray", 0.4, 0.8)]), None);

    let tail = agreement.take_tail(None).unwrap();

    assert_eq!((tail.as_str(), tail.span()), ("X-ray", Some(6_400..12_800)));
}

#[test]
fn an_untimed_word_after_a_compound_is_not_its_last_piece() {
    let mut agreement = Agreement::default();
    confirmed(&mut agreement, heard(&["the", "check-in"]));
    agreement.agree(heard(&["the", "check-in", "in", "Boston"]), None);

    let (segment, _) = agreement.agree(heard(&["the", "check", "in", "Boston"]), None);

    assert_eq!(text_of(segment).as_deref(), Some("in Boston"));
}

#[test]
fn a_joined_word_types_what_it_says_past_the_waiting_words() {
    let out = [("copy", 0.0, 0.3), ("backup", 0.3, 0.6)];
    let before = [&out[..], &spoken_from(0.6, &["hyphen", "main", "dot"])].concat();
    let joined = [out[0], ("backup-main.rs", 0.3, 1.5), ("now", 1.6, 1.8)];

    assert_eq!(
        typed_after(&out, &before, &[&joined, &joined]),
        "hyphen main dot rs now"
    );
}

#[test]
fn a_word_after_a_compound_is_not_its_last_piece() {
    let out = [("the", 0.0, 0.16), ("check-in", 0.16, 0.64)];
    let before = [out[0], out[1], ("in", 0.72, 0.8), ("Boston", 0.8, 1.2)];
    let apart = [out[0], ("check", 0.16, 0.64), ("in", 0.64, 0.72), before[3]];

    assert_eq!(typed_after(&out, &before, &[&apart]), "in Boston");
}

#[rstest::rstest]
#[case::a_typed_hyphen(&[("at", 0.0, 0.2), ("inbox-", 0.2, 0.8)], &[])]
#[case::a_typed_dash(&[("at", 0.0, 0.2), ("inbox", 0.2, 0.6), ("dash", 0.6, 0.8)], &[])]
#[case::after_words_it_also_respells(
    &[("to", 0.0, 0.05), ("rev", 0.05, 0.1), ("at", 0.1, 0.2), ("inbox-", 0.2, 0.8)],
    &[]
)]
#[case::a_period_where_the_window_ended(
    &[("at", 0.0, 0.2), ("inbox.", 0.2, 0.6)],
    &[("dash", 0.6, 0.8), ("router.", 0.8, 1.1)]
)]
fn a_joined_word_types_what_it_says_past_typed_words(
    #[case] out: &[SpokenWord],
    #[case] waiting: &[SpokenWord],
) {
    let before = [out, waiting].concat();
    let joined = [
        ("at", 0.0, 0.2),
        ("inbox-route.example.net", 0.2, 2.0),
        ("and", 2.2, 2.4),
    ];

    let typed = typed_after(out, &before, &[&joined, &joined]);

    assert!(typed.ends_with("route.example.net and"), "{typed}");
}

#[test]
fn two_different_joined_words_confirm_no_word_heard_before() {
    let out = [("call", 0.0, 0.2), ("four", 0.2, 0.4)];
    let before = [out[0], out[1], ("five", 0.4, 0.6), ("one", 0.6, 0.8)];
    let apart = [out[0], out[1], ("nine", 0.4, 0.6), ("two", 0.6, 0.8)];

    assert_eq!(
        typed_after(
            &out,
            &before,
            &[
                &[out[0], ("491", 0.2, 0.8)],
                &[out[0], ("492", 0.2, 0.8)],
                &apart
            ]
        ),
        "nine two"
    );
}

#[test]
fn a_digit_said_again_after_a_typed_year_is_no_part_of_it() {
    let out = [("in", 0.0, 0.16), ("2024", 0.16, 0.96)];
    let before = [out[0], out[1], ("four", 0.96, 1.12)];
    let apart = [
        out[0],
        ("twenty", 0.16, 0.4),
        ("twenty", 0.4, 0.64),
        ("four", 0.64, 0.96),
        ("for", 0.96, 1.12),
        ("example", 1.12, 1.52),
    ];

    assert_eq!(typed_after(&out, &before, &[&apart]), "for example");
}

#[rstest::rstest]
#[case::before_the_waiting_words("cannot", ["can", "not"], &["ship", "the", "release"], 0)]
#[case::in_place_of_the_first("cannot", ["can", "not"], &["even", "ship", "it"], 1)]
#[case::equal_to_the_first("login", ["log", "in"], &["in", "the", "box"], 0)]
fn a_short_decode_types_no_typed_word_again(
    #[case] joined: &'static str,
    #[case] apart: [&'static str; 2],
    #[case] waiting: &[&'static str],
    #[case] dropped: usize,
) {
    let mut out = spoken_from(0.0, &["please", "tell", "the", "team", "that", "we"]);
    out.push((joined, 1.2, 1.5));
    let expected = waiting.join(" ");
    let waiting = spoken_from(1.5, waiting);
    let before = [&out[..], &waiting].concat();
    let apart = [out[4], out[5], (apart[0], 1.2, 1.35), (apart[1], 1.35, 1.5)];
    let short = [&apart[..], &waiting[dropped..]].concat();

    assert_eq!(typed_after(&out, &before, &[&short]), expected);
}

#[test]
fn a_decimal_compound_heard_apart_types_no_unit_again() {
    let out = [
        ("a", 0.0, 0.2),
        ("high-speed", 0.2, 0.8),
        ("low-profile", 0.8, 1.4),
        ("2.5-inch", 1.4, 2.4),
    ];
    let apart = [
        ("a", 0.0, 0.2),
        ("high", 0.2, 0.5),
        ("speed", 0.5, 0.8),
        ("low", 0.8, 1.1),
        ("profile", 1.1, 1.4),
        ("2.5.", 1.4, 2.1),
        ("inch", 2.1, 2.4),
        ("drive", 2.4, 2.8),
    ];

    assert_eq!(typed_after(&out, &out, &[&apart]), "drive");
}

#[rstest::rstest]
#[case::the_same_number("2.5.")]
#[case::the_number_respelled("2.50.")]
fn a_repeated_percentage_keeps_its_own_spelling(#[case] again: &'static str) {
    let out = [("2.5.", 0.0, 0.4)];
    let before = [out[0], ("percent", 0.4, 0.8)];
    let after = [(again, 0.0, 0.4), ("2.5%", 0.4, 0.8)];

    assert_eq!(typed_after(&out, &before, &[&after]), "2.5%");
}

#[rstest::rstest]
#[case::once(&[("cargo.toml.", 0.2, 1.2)], &[("cargo.toml-old", 0.76, 1.8)])]
#[case::said_twice(
    &[("cargo.toml", 0.2, 0.6), ("cargo.toml.", 0.6, 1.2)],
    &[("cargo.toml", 0.4, 1.0), ("cargo.toml-old", 1.0, 1.8)]
)]
fn a_filename_joined_after_a_word_timed_late_keeps_its_suffix(
    #[case] typed: &[SpokenWord],
    #[case] joined: &[SpokenWord],
) {
    let out = [&[("open", 0.0, 0.2)], typed].concat();
    let before = [&out[..], &[("hyphen", 1.2, 1.5), ("old", 1.5, 1.8)]].concat();
    let late = [&[("open", 0.12, 0.4)], joined, &[("now", 1.9, 2.2)]].concat();

    assert_eq!(typed_after(&out, &before, &[&late]), "hyphen old now");
}

fn corrected_after(
    out: &[(&str, f32, f32)],
    before: &[(&str, f32, f32)],
    after: &[&[(&str, f32, f32)]],
) -> String {
    let vocabulary = VocabularyMatcher::default();
    let mut corrector = SegmentCorrector::new(&vocabulary);
    let mut agreement = Agreement::default();
    let mut push = |segment: Option<TranscriptSegment>| {
        if let Some(segment) = segment {
            let _ = corrector.push(segment.as_str(), segment.boundary_before());
        }
    };
    for words in [out, out, before].iter().chain(after) {
        push(agreement.agree(spoken_at(words), None).0);
    }
    push(agreement.take_tail(None));
    corrector.finish().text
}

#[rstest::rstest]
#[case::from_its_start(0.0)]
#[case::timed_late(0.56)]
fn a_join_cannot_remove_an_unattributed_period_from_a_dotted_word(#[case] start: f32) {
    let before = [
        ("cargo.toml", 0.0, 1.0),
        ("hyphen", 1.0, 1.3),
        ("old", 1.3, 1.6),
    ];
    let joined = [("cargo.toml-old", start, 1.6), ("now", 1.7, 2.0)];

    assert_eq!(
        corrected_after(&before[..1], &before, &[&joined, &joined]),
        "cargo.toml-old now"
    );
    assert_eq!(
        corrected_after(&[("cargo.toml.", 0.0, 1.0)], &before, &[&joined, &joined]),
        "cargo.toml. hyphen old now"
    );
}

#[test]
fn a_word_said_after_a_closed_sentence_keeps_its_own_spelling() {
    let first = ("A.", 0.0, 0.4);
    let before = [first, ("A", 0.4, 0.7)];
    let longer = [first, ("AA", 0.4, 1.0), ("batteries", 1.0, 1.4)];

    assert_eq!(
        corrected_after(&[first], &before, &[&longer]),
        "A. AA batteries"
    );
}

#[test]
fn reconfirming_a_dotted_suffix_keeps_the_last_initials_period() {
    let before = [("U", 0.0, 0.3), ("call", 0.6, 1.0)];
    let joined = [("U.S.", 0.0, 0.6), before[1]];

    assert_eq!(
        corrected_after(&before[..1], &before, &[&joined, &joined]),
        "U.S. call"
    );
}

#[test]
fn an_extension_joined_across_a_closing_mark_is_typed_as_written() {
    let before = [("main", 0.0, 1.0), ("dot", 1.0, 1.3), ("go", 1.3, 1.6)];
    let joined = [("main.go", 0.0, 1.6), ("now", 1.7, 2.0)];

    assert_eq!(
        corrected_after(&[("main.", 0.0, 1.0)], &before, &[&joined, &joined]),
        "main.go now"
    );
}

#[test]
fn a_pause_inside_a_respelled_filename_does_not_repeat_its_suffix() {
    assert_eq!(
        typed_from("archive.tar.gz*5", "archive.tar.*3 dot gz now"),
        "archive.tar.gz now"
    );
}

#[rstest::rstest]
#[case::right_after(&[("cargo.toml.bak", 0.8, 2.1)], "cargo.toml.bak")]
#[case::after_another_word(&[("and", 0.8, 0.96), ("cargo.toml.bak", 0.96, 2.1)], "and cargo.toml.bak")]
fn a_filename_after_one_it_opens_with_is_not_split(
    #[case] next: &[(&str, f32, f32)],
    #[case] typed: &str,
) {
    let out = [("cargo.toml.", 0.0, 1.2)];
    let again = [&[("cargo.toml.", 0.0, 0.8)], next, &[("now", 2.1, 2.4)]].concat();

    assert_eq!(
        corrected_after(&out, &out, &[&again]),
        format!("cargo.toml. {typed} now")
    );
}

#[test]
fn growing_decodes_confirm_a_dropped_revision_without_committing_new_opening_early() {
    let out = [("her", 0.0, 0.2)];
    let before = [
        out[0],
        ("parent", 0.2, 0.5),
        ("with", 0.5, 0.6),
        ("her.", 0.65, 0.75),
    ];
    let first = [
        out[0],
        ("parent", 0.3, 0.6),
        ("forever", 0.6, 0.9),
        ("with", 0.9, 1.0),
        ("child", 1.0, 1.2),
    ];
    let second = [
        out[0],
        ("parent", 0.3, 0.6),
        ("forever", 0.6, 0.9),
        ("with", 0.9, 1.0),
        ("the", 1.0, 1.15),
        ("race", 1.15, 1.4),
    ];
    assert_eq!(
        typed_after(&out, &before, &[&first, &second]),
        "parent forever with the race"
    );

    // Before anything is delivered, two growing decodes that drop the first word
    // replace the candidate without bypassing confirmation to deliver early.
    let mut agreement = Agreement::default();
    let initial = [
        ("The", 0.0, 0.08),
        ("bogus", 0.08, 0.48),
        ("legislature", 0.48, 0.96),
    ];
    let dropped_one = [
        ("Bogus", 0.08, 0.48),
        ("legislature", 0.56, 0.96),
        ("number", 1.04, 1.2),
    ];
    let dropped_two = [
        ("Bogus", 0.08, 0.64),
        ("legislature", 0.64, 1.12),
        ("numbered", 1.12, 1.36),
    ];
    let restored = [
        ("The", 0.0, 0.08),
        ("bogus", 0.08, 0.72),
        ("legislature", 0.72, 1.28),
        ("numbered", 1.28, 1.6),
    ];
    assert!(agreement.agree(spoken_at(&initial), None).0.is_none());
    assert!(agreement.agree(spoken_at(&dropped_one), None).0.is_none());
    assert!(agreement.agree(spoken_at(&dropped_two), None).0.is_none());
    assert!(agreement.agree(spoken_at(&restored), None).0.is_none());
    assert_eq!(
        text_of(agreement.agree(spoken_at(&restored), None).0).as_deref(),
        Some("The bogus legislature numbered")
    );
}

#[test]
fn an_unfinished_joined_token_within_drift_of_earlier_words_is_not_dropped() {
    let out = [("open", 0.0, 0.24)];
    let before = [out[0], ("example", 0.32, 0.48), ("dot", 0.56, 0.72)];
    let joined = [out[0], ("example.com", 0.48, 1.12), ("now", 1.2, 1.5)];

    assert_eq!(typed_after(&out, &before, &[&joined]), "example.com now");
}
