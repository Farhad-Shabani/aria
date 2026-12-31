use super::*;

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
    assert_eq!(typed_after(&[], &[], readings), said);
}

#[rstest::rstest]
#[case::code("NURS.", "wan", "NURS-1", "-1")]
#[case::said_as_words("ten", "more", "10x", "x")]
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
    let readings: Vec<_> = (0..=4)
        .map(|said| {
            let later = spoken_from(1.5, &["with", "them", "on", "Friday"][..said]);
            [&[out[0], (joined, 0.3, 1.4)], &later[..]].concat()
        })
        .collect();
    let readings: Vec<_> = readings.iter().map(Vec::as_slice).collect();

    assert_eq!(
        typed_after(&out, &before, &readings),
        format!("{rest} with them on Friday").trim_start()
    );
}

#[test]
fn an_opening_missed_by_later_decodes_holds_nothing_back() {
    let said = [
        "do", "nine", "ever", "send", "it", "to", "them", "again", "please", "Ana",
    ];
    let whole = spoken_from(0., &said);
    let mut agreement = Agreement::default();

    let [first, once, live @ ..] = [&whole[..7], &whole[3..8], &whole[3..9], &whole[3..]]
        .map(|reading| text_of(agreement.agree(spoken_at(reading), None).0).unwrap_or_default());

    assert_eq!([first, once], ["", ""], "one decode can miss an opening");
    let live = live.join(" ").trim_end().to_owned();
    assert_eq!(live, "do nine ever send it to them again please");
    let rest = text_of(agreement.take_tail(None)).unwrap();
    assert_eq!(format!("{live} {rest}").trim_start(), said.join(" "));
}

/// `whole` agreed and held as an open number, then other readings.
fn after_an_agreed_amount(whole: &str, amounts: &[&str]) -> String {
    let mut agreement = Agreement::default();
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
fn an_agreed_amount_changes_once_later_decodes_agree(
    #[case] whole: &str,
    #[case] amounts: &[&str],
    #[case] goes_out: &str,
) {
    assert_eq!(after_an_agreed_amount(whole, amounts), goes_out);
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

    assert_eq!(
        typed_after(&out, &out, &[&joined, &joined, &spoken, &spoken]),
        "-4390-B now"
    );
}

// Parakeet readings of real speech, heard again after a pause cut the buffer.
#[rstest::rstest]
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
#[case::last_digit(
    ("-0426.", 12.576, 14.976),
    15.36,
    &[("six", 14.888, 15.368), ("eight", 15.368, 15.608), ("eight", 15.688, 15.848)],
    "eight eight"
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
fn a_code_heard_again_in_pieces_is_not_typed_again(
    #[case] code: SpokenWord,
    #[case] cut: f32,
    #[case] reading: &[SpokenWord],
    #[case] rest: &str,
) {
    assert_eq!(typed_after_a_cut(code, cut, &[reading, reading]), rest);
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

    assert_eq!(
        typed_after(&first[..1], &first, &[&later, &later]),
        "timeouts only showed"
    );
}

/// Everything typed once the buffer is cut at `cut`, with `code` typed last, by
/// the end of a stream that hears `readings`.
fn typed_after_a_cut(code: SpokenWord, cut: f32, readings: &[&[SpokenWord]]) -> String {
    let samples = |seconds: f32| (seconds * 16_000.).round() as u64;
    let out = [("number", code.1 - 0.4, code.1), code];
    let from = samples(readings[0][0].1 - 0.1);
    let mut agreement = before_revision(&out, &out).next_buffer(samples(cut), from);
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
fn a_number_timed_just_past_its_typed_first_digit_types_the_rest() {
    let first = [
        ("hit", 0.288, 0.528),
        ("4,", 0.608, 0.848),
        ("2.", 1.008, 1.168),
    ];
    let second = [("hit", 0.368, 0.608), ("422.", 0.768, 1.568)];
    let third = [("hit", 0.448, 0.688), ("422.", 0.928, 1.888)];
    let fourth = [("hit", 0.448, 0.688), ("422.", 0.928, 2.048)];

    assert_eq!(
        typed_after(&first[..2], &first, &[&second, &third, &fourth]),
        "22."
    );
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
#[case::after_other_words(
    &[("it", 0., 0.16), ("is", 0.16, 0.32), ("678", 0.32, 0.88)],
    &[("it's", 0., 0.32), ("six", 0.32, 0.48), ("eight", 0.64, 0.88)],
    "it is 678"
)]
fn a_spelling_heard_in_part_as_the_utterance_ends_goes_out(
    #[case] whole: &[SpokenWord],
    #[case] in_part: &[SpokenWord],
    #[case] goes_out: &str,
) {
    let mut agreement = Agreement::default();
    agreement.agree(spoken_at(whole), None);
    agreement.agree(spoken_at(in_part), None);

    assert_eq!(
        text_of(agreement.take_end(32_000)).as_deref(),
        Some(goes_out)
    );
}

#[rstest::rstest]
#[case::in_two_words(&[("R", 1., 1.32), ("two", 1.32, 1.72), ("go", 1.72, 2.04)])]
fn a_word_timed_inside_a_typed_code_is_kept_when_the_code_is_heard_again(
    #[case] reading: &[SpokenWord],
) {
    assert_eq!(typed_after_a_cut(("R2", 1., 2.), 1.76, &[reading]), "go");
}
