use super::*;

type Heard<'a> = (&'a str, u64, u64);

fn words(heard: &[Heard<'_>]) -> Vec<Word> {
    let sample = |ms| canonical_samples(Duration::from_millis(ms));
    heard
        .iter()
        .map(|&(text, start, end)| Word::new(text, Some(sample(start)..sample(end))))
        .collect()
}

fn transcript(decodes: &[&[Heard<'_>]]) -> String {
    let mut agreement = Agreement::default();
    let mut typed: Vec<_> = decodes
        .iter()
        .filter_map(|decode| agreement.agree(words(decode), None).0)
        .map(TranscriptSegment::into_text)
        .collect();
    agreement.check_resolved().unwrap();
    typed.extend(agreement.take_tail(None).map(TranscriptSegment::into_text));
    typed.join(" ")
}

#[test]
fn revising_delivered_words_preserves_only_the_new_speech() {
    for (before, later, expected) in [
        (
            &[("send", 0, 550), ("U.S.", 736, 1093)][..],
            &[
                ("send", 0, 638),
                ("U", 721, 785),
                ("S", 806, 950),
                ("U.S.", 1146, 1373),
                ("now", 1450, 1700),
            ][..],
            "send U.S. U.S. now",
        ),
        (
            &[("use", 0, 200), ("main.rs", 200, 700)][..],
            &[
                ("use", 0, 200),
                ("main.", 200, 700),
                ("dot", 700, 950),
                ("rs", 950, 1200),
            ][..],
            "use main.rs dot rs",
        ),
        (
            &[("read", 200, 500), ("this", 500, 700)][..],
            &[
                ("uh", 0, 200),
                ("read", 200, 400),
                ("the", 400, 500),
                ("this", 500, 700),
                ("now", 700, 900),
            ][..],
            "read this now",
        ),
        (
            &[("read", 0, 200), ("U.S.", 200, 700)][..],
            &[
                ("read", 0, 200),
                ("U", 200, 700),
                ("S", 700, 900),
                ("again", 900, 1200),
            ][..],
            "read U.S. S again",
        ),
    ] {
        assert_eq!(transcript(&[before, before, later]), expected, "{later:?}");
    }
}

#[test]
fn revising_waiting_words_preserves_every_supported_word_in_order() {
    for (before, later, expected) in [
        (
            &[
                ("Friday", 350, 650),
                ("U", 1419, 1652),
                ("S", 1652, 1901),
                ("report", 1901, 2173),
            ][..],
            &[
                ("Friday", 368, 625),
                ("U.S.", 1393, 1767),
                ("report", 1804, 2052),
                ("today", 2143, 2471),
            ][..],
            "Friday U.S. report today",
        ),
        (
            &[("send", 103, 342), ("and", 667, 863), ("the", 1044, 1417)][..],
            &[
                ("send", 61, 216),
                ("the", 384, 687),
                ("and", 687, 820),
                ("and", 868, 1185),
                ("the", 1185, 1406),
                ("report", 1492, 1693),
            ][..],
            "send the and and the report",
        ),
        (
            &[("open", 0, 200), ("main.rs", 900, 1550)][..],
            &[
                ("open", 0, 200),
                ("the", 220, 420),
                ("file", 500, 820),
                ("main", 910, 1100),
                ("dot", 1100, 1300),
                ("rs", 1300, 1550),
                ("now", 1550, 1800),
            ][..],
            "open the file main dot rs now",
        ),
        (
            &[
                ("to", 106, 279),
                ("dot", 690, 945),
                ("go", 945, 996),
                ("now", 1043, 1331),
            ][..],
            &[
                ("to", 152, 311),
                ("main.go", 493, 1021),
                ("now", 1043, 1331),
                ("please", 1340, 1510),
            ][..],
            "to main.go now please",
        ),
        (
            &[
                ("send", 0, 240),
                ("A", 520, 770),
                ("R", 770, 950),
                ("N", 950, 1120),
            ][..],
            &[("send", 0, 240), ("TARN", 285, 1100), ("now", 1120, 1400)][..],
            "send TARN now",
        ),
        (
            &[("enter", 0, 200), ("678", 200, 800)][..],
            &[
                ("enter", 0, 200),
                ("six", 200, 400),
                ("seven", 400, 600),
                ("nine", 600, 800),
            ][..],
            "enter six seven nine",
        ),
        (
            &[
                ("the", 140, 276),
                ("two", 348, 547),
                ("zero", 547, 674),
                ("nine", 774, 884),
                ("209", 948, 1591),
            ][..],
            &[
                ("209", 335, 900),
                ("two", 900, 1120),
                ("zero", 1120, 1355),
                ("nine", 1421, 1545),
                ("please", 1566, 1910),
            ][..],
            "the 209 two zero nine please",
        ),
    ] {
        assert_eq!(
            transcript(&[&before[..1], before, later]),
            expected,
            "{later:?}"
        );
    }
}

#[rstest::rstest]
#[case("main.rs", "main.", "dot", "rs")]
#[case("2.5", "two.", "point", "five")]
fn a_period_inside_the_same_audio_does_not_repeat_a_delivered_suffix(
    #[case] joined: &str,
    #[case] first: &str,
    #[case] separator: &str,
    #[case] last: &str,
) {
    let before = [("use", 0, 200), (joined, 200, 950)];
    let later = [
        ("use", 0, 200),
        (first, 210, 400),
        (separator, 400, 650),
        (last, 650, 930),
        ("now", 950, 1200),
    ];
    assert_eq!(
        transcript(&[&before, &before, &later]),
        format!("use {joined} now")
    );
}

#[test]
fn a_partial_repetition_of_a_delivered_name_leaves_the_next_word_alone() {
    let typed = [("main.rs", 100, 850), ("cargo.toml", 830, 1540)];
    let before = [typed[0], typed[1], ("open", 1710, 1950)];
    let after = [
        typed[0],
        ("dot", 1250, 1435),
        ("toml", 1455, 1705),
        before[2],
        ("now", 2000, 2150),
    ];
    assert_eq!(
        transcript(&[&typed, &typed, &before, &after]),
        "main.rs cargo.toml open now"
    );
}

#[test]
fn a_delivered_fragment_does_not_belong_to_a_later_join_with_the_same_symbol() {
    let typed = words(&[("main.rs", 100, 850), ("cargo.toml", 830, 1540)]);
    let waiting = words(&[
        ("main", 1574, 1915),
        ("dot", 1915, 1935),
        ("rs", 1935, 2224),
        ("hyphen", 2292, 2387),
        ("old", 2542, 2799),
    ]);
    let next = words(&[
        ("main.rs", 162, 883),
        ("dot", 1250, 1435),
        ("toml", 1455, 1705),
        ("main.rs-old", 1705, 2766),
    ]);
    let opening = Opening::delivered(&typed, false, &waiting, &next, None);
    assert_eq!(next[opening.words].text, "main.rs-old");
}

#[test]
fn partial_repeats_do_not_reopen_the_rest_of_a_delivered_phrase() {
    let typed = [("to", 123, 375), ("TARN", 375, 1300), ("send", 1326, 1540)];
    let before = [
        typed[0],
        typed[1],
        typed[2],
        ("long-term", 1617, 1934),
        ("R", 1960, 2162),
    ];
    let after = [
        ("to", 94, 283),
        ("T", 338, 515),
        ("A", 533, 834),
        ("N", 1077, 1260),
        ("long-term", 1549, 1891),
        ("R", 1902, 2320),
        ("I", 2320, 2448),
    ];
    let with_send = [
        after[0],
        ("A", 587, 823),
        ("R", 823, 1078),
        ("N", 1100, 1423),
        ("send", 1423, 1553),
        after[4],
        after[5],
        after[6],
    ];
    for reading in [&after[..], &with_send[..]] {
        assert_eq!(
            transcript(&[&typed, &typed, &before, reading]),
            "to TARN send long-term R I"
        );
    }
}

#[test]
fn a_word_missing_from_alternating_readings_is_not_typed_over() {
    let opening = ("meet", 0, 200);
    let name = ("Lee", 230, 500);
    let at = ("at", 600, 800);
    let place = ("home", 900, 1200);
    let full = [opening, name, at, place];
    assert_eq!(
        transcript(&[
            &[opening, at],
            &[opening, name, place],
            &[opening, at, place],
            &[name, at, place],
            &full,
            &full,
        ]),
        "meet Lee at home"
    );
}

#[test]
fn fragments_of_a_waiting_spelling_cannot_replace_the_whole_word() {
    let first = ("enter", 0, 200);
    let code = ("678", 200, 800);
    let then = ("then", 800, 1000);
    let send = ("send", 1000, 1200);
    let partial = [first, ("six", 200, 400), ("eight", 600, 800), then];
    let complete = [first, code, then];
    let mut agreement = Agreement::default();
    agreement.agree(words(&[first]), None);
    agreement.agree(words(&complete), None);
    agreement.agree(words(&partial), None);
    assert!(agreement.agree(words(&partial), None).0.is_none());
    assert!(agreement.check_resolved().is_err());
    agreement.agree(words(&[first, code, then, send]), None);
    agreement.check_resolved().unwrap();
    assert_eq!(agreement.take_tail(None).unwrap().as_str(), "678 then send");
}

#[test]
fn dropping_a_delivered_word_does_not_consume_the_next_ones_audio() {
    let first = ("send", 0, 200);
    let before = [first, ("the", 200, 400)];
    let after = [first, ("draft", 400, 600), ("today", 600, 800)];
    assert_eq!(
        transcript(&[&before, &before, &after, &after]),
        "send the draft today"
    );
}

#[test]
fn a_late_word_between_finalized_words_prevents_silent_completion() {
    let before = [("pay", 0, 200), ("the", 400, 600), ("bill", 600, 800)];
    let later = [before[0], ("not", 200, 400), before[1], before[2]];
    let mut agreement = Agreement::default();
    agreement.agree(words(&before[..2]), None);
    agreement.agree(words(&before), None);
    assert!(agreement.agree(words(&later), None).0.is_none());
    assert!(agreement.take_tail(None).is_none());
    assert_eq!(
        agreement.conflict().unwrap().review.as_str(),
        "not the bill"
    );
    agreement.agree(words(&before), None);
    agreement.check_resolved().unwrap();
    assert_eq!(agreement.take_tail(None).unwrap().as_str(), "bill");
}

#[test]
fn a_word_can_have_new_audio_even_when_it_overlaps_the_following_word() {
    let before = [("ask", 0, 200), ("to", 400, 600)];
    let after = [before[0], ("call", 300, 550), ("to", 550, 700)];
    let mut agreement = Agreement::default();
    agreement.agree(words(&before), None);
    agreement.agree(words(&before), None);
    agreement.agree(words(&after), None);
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn a_late_lead_in_needs_agreement_on_the_same_earlier_audio() {
    let first = ("my", 500, 750);
    let next = ("team", 750, 1000);
    let later = [("call", 100, 300), first, next];
    for (word, disputed) in [
        (("call", 150, 350), true),
        (("call", 300, 500), false),
        (("ask", 150, 350), false),
    ] {
        let mut agreement = Agreement::default();
        agreement.agree(words(&[first]), None);
        agreement.agree(words(&[first, next]), None);
        agreement.agree(words(&later), None);
        assert!(agreement.check_resolved().is_ok());
        agreement.agree(words(&[word, first, next, ("today", 1000, 1250)]), None);
        assert_eq!(agreement.check_resolved().is_err(), disputed);
    }
}

#[test]
fn a_missing_word_does_not_confirm_the_word_before_it() {
    let typed = [("send", 0, 300)];
    let first = [typed[0], ("Friday", 600, 920), ("to", 940, 1100)];
    let corrected = [
        typed[0],
        ("report", 340, 590),
        first[1],
        first[2],
        ("Sam", 1180, 1450),
    ];
    for start in [1080, 1100] {
        let dropped = [typed[0], first[1], ("Sam", start, 1440)];
        assert_eq!(
            transcript(&[&typed, &typed, &first, &dropped, &corrected, &corrected]),
            "send report Friday to Sam"
        );
    }
}

#[test]
fn matching_the_same_word_twice_needs_two_occurrences_on_the_right_audio() {
    let waiting = words(&[("go", 200, 400), ("go", 400, 600)]);
    let once = words(&[("go", 200, 600)]);
    assert_ne!(Opening::waiting(&waiting, 0, &once, 0, None).missing, 0);
}

#[test]
fn a_retimed_predecessor_cannot_move_the_center_of_a_missing_word() {
    let mut agreement = Agreement::default();
    let before = words(&[("bring", 0, 200), ("coffee", 200, 500)]);
    agreement.agree(before[..1].to_vec(), None);
    agreement.agree(before.clone(), None);
    let edge = before[1].span.as_ref().unwrap().end - 1;
    let after = vec![
        Word::new("bring", Some(0..edge)),
        Word::new("today", Some(edge..edge + 4_800)),
    ];
    agreement.agree(after, None);
    assert_eq!(agreement.take_tail(None).unwrap().as_str(), "coffee");

    let elsewhere = words(&[("bring", 350, 499), ("today", 499, 900)]);
    assert_ne!(Opening::waiting(&before, 0, &elsewhere, 0, None).missing, 0);
}

#[test]
fn progressive_clock_drift_and_bounded_expansion_permit_revisions() {
    let drifted_before = words(&[("to", 0, 160), ("be", 160, 320), ("laid", 320, 560)]);
    let drifted_after = words(&[("to", 80, 240), ("be", 320, 480), ("ladled", 560, 880)]);
    assert_eq!(
        Opening::waiting(&drifted_before, 2, &drifted_after, 2, None).missing,
        0
    );

    let expanded_before = words(&[("Open", 80, 240), ("Zafir", 320, 640), ("Kid", 720, 880)]);
    let expanded_after = words(&[
        ("Open", 0, 240),
        ("Zephyr", 320, 800),
        ("kit", 880, 960),
        ("now", 1120, 1280),
    ]);
    assert_eq!(
        Opening::waiting(&expanded_before, 1, &expanded_after, 1, None).missing,
        0
    );

    // An unshifted overlap still stands even when earlier words shifted right.
    let unshifted_before = words(&[("of", 4960, 5040), ("its", 5120, 5200), ("own", 5360, 5440)]);
    let unshifted_after = words(&[
        ("of", 5120, 5200),
        ("its", 5200, 5360),
        ("well", 5360, 5440),
    ]);
    assert_eq!(
        Opening::waiting(&unshifted_before, 0, &unshifted_after, 0, None).missing,
        0
    );
}
