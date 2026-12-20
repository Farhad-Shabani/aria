use super::*;
use crate::transcription::{ClosingMark, MarkedWord};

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

        // No fragments go free.
        assert_eq!((opening.words, opening.revised), (2, 1));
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
    assert_eq!(agreement.preview(), ".toml");
    let tail = agreement.take_tail(None).unwrap();
    assert_eq!(tail.as_str(), ".toml");
    assert_eq!(tail.span(), Some(6_400..16_000));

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
#[case::hyphen(&["double"], "double-dash", 1.6)]
#[case::opening_on_an_earlier_word(&["e", "z", "e"], "e.z.e.n", 1.6)]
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
fn a_tail_after_a_collapsed_number_keeps_the_word_after_it() {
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

    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some("when you land.")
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
    let last = spoken_at(&[("four", 0.0, 0.3)]).pop().unwrap();
    let waiting = spoken_at(&[("fifty", 0.3, 0.6), ("later", 0.7, 1.0)]);
    let mut current = Decoded::new(spoken_at(&[("450", 0.0, 0.6), ("later", 0.7, 1.0)]), None);

    assert!(decode::split_merged(&mut current, &last, &waiting));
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
