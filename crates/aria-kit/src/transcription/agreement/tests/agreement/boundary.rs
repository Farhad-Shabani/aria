use super::*;

#[rstest::rstest]
#[case::count(&[("two", 0.2, 0.4)], &[], ("200", 0.2, 1.), "00 next")]
#[case::other_number(&[("twenty", 0.2, 0.4)], &[("two", 0.4, 0.6)], ("21", 0.2, 1.), "next")]
#[case::missed_speech(&[("four", 0.2, 0.4)], &[("next", 1.1, 1.3)], ("415-555", 0.2, 1.), "15-555 next")]
#[case::repeated_tail(&[("four", 0.2, 0.4)], &[("next", 0.6, 0.8)], ("415-555", 0.2, 1.), "15-555 next")]
#[case::runs_barely_past(&[("four", 0.2, 0.8)], &[], ("49", 0.2, 0.84), "9 next")]
#[case::drifts_past_a_typed_amount(&[("two", 0.2, 0.5), ("five", 0.5, 0.8)], &[], ("2.5%", 0.2, 0.84), "next")]
fn a_number_written_over_typed_words_types_only_its_rest(
    #[case] typed: &[SpokenWord],
    #[case] waiting: &[SpokenWord],
    #[case] joined: SpokenWord,
    #[case] rest: &str,
) {
    let out = [&[("call", 0., 0.2)], typed].concat();
    let before = [&out[..], waiting].concat();
    let later = [out[0], joined, ("next", 1.1, 1.3)];
    assert_eq!(typed_after(&out, &before, &[&later, &later]), rest);
}

#[rstest::rstest]
#[case::duplicate(&["A"], "AA", "A")]
#[case::longer_run(&["R", "I", "N"], "RINA.", "A.")]
fn a_spelling_joined_to_typed_letters_types_the_letter_after_them(
    #[case] typed: &[&'static str],
    #[case] joined: &'static str,
    #[case] last: &'static str,
) {
    let out = spoken_from(0., typed);
    let through = out.last().unwrap().2;
    let next = ("next", through + 0.3, through + 0.5);
    let before = [&out[..], &[next]].concat();
    let whole = [(joined, 0., through + 0.25), next];
    let apart = [&out[..], &[(last, through, through + 0.25), next]].concat();
    for later in [&whole[..], &apart] {
        assert_eq!(
            typed_after(&out, &before, &[&whole, later, later]),
            format!("{last} next")
        );
    }
}

#[test]
fn a_letter_repeated_in_a_joined_spelling_is_typed() {
    let before = spoken_from(0., &["A", "B"]);
    let later = [("AAB", 0., 0.6)];
    assert_eq!(typed_after(&before[..1], &before, &[&later, &later]), "AB");

    let out = spoken_from(0., &["A", "A"]);
    let later = [out[0], ("AA", 0.2, 0.6), ("next", 0.6, 0.8)];
    assert_eq!(typed_after(&out, &out, &[&later, &later]), "A next");
}

#[rstest::rstest]
#[case::count(&["two", "hundred"], "200", "hundred")]
#[case::digits(&["two", "zero", "zero"], "200", "zero zero")]
#[case::code(&["four", "five"], "45", "five")]
fn a_joined_number_reconfirms_its_observed_reading(
    #[case] reading: &[&'static str],
    #[case] number: &str,
    #[case] expected: &str,
) {
    let words = spoken_from(0.2, reading);
    let mut agreement = before_revision(&words[..1], &words);
    let end = words.last().unwrap().2;
    let later = [("uh", 0., 0.2), (number, 0.2, end)];
    let (segment, _) = agreement.agree(spoken_at(&later), None);
    assert_eq!(segment.unwrap().as_str(), expected);
}

#[rstest::rstest]
#[case::compound("file.", "name", "filename", "name")]
#[case::corrected_hyphen("log?", "out", "log-in", "in")]
fn a_join_retracts_the_mark_on_the_delivered_prefix(
    #[case] typed: &'static str,
    #[case] waiting: &'static str,
    #[case] joined: &str,
    #[case] expected: &str,
) {
    let before = spoken_from(0., &[typed, waiting]);
    let mut agreement = before_revision(&before[..1], &before);
    let later = [(joined, 0., 0.4)];
    let segment = agreement
        .agree(spoken_at(&later), None)
        .0
        .or_else(|| agreement.agree(spoken_at(&later), None).0)
        .unwrap();
    assert_eq!(segment.as_str(), expected);
    assert_eq!(segment.sentence_ended_before(), Some(false));
}

#[rstest::rstest]
#[case::filename(&[("main", 0.734, 0.827), ("dot", 0.912, 1.146), ("rs", 1.156, 1.346)], ("main.rs", 0.737, 1.384), "dot rs")]
#[case::initials(&[("U", 2.899, 2.998), ("S", 3.096, 3.269)], ("U.S.", 2.918, 3.331), "S")]
#[case::punctuated_initials(&[("U", 2.899, 2.998), ("S", 3.096, 3.269)], ("U.S.,", 2.918, 3.331), "S,")]
fn a_short_stem_does_not_prevent_reconfirming_a_spelling(
    #[case] before: &[SpokenWord],
    #[case] joined: SpokenWord,
    #[case] expected: &str,
) {
    let mut agreement = before_revision(&before[..1], before);
    let (segment, _) = agreement.agree(spoken_at(&[joined]), None);
    assert_eq!(segment.unwrap().as_str(), expected);
    let later = [joined, ("next", joined.2, joined.2 + 0.3)];
    let segment = confirmed(&mut agreement, spoken_at(&later)).unwrap();
    assert_eq!(segment.as_str(), "next");
}

#[test]
fn a_timed_dot_distinguishes_an_extension_from_a_repeated_stem() {
    let before = [("main", 2.167, 2.374), ("dot", 2.402, 2.568)];
    let next = [("main.go", 2.297, 2.816), ("the", 2.912, 3.029)];
    let mut agreement = before_revision(&before[..1], &before);
    let later = spoken_at(&next);
    let source = later[0].span.clone().unwrap();
    let (segment, _) = agreement.agree(later, None);
    assert!(segment.is_none());
    let tail = agreement.take_tail(None).unwrap();
    assert_eq!(tail.as_str(), ".go the");
    assert!(tail.inferred_sources().eq([(0, &source)]));
}

#[rstest::rstest]
#[case::decimal("two", "five", "2.5")]
#[case::domain("example", "org", "example.org")]
fn a_revision_inside_delivered_fragments_can_drift_into_the_gap(
    #[case] first: &'static str,
    #[case] last: &'static str,
    #[case] joined: &'static str,
) {
    let before = [
        ("read", 0., 0.2),
        (first, 0.2, 0.4),
        (last, 0.4, 0.6),
        ("then", 0.68, 0.9),
    ];
    let mut agreement = before_revision(&before[..3], &before);
    let later = [
        before[0],
        (joined, 0.2, 0.64),
        before[3],
        ("send", 0.9, 1.1),
    ];
    let (segment, _) = agreement.agree(spoken_at(&later), None);
    assert_eq!(segment.unwrap().as_str(), "then");
    assert_eq!(agreement.take_tail(None).unwrap().as_str(), "send");
}

#[test]
fn an_observed_spelling_confirms_each_repeated_letter_once() {
    let before = spoken_from(0., &["A", "A", "next"]);
    let mut agreement = before_revision(&before[..1], &before);
    let later = [("AA", 0., 0.4), before[2]];
    let (segment, _) = agreement.agree(spoken_at(&later), None);
    assert_eq!(segment.unwrap().as_str(), "A next");
    assert!(agreement.take_tail(None).is_none());
}

#[test]
fn an_overlapping_filler_does_not_account_for_a_delivered_stem() {
    let out = [("main", 0., 0.4)];
    let later = [
        ("um", 0., 0.07),
        ("main.rs", 0.07, 0.7),
        ("today", 0.7, 0.9),
    ];
    let mut agreement = before_revision(&out, &out);
    agreement.agree(spoken_at(&later), None);
    assert_eq!(
        text_of(agreement.take_tail(None)).as_deref(),
        Some(".rs today")
    );
}

#[test]
fn an_unrelated_spelling_does_not_inherit_a_delivered_source() {
    let old = Word::new("S-T", Some(0..8000));
    let delivered = [old.inferred("T", 4000..8000)];
    let mut decoded = Decoded::new(vec![Word::new("PDF", Some(5500..13000))], None);
    decode::split_spelled_letters(&mut decoded, &delivered, &[]);
    assert_eq!(decoded.words()[0].inferred_from, None);
}

#[rstest::rstest]
#[case::spoken_separator(&["archive", "dot", "tar", "dot"], "archive.tar.gz", "gz")]
#[case::written_separator(&["example", "dot", "co"], "example.co.uk", ".uk")]
fn an_extension_confirms_the_measured_prefix_before_inferring_the_rest(
    #[case] reading: &[&'static str],
    #[case] joined: &'static str,
    #[case] suffix: &str,
) {
    let before = spoken_from(0., reading);
    let mut agreement = before_revision(&before[..1], &before);
    let later = spoken_at(&[(joined, 0., 1.1)]);
    let source = later[0].span.clone().unwrap();
    let (segment, _) = agreement.agree(later, None);
    let prefix = segment.unwrap();
    assert_eq!(prefix.as_str(), reading[1..].join(" "));
    assert!(
        prefix
            .word_spans()
            .unwrap()
            .iter()
            .eq(spoken_at(&before[1..])
                .iter()
                .map(|w| w.span.as_ref().unwrap()))
    );
    let tail = agreement.take_tail(None).unwrap();
    assert_eq!(tail.as_str(), suffix);
    assert!(tail.inferred_sources().eq([(0, &source)]));
}

#[test]
fn a_regrouped_spelling_before_a_join_uses_its_delivered_words_once() {
    let before = [
        ("main", 0., 0.2),
        ("dot", 0.2, 0.4),
        ("rs", 0.4, 0.5),
        ("follow", 0.5, 0.8),
        ("through", 0.8, 1.1),
    ];
    let later = [("main.rs", 0., 0.43), ("follow-up", 0.43, 1.1)];
    assert_eq!(typed_after(&before[..4], &before, &[&later]), "up");
}

#[test]
fn a_hyphenated_suffix_of_a_spelled_stem_keeps_its_closing_marks() {
    let before = spoken_from(0., &["main", "dot", "rs", "old"]);
    let mut agreement = before_revision(&before[..3], &before);
    let (segment, _) = agreement.agree(spoken_at(&[("main.rs-old?!", 0., 0.8)]), None);
    let segment = segment.unwrap();
    assert_eq!(segment.as_str(), "old?!");
    assert_eq!(segment.word_spans().unwrap()[0], 9600..12800);
}
