#[cfg(feature = "latency-bench")]
use super::super::testing::marked::marks_of;
use super::super::testing::*;
use super::*;

use aria_kit::audio::RecordingReader;
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;
use aria_kit::transcription::{ClosingMark, HeardBoundary, MarkedWord};
use aria_platform::delivery::{DeliveryError, DeliveryOutcome, OutputMode, TextDelivery};

use crate::dictation::cursor::QUEUE_RETRY;
use crate::dictation::testing::{
    CallLog, FieldWithText, PLACED, PacedDelivery, PlacedDelivery, RecordingDelivery,
    RecordingHistory, ScriptedDelivery, settings,
};
use crate::dictation::{Cursor, DictationEvent, FixedNames, RecordingId};
use crate::stt::{Language, Transcription};

/// What is heard in a short loud recording when the engine answers
/// `text`.
fn heard(text: &'static str) -> Heard {
    let transcription = Transcription::complete(Answering(text));
    let mut operation = transcription.start(&Language::Automatic).unwrap();
    let mut recording = RecordingReader::from_samples(&[0.5; 1600]);
    aria_kit::transcription::next_heard(&mut operation, &mut recording)
        .unwrap()
        .unwrap()
}

#[test]
fn provisional_captions_replace_and_clear_without_being_typed_or_saved() {
    let (events, snapshots) = caption_events();
    let control = ExecutionControl::for_test();
    let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
    let log = CallLog::default();
    let mut outputs = logged(&log);
    outputs.delivery.start(&settings, &control).unwrap();
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    publisher.provisional("turn lift at the light");
    publisher.provisional("turn left");
    publisher.provisional("");
    assert_eq!(log.entries(), ["prepare:Insert"]);

    drop(publisher);
    drop(events);
    let snapshots: Vec<_> = snapshots.iter().collect();
    assert_eq!(snapshots[0].provisional.as_ref(), "turn lift at the light");
    assert_eq!(snapshots[1].provisional.as_ref(), "turn left");
    assert!(snapshots[2].provisional.is_empty());
}

#[test]
fn a_published_segment_clears_the_provisional_caption() {
    let (events, snapshots) = caption_events();
    let control = ExecutionControl::for_test();
    let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
    let log = CallLog::default();
    let mut outputs = logged(&log);
    outputs.delivery.start(&settings, &control).unwrap();
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    let heard = heard("turn left");

    publisher.provisional("uncommitted guess");
    publisher
        .publish(heard, None, &CancelToken::never())
        .unwrap();

    assert_eq!(log.entries(), ["prepare:Insert", "segment:turn left"]);
    drop(publisher);
    drop(events);
    let snapshots: Vec<_> = snapshots.iter().collect();
    assert_eq!(snapshots.last().unwrap().finalized.as_ref(), "turn left");
    assert!(snapshots.last().unwrap().provisional.is_empty());
}

#[test]
fn caption_fields_keep_a_bounded_unicode_suffix() {
    let text = format!("old{}", "é🦀".repeat(2048));
    assert_eq!(caption_suffix(&text).as_ref(), "é🦀".repeat(1024));
    let (events, snapshots) = caption_events();
    let control = ExecutionControl::for_test();
    let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
    let mut outputs = unsaved(ScriptedDelivery::default());
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    publisher.provisional(&text);
    drop(publisher);
    drop(events);
    assert_eq!(
        snapshots.iter().next().unwrap().provisional.chars().count(),
        2048
    );
}

fn finished(transcript: Transcript) -> super::CorrectedTranscript {
    super::CorrectedTranscript {
        transcript,
        attachment: Attachment::default(),
    }
}

fn no_terms() -> &'static mut Names<'static, FixedNames> {
    Box::leak(Box::new(Names::new(
        Box::leak(Box::new(FixedNames(Arc::default()))),
        RecordingId(0),
        Box::leak(Box::new(DictationEventEmitter::unsubscribed())),
    )))
}

fn switching<'a, 'b, F: FnMut() -> Arc<VocabularyMatcher>>(
    names: &'a mut Names<'b, ReadNames<F>>,
) -> SegmentEnds<'a, 'b, ReadNames<F>> {
    SegmentEnds::new(SegmentCorrector::new(rewrites::spoken(None)), names)
}

fn in_turn(reads: &mut usize, names: &[&Arc<VocabularyMatcher>]) -> Arc<VocabularyMatcher> {
    *reads += 1;
    Arc::clone(names[(*reads - 1).min(names.len() - 1)])
}

#[test]
fn held_words_a_pause_releases_take_the_names_ready_then() {
    let first = Arc::default();
    let twenty = listed("Twenty");
    let mut reads = 0;
    let mut read = ReadNames(|| in_turn(&mut reads, &[&first, &twenty]));
    let events = DictationEventEmitter::unsubscribed();
    let mut names = Names::new(&mut read, RecordingId(0), &events);
    let mut ends = switching(&mut names);
    let segment = TranscriptSegment::new("it is twenty", None).unwrap();
    assert_eq!(ends.push(&segment).unwrap().punctuated.text, "it is");

    let released = ends.release_paused().unwrap();

    // With personal words alone, "twenty" types "20". The listed word
    // claims it, so it stays.
    assert_eq!(released.punctuated.text, "twenty");
}

#[test]
fn held_words_the_press_ends_on_take_the_names_ready_then() {
    let first = Arc::default();
    let twenty = listed("Twenty");
    let mut reads = 0;
    let mut read = ReadNames(|| in_turn(&mut reads, &[&first, &twenty]));
    let events = DictationEventEmitter::unsubscribed();
    let mut names = Names::new(&mut read, RecordingId(0), &events);
    let mut ends = switching(&mut names);
    let segment = TranscriptSegment::new("it is twenty", None).unwrap();
    assert_eq!(ends.push(&segment).unwrap().punctuated.text, "it is");

    let end = ends.finish();

    assert_eq!(end.text, "it is twenty");
}

#[test]
fn streaming_completion_keeps_segment_corrections_across_the_final_drain() {
    for fail in [false, true] {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let log = CallLog::default();
        let mut outputs = Outputs {
            delivery: Cursor::new(RecordingDelivery {
                log: log.clone(),
                fail,
            }),
            history: log.history(),
        };
        outputs.delivery.start(&settings, &control).unwrap();
        let mut publisher = Publisher::new(
            &settings,
            no_terms(),
            &mut outputs,
            None,
            &control,
            &events,
            Instant::now(),
        );
        let capture = control
            .start_recording(settings.delivery_mode, settings.route, &events)
            .unwrap();
        let whole = Transcript::new("db2 run db2").unwrap();
        for text in ["d b", "two", "run db2"] {
            publisher
                .publish(heard(text), None, &CancelToken::never())
                .unwrap();
        }
        assert_eq!(capture.should_stop(), fail);
        let result = publisher.finish(finished(whole), false);
        if fail {
            assert!(matches!(result, Err(DictationError::Delivery(_))));
        } else {
            assert_eq!(
                result.unwrap().finished.transcript.as_str(),
                "d b two run db2"
            );
        }
        let log = log.entries();
        assert_eq!(
            log.iter()
                .filter(|entry| entry.starts_with("completed:"))
                .collect::<Vec<_>>(),
            [&"completed:d b two run db2".to_owned()]
        );
        if fail {
            assert_eq!(
                log.iter()
                    .filter(|entry| entry.starts_with("deliver:"))
                    .count(),
                1
            );
        } else {
            assert_eq!(delivered(&log), "d b two run db2");
        }
    }
}

#[test]
fn streaming_ghosts_preview_at_the_caret_and_clear_once_typed() {
    let (events, ghosts) = ghost_events();
    let control = ExecutionControl::for_test();
    let mut outputs = unsaved(Cursor::new(PlacedDelivery));
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    publisher.provisional("turn lift");

    let heard = heard("turn left");
    publisher
        .publish(heard, None, &CancelToken::never())
        .unwrap();
    publisher.provisional("");
    drop(publisher);
    drop(events);

    let ghosts: Vec<_> = ghosts.iter().collect();
    assert_eq!(ghosts.len(), 2);
    assert_eq!(ghosts[0].text.as_ref(), "turn lift");
    assert_eq!(
        ghosts[0].placement.as_ref().map(|placed| placed.caret),
        Some(PLACED)
    );
    assert_eq!(ghosts[1].text.as_ref(), "");
    assert!(ghosts[1].placement.is_none());
}

#[test]
fn streaming_ghost_spaces_after_typed_or_existing_words() {
    for output in [OutputMode::Insert, OutputMode::InsertAndSubmit] {
        let (events, ghosts) = ghost_events();
        let control = ExecutionControl::for_test();
        let mut outputs =
            paced_outputs(|log| PacedDelivery::new(log).with_caret(Caret::between("hello", "")));
        let mut publisher = start_stream(output, &mut outputs, &control, &events);

        publisher.provisional("world");
        publisher
            .publish(heard("world"), None, &CancelToken::never())
            .unwrap();
        publisher.provisional("");
        run_paced(&mut publisher);

        publisher.provisional("again");
        drop(publisher);
        drop(events);

        let ghosts: Vec<_> = ghosts.iter().collect();
        assert_eq!(
            ghosts.first().unwrap().text.as_ref(),
            " world",
            "{output:?}"
        );
        assert_eq!(ghosts.last().unwrap().text.as_ref(), " again", "{output:?}");
        assert_eq!(ghosts.last().unwrap().typed_scalars, 0, "{output:?}");
    }
}

#[test]
fn deferred_words_stay_in_the_ghost_until_they_are_typed() {
    let (events, ghosts) = ghost_events();
    let control = ExecutionControl::for_test();
    let mut outputs = unsaved(Cursor::new(PlacedDelivery));
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);

    let first = heard("open user underscore");
    publisher
        .publish(first, None, &CancelToken::never())
        .unwrap();
    // A gate that hides its part leaves the deferred words showing.
    publisher.provisional("");
    publisher.provisional("id");
    let next = heard("id");
    publisher
        .publish(next, None, &CancelToken::never())
        .unwrap();
    drop(publisher);
    drop(events);

    let texts: Vec<_> = ghosts.iter().map(|ghost| ghost.text.to_string()).collect();
    assert_eq!(texts, [" underscore", " underscore id", ""]);
}

#[test]
fn a_filler_only_segment_clears_the_provisional_caption() {
    let (events, snapshots) = caption_events();
    let control = ExecutionControl::for_test();
    let settings = with_cleanup(
        settings(DeliveryMode::Streaming, OutputMode::Insert),
        true,
        false,
    );
    let mut outputs = unsaved(Cursor::new(PlacedDelivery));
    outputs.delivery.start(&settings, &control).unwrap();
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );

    publisher.provisional("um");
    publisher
        .publish(heard("um"), None, &CancelToken::never())
        .unwrap();
    drop(publisher);
    drop(events);

    let snapshots: Vec<_> = snapshots.iter().collect();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].provisional.as_ref(), "um");
    assert_eq!(snapshots[1].provisional.as_ref(), "");
}

#[test]
fn deferred_words_do_not_flicker_the_ghost_or_duplicate_in_captions() {
    let (events, received) = std::sync::mpsc::channel();
    let emitter = DictationEventEmitter::forwarded_by(move |event| {
        let _ = events.send(event);
    });
    let control = ExecutionControl::for_test();
    let mut outputs = unsaved(Cursor::new(PlacedDelivery));
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &emitter);

    publisher.provisional("open user underscore");
    publisher
        .publish(heard("open user underscore"), None, &CancelToken::never())
        .unwrap();
    publisher
        .publish_after_pause(Pause::Heard, Instant::now())
        .unwrap();
    drop(publisher);
    drop(emitter);

    let all: Vec<_> = received.iter().collect();
    let ghosts: Vec<_> = all
        .iter()
        .filter_map(|event| match event {
            DictationEvent::Ghost(ghost) => Some(ghost.text.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(ghosts, ["open user underscore", " underscore", ""]);

    for event in &all {
        if let DictationEvent::Caption(caption) = event {
            assert!(
                !(caption.finalized.ends_with("underscore")
                    && caption.provisional.as_ref() == "underscore"),
                "duplicate deferred word in caption: finalized={:?} provisional={:?}",
                caption.finalized,
                caption.provisional
            );
        }
    }
}

#[test]
fn deferred_words_leave_the_ghost_when_a_pause_types_them() {
    let (events, ghosts) = ghost_events();
    let control = ExecutionControl::for_test();
    let mut outputs = unsaved(Cursor::new(PlacedDelivery));
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);

    let heard = heard("twenty");
    publisher
        .publish(heard, None, &CancelToken::never())
        .unwrap();
    publisher
        .publish_after_pause(Pause::Heard, Instant::now())
        .unwrap();
    drop(publisher);
    drop(events);

    let texts: Vec<_> = ghosts.iter().map(|ghost| ghost.text.to_string()).collect();
    assert_eq!(texts, ["20", ""]);
}

#[test]
fn the_caption_shows_deferred_words_as_provisional() {
    let (events, snapshots) = caption_events();
    let control = ExecutionControl::for_test();
    let mut outputs = unsaved(Cursor::new(PlacedDelivery));
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);

    let heard = heard("open user underscore");
    publisher
        .publish(heard, None, &CancelToken::never())
        .unwrap();
    drop(publisher);
    drop(events);

    let last = snapshots.iter().last().unwrap();
    assert_eq!(last.finalized.as_ref(), "open user");
    assert_eq!(last.provisional.as_ref(), "underscore");
}

fn unsaved<D>(delivery: D) -> Outputs<D, ()> {
    Outputs {
        delivery,
        history: (),
    }
}

fn logged(log: &CallLog) -> Outputs<Cursor<RecordingDelivery>, RecordingHistory> {
    Outputs {
        delivery: log.cursor(),
        history: log.history(),
    }
}

fn paced_outputs(
    delivery: impl FnOnce(CallLog) -> PacedDelivery,
) -> Outputs<Cursor<PacedDelivery>, RecordingHistory> {
    let log = CallLog::default();
    Outputs {
        history: log.history(),
        delivery: Cursor::new(delivery(log)),
    }
}

fn run_paced<N: PressNames, D: DictationDelivery, H: DictationHistory>(
    publisher: &mut Publisher<'_, '_, N, D, H>,
) {
    let mut now = Instant::now();
    for _ in 0..1_000 {
        let Some(due) = publisher.next_due(now) else {
            return;
        };
        now = due.max(now);
        publisher.advance(now);
    }
    panic!("the pacer never settled");
}

#[test]
fn paced_letters_solidify_in_the_ghost_where_it_was_placed() {
    let (events, ghosts) = ghost_events();
    let control = ExecutionControl::for_test();
    let settings = DictationSettings {
        application: Some(aria_platform::delivery::Application {
            name: "Slack".into(),
            bundle_id: Some("com.tinyspeck.slackmacgap".into()),
        }),
        ..settings(DeliveryMode::Streaming, OutputMode::Insert)
    };
    let mut outputs = paced_outputs(PacedDelivery::new);
    outputs.delivery.start(&settings, &control).unwrap();
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );

    let heard = heard("hello world");
    publisher
        .publish(heard, None, &CancelToken::never())
        .unwrap();
    run_paced(&mut publisher);
    drop(publisher);
    drop(events);

    let ghosts: Vec<_> = ghosts.iter().collect();
    let (last, solidifying) = ghosts.split_last().unwrap();
    assert!(last.text.is_empty());
    assert!(solidifying.len() > 3, "{ghosts:?}");
    assert_eq!(solidifying[0].typed_scalars, 0);
    for (ghost, next) in solidifying.iter().zip(&solidifying[1..]) {
        assert!(next.typed_scalars > ghost.typed_scalars);
    }
    for ghost in solidifying {
        assert_eq!(ghost.text.as_ref(), "hello world");
        assert_eq!(
            ghost.placement.as_ref().map(|placed| placed.caret),
            Some(PLACED)
        );
    }
}

fn finish_with_ghosts(elapsed: Duration) -> Vec<String> {
    let log = CallLog::default();
    let shown = log.clone();
    let events = DictationEventEmitter::forwarded_by(move |event| {
        if let DictationEvent::Ghost(ghost) = event {
            shown.push(format!("ghost:{}:{}", ghost.typed_scalars, ghost.text));
        }
    });
    let control = ExecutionControl::for_test();
    let mut outputs = Outputs {
        delivery: Cursor::new(PacedDelivery::new(log.clone())),
        history: log.history(),
    };
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    let start = Instant::now();
    publisher.outputs.delivery.set_post_time(start);
    let text = "red green blue yellow";
    publisher
        .publish(heard(text), None, &CancelToken::never())
        .unwrap();
    publisher.outputs.delivery.set_post_time(start + elapsed);
    publisher
        .finish(finished(Transcript::new(text).unwrap()), false)
        .unwrap();
    log.entries()
        .into_iter()
        .filter(|entry| entry.starts_with("ghost:") || entry.starts_with("deliver:"))
        .collect()
}

#[test]
fn finishing_a_press_advances_the_ghost_until_the_last_post() {
    assert_eq!(
        finish_with_ghosts(Duration::ZERO),
        [
            "ghost:0:red green blue yellow",
            "deliver:red",
            "ghost:3:red green blue yellow",
            "deliver: green",
            "ghost:9:red green blue yellow",
            "deliver: blue",
            "ghost:14:red green blue yellow",
            "deliver: yellow",
            "ghost:0:",
        ]
    );
}

#[test]
fn finishing_with_all_words_due_clears_the_ghost_after_one_post() {
    assert_eq!(
        finish_with_ghosts(Duration::from_secs(1)),
        [
            "ghost:0:red green blue yellow",
            "deliver:red green blue yellow",
            "ghost:0:",
        ]
    );
}

#[test]
fn a_lagging_transition_recovers_ghost_placement_before_pacing_the_next_segment() {
    let (events, ghosts) = ghost_events();
    let control = ExecutionControl::for_test();
    let settings = DictationSettings {
        application: Some(aria_platform::delivery::Application {
            name: "Slack".into(),
            bundle_id: Some("com.tinyspeck.slackmacgap".into()),
        }),
        ..settings(DeliveryMode::Streaming, OutputMode::Insert)
    };
    let pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut outputs = paced_outputs(|log| PacedDelivery::lagging(log, Arc::clone(&pending)));
    outputs.delivery.start(&settings, &control).unwrap();
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );

    publisher
        .publish(heard("red"), None, &CancelToken::never())
        .unwrap();
    let mut now = Instant::now() + Duration::from_secs(1);
    publisher.advance(now);
    assert!(publisher.outputs.delivery.backlog().unwrap().keep_placement);

    // Segment 2 arrives while segment 1's final keystroke still lags.
    publisher
        .publish(heard("blue green"), None, &CancelToken::never())
        .unwrap();
    pending.store(false, std::sync::atomic::Ordering::Relaxed);
    now += Duration::from_millis(60);
    publisher.advance(now);
    drop(publisher);
    drop(events);

    let placed_blue = ghosts
        .iter()
        .any(|ghost| ghost.text.contains("blue") && ghost.placement.is_some());
    assert!(placed_blue, "segment 2 never recovered ghost placement");
}

#[test]
fn the_next_pacing_wake_clears_a_placed_ghost_when_the_app_loses_focus() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (events, ghosts) = ghost_events();
    let control = ExecutionControl::for_test();
    let pending = Arc::new(AtomicBool::new(false));
    let focused = Arc::new(AtomicBool::new(true));
    let mut outputs = paced_outputs(|log| {
        PacedDelivery::lagging(log, Arc::clone(&pending)).with_focus(Arc::clone(&focused))
    });
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);

    let start = Instant::now();
    publisher
        .publish(heard("red green"), None, &CancelToken::never())
        .unwrap();
    publisher.provisional("blue");
    let first = publisher.next_due(start).unwrap();
    publisher.advance(first);
    let visible = ghosts.try_iter().last().unwrap();
    assert_eq!(visible.text.as_ref(), "red green blue");
    assert!(visible.typed_scalars > 0);
    assert!(visible.placement.is_some());
    assert!(pending.load(Ordering::Relaxed));

    let next = publisher.next_due(first).unwrap();
    publisher.advance(next);
    assert!(ghosts.try_recv().is_err(), "the same app still has focus");

    let due = publisher.next_due(next).unwrap();
    focused.store(false, Ordering::Relaxed);
    publisher.advance(due);

    let cleared = ghosts.try_iter().last().expect("ghost stayed visible");
    assert_eq!(cleared.recording, visible.recording);
    assert!(cleared.placement.is_none());
}

#[test]
fn segments_while_waiting_on_the_person_emit_no_ghost() {
    let (events, ghosts) = ghost_events();
    let control = ExecutionControl::for_test();
    let mut outputs = unsaved(Cursor::new(FailsAfter {
        typed: 0,
        refusal: || DeliveryError::TextSelected,
        delivered: std::sync::atomic::AtomicUsize::new(0),
    }));
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);

    publisher
        .publish(heard("hello"), None, &CancelToken::never())
        .unwrap();
    publisher
        .publish(heard("world"), None, &CancelToken::never())
        .unwrap();
    publisher.provisional("again");
    drop(publisher);
    drop(events);

    assert!(ghosts.iter().all(|ghost| ghost.text.is_empty()));
}

#[test]
fn a_paced_segment_counts_as_delivered_once_its_last_letter_types() {
    let (events, stages) = stage_events();
    let control = ExecutionControl::for_test();
    let mut outputs = paced_outputs(PacedDelivery::new);
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);

    publisher
        .publish(heard("red"), None, &CancelToken::never())
        .unwrap();
    publisher
        .publish(heard("green"), None, &CancelToken::never())
        .unwrap();
    assert!(delivery_stages(stages.try_iter()).is_empty());

    run_paced(&mut publisher);

    assert_eq!(
        delivery_stages(stages.try_iter()),
        vec![DictationStage::SegmentDelivered; 2]
    );
}

#[test]
fn a_segment_that_fails_to_type_clears_its_ghost_for_good() {
    let (events, ghosts) = ghost_events();
    let control = ExecutionControl::for_test();
    let mut outputs = unsaved(Cursor::new(FailsAfter {
        typed: 0,
        refusal: || DeliveryError::TargetUnavailable,
        delivered: std::sync::atomic::AtomicUsize::new(0),
    }));
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    publisher.provisional("red");

    let heard = heard("red");
    publisher
        .publish(heard, None, &CancelToken::never())
        .unwrap();
    // The recording drains after the failure, so previews keep arriving.
    publisher.provisional("red green");
    drop(publisher);
    drop(events);

    let texts: Vec<_> = ghosts.iter().map(|ghost| ghost.text.to_string()).collect();
    assert_eq!(texts, ["red", ""]);
}

fn start_stream<'a, D: TextDelivery, H: DictationHistory>(
    output: OutputMode,
    outputs: &'a mut Outputs<Cursor<D>, H>,
    control: &'a Arc<ExecutionControl>,
    events: &'a DictationEventEmitter,
) -> Publisher<'a, 'static, FixedNames, Cursor<D>, H>
where
    D::Prepared: 'static,
{
    let settings = settings(DeliveryMode::Streaming, output);
    outputs.delivery.start(&settings, control).unwrap();
    Publisher::new(
        &settings,
        no_terms(),
        outputs,
        None,
        control,
        events,
        Instant::now(),
    )
}

#[test]
fn a_segment_decoded_while_focus_is_away_is_queued_and_recording_goes_on() {
    let control = ExecutionControl::for_test();
    let (events, stages) = stage_events();
    let log = CallLog::default();
    let mut outputs = Outputs {
        delivery: Cursor::new(FailsAfter {
            typed: 1,
            refusal: || DeliveryError::TargetChanged,
            delivered: std::sync::atomic::AtomicUsize::new(0),
        }),
        history: log.history(),
    };
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    for text in ["red", "green"] {
        let heard = heard(text);
        publisher
            .publish(heard, None, &CancelToken::never())
            .unwrap();
    }

    assert!(publisher.progress.failure.is_none());
    assert_eq!(log.entries(), ["segment:red", "segment:green"]);
    drop(publisher);
    drop(events);
    let typed = delivery_stages(stages);
    assert_eq!(
        typed,
        [
            DictationStage::SegmentDelivered,
            DictationStage::SegmentQueued
        ]
    );
}

fn away_for(
    away: &'static [usize],
) -> (
    Outputs<Cursor<AwayFor>, ()>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let field = AwayFor {
        away,
        ..AwayFor::default()
    };
    let pending = Arc::clone(&field.pending);
    (unsaved(Cursor::new(field)), pending)
}

#[test]
fn queued_text_types_on_a_silent_return_at_most_once_per_interval() {
    let control = ExecutionControl::for_test();
    let (events, stages) = stage_events();
    let (mut outputs, _) = away_for(&[1, 2]);
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    for text in ["red", "green"] {
        let heard = heard(text);
        publisher
            .publish(heard, None, &CancelToken::never())
            .unwrap();
    }

    // The first retry is still refused. A second one within the interval
    // would type, so a queue still waiting proves it never asked.
    let start = Instant::now();
    publisher.advance(start);
    publisher.advance(start + QUEUE_RETRY - Duration::from_millis(1));
    assert_eq!(publisher.outputs.delivery.held(), Held::OnPerson);
    publisher.advance(start + QUEUE_RETRY);
    assert_eq!(publisher.outputs.delivery.held(), Held::Nothing);
    drop(publisher);
    drop(events);

    let typed = delivery_stages(stages);
    assert_eq!(
        typed,
        [
            DictationStage::SegmentDelivered,
            DictationStage::SegmentQueued,
            DictationStage::SegmentDelivered
        ]
    );
}

#[test]
fn a_segment_held_for_confirmation_is_not_reported_waiting() {
    let control = ExecutionControl::for_test();
    let (events, stages) = stage_events();
    let (mut outputs, pending) = away_for(&[]);
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    publisher
        .publish(heard("red"), None, &CancelToken::never())
        .unwrap();
    pending.store(true, std::sync::atomic::Ordering::Relaxed);
    publisher
        .publish(heard("green"), None, &CancelToken::never())
        .unwrap();
    let now = Instant::now();
    publisher.advance(now);
    assert_eq!(publisher.outputs.delivery.held(), Held::OnField);
    assert_eq!(
        delivery_stages(stages.try_iter()),
        [DictationStage::SegmentDelivered]
    );
    pending.store(false, std::sync::atomic::Ordering::Relaxed);
    publisher.advance(now);
    assert_eq!(publisher.outputs.delivery.held(), Held::Nothing);
    publisher.advance(now);
    drop(publisher);
    drop(events);
    assert_eq!(delivery_stages(stages), [DictationStage::SegmentDelivered]);
}

#[test]
fn a_single_wait_ends_with_one_delivery_per_queued_segment() {
    let control = ExecutionControl::for_test();
    let (events, stages) = stage_events();
    let (mut outputs, _) = away_for(&[0, 1]);
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    for text in ["red", "green"] {
        publisher
            .publish(heard(text), None, &CancelToken::never())
            .unwrap();
    }
    publisher.advance(Instant::now());
    assert_eq!(publisher.outputs.delivery.held(), Held::Nothing);
    drop(publisher);
    drop(events);
    assert_eq!(
        delivery_stages(stages),
        [
            DictationStage::SegmentQueued,
            DictationStage::SegmentDelivered,
            DictationStage::SegmentDelivered
        ]
    );
}

#[test]
fn completion_reports_each_pending_segment_only_if_it_typed() {
    for (away, expected) in [(&[][..], 3), (&[1][..], 1)] {
        let control = ExecutionControl::for_test();
        let (events, stages) = stage_events();
        let (mut outputs, pending) = away_for(away);
        let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
        publisher
            .publish(heard("red"), None, &CancelToken::never())
            .unwrap();
        pending.store(true, std::sync::atomic::Ordering::Relaxed);
        for text in ["green", "blue"] {
            publisher
                .publish(heard(text), None, &CancelToken::never())
                .unwrap();
        }
        assert_eq!(publisher.outputs.delivery.held(), Held::OnField);
        publisher
            .finish(finished(Transcript::new("red green blue").unwrap()), false)
            .unwrap();
        drop(events);
        assert_eq!(
            delivery_stages(stages),
            vec![DictationStage::SegmentDelivered; expected]
        );
    }
}

#[test]
fn a_press_ending_away_from_its_field_reports_not_typed_before_history() {
    for typed in [0, 1] {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let log = CallLog::default();
        let mut outputs = Outputs {
            delivery: Cursor::new(FailsAfter {
                typed,
                refusal: || DeliveryError::TargetChanged,
                delivered: std::sync::atomic::AtomicUsize::new(0),
            }),
            history: log.history(),
        };
        outputs.delivery.start(&settings, &control).unwrap();
        let mut publisher = Publisher::new(
            &settings,
            no_terms(),
            &mut outputs,
            None,
            &control,
            &events,
            Instant::now(),
        );
        for text in ["red", "green"] {
            let heard = heard(text);
            publisher
                .publish(heard, None, &CancelToken::never())
                .unwrap();
        }

        let result = publisher.finish(finished(Transcript::new("red green").unwrap()), false);

        assert!(result.is_ok());
        assert_eq!(
            outputs.delivery.typed().map(|typed| typed.outcome),
            Some(TypingOutcome::NotTyped)
        );
    }
}

/// Answers each call in turn from `answers`, `None` typing the text,
/// and types everything after the last.
struct AnswersInTurn {
    answers: Vec<Option<fn() -> DeliveryError>>,
    calls: std::sync::atomic::AtomicUsize,
    paced: bool,
}

impl AnswersInTurn {
    fn new(answers: Vec<Option<fn() -> DeliveryError>>) -> Self {
        Self {
            answers,
            calls: std::sync::atomic::AtomicUsize::new(0),
            paced: false,
        }
    }
}

impl TextDelivery for AnswersInTurn {
    type Prepared = ();
    const DEFAULT_MODE: OutputMode = OutputMode::Insert;
    const OUTLIVES_PROCESS: bool = true;

    fn paces(&self, _: &()) -> Option<aria_platform::delivery::Input> {
        self.paced.then_some(aria_platform::delivery::Input::Field)
    }

    fn frontmost(&self) -> Option<aria_platform::delivery::Application> {
        None
    }

    fn follow_caret(&self, _: &()) -> Result<Option<Caret>, DeliveryError> {
        Ok(Some(Caret::between("(", "")))
    }

    fn prepare(
        &self,
        _mode: OutputMode,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        Ok(())
    }

    fn finish(
        &self,
        _prepared: &(),
        _should_cancel: impl Fn() -> bool,
    ) -> Result<aria_platform::delivery::Finished, DeliveryError> {
        Ok(aria_platform::delivery::Finished::Typed)
    }

    fn press_return(
        &self,
        _prepared: &Self::Prepared,
        _intent: aria_platform::delivery::ReturnIntent,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        // Names no target process, so it never takes a Return.
        Err(DeliveryError::TargetUnavailable)
    }

    fn deliver_closing_space(
        &self,
        prepared: &Self::Prepared,
        space: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        self.deliver(prepared, space, should_cancel).map(|_| ())
    }

    fn deliver(
        &self,
        _prepared: &(),
        _text: &str,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        let call = self
            .calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match self.answers.get(call).copied().flatten() {
            Some(refusal) => Err(refusal()),
            None => Ok(DeliveryOutcome::Inserted),
        }
    }
}

#[test]
fn a_refused_closing_mark_behind_a_pending_post_fails_only_with_unsent_words() {
    for unsent in [false, true] {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let field = AwayFor {
            away: &[1],
            ..AwayFor::default()
        };
        let pending = Arc::clone(&field.pending);
        let mut outputs = unsaved(Cursor::new(field));
        let mut publisher =
            start_stream(OutputMode::InsertAndSubmit, &mut outputs, &control, &events);
        let first = if unsent { "hello" } else { "hello." };
        publisher
            .publish(heard(first), None, &CancelToken::never())
            .unwrap();
        pending.store(true, std::sync::atomic::Ordering::Relaxed);
        if unsent {
            publisher
                .publish(heard("world."), None, &CancelToken::never())
                .unwrap();
        }
        let result = publisher.finish(finished(Transcript::new("unused").unwrap()), false);
        if unsent {
            assert!(matches!(result, Err(DictationError::DeliveryInterrupted)));
        } else {
            assert!(result.is_ok());
        }
    }
}

#[test]
fn a_closing_mark_behind_a_pending_post_reaches_history_once_and_types_before_completion() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let log = CallLog::default();
    let field = AwayFor::default();
    let calls = Arc::clone(&field.calls);
    let pending = Arc::clone(&field.pending);
    let mut outputs = Outputs {
        delivery: Cursor::new(field),
        history: log.history(),
    };
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    let heard = heard("we should.");
    publisher
        .publish(heard, None, &CancelToken::never())
        .unwrap();
    pending.store(true, std::sync::atomic::Ordering::Relaxed);

    publisher.publish_ends().unwrap();

    assert_eq!(segments(&log), ["segment:we should", "segment:."]);
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
}

#[test]
fn a_refused_paced_mark_neither_retries_alone_nor_counts_as_delivered() {
    let refusals: [fn() -> DeliveryError; 2] =
        [|| DeliveryError::CaretMoved, || DeliveryError::TextSelected];
    for refuse in refusals {
        let control = ExecutionControl::for_test();
        let (events, stages) = stage_events();
        let mut field = AnswersInTurn::new(vec![
            None,
            Some(refuse),
            Some(|| DeliveryError::TargetChanged),
        ]);
        field.paced = true;
        let mut outputs = unsaved(Cursor::new(field));
        let mut publisher =
            start_stream(OutputMode::InsertAndSubmit, &mut outputs, &control, &events);
        publisher
            .publish(heard("hello."), None, &CancelToken::never())
            .unwrap();
        run_paced(&mut publisher);
        publisher
            .finish(finished(Transcript::new("hello.").unwrap()), false)
            .unwrap();
        assert_eq!(
            delivery_stages(stages.try_iter()),
            [DictationStage::SegmentDelivered]
        );
    }
}

#[test]
fn a_mark_left_at_the_old_caret_is_not_announced_as_delivered() {
    let control = ExecutionControl::for_test();
    let (events, stages) = stage_events();
    let log = CallLog::default();
    let field = AnswersInTurn::new(vec![None, Some(|| DeliveryError::CaretMoved)]);
    let mut outputs = Outputs {
        delivery: Cursor::new(field),
        history: log.history(),
    };
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    publisher
        .publish(heard("hello."), None, &CancelToken::never())
        .unwrap();

    let result = publisher
        .finish(finished(Transcript::new("unused").unwrap()), false)
        .unwrap();

    assert_eq!(result.finished.transcript.as_str(), "hello.");
    assert_eq!(segments(&log), ["segment:hello", "segment:."]);
    assert_eq!(
        delivery_stages(stages.try_iter()),
        [DictationStage::SegmentDelivered]
    );
}

#[test]
fn a_refused_period_is_not_retried_as_words_at_completion() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let mut outputs = unsaved(Cursor::new(AnswersInTurn::new(vec![
        None,
        Some(|| DeliveryError::TextSelected),
        Some(|| DeliveryError::TargetChanged),
    ])));
    let mut publisher = start_stream(OutputMode::InsertAndSubmit, &mut outputs, &control, &events);
    publisher
        .publish(heard("hello."), None, &CancelToken::never())
        .unwrap();

    let result = publisher
        .finish(finished(Transcript::new("unused").unwrap()), false)
        .unwrap();
    assert_eq!(result.finished.transcript.as_str(), "hello.");
}

#[test]
fn queued_words_lost_with_the_closing_mark_fail_the_press() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let field = AnswersInTurn::new(vec![
        None,
        Some(|| DeliveryError::TargetChanged),
        Some(|| DeliveryError::TargetUnverified),
    ]);
    let mut outputs = unsaved(Cursor::new(field));
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    for text in ["red", "green."] {
        let heard = heard(text);
        publisher
            .publish(heard, None, &CancelToken::never())
            .unwrap();
    }
    assert_eq!(publisher.outputs.delivery.held(), Held::OnPerson);

    let result = publisher.finish(finished(Transcript::new("red green.").unwrap()), false);

    assert!(matches!(result, Err(DictationError::DeliveryInterrupted)));
}

#[test]
fn no_text_field_after_typed_text_reads_as_stopped_partway() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = settings(DeliveryMode::Streaming, OutputMode::InsertAndSubmit);
    let mut outputs = unsaved(Cursor::new(FailsAfter {
        typed: 1,
        refusal: || DeliveryError::NoTextField,
        delivered: std::sync::atomic::AtomicUsize::new(0),
    }));
    outputs.delivery.start(&settings, &control).unwrap();
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    for text in ["red", "green"] {
        let heard = heard(text);
        publisher
            .publish(heard, None, &CancelToken::never())
            .unwrap();
    }

    let result = publisher.finish(finished(Transcript::new("red green").unwrap()), false);

    assert!(matches!(result, Err(DictationError::DeliveryInterrupted)));
}

#[test]
fn a_caret_moved_by_hand_keeps_the_press_going() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let field = AnswersInTurn::new(vec![None, Some(|| DeliveryError::CaretMoved)]);
    let mut outputs = unsaved(Cursor::new(field));
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    for text in ["red.", "green."] {
        let heard = heard(text);
        publisher
            .publish(heard, None, &CancelToken::never())
            .unwrap();
    }

    let result = publisher.finish(finished(Transcript::new("red. green.").unwrap()), false);
    assert!(result.is_ok());
}

#[test]
fn words_needing_the_person_again_are_reported_waiting_again() {
    let control = ExecutionControl::for_test();
    let (events, stages) = stage_events();
    let (mut outputs, pending) = away_for(&[1, 3]);
    let mut publisher = start_stream(OutputMode::Insert, &mut outputs, &control, &events);
    for text in ["red", "green", "blue"] {
        publisher
            .publish(heard(text), None, &CancelToken::never())
            .unwrap();
    }
    pending.store(true, std::sync::atomic::Ordering::Relaxed);
    publisher
        .publish(heard("gold"), None, &CancelToken::never())
        .unwrap();
    pending.store(false, std::sync::atomic::Ordering::Relaxed);
    let start = Instant::now();
    publisher.advance(start);
    assert_eq!(publisher.outputs.delivery.held(), Held::OnPerson);
    publisher.advance(start + QUEUE_RETRY);
    assert_eq!(publisher.outputs.delivery.held(), Held::Nothing);
    drop(publisher);
    drop(events);
    let typed = delivery_stages(stages);
    assert_eq!(
        typed,
        [
            DictationStage::SegmentDelivered,
            DictationStage::SegmentQueued,
            DictationStage::SegmentDelivered,
            DictationStage::SegmentDelivered,
            DictationStage::SegmentQueued,
            DictationStage::SegmentDelivered
        ]
    );
}

#[test]
fn a_streamed_segment_of_only_fillers_is_neither_typed_nor_kept() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = with_cleanup(
        settings(DeliveryMode::Streaming, OutputMode::Insert),
        true,
        false,
    );
    let log = CallLog::default();
    let mut outputs = logged(&log);
    outputs.delivery.start(&settings, &control).unwrap();
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    for text in ["um", "run"] {
        publisher
            .publish(heard(text), None, &CancelToken::never())
            .unwrap();
    }
    let whole = Transcript::new("um run").unwrap();

    let result = publisher.finish(finished(whole), false).unwrap();

    assert_eq!(result.finished.transcript.as_str(), "run");
    assert_eq!(delivered(&log.entries()), "run");
}

#[test]
fn a_mark_read_on_a_filler_cleanup_took_out_is_not_typed() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = with_cleanup(
        settings(DeliveryMode::Streaming, OutputMode::Insert),
        true,
        false,
    );
    let log = CallLog::default();
    let mut outputs = logged(&log);
    outputs.delivery.start(&settings, &control).unwrap();
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    let late = |word| HeardBoundary::Marked(MarkedWord::new(word, ClosingMark::Question));
    // Each "?" was decoded on a filler that cleanup took out: a whole
    // segment while "twenty" was held, a segment's last word, and an
    // "hm" spelled like the "H&M" left before it.
    for (text, before) in [
        ("we need twenty", HeardBoundary::Unknown),
        ("um", HeardBoundary::GoesOn),
        ("copies", late("um")),
        ("of the um", HeardBoundary::GoesOn),
        ("file", late("um")),
        ("for H&M hm", HeardBoundary::GoesOn),
        ("stores", late("hm")),
    ] {
        let mut heard = heard(text);
        heard.segment = heard.segment.with_boundary_before(before);
        publisher
            .publish(heard, None, &CancelToken::never())
            .unwrap();
    }
    let whole = Transcript::new("we need twenty copies of the file for H&M stores").unwrap();

    publisher.finish(finished(whole), false).unwrap();

    assert_eq!(
        delivered(&log.entries()),
        "we need 20 copies of the file for H&M stores"
    );
}

#[test]
fn each_streamed_segment_logs_where_its_words_end() {
    let captured = CapturedLogs::start(tracing::Level::INFO);
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = streaming();
    let log = CallLog::default();
    let mut outputs = logged(&log);
    outputs.delivery.start(&settings, &control).unwrap();
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );

    for (text, end) in [("first part", 1_600), ("second part", 16_000)] {
        let mut heard = heard(text);
        heard.span = Some(0..end);
        publisher
            .publish(heard, None, &CancelToken::never())
            .unwrap();
    }

    let log = captured.text();
    let typed: Vec<_> = log
        .lines()
        .filter(|line| line.contains("dictation segment typed"))
        .collect();
    assert_eq!(typed.len(), 2, "{log}");
    assert!(
        typed[0].contains("words=2") && typed[0].contains("spoken_to_ms=100"),
        "{log}"
    );
    assert!(
        typed[1].contains("words=2") && typed[1].contains("spoken_to_ms=1000"),
        "{log}"
    );
}

#[test]
fn a_short_silence_does_not_end_a_streamed_sentence() {
    let control = ExecutionControl::for_test();
    let (events, stages) = stage_events();
    let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
    let log = CallLog::default();
    let mut outputs = logged(&log);
    outputs.delivery.start(&settings, &control).unwrap();
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    // Each segment after the first was decoded with the audio before
    // its cut, so the model heard the sentence so far.
    for (text, ended_before) in [
        ("with the capital character.", HeardBoundary::Unknown),
        ("while it shouldn't.", HeardBoundary::GoesOn),
        ("Ship it.", HeardBoundary::Ended),
    ] {
        let mut heard = heard(text);
        heard.segment = heard.segment.with_boundary_before(ended_before);
        publisher
            .publish(heard, None, &CancelToken::never())
            .unwrap();
    }
    let whole = Transcript::new("unused").unwrap();

    let result = publisher.finish(finished(whole), false).unwrap();

    let said = "with the capital character while it shouldn't. Ship it.";
    assert_eq!(result.finished.transcript.as_str(), said);
    assert_eq!(delivered(&log.entries()), said);
    let announced: Vec<_> = stages
        .try_iter()
        .filter_map(|stage| match stage {
            DictationStage::SegmentTranscribed { text, .. } => Some(text.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(
        announced,
        [
            "with the capital character",
            "while it shouldn't",
            ". Ship it",
            "."
        ]
    );
}

#[test]
fn a_cancelled_press_owes_no_closing_period() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = streaming();
    let log = CallLog::default();
    let mut outputs = Outputs {
        delivery: ScriptedDelivery::default(),
        history: log.history(),
    };
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    let heard = heard("we should.");
    publisher
        .publish(heard, None, &CancelToken::never())
        .unwrap();
    assert!(control.cancel());

    publisher
        .finish(finished(Transcript::new("unused").unwrap()), false)
        .unwrap();

    assert_eq!(segments(&log), ["segment:we should"]);
}

#[test]
fn a_closing_period_that_fails_to_type_does_not_fail_the_press() {
    let refused = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
    let mut outputs = Outputs {
        delivery: ScriptedDelivery {
            on_segment: Box::new({
                let refused = Arc::clone(&refused);
                move |text| {
                    if text == "." {
                        refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return Err(DictationError::DeliveryTargetChanged);
                    }
                    Ok(())
                }
            }),
            ..ScriptedDelivery::default()
        },
        history: (),
    };
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    let heard = heard("we should.");
    publisher
        .publish(heard, None, &CancelToken::never())
        .unwrap();
    let whole = Transcript::new("unused").unwrap();

    let result = publisher.finish(finished(whole), false).unwrap();

    assert_eq!(refused.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(result.finished.transcript.as_str(), "we should.");
}

/// A streaming press that heard "it is twenty" and holds "twenty".
fn holding_twenty<'a, D: DictationDelivery, H: DictationHistory>(
    settings: &DictationSettings,
    control: &'a ExecutionControl,
    events: &'a DictationEventEmitter,
    outputs: &'a mut Outputs<D, H>,
) -> Publisher<'a, 'static, FixedNames, D, H> {
    let mut publisher = Publisher::new(
        settings,
        no_terms(),
        outputs,
        None,
        control,
        events,
        Instant::now(),
    );
    let heard = heard("it is twenty");
    publisher
        .publish(heard, None, &CancelToken::never())
        .unwrap();
    publisher
}

#[test]
fn held_words_are_published_once_the_speaker_pauses() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
    let log = CallLog::default();
    let mut outputs = logged(&log);
    let mut publisher = holding_twenty(&settings, &control, &events, &mut outputs);

    publisher
        .publish_after_pause(Pause::NotYet, Instant::now() + DEFERRED_WAIT)
        .unwrap();
    assert_eq!(segments(&log), ["segment:it is"]);

    publisher
        .publish_after_pause(Pause::Heard, Instant::now())
        .unwrap();
    assert_eq!(segments(&log), ["segment:it is", "segment:20"]);
}

#[test]
fn a_path_split_anywhere_types_whole_before_the_text_after_the_caret() {
    let splits: [&[&'static str]; 2] = [
        &["open src forward slash", "main"],
        &["open src", "forward slash main"],
    ];
    for segments in splits {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let log = CallLog::default();
        let field = FieldWithText::new(log.clone(), Caret::between("", "notes"));
        let mut outputs = Outputs {
            delivery: Cursor::new(field),
            history: log.history(),
        };
        outputs.delivery.start(&settings, &control).unwrap();
        let mut publisher = Publisher::new(
            &settings,
            no_terms(),
            &mut outputs,
            None,
            &control,
            &events,
            Instant::now(),
        );
        for text in segments {
            let heard = heard(text);
            publisher
                .publish(heard, None, &CancelToken::never())
                .unwrap();
        }
        assert_eq!(delivered(&log.entries()), "open src/main", "{segments:?}");
        publisher
            .finish(finished(Transcript::new("unused").unwrap()), false)
            .unwrap();
        let typed: Vec<String> = log
            .entries()
            .into_iter()
            .filter(|entry| entry.starts_with("deliver:") || entry.starts_with("space:"))
            .collect();
        assert_eq!(
            typed,
            ["deliver:open src", "deliver:/main", "space: "],
            "{segments:?}"
        );
    }
}

#[test]
fn the_closing_mark_leaves_the_space_before_the_text_after_the_caret_to_the_end() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
    let log = CallLog::default();
    let field = FieldWithText::new(log.clone(), Caret::between("", "notes"));
    let mut outputs = Outputs {
        delivery: Cursor::new(field),
        history: log.history(),
    };
    outputs.delivery.start(&settings, &control).unwrap();
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );

    publisher
        .publish(heard("we ship."), None, &CancelToken::never())
        .unwrap();
    publisher
        .finish(finished(Transcript::new("unused").unwrap()), false)
        .unwrap();

    let delivered: Vec<String> = log
        .entries()
        .into_iter()
        .filter(|entry| entry.starts_with("deliver:") || entry.starts_with("space:"))
        .collect();
    assert_eq!(delivered, ["deliver:we ship", "deliver:.", "space: "]);
}

#[test]
fn a_pause_leaves_a_slash_waiting_for_its_word() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
    let log = CallLog::default();
    let mut outputs = logged(&log);
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    for text in ["open src forward slash", "main"] {
        let heard = heard(text);
        publisher
            .publish(heard, None, &CancelToken::never())
            .unwrap();
        publisher
            .publish_after_pause(Pause::Heard, Instant::now())
            .unwrap();
    }
    assert_eq!(log.entries(), ["segment:open src", "joined:/main"]);
}

#[test]
fn without_a_speech_map_held_words_wait_out_the_clock() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
    let log = CallLog::default();
    let mut outputs = logged(&log);
    let mut publisher = holding_twenty(&settings, &control, &events, &mut outputs);

    publisher
        .publish_after_pause(Pause::Unjudged, Instant::now())
        .unwrap();
    assert_eq!(segments(&log), ["segment:it is"]);

    publisher
        .publish_after_pause(Pause::Unjudged, Instant::now() + DEFERRED_WAIT)
        .unwrap();
    assert_eq!(segments(&log), ["segment:it is", "segment:20"]);
}

#[test]
fn a_segment_cancelled_while_rewritten_leaves_the_held_words_held() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = streaming();
    let log = CallLog::default();
    let mut outputs = logged(&log);
    let mut publisher = holding_twenty(&settings, &control, &events, &mut outputs);
    let cancel = CancelToken::from_fn(|| true);

    let published = publisher.publish(heard("one"), None, &cancel);

    assert!(matches!(published, Err(DictationError::Cancelled)));
    assert!(publisher.ends.is_deferring());
}

#[test]
fn complete_delivery_keeps_held_words_through_a_pause() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
    let log = CallLog::default();
    let mut outputs = logged(&log);
    let mut publisher = holding_twenty(&settings, &control, &events, &mut outputs);

    publisher
        .publish_after_pause(Pause::Heard, Instant::now() + DEFERRED_WAIT)
        .unwrap();

    assert_eq!(segments(&log), ["segment:it is"]);
}

#[test]
fn complete_delivery_keeps_a_held_mark_whatever_the_next_reading() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
    let log = CallLog::default();
    let mut outputs = logged(&log);
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    for (text, sentence_ended_before) in [
        ("I have twenty.", HeardBoundary::Unknown),
        ("one apple.", HeardBoundary::GoesOn),
    ] {
        let mut heard = heard(text);
        heard.segment = heard.segment.with_boundary_before(sentence_ended_before);
        publisher
            .publish(heard, None, &CancelToken::never())
            .unwrap();
    }

    // The whole transcript, "I have twenty. one apple.", types the same.
    assert_eq!(segments(&log), ["segment:I have", "segment:20. one apple."]);
}

#[test]
fn held_words_that_fail_to_type_fail_the_press() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
    let mut outputs = Outputs {
        delivery: ScriptedDelivery {
            on_segment: Box::new(|text| match text {
                "21" => Err(DictationError::DeliveryTargetChanged),
                _ => Ok(()),
            }),
            on_completed: Box::new(|| panic!("a failed delivery hears no completion")),
            ..ScriptedDelivery::default()
        },
        history: (),
    };
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    let heard = heard("it is twenty one");
    publisher
        .publish(heard, None, &CancelToken::never())
        .unwrap();
    let whole = Transcript::new("unused").unwrap();

    let result = publisher.finish(finished(whole), false);

    assert!(matches!(result, Err(DictationError::DeliveryTargetChanged)));
}

#[test]
fn complete_delivery_publishes_segments_unjoined() {
    let control = ExecutionControl::for_test();
    let events = DictationEventEmitter::unsubscribed();
    let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
    let log = CallLog::default();
    let mut outputs = logged(&log);
    let mut publisher = Publisher::new(
        &settings,
        no_terms(),
        &mut outputs,
        None,
        &control,
        &events,
        Instant::now(),
    );
    for text in ["we should.", "And ship it."] {
        let heard = heard(text);
        publisher
            .publish(heard, None, &CancelToken::never())
            .unwrap();
    }

    assert_eq!(
        log.entries(),
        ["segment:we should.", "segment:And ship it."]
    );
}

#[cfg(feature = "latency-bench")]
#[test]
fn a_piece_marks_its_sources_per_word_only_while_cleanup_keeps_each_word() {
    use aria_kit::marks::Mark;

    for (text, per_word) in [("it is fine", true), ("it um fine", false)] {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = with_cleanup(
            settings(DeliveryMode::Streaming, OutputMode::Insert),
            true,
            false,
        );
        let log = CallLog::default();
        let mut outputs = logged(&log);
        let mut publisher = Publisher::new(
            &settings,
            no_terms(),
            &mut outputs,
            None,
            &control,
            &events,
            Instant::now(),
        );
        let heard = heard(text);

        let seen = marks_of(|| {
            publisher
                .publish(heard, None, &CancelToken::never())
                .unwrap();
        });

        let pieces: Vec<&Mark> = seen
            .iter()
            .filter(|mark| matches!(mark, Mark::Sink { .. }))
            .collect();
        let piece = Mark::Sink {
            piece: 0,
            words: vec![0, 1, 2],
            per_word,
        };
        assert_eq!(pieces, [&piece], "{text}");
    }
}
