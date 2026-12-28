use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_kit::audio::canonical_duration;
use aria_kit::cancel::CancelToken;
#[cfg(feature = "latency-bench")]
use aria_kit::marks;
use aria_kit::transcription::layer::Layer;
use aria_kit::transcription::{
    Attachment, Heard, SegmentCorrector, Sourced, SourcedEnd, Spacing, check_cancelled,
};
use aria_platform::delivery::Caret;
use aria_primitives::error_chain;

use super::failures::{
    log_delivery_error, log_transcription_error, map_delivery_error, stopped_partway,
};
use super::{Boost, Names};
use crate::dictation::caret::Tracking;
use crate::dictation::cursor::PACER_POLL;
use crate::dictation::preview::{Ghost, Preview, caption_suffix};
use crate::dictation::rewrites::{self, CorrectedTranscript, KeptText};
use crate::dictation::{
    CaptionSnapshot, DeliveryMode, DictationDelivery, DictationError, DictationEventEmitter,
    DictationHistory, DictationSettings, DictationStage, ExecutionControl, Held, Paced, PressNames,
    Rewrites, TypingOutcome, Utterance,
};
use crate::hearing::Pause;
use crate::speaker::SpeakerName;
use crate::stt::{Transcript, TranscriptSegment, TranscriptionError};

/// Where a press's text goes. History hears each piece first, so text an app
/// refuses is still on record.
pub(super) struct Outputs<D, H> {
    pub(super) delivery: D,
    pub(super) history: H,
}

impl<D: DictationDelivery, H: DictationHistory> Outputs<D, H> {
    fn segment(&mut self, utterance: Utterance<'_>) -> Result<(), D::Error> {
        self.history.segment(utterance.clone());
        self.delivery.segment(utterance)
    }

    fn close_sentence(&mut self, mark: Utterance<'_>) -> Result<(), D::Error> {
        self.history.segment(mark.clone());
        self.delivery.close_sentence(mark)
    }

    pub(super) fn completed(
        &mut self,
        utterance: Utterance<'_>,
        posted: &mut impl FnMut(Paced, Held),
    ) -> Result<(), D::Error> {
        self.history.completed(utterance.clone());
        self.delivery.completed(utterance, posted)
    }
}

pub(super) struct Publisher<'a, 'b, N, D, H> {
    ends: SegmentEnds<'a, 'b, N>,
    progress: DeliveryProgress<'a>,
    outputs: &'a mut Outputs<D, H>,
}

impl<'a, 'b, N: PressNames, D: DictationDelivery, H: DictationHistory> Publisher<'a, 'b, N, D, H> {
    pub(super) fn new(
        settings: &DictationSettings,
        names: &'a mut Names<'b, N>,
        outputs: &'a mut Outputs<D, H>,
        caret: Option<Tracking>,
        control: &'a ExecutionControl,
        events: &'a DictationEventEmitter,
        started_at: Instant,
    ) -> Self {
        let streaming = settings.delivery_mode == DeliveryMode::Streaming;
        // Complete delivery types the decoder's whole transcript, which
        // keeps every mark.
        // Every correction reads its names first, so a corrector never
        // corrects with the names it starts with.
        let none = rewrites::spoken(None);
        let corrector = if streaming {
            SegmentCorrector::new(none)
        } else {
            SegmentCorrector::keeping_marks(none)
        }
        .with_writing(settings.writing())
        .with_language(settings.stt_language.clone());
        // The corrector drops fillers and repeats, since a stream can split
        // a unit from its number or a repeat across two segments.
        let corrector = if settings.cleanup.drops_fillers() {
            corrector.without_hesitations().without_repeats()
        } else {
            corrector
        };
        Self {
            ends: SegmentEnds::new(corrector, names),
            progress: DeliveryProgress {
                streaming,
                caret,
                ghost: Ghost::new(control.recording_id()),
                preview: Preview::default(),
                heard_to: 0,
                failure: None,
                pending_segments: 0,
                waiting: false,
                #[cfg(feature = "latency-bench")]
                pieces: 0,
                caption: settings
                    .route
                    .delivers()
                    .then(|| CaptionSnapshot::empty(control.recording_id(), false)),
                control,
                events,
                started_at,
            },
            outputs,
        }
    }

    /// The text typed may open with words deferred from an earlier segment and
    /// leave out the last ones in `heard`.
    pub(super) fn publish(
        &mut self,
        heard: Heard,
        speaker: Option<&SpeakerName>,
        cancel: &CancelToken,
    ) -> Result<(), DictationError> {
        // Checked before `push` hands back the words it held: failing after
        // that would lose them.
        check_cancelled(cancel).map_err(|error| {
            log_transcription_error(error, self.progress.control, self.progress.started_at)
        })?;
        let typed = self.ends.push(&heard.segment);
        // The gate dropped its provisional text when it held this segment.
        self.progress.preview.gate.clear();
        self.progress.preview.deferred = self.ends.deferred_words();
        self.progress.heard_to = heard.window.end;
        // A streamed segment of only fillers or deferred words has nothing to type.
        let typed = match typed {
            None => Ok(()),
            Some(typed) => {
                // Words held back end the span, so the typed ones end earlier, at a
                // point no one tracks.
                let spoken_to = heard
                    .span
                    .as_ref()
                    .filter(|_| !self.ends.is_deferring())
                    .map(|span| span.end);
                self.progress
                    .type_text(
                        &typed,
                        heard.window.start,
                        heard.span,
                        spoken_to,
                        speaker,
                        self.outputs,
                    )
                    .or_else(|error| self.progress.undelivered(error))
            }
        };
        self.progress.show_preview(&self.outputs.delivery);
        typed
    }

    /// With no audio to judge, deferred words wait [`DEFERRED_WAIT`] by `now`.
    /// Complete delivery holds them to the end of the press.
    pub(super) fn publish_after_pause(
        &mut self,
        pause: Pause,
        now: Instant,
    ) -> Result<(), DictationError> {
        let paused = match pause {
            Pause::Heard => true,
            Pause::NotYet => false,
            Pause::Unjudged => self.ends.is_overdue(now),
        };
        if !self.progress.streaming || !paused {
            return Ok(());
        }
        let deferred = self.ends.release_paused();
        if deferred.is_none() {
            return Ok(());
        }
        self.progress.preview.deferred = self.ends.deferred_words();
        let published = self.progress.publish_deferred(deferred, self.outputs);
        self.progress.show_preview(&self.outputs.delivery);
        published
    }

    pub(super) fn interrupted(mut self, error: DictationError) -> DictationError {
        // After a failed delivery the drain can skip entire segments. Its
        // ending no longer belongs next to the prefix history received.
        if let Some(failure) = self.progress.failure {
            return match error {
                DictationError::Speaker(_) => error,
                _ => failure,
            };
        }
        if matches!(error, DictationError::Cancelled) || self.progress.control.is_cancelled() {
            return error;
        }
        // Withheld speech can continue the sentence after the supported words.
        let unresolved = matches!(&error, DictationError::TranscriptionIncomplete(_));
        let published = if unresolved {
            self.progress.preview = Preview::default();
            let held = self
                .progress
                .publish_deferred(self.ends.finish().words, self.outputs);
            self.progress.show_preview(&self.outputs.delivery);
            held
        } else {
            self.publish_ends().map(drop)
        };
        if let Err(failure) = published {
            tracing::warn!(%failure, "failed to publish deferred words after a failed press");
        }
        error
    }

    fn publish_ends(self) -> Result<String, DictationError> {
        let Self {
            ends,
            mut progress,
            outputs,
        } = self;
        progress.publish_ends(ends, outputs)
    }

    pub(super) fn finish(
        self,
        finished: CorrectedTranscript,
        own_voice: bool,
    ) -> Result<Dictated, DictationError> {
        let Self {
            ends,
            mut progress,
            outputs,
        } = self;
        let typed = progress.publish_ends(ends, outputs)?;
        progress.finish(typed, finished, own_voice, outputs)
    }

    pub(super) fn boost(&mut self) -> Boost<'_> {
        self.ends.names.boost()
    }

    pub(super) fn announce_vocabulary(&mut self) {
        self.ends.names.announce();
    }

    pub(super) fn served_by(&mut self, engine: &'static str) {
        self.outputs.history.served_by(engine);
    }

    pub(super) fn wants_previews(&self) -> bool {
        self.progress.caption.is_some() || self.progress.streaming
    }

    pub(super) fn provisional(&mut self, text: &str) {
        self.progress.provisional(text, &self.outputs.delivery);
    }

    pub(super) fn advance(&mut self, now: Instant) {
        self.progress.advance(now, &mut self.outputs.delivery);
    }

    pub(super) fn next_due(&self, now: Instant) -> Option<Instant> {
        self.progress.next_due(now, &self.outputs.delivery)
    }

    pub(super) fn correct_whole<L: Layer>(
        &mut self,
        kept: KeptText,
        settings: &DictationSettings,
        rewrites: &Rewrites<L>,
        cancel: &CancelToken,
    ) -> Result<CorrectedTranscript, TranscriptionError> {
        self.ends.vocabulary();
        let names = &mut *self.ends.names;
        names.corrections.finish(
            kept,
            settings.correction(names.current.as_deref()),
            rewrites,
            cancel,
        )
    }
}

/// What a stream holds back at each segment's end, the closing mark and
/// words the next segment may still change, with when it began to hold
/// them.
struct SegmentEnds<'a, 'b, N> {
    corrector: SegmentCorrector<'a>,
    names: &'a mut Names<'b, N>,
    /// When a segment last left words deferred, so a pause is noticed.
    deferred_since: Option<Instant>,
}

impl<'a, 'b, N: PressNames> SegmentEnds<'a, 'b, N> {
    fn new(corrector: SegmentCorrector<'a>, names: &'a mut Names<'b, N>) -> Self {
        Self {
            corrector,
            names,
            deferred_since: None,
        }
    }

    fn vocabulary(&mut self) {
        let next = self.names.press.names();
        // After every read, so the last readiness sent is the one the
        // correction used, the press's final correction included.
        self.names.announce();
        let changed = !self
            .names
            .current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &next));
        if changed {
            self.corrector.set_vocabulary(Arc::clone(&next));
            self.names.current = Some(next);
        }
    }

    fn push(&mut self, segment: &TranscriptSegment) -> Option<Sourced> {
        self.vocabulary();
        let started = Instant::now();
        let typed = self.corrector.push_sourced(segment, segment.as_str());
        self.names.corrections.record(started.elapsed());
        self.deferred_since = self.corrector.is_holding().then(Instant::now);
        typed
    }

    /// Releases deferred words after a pause. "cd forward slash" keeps
    /// waiting for its next word, and its wait starts over.
    fn release_paused(&mut self) -> Option<Sourced> {
        let holding = self.corrector.is_holding();
        if holding {
            self.vocabulary();
        }
        let started = holding.then(Instant::now);
        let released = self.corrector.release_paused_sourced();
        let still_holding = self.corrector.is_holding();
        if let Some(started) = started
            && !still_holding
        {
            self.names.corrections.record(started.elapsed());
        }
        self.deferred_since = still_holding.then(Instant::now);
        released
    }

    fn is_deferring(&self) -> bool {
        self.corrector.is_holding()
    }

    fn deferred_words(&self) -> Option<String> {
        self.corrector.deferred_words()
    }

    /// Everything typed so far, without what is still deferred.
    fn text(&self) -> &str {
        self.corrector.text()
    }

    /// What the last segment still owes, corrected with the best names
    /// ready now.
    fn finish(mut self) -> SourcedEnd {
        let holding = self.corrector.is_holding();
        if holding {
            self.vocabulary();
        }
        let started = holding.then(Instant::now);
        let ended = self.corrector.finish_sourced();
        if let Some(started) = started {
            self.names.corrections.record(started.elapsed());
        }
        ended
    }

    /// Whether the deferred words have waited [`DEFERRED_WAIT`] by `now`.
    fn is_overdue(&self, now: Instant) -> bool {
        self.deferred_since
            .is_some_and(|since| now.duration_since(since) >= DEFERRED_WAIT)
    }
}

/// How long the audio stays silent before deferred words go out, or, with no
/// detector, how long they wait. By then the speaker has moved on.
pub(super) const DEFERRED_WAIT: Duration = Duration::from_millis(1500);

struct DeliveryProgress<'a> {
    streaming: bool,
    caret: Option<Tracking>,
    ghost: Ghost,
    preview: Preview,
    /// Where the last segment was decoded through: where its deferred mark
    /// lands.
    heard_to: u64,
    failure: Option<DictationError>,
    // One post can deliver several previously announced segments.
    pending_segments: usize,
    waiting: bool,
    #[cfg(feature = "latency-bench")]
    pieces: u64,
    caption: Option<CaptionSnapshot>,
    control: &'a ExecutionControl,
    events: &'a DictationEventEmitter,
    started_at: Instant,
}

impl DeliveryProgress<'_> {
    /// A streamed delivery that failed stops the press, which still drains
    /// for history. Any other delivery fails at once.
    fn undelivered(&mut self, error: DictationError) -> Result<(), DictationError> {
        if !self.streaming {
            return Err(error);
        }
        self.give_up(error);
        Ok(())
    }

    /// Publishes the deferred words `held`, corrected as a last segment. A
    /// failure fails the press, as it does for any segment.
    fn publish_deferred<D: DictationDelivery, H: DictationHistory>(
        &mut self,
        held: Option<Sourced>,
        outputs: &mut Outputs<D, H>,
    ) -> Result<(), DictationError> {
        let Some(held) = held else {
            return Ok(());
        };
        // Deferred words close the last segment, so they end where it was heard to.
        self.type_text(
            &held,
            self.heard_to,
            None,
            Some(self.heard_to),
            None,
            outputs,
        )
        .or_else(|error| self.undelivered(error))
    }

    /// Publishes what the last segment still owes once nothing follows: its
    /// deferred words, then its closing mark. Returns everything the press
    /// typed. A cancelled press owes nothing.
    fn publish_ends<N: PressNames, D: DictationDelivery, H: DictationHistory>(
        &mut self,
        ends: SegmentEnds<'_, '_, N>,
        outputs: &mut Outputs<D, H>,
    ) -> Result<String, DictationError> {
        if self.control.is_cancelled() {
            return Ok(ends.text().to_owned());
        }
        let end = ends.finish();
        self.preview = Preview::default();
        let held = self.publish_deferred(end.words, outputs);
        self.close_last_sentence(end.mark, outputs);
        self.show_preview(&outputs.delivery);
        held.map(|()| end.text)
    }

    /// Types `typed` at `at`. The error is a delivery that failed, already
    /// logged.
    fn type_text<D: DictationDelivery, H: DictationHistory>(
        &mut self,
        typed: &Sourced,
        at: u64,
        span: Option<std::ops::Range<u64>>,
        spoken_to: Option<u64>,
        speaker: Option<&SpeakerName>,
        outputs: &mut Outputs<D, H>,
    ) -> Result<(), DictationError> {
        if self.failure.is_some() {
            return Ok(());
        }
        let text = &typed.punctuated.text;
        let spacing = typed.punctuated.spacing;
        // History keeps no names for dictation: the ring shows them.
        let utterance = Utterance {
            spacing,
            ..Utterance::new(text, None, at, span)
        };
        #[cfg(feature = "latency-bench")]
        let utterance = utterance.with_piece(self.next_piece(typed));
        let typing = Instant::now();
        if let Err(error) = outputs.segment(utterance) {
            return Err(self.delivery_failed(error, &outputs.delivery));
        }
        let typed_at = Instant::now();
        let held = outputs.delivery.held();
        self.announce(text, spacing, speaker, held);
        // Queued text lands later, on a retry, so it was not typed here.
        if self.streaming && held == Held::Nothing {
            // After the text and its announcement, so neither waits on the log.
            tracing::info!(
                stage = "delivery",
                words = text.split_whitespace().count(),
                elapsed_ms = typed_at.duration_since(self.started_at).as_millis(),
                typing_ms = typed_at.duration_since(typing).as_millis(),
                spoken_to_ms = spoken_to.map(|end| canonical_duration(end).as_millis()),
                "dictation segment typed"
            );
        } else if self.streaming && held == Held::OnPacer {
            tracing::info!(
                stage = "delivery",
                words = text.split_whitespace().count(),
                elapsed_ms = typed_at.duration_since(self.started_at).as_millis(),
                spoken_to_ms = spoken_to.map(|end| canonical_duration(end).as_millis()),
                "dictation segment paced"
            );
        }
        Ok(())
    }

    fn delivery_failed<D: DictationDelivery>(
        &self,
        error: D::Error,
        delivery: &D,
    ) -> DictationError {
        let error = stopped_partway(map_delivery_error(error, self.control), delivery);
        log_delivery_error(self.started_at.elapsed(), error)
    }

    /// Stops listening, then drains without typing, so history keeps
    /// everything said up to here.
    fn give_up(&mut self, error: DictationError) {
        self.control.request_recording_stop();
        self.failure = Some(error);
        if let Some(cleared) = self.ghost.clear() {
            self.events.emit(cleared);
        }
    }

    fn next_due<D: DictationDelivery>(&self, now: Instant, delivery: &D) -> Option<Instant> {
        if let Some(due) = delivery.next_due(now) {
            return Some(due);
        }
        if self.streaming
            && self.failure.is_none()
            && !self.waiting
            && self.ghost.needs_placement()
            && delivery
                .backlog()
                .is_some_and(|backlog| backlog.keep_placement)
        {
            return Some(now + PACER_POLL);
        }
        None
    }

    fn place_ghost_if_ready<D: DictationDelivery>(&mut self, delivery: &D) {
        if self.ghost.needs_placement()
            && !self.waiting
            && !delivery
                .backlog()
                .is_some_and(|backlog| backlog.keep_placement)
        {
            self.show_preview(delivery);
        }
    }

    fn advance<D: DictationDelivery>(&mut self, now: Instant, delivery: &mut D) {
        if !self.streaming || self.failure.is_some() {
            return;
        }
        self.place_ghost_if_ready(delivery);
        let paced = match delivery.advance(now) {
            Ok(paced) => paced,
            Err(error) => {
                let error = self.delivery_failed(error, delivery);
                self.give_up(error);
                return;
            }
        };
        if paced.text.is_empty()
            && self.ghost.is_placed()
            && delivery.placement_revoked()
            && let Some(cleared) = self.ghost.clear()
        {
            self.events.emit(cleared);
        }
        self.progress(paced, delivery.held());
        self.place_ghost_if_ready(delivery);
    }

    fn progress(&mut self, paced: Paced, held: Held) {
        if paced.dropped_mark {
            self.pending_segments = self.pending_segments.saturating_sub(1);
            if let Some(cleared) = self.ghost.clear() {
                self.events.emit(cleared);
            }
        } else if !paced.text.is_empty() || paced.moved {
            if let Some(caret) = &self.caret {
                caret.posted();
            }
            if let Some(ghost) = self.ghost.follow(&paced, &self.preview.text()) {
                self.events.emit(ghost);
            }
        }
        if self.pending_segments != 0 {
            self.report_delivery(held, paced.segments);
        }
    }

    /// Types the mark the last segment owes. A failure is only logged,
    /// unless queued words were still waiting: they can't land then, so the
    /// press fails.
    fn close_last_sentence<D: DictationDelivery, H: DictationHistory>(
        &mut self,
        mark: Option<Sourced>,
        outputs: &mut Outputs<D, H>,
    ) {
        let Some(mark) = mark else {
            return;
        };
        if self.failure.is_some() {
            return;
        }
        let utterance = Utterance {
            spacing: mark.punctuated.spacing,
            ..Utterance::new(&mark.punctuated.text, None, self.heard_to, None)
        };
        #[cfg(feature = "latency-bench")]
        let utterance = utterance.with_piece(self.next_piece(&mark));
        let words_waited = outputs.delivery.held() != Held::Nothing;
        if let Err(error) = outputs.close_sentence(utterance) {
            if words_waited {
                self.failure = Some(self.delivery_failed(error, &outputs.delivery));
                return;
            }
            let error: DictationError = error.into();
            tracing::warn!(
                error = %error_chain(&error),
                "closing period not typed"
            );
            return;
        }
        self.announce(
            &mark.punctuated.text,
            mark.punctuated.spacing,
            None,
            outputs.delivery.held(),
        );
    }

    #[cfg(feature = "latency-bench")]
    fn next_piece(&mut self, typed: &Sourced) -> u64 {
        let piece = self.pieces;
        self.pieces += 1;
        marks::sink(piece, typed.sources(), typed.pairs_per_word());
        piece
    }

    fn announce(
        &mut self,
        text: &str,
        spacing: Spacing,
        speaker: Option<&SpeakerName>,
        held: Held,
    ) {
        if let Some(caption) = &mut self.caption {
            let spaced = Caret::between(&caption.finalized, "").insert_with(text, spacing);
            caption.finalized = caption_suffix(&format!("{}{spaced}", caption.finalized));
            caption.provisional = caption_suffix(&self.preview.text());
            self.events.emit(caption.clone());
        }
        self.events.emit(DictationStage::SegmentTranscribed {
            text: Arc::from(text),
            speaker: speaker.cloned(),
        });
        if self.streaming {
            self.pending_segments += 1;
            self.report_delivery(held, 0);
        }
    }

    fn report_delivery(&mut self, held: Held, paced: usize) {
        match held {
            Held::OnField => {}
            Held::OnPacer => {
                let posted = paced.min(self.pending_segments);
                self.pending_segments -= posted;
                report_posted(self.events, posted);
            }
            Held::OnPerson => {
                if !self.waiting {
                    self.waiting = true;
                    self.events.emit(DictationStage::SegmentQueued);
                    self.ghost.hidden();
                }
            }
            Held::Nothing => {
                self.waiting = false;
                report_posted(self.events, std::mem::take(&mut self.pending_segments));
            }
        }
    }

    /// `typed` is every segment's text, spaced as the cursor typed it. Text
    /// that failed to type counts too, so no word is lost.
    fn finish<D: DictationDelivery, H: DictationHistory>(
        mut self,
        typed: String,
        finished: CorrectedTranscript,
        own_voice: bool,
        outputs: &mut Outputs<D, H>,
    ) -> Result<Dictated, DictationError> {
        if !self.streaming {
            return Ok(Dictated {
                finished,
                own_voice,
                _caret: self.caret.take(),
            });
        }
        let transcript = Transcript::new(typed)
            .map_err(|error| log_transcription_error(error, self.control, self.started_at))?;
        if outputs.delivery.held() == Held::OnPacer && self.failure.is_none() {
            self.preview = Preview::default();
            self.show_preview(&outputs.delivery);
        }
        let utterance = Utterance::anonymous(transcript.as_str());
        if let Some(error) = self.failure {
            outputs.history.completed(utterance);
            return Err(error);
        }
        outputs
            .completed(utterance, &mut |paced, held| self.progress(paced, held))
            .map_err(|error| self.delivery_failed(error, &outputs.delivery))?;
        if self.pending_segments != 0
            && outputs
                .delivery
                .typed()
                .is_some_and(|typed| typed.outcome == TypingOutcome::Inserted)
        {
            self.report_delivery(outputs.delivery.held(), 0);
        }
        tracing::info!(
            stage = "delivery",
            status = "completed",
            elapsed_ms = self.started_at.elapsed().as_millis(),
            "dictation streaming delivery completed"
        );
        Ok(Dictated {
            finished: CorrectedTranscript {
                transcript,
                attachment: Attachment::default(),
            },
            own_voice,
            _caret: None,
        })
    }

    fn provisional<D: DictationDelivery>(&mut self, text: &str, delivery: &D) {
        text.clone_into(&mut self.preview.gate);
        self.show_preview(delivery);
    }

    fn show_preview<D: DictationDelivery>(&mut self, delivery: &D) {
        let preview = self.preview.text();
        let shown = caption_suffix(&preview);
        if let Some(caption) = &mut self.caption
            && caption.provisional != shown
        {
            caption.provisional = Arc::clone(&shown);
            self.events.emit(caption.clone());
        }
        if self.streaming
            && self.failure.is_none()
            && !self.waiting
            && delivery.held() != Held::OnPerson
            && let Some(ghost) = self.ghost.show(
                delivery.backlog(),
                delivery.caret().unwrap_or_default(),
                || delivery.placement(),
                &preview,
            )
        {
            self.events.emit(ghost);
        }
    }
}

pub(super) fn report_posted(events: &DictationEventEmitter, segments: usize) {
    for _ in 0..segments {
        events.emit(DictationStage::SegmentDelivered);
    }
}

/// A press's text once hearing has ended.
pub(super) struct Dictated {
    pub(super) finished: CorrectedTranscript,
    /// Every word typed was the owner's, judged on the whole recording.
    pub(super) own_voice: bool,
    /// Keeps Return focus monitoring alive until Complete delivery disarms Return.
    _caret: Option<Tracking>,
}

#[cfg(test)]
mod tests;
