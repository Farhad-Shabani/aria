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
#[case::hyphenated("follow", "up", "follow-up", "up")]
#[case::code("NURS.", "wan", "NURS-1", "-1")]
#[case::other_symbol("log", "out", "log:in", ":in")]
#[case::percent("4", "5", "4-5%", "-5%")]
#[case::option("dry", "run", "--dry-run", "-run")]
#[case::said_as_words("ten", "gas", "10x", "x")]
#[case::digits_after_a_said_one("four", "five", "415-555-0101.", "15-555-0101.")]
#[case::other_number("two", "five", "415-555-0101.", "")]
fn a_join_types_what_follows_the_typed_words_once(
    #[case] last: &'static str,
    #[case] waiting: &'static str,
    #[case] joined: &'static str,
    #[case] rest: &str,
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
    assert!(agreement.check_resolved().is_ok());
}

#[rstest::rstest]
#[case::later_speech_goes_on(true, "do nine ever send it to them again please")]
#[case::later_speech_waits(false, "")]
fn an_opening_missed_by_later_decodes_holds_back_only_where_speech_waits(
    #[case] goes_on: bool,
    #[case] typed_live: &str,
) {
    let said = [
        "do", "nine", "ever", "send", "it", "to", "them", "again", "please", "Ana",
    ];
    let whole = spoken_from(0., &said);
    let mut agreement = Agreement::default();
    if goes_on {
        agreement = delivering_later_speech(agreement);
    }

    let [first, once, live @ ..] = [&whole[..7], &whole[3..8], &whole[3..9], &whole[3..]]
        .map(|reading| text_of(agreement.agree(spoken_at(reading), None).0).unwrap_or_default());

    assert_eq!([first, once], ["", ""], "one decode can miss an opening");
    let live = live.join(" ").trim_end().to_owned();
    assert_eq!(live, typed_live);
    let rest = text_of(agreement.take_tail(None)).unwrap();
    assert_eq!(format!("{live} {rest}").trim_start(), said.join(" "));
}

#[test]
fn a_number_split_after_a_said_digit_waits_where_later_speech_does() {
    let out = [("gate", 0., 0.2), ("four", 0.2, 0.4)];
    let joined = [out[0], ("49B", 0.2, 1.), ("now", 1., 1.2)];
    let mut agreement = before_revision(&out, &out);

    assert_eq!(typed(&mut agreement, &[&joined, &joined, &joined]), "");
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn a_reading_that_only_runs_a_little_long_is_settled_by_the_typed_words() {
    let out = [("code", 0., 0.2), ("for", 0.2, 0.4)];
    let now = ("now", 0.5, 0.7);
    let mut agreement = before_revision(&out, &out);

    let typed = typed(
        &mut agreement,
        &[
            &[out[0], ("49%", 0.2, 0.45)],
            &[out[0], out[1], now],
            &[out[0], out[1], now],
        ],
    );

    assert_eq!(typed, "now");
    assert!(agreement.check_resolved().is_ok());
}

#[test]
fn a_number_heard_without_times_does_not_settle_one_that_opened_the_stream() {
    let first = spoken_at(&[("nine", 0., 0.2)]);
    let mut agreement = Agreement::default();
    agreement.doubt.lose(&first[0], doubt::SettledBy::Spelling);

    agreement.doubt.settle(&[Word::new("nine", None)]);

    assert!(agreement.check_resolved().is_err());
}

#[test]
fn later_speech_still_goes_on_after_the_buffer_is_replaced() {
    let mut state = AgreementState::new(cadence(5_000), ON_LEAD_IN);
    state.deliver_later_speech();

    state.skip_before(8_000);

    assert!(!state.buffer.agreement.doubt.withholds());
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

#[test]
fn a_number_heard_again_settles_the_doubt() {
    let before = spoken_from(0., &["please", "book", "nine", "morning"]);
    let mut agreement = before_revision(&before[..1], &before);
    agreement.agree(spoken_at(&[before[0], before[1], ("five", 0.4, 0.6)]), None);
    assert!(agreement.check_resolved().is_err());

    assert_eq!(typed(&mut agreement, &[&before, &before]), "nine morning");
    assert!(agreement.check_resolved().is_ok());
}

/// `whole` agreed and held as an open number, then other readings.
fn after_an_agreed_amount(mut agreement: Agreement, whole: &str, amounts: &[&str]) -> String {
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
    typed.join(" ").replacen("rated at ", "", 1)
}

#[rstest::rstest]
#[case::cut_short("200 thousand", &["200", "200"], "200 thousand")]
#[case::other_amount("200 thousand", &["250", "250"], "250")]
#[case::other_amount_then_scale_dropped("200 thousand", &["250", "250", "200"], "200")]
#[case::grouped_scale_dropped("200,000", &["200", "200"], "200")]
#[case::scale_dropped_in_words("200000", &["two hundred", "two hundred"], "two hundred")]
#[case::point_dropped("2.5", &["25ms", "25ms"], "25ms")]
#[case::digit_dropped_before_a_unit("25", &["2ms", "2ms"], "2ms")]
#[case::digit_changed("491", &["451", "451"], "451")]
fn an_agreed_amount_changes_only_where_later_speech_goes_on(
    #[case] whole: &str,
    #[case] amounts: &[&str],
    #[case] goes_out: &str,
) {
    assert_eq!(
        after_an_agreed_amount(Agreement::default(), whole, amounts),
        whole
    );

    let continuing = delivering_later_speech(Agreement::default());
    assert_eq!(after_an_agreed_amount(continuing, whole, amounts), goes_out);
}

#[test]
fn a_number_still_being_spoken_can_grow_past_what_was_agreed() {
    let continuing = delivering_later_speech(Agreement::default());
    let whole = "630-555-0124";
    assert_eq!(
        after_an_agreed_amount(continuing, "630553.", &[whole, whole]),
        whole
    );
}

#[test]
fn words_restored_from_an_earlier_decode_settle_nothing() {
    let before = spoken_from(
        0.,
        &["nine", "send", "it", "to", "them", "over", "email", "today"],
    );
    let mut replaced = before[..7].to_vec();
    replaced[0].0 = "please";
    let mut agreement = Agreement::default();

    let typed = typed(&mut agreement, &[&before, &replaced, &replaced[3..]]);

    assert_eq!(typed, "");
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
    let mut agreement = Agreement::default();

    typed(&mut agreement, &[&before, &part, &part]);

    assert!(agreement.check_resolved().is_err());
}

#[test]
fn the_same_spelling_beside_a_lost_one_does_not_stand_in_for_it() {
    let enter = ("enter", 0., 0.2);
    let rest = [("ABC", 0.8, 1.4), ("then", 1.4, 1.6)];
    let before = [&[enter, ("ABC", 0.2, 0.8)][..], &rest].concat();
    let part = [&[enter, ("A", 0.2, 0.4), ("C", 0.6, 0.8)][..], &rest].concat();
    let mut agreement = before_revision(&[enter], &before);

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
    let mut agreement = before_revision(&out, &out);

    assert_eq!(
        typed(&mut agreement, &[&joined, &joined, &split, &split]),
        "B now"
    );
    assert!(agreement.check_resolved().is_ok());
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
fn a_typed_ending_that_covers_too_little_keeps_holding_speech_back() {
    let out = [("use", 0., 0.24), ("NURS", 0.24, 0.64)];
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

#[rstest::rstest]
#[case::alone(
    &[("678", 0., 0.448)],
    &[("six", 0., 0.16), ("eight", 0.288, 0.448)],
    "678"
)]
#[case::after_other_words(
    &[("it", 0., 0.16), ("is", 0.16, 0.32), ("678", 0.32, 0.88)],
    &[("it's", 0., 0.32), ("six", 0.32, 0.48), ("eight", 0.64, 0.88)],
    "it is 678"
)]
#[case::before_other_words(
    &[("678", 0., 0.64), ("now", 0.64, 0.96)],
    &[("six", 0., 0.24), ("eight", 0.4, 0.64), ("now", 0.64, 0.96)],
    "678 now"
)]
fn a_spelling_heard_in_part_as_the_utterance_ends_goes_out(
    #[case] whole: &[SpokenWord],
    #[case] in_part: &[SpokenWord],
    #[case] goes_out: &str,
) {
    let mut agreement = delivering_later_speech(Agreement::default());
    agreement.agree(spoken_at(whole), None);
    agreement.agree(spoken_at(in_part), None);

    assert_eq!(
        text_of(agreement.take_end(32_000)).as_deref(),
        Some(goes_out)
    );
}

#[test]
fn a_join_cannot_settle_an_earlier_one_with_its_own_rest() {
    let out = [("open", 0., 0.2), ("double", 0.2, 0.4)];
    let mut agreement = before_revision(&out, &out);
    let later = [out[0], ("double-dash", 0.2, 1.2), ("now", 1.2, 1.6)];

    assert_eq!(
        typed(
            &mut agreement,
            &[&[out[0], ("triple-dash", 0.2, 1.2)], &later]
        ),
        ""
    );
    assert!(agreement.check_resolved().is_err());
}

#[test]
fn an_agreed_number_heard_in_part_stays_in_doubt() {
    let mut agreement = Agreement::default();
    for reading in [
        &[("678", 0., 0.3)][..],
        &[("678", 0., 0.6)],
        &[("six", 0., 0.2), ("eight", 0.4, 0.6)],
    ] {
        let decoded = Decoded::new(spoken_at(reading), None);
        agreement.agree_in(decoded, DecodeWindow::Stride, |_| false, |_, _| None);
    }

    agreement.take_tail(None);

    assert!(agreement.check_resolved().is_err());
}

#[rstest::rstest]
#[case::the_same_word(&[("R2", 1., 1.84), ("go", 1.84, 2.04)])]
#[case::in_two_words(&[("R", 1., 1.32), ("two", 1.32, 1.72), ("go", 1.72, 2.04)])]
fn a_word_timed_inside_a_typed_code_is_kept_when_the_code_is_heard_again(
    #[case] reading: &[SpokenWord],
) {
    assert_eq!(typed_after_a_cut(("R2", 1., 2.), 1.76, &[reading]), "go");
}

#[test]
fn a_reading_left_out_at_the_end_gets_a_closing_decode() {
    let out = [("code", 0., 0.28), ("for", 0.28, 0.92)];
    let mut state = AgreementState::new(cadence(5_000), ON_LEAD_IN);
    state.buffer.agreement = delivering_later_speech(before_revision(&out, &out));
    assert!(!state.can_decode_the_end_again());

    let reading = [out[0], ("49%", 0.28, 1.48)];
    state.buffer.agreement.agree(spoken_at(&reading), None);
    assert!(state.can_decode_the_end_again());

    state.buffer.agreement = state.buffer.agreement.next_buffer(10_240, 0);
    assert!(state.can_decode_the_end_again());
}

#[rstest::rstest]
#[case::a_compound_beside_its_own_last_word(
    &[("check", 0., 0.24), ("out", 0.24, 0.48)],
    &[("checkout", 0., 0.26), ("out", 0.26, 0.48), ("now", 0.48, 1.1)],
    "now"
)]
#[case::a_name_said_twice(
    &[("Bora", 0., 0.24), ("Bora", 0.4, 0.8)],
    &[("Bora-Bora-bound", 0.36, 1.28)],
    "-bound"
)]
fn typed_words_joined_later_are_not_typed_again(
    #[case] out: &[SpokenWord],
    #[case] later: &[SpokenWord],
    #[case] rest: &str,
) {
    let mut agreement = delivering_later_speech(before_revision(out, out));

    assert_eq!(typed(&mut agreement, &[later]), rest);
}

#[test]
fn a_stream_told_late_to_go_on_drops_what_held_it_back() {
    let out = [("code", 0., 0.2), ("for", 0.2, 0.4)];
    let mut agreement = before_revision(&out, &out);
    agreement.agree(spoken_at(&[out[0], ("49%", 0.2, 1.5)]), None);
    assert!(agreement.check_resolved().is_err());

    assert!(delivering_later_speech(agreement).check_resolved().is_ok());
}
