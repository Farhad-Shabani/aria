use super::*;

fn delivering_later_speech(mut agreement: Agreement) -> Agreement {
    agreement.doubt.deliver_later_speech();
    agreement
}

/// Everything typed by the end of a stream that hears `readings`.
fn typed(agreement: &mut Agreement, readings: &[&[SpokenWord]]) -> String {
    let mut typed: Vec<String> = readings
        .iter()
        .filter_map(|reading| text_of(agreement.agree(spoken_at(reading), None).0))
        .collect();
    typed.extend(text_of(agreement.take_tail(None)));
    typed.join(" ")
}

// Parakeet readings of real speech, 500 ms apart.
const WORD_TIMES_DRIFT: &[&[SpokenWord]] = &[
    &[("to", 2.448, 2.608), ("be", 2.608, 2.768)],
    &[
        ("to", 2.608, 2.688),
        ("be", 2.688, 2.848),
        ("the", 2.848, 2.928),
        ("captain", 3.008, 3.248),
        ("of", 3.328, 3.408),
    ],
    &[
        ("to", 2.768, 2.928),
        ("be", 2.928, 3.008),
        ("the", 3.008, 3.088),
        ("captive", 3.088, 3.328),
        ("Sweden.", 3.488, 3.808),
    ],
    &[
        ("to", 2.848, 3.008),
        ("be", 3.008, 3.168),
        ("the", 3.168, 3.248),
        ("captive", 3.248, 3.648),
        ("sweetheart.", 3.728, 4.208),
    ],
    &[
        ("to", 2.848, 3.008),
        ("be", 3.008, 3.168),
        ("the", 3.168, 3.328),
        ("captive", 3.328, 3.648),
        ("sweetheart,", 3.808, 4.288),
        ("who", 4.368, 4.528),
    ],
    &[
        ("to", 2.928, 3.008),
        ("be", 3.008, 3.168),
        ("the", 3.168, 3.328),
        ("captive", 3.328, 3.808),
        ("sweetheart,", 3.808, 4.368),
        ("who", 4.528, 4.688),
        ("wheedles", 4.688, 5.168),
    ],
];
const TYPED_NUMBER_REWRITTEN: &[&[SpokenWord]] = &[
    &[
        ("like", 5.44, 5.76),
        ("a", 5.76, 6.0),
        ("hundred", 6.0, 6.32),
        ("and", 6.32, 6.48),
        ("sixty", 6.48, 6.88),
    ],
    &[
        ("like", 5.44, 5.76),
        ("a", 5.84, 6.08),
        ("hundred", 6.08, 6.32),
        ("and", 6.32, 6.48),
        ("sixty", 6.48, 6.88),
        ("champions.", 6.88, 7.36),
    ],
    &[
        ("like", 5.44, 5.76),
        ("160", 6.16, 7.04),
        ("champions.", 7.04, 7.6),
    ],
    &[
        ("like", 5.44, 5.76),
        ("160", 6.16, 7.12),
        ("champions", 7.12, 7.84),
        ("even", 7.92, 8.16),
    ],
    &[
        ("like", 5.44, 5.76),
        ("160", 6.16, 7.2),
        ("champions,", 7.2, 7.84),
        ("even", 8.0, 8.24),
        ("if", 8.24, 8.48),
    ],
];

#[rstest::rstest]
#[case::word_times_drift(WORD_TIMES_DRIFT, "to be the captive sweetheart, who wheedles")]
#[case::typed_number_rewritten(
    TYPED_NUMBER_REWRITTEN,
    "like a hundred and sixty champions. even if"
)]
fn a_disagreement_never_stops_the_speech_after_it(
    #[case] readings: &[&[SpokenWord]],
    #[case] said: &str,
) {
    let mut agreement = delivering_later_speech(Agreement::default());
    assert_eq!(typed(&mut agreement, readings), said);
    assert!(agreement.check_resolved().is_ok());
}

#[rstest::rstest]
#[case::before_a_new_word(&["please", "do"], &["nine", "send"], "now", &["send", "it", "to", "them"])]
#[case::before_a_waiting_word(&["please", "do"], &["nine", "send"], "send", &["send", "it", "to", "them"])]
#[case::repeated_digit(&["code", "two"], &["one", "one"], "nine", &["one", "please", "confirm"])]
fn text_without_a_number_once_heard_never_counts_as_complete(
    #[case] out: &[&'static str],
    #[case] waiting: &[&'static str],
    #[case] contradiction: &'static str,
    #[case] later: &[&'static str],
) {
    let at = 0.2 * out.len() as f32;
    let reading = |words: &[&'static str], from: f32| {
        [spoken_from(0., out), spoken_from(from, words)].concat()
    };
    let mut agreement = delivering_later_speech(before_revision(
        &spoken_from(0., out),
        &reading(waiting, at),
    ));
    let mut readings = vec![reading(&[contradiction], at)];
    readings.extend((1..=later.len()).map(|heard| reading(&later[..heard], at + 0.2)));
    let readings: Vec<_> = readings.iter().map(Vec::as_slice).collect();

    let typed = typed(&mut agreement, &readings);

    assert_eq!(typed, later.join(" "));
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn a_number_heard_again_after_later_words_went_out_stays_in_doubt() {
    let before = spoken_from(0., &["please", "do", "nine", "share"]);
    let mut agreement = delivering_later_speech(before_revision(&before[..2], &before));
    let against = [&before[..2], &[("send", 0.4, 0.6)]].concat();
    let later = spoken_from(0.6, &["send", "it", "today"]);
    let without = [&before[..2], &later].concat();
    let with = [&before[..3], &later].concat();

    let typed = typed(
        &mut agreement,
        &[&against, &without, &without, &with, &with, &with],
    );

    assert!(!typed.contains("nine"), "{typed:?}");
    assert!(agreement.check_resolved().is_err());
}

#[rstest::rstest]
#[case::hyphenated("follow", "up", "follow-up", "up", false)]
#[case::code("NURS.", "wan", "NURS-1", "-1", false)]
#[case::other_symbol("log", "out", "log:in", ":in", false)]
#[case::percent("4", "5", "4-5%", "-5%", false)]
#[case::option("dry", "run", "--dry-run", "-run", false)]
#[case::said_as_words("ten", "gas", "10x", "x", false)]
#[case::digits_after_a_said_one("four", "five", "415-555-0101.", "15-555-0101.", false)]
#[case::other_number("two", "five", "415-555-0101.", "", true)]
fn a_join_types_what_follows_the_typed_words_once(
    #[case] last: &'static str,
    #[case] waiting: &'static str,
    #[case] joined: &'static str,
    #[case] rest: &str,
    #[case] in_doubt: bool,
) {
    let out = [("please", 0.0, 0.3), (last, 0.3, 0.6)];
    let before = [&out[..], &[(waiting, 0.6, 0.8)]].concat();
    let mut agreement = delivering_later_speech(before_revision(&out, &before));
    let readings: Vec<_> = (0..=4)
        .map(|said| {
            let later = spoken_from(1.5, &["with", "them", "on", "Friday"][..said]);
            [&[out[0], (joined, 0.3, 1.4)], &later[..]].concat()
        })
        .collect();
    let readings: Vec<_> = readings.iter().map(Vec::as_slice).collect();

    assert_eq!(
        typed(&mut agreement, &readings),
        format!("{rest} with them on Friday").trim_start()
    );
    assert_eq!(agreement.check_resolved().is_err(), in_doubt);
}

#[test]
fn an_opening_missed_by_every_later_decode_cannot_hold_back_new_speech() {
    let said = [
        "do", "nine", "ever", "send", "it", "to", "them", "again", "please", "Ana",
    ];
    let whole = spoken_from(0., &said);
    let mut agreement = delivering_later_speech(Agreement::default());
    agreement.agree(spoken_at(&whole[..7]), None);
    let mut typed = Vec::new();
    for heard in [8, 9, 9, 10, 10] {
        typed.extend(text_of(
            agreement.agree(spoken_at(&whole[3..heard]), None).0,
        ));
    }
    assert!(
        typed
            .join(" ")
            .ends_with("send it to them again please Ana"),
        "{typed:?}"
    );
    assert!(typed[0].starts_with("do nine ever") || agreement.check_resolved().is_err());
}

#[rstest::rstest]
#[case::number("678", ["six", "eight"], 1)]
#[case::number_repeated("678", ["six", "eight"], 3)]
#[case::name("ABC", ["A", "C"], 1)]
#[case::name_repeated("ABC", ["A", "C"], 3)]
fn readings_of_part_of_a_spelling_leave_it_in_doubt(
    #[case] whole: &'static str,
    #[case] parts: [&'static str; 2],
    #[case] times: usize,
) {
    let enter = ("enter", 0., 0.2);
    let before = [enter, (whole, 0.2, 0.8), ("then", 0.8, 1.)];
    let mut agreement = delivering_later_speech(before_revision(&[enter], &before));
    let part = [enter, (parts[0], 0.2, 0.4), (parts[1], 0.6, 0.8), before[2]];

    let typed = typed(&mut agreement, &vec![&part[..]; times]);

    assert!(typed.ends_with("then"), "{typed:?}");
    assert!(typed.contains(whole) || agreement.check_resolved().is_err());
}

#[test]
fn an_ignored_decode_cannot_bring_a_lost_number_back() {
    let out = spoken_from(0., &["please", "do"]);
    let reading = |later: &[SpokenWord]| [&out[..], later].concat();
    let mut agreement = delivering_later_speech(before_revision(
        &out,
        &reading(&spoken_from(0.4, &["nine", "share"])),
    ));
    let without = reading(&spoken_from(0.7, &["send", "it", "today"]));

    let typed = typed(
        &mut agreement,
        &[
            &reading(&[("now", 0.4, 0.6)]),
            &without,
            &without,
            &reading(&[("nine", 0.4, 0.6)]),
        ],
    );

    assert_eq!(typed, "send it today");
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn a_digit_passed_over_in_a_join_stays_in_doubt() {
    let out = [("code", 0., 0.2), ("for", 0.2, 0.4)];
    let now = ("now", 0.8, 1.);
    let mut agreement = delivering_later_speech(before_revision(&out, &out));
    let joined = [out[0], ("49%", 0.2, 0.8), now];
    let split = [out[0], out[1], ("nine", 0.4, 0.8), now];

    let typed = typed(&mut agreement, &[&joined, &joined, &split, &split]);

    assert_eq!(typed, "now");
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn a_corrected_join_releases_what_waited_though_its_times_drift() {
    let out = [("code", 0., 0.2), ("four", 0.2, 0.4)];
    let mut agreement = before_revision(&out, &out);
    agreement.agree(spoken_at(&[out[0], ("49%", 0.2, 1.2)]), None);
    assert!(agreement.check_resolved().is_err());
    let corrected = [
        out[0],
        ("four", 0.2, 0.65),
        ("nine", 0.65, 1.2),
        ("now", 1.2, 1.5),
    ];

    assert_eq!(typed(&mut agreement, &[&corrected, &corrected]), "nine now");
    assert!(agreement.check_resolved().is_ok());
}

#[test]
fn a_reading_without_times_cannot_release_what_a_doubt_holds() {
    let out = [("code", 0., 0.2), ("four", 0.2, 0.4)];
    let before = [out[0], out[1], ("five", 0.4, 1.2)];
    let mut agreement = before_revision(&out, &before);
    agreement.agree(spoken_at(&[out[0], ("49%", 0.2, 1.6)]), None);
    let untimed = heard(&["code", "four", "five", "now"]);

    assert!(confirmed(&mut agreement, untimed).is_none());
    assert!(agreement.take_tail(None).is_none());
    assert!(agreement.check_resolved().is_err());
}

#[rstest::rstest]
#[case::same_times(0.4)]
#[case::the_word_before_ends_late(0.42)]
fn a_number_heard_again_before_later_words_went_out_settles_the_doubt(#[case] book_ends: f32) {
    let before = spoken_from(0., &["please", "book", "nine", "morning"]);
    let mut agreement = delivering_later_speech(before_revision(&before[..1], &before));
    let other = [
        before[0],
        ("book", 0.2, book_ends),
        ("five", book_ends, 0.6),
    ];
    agreement.agree(spoken_at(&other), None);
    assert!(agreement.check_resolved().is_err());

    assert_eq!(typed(&mut agreement, &[&before, &before]), "nine morning");
    assert!(agreement.check_resolved().is_ok());
}

/// `whole` agreed and held as an open number, then other readings.
fn after_an_agreed_amount(
    mut agreement: Agreement,
    whole: &str,
    amounts: &[&str],
) -> (String, bool) {
    let mut typed = Vec::new();
    for amount in [&[whole, whole], amounts].concat() {
        let words: Vec<_> = amount.split(' ').collect();
        let long = 0.8 / words.len() as f32;
        let mut reading = vec![("rated", 0., 0.2), ("at", 0.2, 0.4)];
        reading.extend(words.iter().zip(0..).map(|(&word, at)| {
            let start = 0.4 + long * at as f32;
            (word, start, start + long)
        }));
        let decoded = Decoded::new(spoken_at(&reading), None);
        let (segment, _) =
            agreement.agree_in(decoded, DecodeWindow::Stride, |_| false, |_, _| None);
        typed.extend(text_of(segment));
    }
    typed.extend(text_of(agreement.take_tail(None)));
    let typed = typed.join(" ").replacen("rated at ", "", 1);
    (typed, agreement.check_resolved().is_ok())
}

#[rstest::rstest]
#[case::cut_short("200 thousand", &["200", "200"], "200 thousand", false)]
#[case::other_amount("200 thousand", &["250", "250"], "250", true)]
#[case::other_amount_then_scale_dropped("200 thousand", &["250", "250", "200"], "200", true)]
#[case::grouped_scale_dropped("200,000", &["200", "200"], "200", true)]
#[case::scale_dropped_in_words("200000", &["two hundred", "two hundred"], "two hundred", true)]
#[case::point_dropped("2.5", &["25ms", "25ms"], "25ms", true)]
#[case::digit_dropped_before_a_unit("25", &["2ms", "2ms"], "2ms", true)]
#[case::digit_changed("491", &["451", "451"], "451", false)]
fn an_agreed_amount_that_lost_a_part_is_in_doubt(
    #[case] whole: &str,
    #[case] amounts: &[&str],
    #[case] goes_out: &str,
    #[case] in_doubt: bool,
) {
    assert_eq!(
        after_an_agreed_amount(Agreement::default(), whole, amounts),
        (whole.to_owned(), true)
    );

    let continuing = delivering_later_speech(Agreement::default());
    assert_eq!(
        after_an_agreed_amount(continuing, whole, amounts),
        (goes_out.to_owned(), !in_doubt)
    );
}

#[test]
fn a_number_still_being_spoken_can_grow_past_what_was_agreed() {
    let continuing = delivering_later_speech(Agreement::default());
    let whole = "630-555-0124";
    assert_eq!(
        after_an_agreed_amount(continuing, "630553.", &[whole, whole]),
        (whole.to_owned(), true)
    );
}

#[test]
fn hearing_only_the_typed_part_of_a_join_again_settles_nothing() {
    let out = [("code", 0., 0.2), ("for", 0.2, 0.4)];
    let now = ("now", 0.8, 1.);
    let joined = [out[0], ("49%", 0.2, 0.8), now];
    let without = [out[0], out[1], now];
    let split = [out[0], out[1], ("nine", 0.4, 0.8), now];
    for readings in [
        &[&joined[..], &without][..],
        &[&joined, &without, &split, &split],
        &[&joined, &out],
    ] {
        let mut agreement = delivering_later_speech(before_revision(&out, &out));
        assert_eq!(typed(&mut agreement, readings), "now");
        assert!(agreement.check_resolved().is_err(), "{readings:?}");
    }
}

#[test]
fn words_restored_from_an_earlier_decode_settle_nothing() {
    let before = spoken_from(
        0.,
        &["nine", "send", "it", "to", "them", "over", "email", "today"],
    );
    let mut replaced = before[..7].to_vec();
    replaced[0].0 = "please";
    let mut agreement = delivering_later_speech(Agreement::default());

    let typed = typed(&mut agreement, &[&before, &replaced, &replaced[3..]]);

    assert_eq!(typed, "please send it to them over email");
    assert!(agreement.check_resolved().is_err());
}

#[rstest::rstest]
#[case::name("ABC", ["A", "C"])]
#[case::number("678", ["six", "eight"])]
fn another_change_in_the_decode_cannot_hide_a_partial_spelling(
    #[case] whole: &'static str,
    #[case] parts: [&'static str; 2],
) {
    let then = ("then", 0.8, 1.);
    let before = [("pin", 0., 0.2), (whole, 0.2, 0.8), then];
    let part = [
        ("code", 0., 0.2),
        (parts[0], 0.2, 0.4),
        (parts[1], 0.6, 0.8),
        then,
    ];
    let mut agreement = delivering_later_speech(Agreement::default());

    typed(&mut agreement, &[&before, &part, &part]);

    assert!(agreement.check_resolved().is_err());
}

#[test]
fn the_same_spelling_beside_a_lost_one_does_not_stand_in_for_it() {
    let enter = ("enter", 0., 0.2);
    let rest = [("ABC", 0.8, 1.4), ("then", 1.4, 1.6)];
    let before = [&[enter, ("ABC", 0.2, 0.8)][..], &rest].concat();
    let part = [&[enter, ("A", 0.2, 0.4), ("C", 0.6, 0.8)][..], &rest].concat();
    let mut agreement = delivering_later_speech(before_revision(&[enter], &before));

    let mut drifted = part.clone();
    drifted[2].2 = 0.72;
    drifted[3].1 = 0.72;

    typed(&mut agreement, &[&part, &part, &part, &drifted]);

    assert!(agreement.check_resolved().is_err());
}

#[test]
fn typed_letters_heard_one_by_one_settle_their_join() {
    let out = [("code", 0., 0.2), ("A", 0.2, 0.4)];
    let now = ("now", 0.6, 0.8);
    let joined = [out[0], ("AB", 0.2, 0.6), now];
    let split = [out[0], out[1], ("B", 0.4, 0.6), now];
    let mut agreement = delivering_later_speech(before_revision(&out, &out));

    assert_eq!(
        typed(&mut agreement, &[&joined, &joined, &split, &split]),
        "B now"
    );
    assert!(agreement.check_resolved().is_ok());
}

#[test]
fn a_doubt_carried_past_a_cut_still_gets_a_closing_decode() {
    let out = [("code", 0., 0.2), ("four", 0.2, 0.4)];
    let mut agreement = delivering_later_speech(before_revision(&out, &out));
    agreement.agree(spoken_at(&[out[0], ("49%", 0.2, 0.9)]), None);
    let mut state = AgreementState::new(cadence(5_000), ON_LEAD_IN);
    state.buffer.agreement = agreement.next_buffer(6_400, 0);
    state.decoded_end = 14_400;
    let mut recording = recorded(&vec![8_192; 14_400]);
    let mut decodes = 0;
    let pull = Pull {
        previews: false,
        horizon: Horizon::Unbounded,
    };
    let step = state.next_within(
        &mut recording,
        &mut Ordinals::default(),
        &CancelToken::never(),
        pull,
        |_| {
            decodes += 1;
            Ok(Hypothesis::new(""))
        },
    );
    assert!(step.is_err());
    assert_eq!(decodes, 1);
}

#[test]
fn hearing_another_opening_word_again_does_not_settle_a_missed_number() {
    let words = [
        "please", "do", "nine", "ever", "send", "it", "to", "them", "by", "email", "today",
    ];
    let times = [
        0., 0.16, 0.24, 0.4, 0.56, 0.8, 0.88, 0.96, 1.12, 1.28, 1.6, 1.92,
    ];
    let whole: Vec<_> = (0..words.len())
        .map(|at| (words[at], times[at], times[at + 1]))
        .collect();
    let recovered = [&whole[..1], &whole[4..]].concat();
    let mut agreement = delivering_later_speech(Agreement::default());

    let typed = typed(
        &mut agreement,
        &[
            &whole[..8],
            &whole[4..9],
            &whole[4..10],
            &whole[4..],
            &recovered,
        ],
    );

    assert!(
        typed.ends_with("send it to them by email today"),
        "{typed:?}"
    );
    assert!(typed.contains("do nine ever") || agreement.check_resolved().is_err());
}

#[test]
fn a_shorter_reading_does_not_shrink_what_is_in_doubt() {
    let out = [("code", 0., 0.2), ("four", 0.2, 0.4)];
    let mut agreement = delivering_later_speech(before_revision(&out, &out));
    let split = [out[0], out[1], ("nine", 0.4, 0.64), ("now", 1., 1.2)];

    let typed = typed(
        &mut agreement,
        &[
            &[out[0], ("491", 0.2, 1.)],
            &[out[0], ("49", 0.2, 0.64)],
            &split,
            &split,
        ],
    );

    assert_eq!(typed, "nine now");
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn a_longer_reading_does_not_hide_a_digit_missing_from_a_shorter_one() {
    let out = [("code", 0., 0.2), ("four", 0.2, 0.4)];
    let mut agreement = delivering_later_speech(before_revision(&out, &out));
    let split = [out[0], out[1], ("one", 0.64, 1.), ("now", 1., 1.2)];

    let typed = typed(
        &mut agreement,
        &[
            &[out[0], ("49", 0.2, 0.64)],
            &[out[0], ("491", 0.2, 1.)],
            &split,
            &split,
            &split,
        ],
    );

    assert_eq!(typed, "one now");
    assert!(agreement.check_resolved().is_err());
}

#[rstest::rstest]
#[case::whole_ending(&[("NURS-1", 0.24, 0.88)], &[NURS], 0.88)]
#[case::part_of_the_ending(&[("NURS-12", 0.24, 1.2)], &[NURS, ("1", 0.64, 0.88)], 1.2)]
#[case::short_ending(&[("NURS-1", 0.24, 0.72)], &[NURS], 0.72)]
#[case::shorter_join(&[("NURS-12", 0.24, 1.2)], &[("NURS-1", 0.24, 0.96)], 1.2)]
#[case::other_spelling(&[("NURS-1", 0.24, 0.72), ("NRS-1", 0.24, 0.72)], &[NURS], 0.72)]
fn a_code_ending_that_never_went_out_stays_in_doubt(
    #[case] joined: &[SpokenWord],
    #[case] later: &[SpokenWord],
    #[case] now_starts: f32,
) {
    let out = [("use", 0., 0.24), NURS];
    let later = [&out[..1], later, &[("now", now_starts, now_starts + 0.24)]].concat();
    let joined: Vec<_> = joined.iter().map(|&word| [out[0], word]).collect();
    for times in 2..=4 {
        let mut agreement = delivering_later_speech(before_revision(&out, &out));
        let mut readings: Vec<_> = joined.iter().map(<[_; 2]>::as_slice).collect();
        readings.extend(vec![&later[..]; times]);

        let typed = typed(&mut agreement, &readings);

        assert!(typed.ends_with("now"), "{typed:?}");
        assert!(agreement.check_resolved().is_err(), "{typed:?}");
    }
}

const NURS: SpokenWord = ("NURS", 0.24, 0.64);

#[test]
fn an_older_ending_typed_over_a_code_leaves_it_in_doubt() {
    let out = [("use", 0., 0.24), NURS];
    let older = [
        ("A", 0.64, 0.96),
        ("dash", 0.96, 1.28),
        ("five", 1.28, 1.6),
        ("A", 1.6, 1.92),
    ];
    let before = [&out[..], &older].concat();
    let mut agreement = delivering_later_speech(before_revision(&out, &before));

    let typed = typed(&mut agreement, &[&[out[0], ("NURS-A-58", 0.24, 1.92)]]);

    assert!(
        typed.ends_with('8') || agreement.check_resolved().is_err(),
        "{typed:?}"
    );
}

#[rstest::rstest]
#[case::same_times(("go", 0.56, 0.88))]
#[case::the_next_word_stretches_over_it(("go", 0.4, 0.88))]
#[case::one_word_over_both(("know", 0.4, 0.88))]
fn correcting_one_word_does_not_excuse_a_number_left_out(#[case] go: SpokenWord) {
    let i = ("I", 0., 0.16);
    let first = [
        i,
        ("should", 0.16, 0.4),
        ("nine", 0.4, 0.56),
        ("go", 0.56, 0.88),
    ];
    let second = [i, ("would", 0.16, 0.4), go];
    let closing = [i, ("should", 0.16, 0.4), ("go", 0.56, 0.8)];
    let mut agreement = delivering_later_speech(before_revision(&[i], &first));

    let typed = typed(&mut agreement, &[&second, &closing]);

    assert!(
        typed.contains("nine") || agreement.check_resolved().is_err(),
        "{typed:?}"
    );
}

#[test]
fn a_letter_passed_over_stays_in_doubt_when_heard_again() {
    let out = [("code", 0., 0.2), ("A", 0.2, 0.4)];
    let now = ("now", 0.6, 0.8);
    let joined = [out[0], ("AB", 0.2, 0.6), now];
    let first = [out[0], out[1], now];
    let both = [out[0], out[1], ("B", 0.4, 0.6), now];
    let mut agreement = delivering_later_speech(before_revision(&out, &out));

    let typed = typed(
        &mut agreement,
        &[&joined, &first, &first, &first, &both, &both],
    );

    assert_eq!(typed, "now");
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn every_partial_spelling_in_a_decode_stays_in_doubt() {
    let (enter, then, now) = (("enter", 0., 0.2), ("then", 0.8, 1.), ("now", 1.6, 1.8));
    let before = [enter, ("ABC", 0.2, 0.8), then, ("DEF", 1., 1.6), now];
    let (a, c) = (("A", 0.2, 0.4), ("C", 0.6, 0.8));
    let (d, f) = (("D", 1., 1.2), ("F", 1.4, 1.6));
    let part = [enter, a, c, then, d, f, now];
    let restored = [enter, a, ("B", 0.4, 0.6), c, then, d, f, now];
    let mut agreement = delivering_later_speech(before_revision(&[enter], &before));

    typed(&mut agreement, &[&part, &part, &restored, &restored]);

    assert!(agreement.check_resolved().is_err());
}

#[test]
fn a_domain_typed_in_two_pieces_does_not_swallow_the_next_word() {
    let out = [("at", 0., 0.2), ("diverse", 0.2, 0.6)];
    let joined = ("diverseemail.example.com.", 0.2, 1.4);
    let short: Vec<_> = [&out[..1], &[joined]].concat();
    let long: Vec<_> = [&short[..], &spoken_from(1.5, &["once", "you", "confirm"])].concat();
    let mut agreement = delivering_later_speech(before_revision(&out, &out));

    assert_eq!(
        typed(&mut agreement, &[&short, &short, &long, &long]),
        "email.example.com. once you confirm"
    );
    assert!(agreement.check_resolved().is_ok());
}

#[test]
fn a_code_typed_in_pieces_around_its_reading_leaves_nothing_out() {
    let out = [
        ("ticket", 0., 0.2),
        ("nine", 0.2, 0.44),
        ("zero", 0.44, 0.6),
        ("four", 0.6, 0.8),
    ];
    let two = ("two", 0.8, 1.);
    let mut agreement =
        delivering_later_speech(before_revision(&out, &[&out[..], &[two]].concat()));

    typed(&mut agreement, &[&[out[0], out[1], ("9042.", 0.4, 1.)]]);

    assert!(agreement.check_resolved().is_ok());
}

#[test]
fn a_number_beside_a_lost_one_does_not_make_up_for_it() {
    let before = [
        ("room", 0., 0.2),
        ("12", 0.2, 0.4),
        ("678", 0.4, 0.8),
        ("today", 0.8, 1.2),
    ];
    let mut agreement = delivering_later_speech(before_revision(&before[..2], &before));
    let parts = [("six", 0.4, 0.5), ("eight", 0.5, 0.6), ("today", 0.6, 1.2)];
    let part = [&before[..2], &parts].concat();

    let typed = typed(&mut agreement, &[&part, &part, &part]);

    assert!(typed.ends_with("today"), "{typed:?}");
    assert!(typed.contains("678") || agreement.check_resolved().is_err());
}

#[test]
fn a_code_spelled_out_after_it_was_typed_is_not_typed_again() {
    let out = [("use", 0., 0.2), ("RX", 0.2, 0.6)];
    let joined = [out[0], ("RX-4390-B", 0.2, 2.)];
    let spoken = [
        out[0],
        out[1],
        ("dash", 0.6, 0.8),
        ("4390", 0.8, 1.4),
        ("dash", 1.4, 1.6),
        ("B", 1.6, 2.),
        ("now", 2., 2.2),
    ];
    let mut agreement = delivering_later_speech(before_revision(&out, &out));

    assert_eq!(
        typed(&mut agreement, &[&joined, &joined, &spoken, &spoken]),
        "-4390-B now"
    );
    assert!(agreement.check_resolved().is_ok());
}

#[test]
fn a_number_split_after_a_said_digit_does_not_swallow_the_next_word() {
    let out = [("gate", 0., 0.2), ("four", 0.2, 0.4)];
    let short = [out[0], ("49B", 0.2, 1.)];
    let long = [short[0], short[1], ("now", 1., 1.2)];
    let mut agreement = delivering_later_speech(before_revision(&out, &out));

    assert_eq!(
        typed(&mut agreement, &[&short, &short, &long, &long]),
        "9B now"
    );
}

#[test]
fn a_number_near_a_lost_code_does_not_make_up_for_it() {
    let (enter, number) = (("enter", 0., 0.2), ("123", 0.8, 1.4));
    let before = [enter, ("ABC", 0.2, 0.8), number];
    let part = [enter, ("A", 0.2, 0.4), ("C", 0.6, 0.8), number];
    let mut agreement = delivering_later_speech(before_revision(&[enter], &before));

    typed(&mut agreement, &[&part, &part, &part]);

    assert!(agreement.check_resolved().is_err());
}

#[test]
fn one_short_word_over_a_word_and_a_number_leaves_the_number_out() {
    let i = ("I", 0., 0.16);
    let first = [
        i,
        ("should", 0.16, 0.4),
        ("nine", 0.4, 0.56),
        ("go", 0.56, 0.88),
    ];
    let closing = [i, ("would", 0.16, 0.4), ("know", 0.4, 0.8)];
    let mut agreement = delivering_later_speech(before_revision(&[i], &first));

    typed(&mut agreement, &[&closing]);

    assert!(agreement.check_resolved().is_err());
}

#[test]
fn a_typed_ending_that_covers_too_little_keeps_holding_speech_back() {
    let out = [("use", 0., 0.24), NURS];
    let mut agreement = before_revision(&out, &out);
    let split = [out[0], out[1], ("1", 0.64, 0.8)];

    typed(&mut agreement, &[&[out[0], ("NURS-1", 0.24, 1.2)], &split]);

    assert!(agreement.check_resolved().is_err());
}

// Parakeet readings of real speech, heard again after a pause cut the buffer.
#[rstest::rstest]
#[case::code(
    ("-4390-B.", 7.368, 10.328),
    10.688,
    &[
        ("dash", 7.64, 7.96),
        ("four", 8.12, 8.44),
        ("three", 8.6, 8.92),
        ("nine", 9.0, 9.4),
        ("zero", 9.4, 9.72),
        ("dash", 9.8, 10.12),
        ("B.", 10.28, 10.6),
        ("On", 10.76, 10.92),
        ("that", 10.92, 11.08),
    ],
    "On that"
)]
#[case::end_of_a_phone_number(
    ("707-55-0134.", 28.712, 34.232),
    34.464,
    &[
        ("five", 31.496, 31.736),
        ("dash", 31.896, 32.376),
        ("zero", 32.536, 33.016),
        ("one", 33.016, 33.256),
        ("three", 33.416, 33.656),
        ("four", 33.896, 34.456),
        ("then", 34.696, 34.856),
    ],
    "then"
)]
#[case::phone_number_from_the_middle(
    ("425-555-0137.", 24.816, 29.376),
    29.664,
    &[
        ("five", 26.984, 27.224),
        ("five", 27.224, 27.384),
        ("dash", 27.464, 27.784),
        ("zero", 27.944, 28.344),
        ("one", 28.344, 28.504),
        ("three", 28.664, 28.904),
        ("seven", 28.984, 29.544),
        ("then", 29.864, 30.024),
    ],
    "then"
)]
#[case::its_end_as_one_number(
    ("6235550141.", 17.352, 22.392),
    22.656,
    &[("550141.", 19.928, 22.408), ("Ask", 23.608, 24.088), ("for", 24.088, 24.408)],
    "Ask for"
)]
#[case::last_digit(
    ("-0426.", 12.576, 14.976),
    15.36,
    &[("six", 14.888, 15.368), ("eight", 15.368, 15.608), ("eight", 15.688, 15.848)],
    "eight eight"
)]
#[case::end_of_a_spelled_name(
    ("-I-Y-A-N-O-L.", 36.056, 41.592),
    42.24,
    &[
        ("A", 39.048, 39.288),
        ("N", 39.768, 40.008),
        ("O", 40.728, 40.968),
        ("L", 41.608, 41.848),
        ("L.", 42.408, 42.648),
    ],
    "L."
)]
fn a_code_heard_again_in_pieces_is_not_typed_again(
    #[case] code: SpokenWord,
    #[case] cut: f32,
    #[case] reading: &[SpokenWord],
    #[case] rest: &str,
) {
    let samples = |seconds: f32| (seconds * 16_000.).round() as u64;
    let out = [("number", code.1 - 0.4, code.1), code];
    let from = samples(reading[0].1 - 0.1);
    let mut agreement =
        delivering_later_speech(before_revision(&out, &out)).next_buffer(samples(cut), from);
    let window = LookbackWindow {
        from,
        pause_end: None,
    };

    let own = agreement.split_lookback(Decoded::new(spoken_at(reading), None), window, false);

    let own = own.unwrap_or_else(|_| panic!("every word is timed"));
    assert_eq!(segment_of(own.words()).unwrap().as_str(), rest);
}

#[test]
fn a_word_split_in_two_after_it_was_typed_is_not_typed_again() {
    let first = [
        ("checkout", 0.136, 0.696),
        ("timeouts", 0.856, 1.336),
        ("only", 1.336, 1.576),
    ];
    let later = [
        ("Check", 0.184, 0.504),
        ("out", 0.664, 0.744),
        ("timeouts", 0.904, 1.384),
        ("only", 1.384, 1.544),
        ("showed", 1.544, 1.864),
    ];
    let mut agreement = delivering_later_speech(before_revision(&first[..1], &first));

    assert_eq!(
        typed(&mut agreement, &[&later, &later]),
        "timeouts only showed"
    );
}

/// Everything typed once the buffer is cut at `cut`, with `code` typed last, by
/// the end of a stream that hears `readings`.
fn typed_after_a_cut(code: SpokenWord, cut: f32, readings: &[&[SpokenWord]]) -> String {
    let samples = |seconds: f32| (seconds * 16_000.).round() as u64;
    let out = [("number", code.1 - 0.4, code.1), code];
    let from = samples(readings[0][0].1 - 0.1);
    let mut agreement =
        delivering_later_speech(before_revision(&out, &out)).next_buffer(samples(cut), from);
    let mut typed = Vec::new();
    for reading in readings {
        let window = LookbackWindow {
            from,
            pause_end: None,
        };
        let own = agreement
            .split_lookback(Decoded::new(spoken_at(reading), None), window, false)
            .unwrap_or_else(|_| panic!("every word is timed"));
        typed.extend(text_of(agreement.agree_decoded(own, None).0));
        if agreement.lookback_from().is_none() {
            break;
        }
    }
    typed.extend(text_of(agreement.take_tail(None)));
    typed.join(" ")
}

#[test]
fn a_code_stays_typed_once_through_every_lookback_decode() {
    let pieces = [
        ("five", 26.984, 27.224),
        ("five", 27.224, 27.384),
        ("dash", 27.464, 27.784),
        ("zero", 27.944, 28.344),
        ("one", 28.344, 28.504),
        ("three", 28.664, 28.904),
        ("seven", 28.984, 29.544),
    ];
    let first = [&pieces[..], &[("then", 29.864, 30.024)]].concat();
    let second = [
        &pieces[..],
        &[
            ("then", 30.024, 30.184),
            ("enter", 30.344, 30.744),
            ("x", 30.744, 30.904),
        ],
    ]
    .concat();
    assert_eq!(
        typed_after_a_cut(
            ("425-555-0137.", 24.816, 29.376),
            29.664,
            &[&first, &second]
        ),
        "then enter x"
    );
}

#[test]
fn a_joined_word_that_goes_on_past_the_cut_is_kept() {
    let reading = [
        ("O", 40.728, 40.968),
        ("L-L.", 41.608, 42.648),
        ("which", 43.768, 44.088),
    ];
    let typed = typed_after_a_cut(
        ("-I-Y-A-N-O-L.", 36.056, 41.592),
        42.24,
        &[&reading, &reading],
    );
    assert_eq!(typed, "L-L. which");
}

#[test]
fn a_word_repeated_right_after_a_joined_one_is_typed() {
    let out = [("we", 0., 0.2), ("cannot", 0.2, 0.6)];
    let later = [
        out[0],
        ("can", 0.2, 0.6),
        ("not", 0.68, 0.9),
        ("go", 0.9, 1.1),
    ];
    let mut agreement = delivering_later_speech(before_revision(&out, &out));

    assert_eq!(typed(&mut agreement, &[&later, &later]), "not go");
}

#[test]
fn a_number_timed_just_past_its_typed_first_digit_types_the_rest() {
    let first = [
        ("hit", 0.288, 0.528),
        ("4,", 0.608, 0.848),
        ("2.", 1.008, 1.168),
    ];
    let second = [("hit", 0.368, 0.608), ("422.", 0.768, 1.568)];
    let third = [("hit", 0.448, 0.688), ("422.", 0.928, 1.888)];
    let fourth = [("hit", 0.448, 0.688), ("422.", 0.928, 2.048)];
    let mut agreement = delivering_later_speech(before_revision(&first[..2], &first));

    assert_eq!(typed(&mut agreement, &[&second, &third, &fourth]), "22.");
    assert!(agreement.check_resolved().is_ok());
}

#[test]
fn a_number_heard_again_that_says_more_than_was_typed_is_kept() {
    let reading = [("422.", 27.848, 28.888), ("My", 29.576, 29.816)];

    assert_eq!(
        typed_after_a_cut(("4,", 27.608, 27.848), 29.3, &[&reading, &reading]),
        "422. My"
    );
}

#[rstest::rstest]
#[case::last_digit_past_a_stale_end(
    ("-0426.", 12.576, 14.736),
    15.36,
    &[("six", 14.888, 15.368), ("eight", 15.368, 15.608), ("eight", 15.688, 15.848)],
    "eight eight"
)]
#[case::cut_inside_the_code(
    ("HD-WIFI-4410.", 30.424, 36.984),
    35.008,
    &[
        ("W", 31.944, 32.264),
        ("IFI", 32.744, 33.864),
        ("dash", 34.184, 34.584),
        ("four", 35.224, 35.784),
        ("four", 35.784, 36.424),
        ("one", 36.424, 36.664),
        ("zero", 36.904, 37.384),
        ("for", 37.8, 38.0),
    ],
    "for"
)]
#[case::the_same_digit_said_again(
    ("1555.", 13.4, 14.98),
    15.3,
    &[
        ("five", 14.32, 14.64),
        ("five", 14.64, 14.98),
        ("five", 15.6, 15.84),
        ("and", 15.84, 16.08),
    ],
    "five and"
)]
#[case::the_same_digit_right_after_a_cut_inside_the_code(
    ("1555.", 13.4, 14.98),
    14.5,
    &[
        ("five", 14.32, 14.64),
        ("five", 14.64, 14.98),
        ("five", 15.02, 15.3),
        ("and", 15.3, 15.6),
    ],
    "five and"
)]
#[case::last_digit_timed_just_past_the_code(
    ("203.0.113.", 11.232, 16.512),
    14.816,
    &[
        ("dot", 14.376, 14.696),
        ("one", 15.096, 15.336),
        ("one", 15.816, 16.056),
        ("three", 16.536, 17.016),
        ("then", 17.736, 18.0),
    ],
    "then"
)]
#[case::a_new_digit_after_the_code(
    ("HD-WIFI-4410.", 30.424, 36.984),
    35.008,
    &[
        ("four", 35.784, 36.424),
        ("one", 36.424, 36.664),
        ("zero", 36.704, 36.984),
        ("zero", 37.0, 37.384),
        ("for", 37.8, 38.0),
    ],
    "zero for"
)]
fn a_run_that_spells_the_end_of_a_code_is_not_typed_again(
    #[case] code: SpokenWord,
    #[case] cut: f32,
    #[case] reading: &[SpokenWord],
    #[case] rest: &str,
) {
    assert_eq!(typed_after_a_cut(code, cut, &[reading, reading]), rest);
}

#[rstest::rstest]
#[case::a_word("not")]
#[case::a_short_one("I")]
fn an_ordinary_word_later_readings_drop_raises_no_doubt_while_typing_goes_on(
    #[case] dropped: &'static str,
    #[values(true, false)] types_on: bool,
) {
    let before = spoken_from(0., &["please", "do", dropped, "send"]);
    let mut agreement = before_revision(&before[..2], &before);
    if types_on {
        agreement = delivering_later_speech(agreement);
    }
    let against = [&before[..2], &[("now", 0.4, 0.6)]].concat();
    let without = [&before[..2], &spoken_from(0.6, &["send", "it", "today"])].concat();

    let typed = typed(&mut agreement, &[&against, &without, &without]);

    assert_eq!(typed, if types_on { "send it today" } else { "" });
    assert_eq!(agreement.check_resolved().is_ok(), types_on);
}

#[test]
fn a_repeated_digit_heard_earlier_while_it_waits_is_typed() {
    let reading = |starts: f32| {
        [
            ("five", 14.32, 14.64),
            ("five", 14.64, 14.98),
            ("five", starts, 15.84),
            ("and", 15.84, 16.08),
        ]
    };
    let (first, later) = (reading(15.6), reading(15.52));

    assert_eq!(
        typed_after_a_cut(("1555.", 13.4, 14.98), 15.3, &[&first, &later, &later]),
        "five and"
    );
}
