mod insertion;
mod pacer;
mod watch;

use insertion::{Post, Unit};

use super::execution::{ArmedReturn, TakenReturn};
use super::{
    Backlog, DeliveryMode, DictationDelivery, DictationError, DictationSettings, ExecutionControl,
    Held, Paced, ReturnOffer, TargetApplication, Typed, TypingOutcome, Utterance,
};
use aria_kit::transcription::Writing;
use aria_platform::delivery::{
    Caret, DeliveryError, Destination, Finished, Input, OutputMode, Placement, ReturnIntent,
    TargetFocus, TargetPolicy, TextDelivery,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

use insertion::Insertion;
#[cfg(feature = "latency-bench")]
pub use watch::{Attempt, DeliveryWatch, Placed};
use watch::{NO_LAYOUT, Watching};

pub(super) const QUEUE_RETRY: Duration = Duration::from_millis(250);
pub(super) const PACER_POLL: Duration = pacer::POST_INTERVAL;

/// Streaming can queue segments. Complete mode types the transcript once.
/// A transcript-only press binds no target and types nothing.
pub struct Cursor<D: TextDelivery> {
    /// Shared with the offered Return, which presses after the press ends.
    delivery: Arc<D>,
    watching: Watching,
    session: Option<Session<D>>,
}

struct Target<D: TextDelivery> {
    policy: TargetPolicy,
    prepared: D::Prepared,
    watching: Watching,
}

impl<D: TextDelivery> Target<D> {
    fn prepare(
        policy: &TargetPolicy,
        output: OutputMode,
        delivery: &D,
        control: &ExecutionControl,
        watching: &Watching,
    ) -> Result<Self, DeliveryError> {
        policy.confirm_front(delivery)?;
        let mut prepared = delivery.prepare(output, should_cancel(control))?;
        policy.confirm_front(delivery)?;
        if let Some(undo) = control.undo.get() {
            delivery.track_undo(&mut prepared, undo.insertion());
        }
        Ok(Self {
            policy: policy.clone(),
            prepared,
            watching: watching.clone(),
        })
    }

    fn copy(
        &self,
        text: &str,
        delivery: &D,
        control: &ExecutionControl,
    ) -> Result<TypingOutcome, DeliveryError> {
        // The starting app's overrides don't apply to the clipboard. Exclusions still do.
        if self.policy.excludes(delivery.frontmost().as_ref()) {
            return Err(DeliveryError::ApplicationExcluded);
        }
        let clipboard = delivery.prepare(OutputMode::Copy, should_cancel(control))?;
        self.watching
            .write(delivery, &clipboard, text, &NO_LAYOUT, || {
                delivery.deliver(&clipboard, text, should_cancel(control))
            })
            .map(Into::into)
    }

    fn into_offer(self, delivery: &Arc<D>) -> Option<ReturnOffer>
    where
        D::Prepared: 'static,
    {
        delivery.target_process(&self.prepared)?;
        if !delivery.return_support(&self.prepared).offers() {
            return None;
        }
        let application = delivery.target_application(&self.prepared).cloned();
        let delivery = Arc::clone(delivery);
        Some(ReturnOffer::new(application, move |intent, cancel| {
            self.watching.guarded(&*delivery, &self.prepared, || {
                delivery.press_return(&self.prepared, intent, || cancel.is_cancelled())
            })
        }))
    }
}

#[derive(Clone, Copy)]
enum Plan {
    Complete(OutputMode),
    Streaming(Leftover),
    StreamingSubmit,
}

#[derive(Clone, Copy)]
enum Leftover {
    Clipboard,
    Nowhere,
}

impl Plan {
    fn from_settings(settings: &DictationSettings) -> Result<Self, DeliveryError> {
        if settings.delivery_mode == DeliveryMode::Complete {
            return Ok(Self::Complete(settings.output_mode));
        }
        match settings.output_mode {
            OutputMode::Insert => Ok(Self::Streaming(Leftover::Nowhere)),
            OutputMode::InsertOrCopy => Ok(Self::Streaming(Leftover::Clipboard)),
            OutputMode::InsertAndSubmit => Ok(Self::StreamingSubmit),
            OutputMode::Copy => Err(DeliveryError::InsertionUnsupported),
        }
    }

    fn output(self) -> OutputMode {
        match self {
            Self::Complete(output) => output,
            Self::Streaming(_) => OutputMode::Insert,
            Self::StreamingSubmit => OutputMode::InsertAndSubmit,
        }
    }

    fn streaming_leftover(self) -> Option<Leftover> {
        match self {
            Self::Complete(_) => None,
            Self::Streaming(leftover) => Some(leftover),
            Self::StreamingSubmit => Some(Leftover::Nowhere),
        }
    }

    fn waits_for_focus(self) -> bool {
        matches!(self, Self::Streaming(_))
    }

    fn keeps_queue(self, error: &DeliveryError) -> bool {
        match error {
            DeliveryError::TextSelected | DeliveryError::CaretMoved => {
                !matches!(self, Self::Complete(_))
            }
            DeliveryError::TargetChanged
            | DeliveryError::ApplicationExcluded
            | DeliveryError::NoTextField
            | DeliveryError::FocusUnreadable => self.waits_for_focus(),
            _ => false,
        }
    }
}

struct Session<D: TextDelivery> {
    target: Target<D>,
    plan: Plan,
    control: Arc<ExecutionControl>,
    insertion: Insertion,
    clock: PostClock,
    retried: Option<Instant>,
    stage: Stage,
    typed: Option<Typed>,
    return_process: Option<u32>,
}

#[derive(Default)]
struct PostClock {
    #[cfg(test)]
    now: Option<Instant>,
}

impl PostClock {
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.now {
            return now;
        }
        Instant::now()
    }

    fn wait_until(&mut self, due: Instant) -> Instant {
        #[cfg(test)]
        if let Some(now) = &mut self.now {
            *now = (*now).max(due);
            return *now;
        }
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        Instant::now()
    }
}

enum Stage {
    Typing(Option<ArmedReturn>),
    // The last word may still need a space.
    Refused,
    Finished,
    Offer,
}

enum Text<'a> {
    Words(Utterance<'a>),
    ClosingMark(Utterance<'a>),
    Queued,
}

impl<D: TextDelivery> Session<D> {
    fn is_typing(&self) -> bool {
        matches!(self.stage, Stage::Typing(_))
    }

    fn is_streaming(&self) -> bool {
        self.is_typing() && !matches!(self.plan, Plan::Complete(_))
    }

    fn is_queueing(&self) -> bool {
        self.is_typing() && self.insertion.is_queueing()
    }

    fn held(&self) -> Held {
        if self.is_typing() {
            self.insertion.held()
        } else {
            Held::Nothing
        }
    }

    fn start(
        settings: &DictationSettings,
        delivery: &D,
        control: &Arc<ExecutionControl>,
        watching: &Watching,
    ) -> Result<Self, DeliveryError> {
        let plan = Plan::from_settings(settings)?;
        let target = Target::prepare(&settings.target, plan.output(), delivery, control, watching)?;
        let initial = delivery
            .prepared_caret(&target.prepared)
            .unwrap_or_else(|| {
                if plan.waits_for_focus() {
                    delivery.caret(&target.prepared)
                } else {
                    Caret::default()
                }
            });
        let return_process = settings
            .return_sends
            .then(|| delivery.target_process(&target.prepared))
            .flatten();
        let armed = return_process
            .filter(|_| delivery.return_support(&target.prepared).intercepts())
            .map(|process| control.arm_return(process, delivery.initial_focus(&target.prepared)));
        let insertion = match delivery.paces(&target.prepared) {
            Some(input) if !matches!(plan, Plan::Complete(_)) => {
                Insertion::paced(paced_unit(input, settings), Instant::now(), initial)
            }
            _ => Insertion::new(initial),
        };
        Ok(Self {
            target,
            plan,
            control: Arc::clone(control),
            insertion,
            clock: PostClock::default(),
            retried: None,
            stage: Stage::Typing(armed),
            typed: None,
            return_process,
        })
    }

    fn advance(&mut self, now: Instant, delivery: &D) -> Result<Paced, DeliveryError> {
        if self.held() != Held::OnPacer {
            return self.retry(now, delivery);
        }
        let posted =
            self.insertion
                .type_due(now, &self.target, delivery, should_cancel(&self.control));
        match posted {
            Ok(Some((outcome, paced))) => {
                self.posted(outcome, delivery);
                Ok(paced)
            }
            Ok(None) => Ok(Paced::default()),
            Err(DeliveryError::Cancelled) => {
                Err(self.refuse(DeliveryError::Cancelled, self.insertion.has_words()))
            }
            Err(error) if !self.insertion.has_words() => {
                if !self.plan.keeps_queue(&error) {
                    let _ = self.refuse(error, false);
                    tracing::warn!("closing period not typed");
                }
                Ok(self.insertion.discard_mark())
            }
            Err(error) if self.plan.keeps_queue(&error) => {
                self.hold_for_person();
                Ok(Paced::default())
            }
            Err(error) => Err(self.refuse(error, true)),
        }
    }

    fn next_due(&self, now: Instant, delivery: &D) -> Option<Instant> {
        if !self.is_typing() {
            return None;
        }
        self.insertion.next_due(now, &self.target, delivery)
    }

    fn drain(
        &mut self,
        delivery: &D,
        posted: &mut impl FnMut(Paced, Held),
    ) -> Result<(), DeliveryError> {
        self.insertion.hurry(self.clock.now());
        while let Some(due) = self.next_due(self.clock.now(), delivery) {
            if self.control.should_stop() {
                return Err(DeliveryError::Cancelled);
            }
            let now = self.clock.wait_until(due);
            let paced = self.advance(now, delivery)?;
            if paced != Paced::default() {
                posted(paced, self.held());
            }
        }
        Ok(())
    }

    fn hold_for_person(&mut self) {
        self.insertion.hold_for_person();
        self.hold_return();
    }

    fn hold_return(&self) {
        if let Stage::Typing(Some(armed)) = &self.stage {
            armed.hold_for_person();
        }
    }

    fn posted(&mut self, outcome: TypingOutcome, delivery: &D) {
        if self.typed.is_none()
            && outcome == TypingOutcome::Inserted
            && let Some(undo) = self.control.undo.get()
        {
            undo.inserted();
        }
        if let Some(process) = self.return_process
            && outcome == TypingOutcome::Inserted
            && let Stage::Typing(armed) = &mut self.stage
        {
            let focus = delivery.posted_focus(&self.target.prepared);
            // A terminal can show that its caret moves only after a post.
            // Focus samples alone cannot establish that.
            if !delivery.return_support(&self.target.prepared).intercepts() {
                if let Some(armed) = armed {
                    armed.hold_for_person();
                }
            } else if let Some(armed) = armed {
                if focus == TargetFocus::Blocked {
                    armed.give_up_taken();
                }
                armed.resume(focus);
            } else {
                *armed = Some(self.control.arm_return(process, focus));
            }
        }
        self.retried = None;
        self.typed = Some(Typed {
            outcome,
            words: None,
        });
    }

    /// A lone mark can fail without failing the press. Report the skipped
    /// automatic Return even then.
    fn refuse(&mut self, error: DeliveryError, has_words: bool) -> DeliveryError {
        self.stage = Stage::Refused;
        if !has_words && self.plan.output() == OutputMode::InsertAndSubmit {
            self.control.drop_submitted_return();
        }
        error
    }

    fn retry(&mut self, now: Instant, delivery: &D) -> Result<Paced, DeliveryError> {
        // Checking a pending insertion must not start the retry timer.
        if !self.is_queueing() || delivery.insertion_pending(&self.target.prepared) {
            return Ok(Paced::default());
        }
        if self
            .retried
            .is_some_and(|at| now.duration_since(at) < QUEUE_RETRY)
        {
            return Ok(Paced::default());
        }
        self.retried = Some(now);
        // Skip field reads while another app has focus. Submission must detect focus loss.
        if self.plan.waits_for_focus()
            && let Some(app) = delivery.target_application(&self.target.prepared)
            && delivery.frontmost().as_ref() != Some(app)
        {
            self.hold_for_person();
            return Ok(Paced::default());
        }
        self.type_text(Text::Queued, delivery)
    }

    fn type_text(&mut self, text: Text<'_>, delivery: &D) -> Result<Paced, DeliveryError> {
        let streaming = self.is_streaming();
        let prepared = &self.target.prepared;
        if streaming && self.insertion.is_pacing() {
            let is_mark = matches!(text, Text::ClosingMark(_));
            if let Text::Words(words) | Text::ClosingMark(words) = text {
                if !words.text.is_empty()
                    && let Err(error) = delivery.validate(prepared, words.text)
                {
                    let has_words = !is_mark || self.insertion.has_words();
                    return Err(self.refuse(error, has_words));
                }
                self.insertion
                    .enqueue_paced(words, is_mark, &self.clock, || delivery.caret(prepared));
                return Ok(Paced::default());
            }
        }
        let (next, has_words) = match text {
            Text::Words(words) if streaming && delivery.insertion_pending(prepared) => {
                self.insertion.enqueue(words, Held::OnField);
                return Ok(Paced::default());
            }
            Text::Words(words) => (Some(words), true),
            Text::ClosingMark(mark) => (Some(mark), self.insertion.is_queueing()),
            Text::Queued if !self.insertion.is_queueing() => return Ok(Paced::default()),
            Text::Queued => (None, true),
        };
        let post = if streaming {
            Post::Segment
        } else {
            Post::Whole
        };
        let posted = self.insertion.type_text(
            next.as_ref(),
            &self.target,
            delivery,
            post,
            should_cancel(&self.control),
        );
        match posted {
            Ok((outcome, paced)) => {
                self.posted(outcome, delivery);
                return Ok(paced);
            }
            Err(error) if self.plan.keeps_queue(&error) => match next {
                Some(utterance) if has_words => {
                    self.insertion.enqueue(utterance, Held::OnPerson);
                    self.hold_return();
                }
                Some(_) => return Err(error),
                None => self.hold_for_person(),
            },
            Err(error) => return Err(self.refuse(error, has_words)),
        }
        Ok(Paced::default())
    }

    fn leave_queue(&mut self, leftover: Leftover, delivery: &D) -> Result<(), DeliveryError> {
        let text = self.insertion.take_leftover();
        let text = text.trim_matches(' ');
        if text.is_empty() {
            return Ok(());
        }
        let outcome = match leftover {
            Leftover::Nowhere => TypingOutcome::NotTyped,
            Leftover::Clipboard => self.target.copy(text, delivery, &self.control)?,
        };
        self.typed = Some(Typed {
            outcome,
            words: Some(text.split_whitespace().count() as u32),
        });
        Ok(())
    }

    fn complete(
        &mut self,
        utterance: Utterance<'_>,
        delivery: &D,
        posted: &mut impl FnMut(Paced, Held),
    ) -> Result<(), DeliveryError> {
        match self.plan.streaming_leftover() {
            None => {
                self.type_text(Text::Words(utterance), delivery)?;
            }
            Some(leftover) => {
                self.drain(delivery, posted)?;
                if !self.is_typing() {
                    return Ok(());
                }
                let retried = self.type_text(Text::Queued, delivery)?;
                if retried.segments > 0 {
                    posted(retried, self.held());
                }
                if let Err(error) = self.leave_queue(leftover, delivery) {
                    self.stage = Stage::Refused;
                    return Err(error);
                }
            }
        }
        let closed = self.insertion.type_closing_space(&self.target, delivery);
        if matches!(closed, Ok(true))
            && let Stage::Typing(Some(armed)) = &self.stage
            && delivery.posted_focus(&self.target.prepared) == TargetFocus::Blocked
        {
            armed.give_up_taken();
        }
        // Disarm first so the next Return reaches the app.
        let taken = self.disarm();
        self.stage = Stage::Finished;
        let Some(typed) = self.typed else {
            return Ok(());
        };
        if typed.outcome != TypingOutcome::Inserted || closed.is_err() {
            if self.plan.output() == OutputMode::InsertAndSubmit {
                self.control.drop_submitted_return();
            }
            return Ok(());
        }
        let finished = self.insertion.following(&self.target, delivery, |_| {
            self.target
                .watching
                .guarded(delivery, &self.target.prepared, || {
                    delivery.finish(&self.target.prepared, should_cancel(&self.control))
                })
        });
        match finished {
            Err(DeliveryError::Cancelled) => return Err(DeliveryError::Cancelled),
            Err(error) => {
                tracing::warn!(%error, "submission typed the text but pressed no Return");
                match taken {
                    Some(taken) => self.press_return(taken, delivery),
                    None => self.control.drop_submitted_return(),
                }
            }
            Ok(Finished::Submitted) => {
                if let Some(taken) = taken {
                    taken.mark_pressed();
                }
            }
            Ok(Finished::Typed) => {
                if let Some(taken) = taken {
                    self.press_return(taken, delivery);
                } else if self.plan.output() == OutputMode::Insert && self.insertion.is_after_text()
                {
                    self.stage = Stage::Offer;
                }
            }
        }
        Ok(())
    }

    fn disarm(&mut self) -> Option<TakenReturn> {
        self.return_process = None;
        match &mut self.stage {
            Stage::Typing(armed) => armed.take().and_then(ArmedReturn::finish),
            _ => None,
        }
    }

    fn press_return(&mut self, taken: TakenReturn, delivery: &D) {
        if self.control.should_stop() {
            return;
        }
        if taken.is_given_up() {
            tracing::warn!("a suggestion was open; the Return the person pressed was not pressed");
            return;
        }
        match self.insertion.following(&self.target, delivery, |_| {
            self.target
                .watching
                .guarded(delivery, &self.target.prepared, || {
                    delivery.press_return(
                        &self.target.prepared,
                        ReturnIntent::Asked,
                        should_cancel(&self.control),
                    )
                })
        }) {
            Ok(()) => taken.mark_pressed(),
            Err(error) => tracing::warn!(%error, "the Return the person pressed was not pressed"),
        }
    }

    fn target_application(&self, delivery: &D) -> Option<TargetApplication> {
        let application = delivery.target_application(&self.target.prepared)?;
        let typed_whole = matches!(self.stage, Stage::Finished | Stage::Offer)
            && self
                .typed
                .is_some_and(|typed| typed.outcome == TypingOutcome::Inserted)
            // A focus change can send the last keys to another app.
            && delivery.frontmost().as_ref() == Some(application);
        let application = application.clone();
        Some(if typed_whole {
            TargetApplication::TypedWhole(application)
        } else {
            TargetApplication::Intended(application)
        })
    }

    fn finish_incomplete(mut self, error: &DictationError, delivery: &D) -> usize {
        // Hearing has released the focus watch. Cleanup can still post words,
        // but must neither take another key nor arm Return for the first time.
        let taken = self.disarm();
        let queued = self.insertion.queued_segments();
        // Preserve the original error. Never submit a partial transcript.
        if !matches!(error, DictationError::Cancelled)
            && !self.control.should_stop()
            && matches!(self.held(), Held::OnField | Held::OnPacer)
            && let Err(error) = self.type_text(Text::Queued, delivery)
        {
            tracing::warn!(%error, "could not type queued words after dictation failed");
        }
        // Cancelling must not join the last word to the next one.
        let _ = self.insertion.type_closing_space(&self.target, delivery);
        if let Some(taken) = taken
            && matches!(error, DictationError::NoSpeech)
            && self.typed.is_none()
            && queued == 0
            && (self.plan.waits_for_focus()
                || delivery.prepared_caret(&self.target.prepared).is_some())
        {
            self.press_return(taken, delivery);
        }
        queued - self.insertion.queued_segments()
    }
}

impl<D: TextDelivery> Cursor<D> {
    #[cfg(test)]
    pub(super) fn set_post_time(&mut self, now: Instant) {
        self.session.as_mut().unwrap().clock.now = Some(now);
    }

    pub fn new(delivery: D) -> Self {
        Self {
            delivery: Arc::new(delivery),
            watching: Watching::default(),
            session: None,
        }
    }

    #[cfg(feature = "latency-bench")]
    #[must_use]
    pub fn with_watch(mut self, watch: Arc<dyn DeliveryWatch>) -> Self {
        self.watching = Watching::new(watch);
        self
    }
}

#[deny(clippy::missing_trait_methods)]
impl<D: TextDelivery> DictationDelivery for Cursor<D>
where
    D::Prepared: 'static,
{
    type Error = DeliveryError;
    const STREAMS: bool = D::STREAMS;

    fn start(
        &mut self,
        settings: &DictationSettings,
        control: &Arc<ExecutionControl>,
    ) -> Result<Option<Destination>, DeliveryError> {
        self.session = None;
        if !settings.route.delivers() {
            return Ok(None);
        }
        let session = Session::start(settings, &*self.delivery, control, &self.watching)?;
        let destination = self.delivery.destination(&session.target.prepared);
        self.session = Some(session);
        Ok(destination)
    }

    fn segment(&mut self, utterance: Utterance<'_>) -> Result<(), DeliveryError> {
        if let Some(session) = &mut self.session
            && session.is_streaming()
        {
            session.type_text(Text::Words(utterance), &*self.delivery)?;
        }
        Ok(())
    }

    fn close_sentence(&mut self, mark: Utterance<'_>) -> Result<(), DeliveryError> {
        if let Some(session) = &mut self.session
            && session.is_streaming()
        {
            session.type_text(Text::ClosingMark(mark), &*self.delivery)?;
        }
        Ok(())
    }

    fn completed(
        &mut self,
        utterance: Utterance<'_>,
        posted: &mut impl FnMut(Paced, Held),
    ) -> Result<(), DeliveryError> {
        if let Some(session) = &mut self.session
            && session.is_typing()
        {
            session.complete(utterance, &*self.delivery, posted)?;
        }
        Ok(())
    }

    fn typed(&self) -> Option<Typed> {
        self.session.as_ref()?.typed
    }

    fn target_application(&self) -> Option<TargetApplication> {
        self.session.as_ref()?.target_application(&self.delivery)
    }

    fn held(&self) -> Held {
        self.session.as_ref().map_or(Held::Nothing, Session::held)
    }

    fn advance(&mut self, now: Instant) -> Result<Paced, DeliveryError> {
        match &mut self.session {
            Some(session) => session.advance(now, &*self.delivery),
            None => Ok(Paced::default()),
        }
    }

    fn next_due(&self, now: Instant) -> Option<Instant> {
        self.session.as_ref()?.next_due(now, &*self.delivery)
    }

    fn backlog(&self) -> Option<Backlog> {
        let session = self
            .session
            .as_ref()
            .filter(|session| session.is_streaming())?;
        let prepared = &session.target.prepared;
        Some(Backlog {
            text: session.insertion.backlog()?,
            keep_placement: self.delivery.insertion_pending(prepared)
                && self.delivery.can_reuse_placement(prepared),
        })
    }

    fn placement_revoked(&self) -> bool {
        self.session.as_ref().is_some_and(|session| {
            let prepared = &session.target.prepared;
            session.is_streaming()
                && self.delivery.insertion_pending(prepared)
                && !self.delivery.can_reuse_placement(prepared)
        })
    }

    fn caret(&self) -> Option<Caret> {
        let session = self
            .session
            .as_ref()
            .filter(|session| session.is_streaming())?;
        Some(session.insertion.projected_caret())
    }

    fn placement(&self) -> Option<Placement> {
        let session = self.session.as_ref()?;
        if !session.is_streaming() {
            return None;
        }
        self.delivery.placement(&session.target.prepared)
    }

    fn finish(&mut self) -> Option<ReturnOffer> {
        let mut session = self.session.take()?;
        match session.stage {
            Stage::Offer => session.target.into_offer(&self.delivery),
            Stage::Finished => None,
            // A refused closing mark ends typing without failing the press.
            Stage::Typing(_) | Stage::Refused => {
                session.disarm();
                let _ = session
                    .insertion
                    .type_closing_space(&session.target, &*self.delivery);
                None
            }
        }
    }

    fn interrupt(&mut self, error: &DictationError) -> usize {
        let Some(session) = self.session.take() else {
            return 0;
        };
        match session.stage {
            Stage::Offer | Stage::Finished => 0,
            Stage::Typing(_) | Stage::Refused => session.finish_incomplete(error, &self.delivery),
        }
    }
}

fn should_cancel(control: &ExecutionControl) -> impl Fn() -> bool + '_ {
    || control.should_stop()
}

fn paced_unit(input: Input, settings: &DictationSettings) -> Unit {
    match input {
        Input::Shell => Unit::Letters,
        Input::Field if settings.writing() == Writing::Prose => Unit::Letters,
        Input::Field => Unit::Words,
    }
}

#[cfg(test)]
mod tests {
    use crate::dictation::testing::{
        CallLog, FieldWithText, PlacedDelivery, RecordingDelivery, TYPED_PROCESS, settings,
    };
    use aria_kit::transcription::{Attachment, Caret, Ending, Lead, Spacing};

    use super::*;
    use crate::dictation::ActiveDictation;
    use aria_platform::delivery::{Application, DeliveryOutcome as Posted, ReturnSupport};

    fn cursor() -> (CallLog, Cursor<RecordingDelivery>) {
        let log = CallLog::default();
        let cursor = log.cursor();
        (log, cursor)
    }

    type OnBind = Box<dyn Fn(&Wandering) + Send + Sync>;

    struct PreparedField {
        mode: OutputMode,
        application: Option<Application>,
    }

    /// Types like `RecordingDelivery` until the field goes away, then
    /// refuses as told. A `Copy` target always takes the text.
    struct Wandering {
        delivery: RecordingDelivery,
        refusal: std::sync::Mutex<Option<fn() -> DeliveryError>>,
        /// Refuses the person's Return. The field leaving alone doesn't:
        /// only the app is checked, as with an unreadable field.
        return_refusal: std::sync::Mutex<Option<fn() -> DeliveryError>>,
        submit_refusal: std::sync::Mutex<Option<fn() -> DeliveryError>>,
        front: std::sync::Mutex<Option<Application>>,
        on_bind: Option<OnBind>,
        prepared_caret: Option<Caret>,
        return_support: std::sync::Mutex<ReturnSupport>,
        front_reads: std::sync::atomic::AtomicUsize,
        caret: std::sync::Mutex<Caret>,
        caret_reads: std::sync::atomic::AtomicUsize,
        /// The person moved the caret: posts refuse until it is followed.
        moved: std::sync::atomic::AtomicBool,
        pending: std::sync::atomic::AtomicBool,
        /// The person selected text: posts refuse, and nothing follows.
        selected: std::sync::atomic::AtomicBool,
        paces: Option<Input>,
        popup_open: std::sync::atomic::AtomicBool,
        /// What `popup_open` was at the last post, as the real target keeps it.
        posted_past_popup: std::sync::atomic::AtomicBool,
    }

    impl Wandering {
        fn open_popup(&self, open: bool) {
            self.popup_open
                .store(open, std::sync::atomic::Ordering::Relaxed);
        }

        fn move_caret(&self, to: Caret) {
            *self.caret.lock().unwrap() = to;
            self.moved.store(true, std::sync::atomic::Ordering::Relaxed);
        }

        fn select(&self, selected: bool) {
            self.selected
                .store(selected, std::sync::atomic::Ordering::Relaxed);
        }

        fn set_pending(&self, pending: bool) {
            self.pending
                .store(pending, std::sync::atomic::Ordering::Relaxed);
        }

        fn refuses_caret(&self) -> Result<(), DeliveryError> {
            if self.selected.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(DeliveryError::TextSelected);
            }
            if self.moved.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(DeliveryError::CaretMoved);
            }
            Ok(())
        }

        fn leave(&self, refusal: fn() -> DeliveryError) {
            *self.refusal.lock().unwrap() = Some(refusal);
        }

        fn come_back(&self) {
            *self.refusal.lock().unwrap() = None;
        }
    }

    impl TextDelivery for Wandering {
        type Prepared = PreparedField;
        const DEFAULT_MODE: OutputMode = OutputMode::Insert;
        const OUTLIVES_PROCESS: bool = true;

        fn insertion_pending(&self, _: &PreparedField) -> bool {
            self.pending.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn can_reuse_placement(&self, _: &PreparedField) -> bool {
            self.refusal.lock().unwrap().is_none()
        }

        fn paces(&self, prepared: &PreparedField) -> Option<Input> {
            self.paces.filter(|_| prepared.mode != OutputMode::Copy)
        }

        fn frontmost(&self) -> Option<Application> {
            self.front_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.front.lock().unwrap().clone()
        }

        fn prepare(
            &self,
            mode: OutputMode,
            should_cancel: impl Fn() -> bool,
        ) -> Result<PreparedField, DeliveryError> {
            Ok(PreparedField {
                mode: self.delivery.prepare(mode, should_cancel)?,
                application: self.front.lock().unwrap().clone(),
            })
        }

        fn finish(
            &self,
            prepared: &PreparedField,
            should_cancel: impl Fn() -> bool,
        ) -> Result<Finished, DeliveryError> {
            if prepared.mode == OutputMode::InsertAndSubmit {
                self.refuses_caret()?;
                if let Some(refusal) = *self.submit_refusal.lock().unwrap() {
                    return Err(refusal());
                }
            }
            self.delivery.finish(&prepared.mode, should_cancel)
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
            prepared: &PreparedField,
            text: &str,
            should_cancel: impl Fn() -> bool,
        ) -> Result<Posted, DeliveryError> {
            if prepared.mode == OutputMode::Copy {
                self.delivery.deliver(&prepared.mode, text, should_cancel)?;
                return Ok(Posted::Copied);
            }
            if let Some(refusal) = *self.refusal.lock().unwrap() {
                return Err(refusal());
            }
            self.refuses_caret()?;
            self.posted_past_popup.store(
                self.popup_open.load(std::sync::atomic::Ordering::Relaxed),
                std::sync::atomic::Ordering::Relaxed,
            );
            self.delivery.deliver(&prepared.mode, text, should_cancel)
        }

        fn target_process(&self, prepared: &PreparedField) -> Option<u32> {
            self.delivery.target_process(&prepared.mode)
        }

        fn target_application<'a>(&self, prepared: &'a PreparedField) -> Option<&'a Application> {
            prepared.application.as_ref()
        }

        fn return_support(&self, _prepared: &PreparedField) -> ReturnSupport {
            *self.return_support.lock().unwrap()
        }

        fn posted_focus(&self, _prepared: &PreparedField) -> aria_platform::delivery::TargetFocus {
            if self
                .posted_past_popup
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                aria_platform::delivery::TargetFocus::Blocked
            } else {
                aria_platform::delivery::TargetFocus::Ready
            }
        }

        fn initial_focus(&self, _prepared: &PreparedField) -> aria_platform::delivery::TargetFocus {
            if self.refusal.lock().unwrap().is_none()
                && !self.selected.load(std::sync::atomic::Ordering::Relaxed)
            {
                aria_platform::delivery::TargetFocus::Ready
            } else {
                aria_platform::delivery::TargetFocus::Blocked
            }
        }

        fn press_return(
            &self,
            prepared: &PreparedField,
            intent: ReturnIntent,
            should_cancel: impl Fn() -> bool,
        ) -> Result<(), DeliveryError> {
            if let Some(refusal) = *self.return_refusal.lock().unwrap() {
                return Err(refusal());
            }
            self.refuses_caret()?;
            self.delivery
                .press_return(&prepared.mode, intent, should_cancel)
        }

        fn caret(&self, _prepared: &PreparedField) -> Caret {
            let reads = self
                .caret_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if reads == 0
                && let Some(on_bind) = &self.on_bind
            {
                on_bind(self);
            }
            *self.caret.lock().unwrap()
        }

        fn prepared_caret(&self, _prepared: &PreparedField) -> Option<Caret> {
            self.prepared_caret
        }

        fn follow_caret(&self, _prepared: &PreparedField) -> Result<Option<Caret>, DeliveryError> {
            if self.selected.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(DeliveryError::TextSelected);
            }
            Ok(self
                .moved
                .swap(false, std::sync::atomic::Ordering::Relaxed)
                .then(|| *self.caret.lock().unwrap()))
        }
    }

    fn wandering(log: &CallLog) -> Wandering {
        Wandering {
            delivery: RecordingDelivery {
                log: log.clone(),
                fail: false,
            },
            refusal: std::sync::Mutex::new(None),
            return_refusal: std::sync::Mutex::new(None),
            submit_refusal: std::sync::Mutex::new(None),
            front: std::sync::Mutex::new(None),
            on_bind: None,
            prepared_caret: None,
            return_support: std::sync::Mutex::new(ReturnSupport::OfferAndIntercept),
            front_reads: std::sync::atomic::AtomicUsize::new(0),
            caret: std::sync::Mutex::new(Caret::default()),
            caret_reads: std::sync::atomic::AtomicUsize::new(0),
            moved: std::sync::atomic::AtomicBool::new(false),
            pending: std::sync::atomic::AtomicBool::new(false),
            selected: std::sync::atomic::AtomicBool::new(false),
            paces: None,
            popup_open: std::sync::atomic::AtomicBool::new(false),
            posted_past_popup: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn streaming_at(
        output: OutputMode,
        caret: Caret,
    ) -> (CallLog, Cursor<Wandering>, Arc<ExecutionControl>) {
        let log = CallLog::default();
        let delivery = wandering(&log);
        *delivery.caret.lock().unwrap() = caret;
        let mut cursor = Cursor::new(delivery);
        let control = ExecutionControl::for_test();
        cursor
            .start(&settings(DeliveryMode::Streaming, output), &control)
            .unwrap();
        (log, cursor, control)
    }

    /// A streaming press in `mode` that typed `first`, then lost its field.
    fn left_after(mode: OutputMode, first: Utterance<'_>) -> (CallLog, Cursor<Wandering>) {
        let log = CallLog::default();
        let mut cursor = Cursor::new(wandering(&log));
        let control = ExecutionControl::for_test();
        cursor
            .start(&settings(DeliveryMode::Streaming, mode), &control)
            .unwrap();
        cursor.segment(first).unwrap();
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        (log, cursor)
    }

    fn app(name: &str, bundle_id: &str) -> Application {
        Application {
            name: name.into(),
            bundle_id: Some(bundle_id.into()),
        }
    }

    /// A streamed segment, whose end the next segment may still join.
    fn streamed(text: &str) -> Utterance<'_> {
        Utterance {
            spacing: Spacing {
                ending: Ending::Open,
                ..Spacing::default()
            },
            ..Utterance::anonymous(text)
        }
    }

    fn deferring(text: &str) -> Utterance<'_> {
        Utterance {
            spacing: Spacing {
                ending: Ending::MarkDeferred,
                ..Spacing::default()
            },
            ..Utterance::anonymous(text)
        }
    }

    /// Opens with the mark the segment before deferred.
    fn opened_with_mark(text: &str) -> Utterance<'_> {
        Utterance {
            spacing: Spacing {
                lead: Lead::DeferredEnding,
                ..Spacing::default()
            },
            ..Utterance::anonymous(text)
        }
    }

    #[test]
    fn text_waits_while_no_text_field_has_focus() {
        let refusals: [fn() -> DeliveryError; 2] = [
            || DeliveryError::NoTextField,
            || DeliveryError::FocusUnreadable,
        ];
        for refusal in refusals {
            let (log, mut cursor, _) = streaming_at(OutputMode::Insert, Caret::default());
            cursor.delivery.leave(refusal);

            cursor.segment(Utterance::anonymous("hello")).unwrap();
            assert_eq!(cursor.held(), Held::OnPerson);
            cursor.delivery.come_back();
            cursor.advance(Instant::now()).unwrap();

            assert_eq!(cursor.held(), Held::Nothing);
            assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello"]);
        }
    }

    #[test]
    fn a_retry_types_the_queue_only_once_the_start_app_is_back_in_front() {
        let log = CallLog::default();
        let mut cursor = Cursor::new(wandering(&log));
        *cursor.delivery.front.lock().unwrap() = Some(app("com.notes", "com.notes"));
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::Insert),
                &ExecutionControl::for_test(),
            )
            .unwrap();
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        *cursor.delivery.front.lock().unwrap() = Some(app("com.safari", "com.safari"));
        cursor.segment(Utterance::anonymous("there")).unwrap();

        cursor.delivery.come_back();
        let start = Instant::now();
        cursor.advance(start).unwrap();
        assert_eq!(
            cursor.held(),
            Held::OnPerson,
            "another app is still in front"
        );

        *cursor.delivery.front.lock().unwrap() = Some(app("com.notes", "com.notes"));
        cursor.advance(start + QUEUE_RETRY).unwrap();

        assert_eq!(cursor.held(), Held::Nothing);
        assert_eq!(
            log.entries(),
            ["prepare:Insert", "deliver:hello", "deliver: there"]
        );
    }

    #[test]
    fn a_queue_refused_on_retry_waits_on_the_person_then_types_once() {
        let (log, mut cursor, _) = streaming_at(OutputMode::Insert, Caret::default());
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        cursor.delivery.set_pending(true);
        cursor.segment(Utterance::anonymous("there")).unwrap();
        assert_eq!(cursor.held(), Held::OnField);

        cursor.delivery.set_pending(false);
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        let start = Instant::now();
        cursor.advance(start).unwrap();
        assert_eq!(cursor.held(), Held::OnPerson);

        cursor.delivery.come_back();
        cursor.advance(start + QUEUE_RETRY).unwrap();
        assert_eq!(cursor.held(), Held::Nothing);
        assert_eq!(
            log.entries(),
            ["prepare:Insert", "deliver:hello", "deliver: there"]
        );
    }

    #[test]
    fn only_a_queueing_press_binds_its_field_as_it_starts() {
        for (mode, output, reads) in [
            (DeliveryMode::Streaming, OutputMode::Insert, 1),
            (DeliveryMode::Streaming, OutputMode::InsertAndSubmit, 0),
            (DeliveryMode::Complete, OutputMode::Insert, 0),
        ] {
            let mut cursor = Cursor::new(wandering(&CallLog::default()));
            cursor
                .start(&settings(mode, output), &ExecutionControl::for_test())
                .unwrap();
            assert_eq!(
                cursor
                    .delivery
                    .caret_reads
                    .load(std::sync::atomic::Ordering::Relaxed),
                reads,
                "{mode:?} {output:?}"
            );
        }
    }

    #[test]
    fn settings_chosen_for_the_start_app_still_copy_its_leftover() {
        let notes = app("Notes", "com.notes");
        let log = CallLog::default();
        let mut cursor = Cursor::new(wandering(&log));
        *cursor.delivery.front.lock().unwrap() = Some(notes);
        let mut settings = settings(DeliveryMode::Streaming, OutputMode::InsertOrCopy);
        settings.target.overridden_for = Some("com.notes".into());
        cursor
            .start(&settings, &ExecutionControl::for_test())
            .unwrap();
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        *cursor.delivery.front.lock().unwrap() = Some(app("Safari", "com.safari"));

        cursor.segment(Utterance::anonymous("there")).unwrap();
        cursor
            .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            cursor.typed().map(|typed| typed.outcome),
            Some(TypingOutcome::Copied)
        );
    }

    #[test]
    fn text_queued_while_an_app_with_aria_off_is_in_front_is_never_copied() {
        let log = CallLog::default();
        let mut cursor = Cursor::new(wandering(&log));
        let mut settings = settings(DeliveryMode::Streaming, OutputMode::InsertOrCopy);
        settings.target.excluded = vec!["com.secret".into()];
        cursor
            .start(&settings, &ExecutionControl::for_test())
            .unwrap();
        *cursor.delivery.front.lock().unwrap() = Some(app("Vault", "com.secret"));

        cursor.segment(Utterance::anonymous("hello")).unwrap();
        let ended = cursor.completed(Utterance::anonymous("hello"), &mut |_, _| {});

        assert!(matches!(ended, Err(DeliveryError::ApplicationExcluded)));
        assert_eq!(log.entries(), ["prepare:Insert"]);
    }

    #[test]
    fn the_mark_owed_to_typed_text_is_never_left_behind() {
        for mode in [OutputMode::Insert, OutputMode::InsertOrCopy] {
            let (log, mut cursor) = left_after(mode, deferring("we should"));

            assert!(matches!(
                cursor.close_sentence(opened_with_mark(".")),
                Err(DeliveryError::TargetChanged)
            ));
            assert_eq!(cursor.held(), Held::Nothing);
            cursor.delivery.come_back();
            cursor
                .completed(Utterance::anonymous("we should."), &mut |_, _| {})
                .unwrap();
            let return_offer = cursor.finish();

            assert!(return_offer.is_some());
            assert_eq!(log.entries(), ["prepare:Insert", "deliver:we should"]);
        }
    }

    #[test]
    fn a_refused_mark_allows_submission_only_after_the_selection_clears() {
        enum AfterRefusal {
            Cleared,
            StillSelected,
            Cancelled,
        }
        use AfterRefusal::{Cancelled, Cleared, StillSelected};

        for next in [Cleared, StillSelected, Cancelled] {
            let (log, mut cursor, control) = typed(OutputMode::InsertAndSubmit, deferring("hello"));
            cursor.delivery.select(true);
            assert!(matches!(
                cursor.close_sentence(opened_with_mark(".")),
                Err(DeliveryError::TextSelected)
            ));
            assert_eq!(cursor.held(), Held::Nothing);

            let whole = Utterance::anonymous("hello.");
            match next {
                Cleared => {
                    cursor.delivery.select(false);
                    cursor.completed(whole, &mut |_, _| {}).unwrap();
                    assert_eq!(
                        log.entries(),
                        ["prepare:InsertAndSubmit", "deliver:hello", "submit"]
                    );
                    assert!(!control.return_dropped());
                }
                StillSelected => {
                    cursor.completed(whole, &mut |_, _| {}).unwrap();
                    assert_eq!(log.entries(), ["prepare:InsertAndSubmit", "deliver:hello"]);
                    assert!(control.return_dropped());
                }
                Cancelled => {
                    cursor.delivery.select(false);
                    assert!(control.cancel());
                    assert!(matches!(
                        cursor.completed(whole, &mut |_, _| {}),
                        Err(DeliveryError::Cancelled)
                    ));
                    assert_eq!(log.entries(), ["prepare:InsertAndSubmit", "deliver:hello"]);
                }
            }
        }
    }

    #[test]
    fn text_typed_past_a_suggestion_leaves_the_return_to_the_app() {
        let (log, mut cursor, control) = typed(OutputMode::Insert, Utterance::anonymous("hi @al"));
        cursor.delivery.open_popup(true);
        cursor.segment(Utterance::anonymous("ice")).unwrap();
        assert!(!control.take_return(), "it would choose the suggestion");

        cursor.delivery.open_popup(false);
        cursor.segment(Utterance::anonymous("thanks")).unwrap();
        assert!(control.take_return());
        assert_eq!(log.entries().len(), 4);
    }

    #[test]
    fn a_return_taken_as_a_suggestion_opened_is_dropped_not_sent() {
        let (log, mut cursor, control) = typed(OutputMode::Insert, Utterance::anonymous("hi @al"));
        assert!(control.take_return(), "no look has seen the suggestion yet");
        cursor.delivery.open_popup(true);
        cursor.segment(Utterance::anonymous("thanks")).unwrap();
        assert!(
            control.take_return(),
            "a second Return joins the first, or it would cut the text short"
        );
        // The words closed it, so a Return pressed now would send the draft.
        cursor.delivery.open_popup(false);
        cursor
            .completed(Utterance::anonymous("hi @al thanks"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            log.entries(),
            ["prepare:Insert", "deliver:hi @al", "deliver: thanks"]
        );
        assert!(control.return_dropped());
    }

    #[test]
    fn a_return_pressed_after_the_suggestion_closed_is_sent() {
        let (log, mut cursor, control) = typed(OutputMode::Insert, Utterance::anonymous("hi @al"));
        cursor.delivery.open_popup(true);
        cursor.segment(Utterance::anonymous("thanks")).unwrap();
        cursor.delivery.open_popup(false);
        control.update_focus(
            control.focus_epoch(),
            aria_platform::delivery::TargetFocus::Ready,
        );
        assert!(control.take_return());
        cursor
            .completed(Utterance::anonymous("hi @al thanks"), &mut |_, _| {})
            .unwrap();

        assert_eq!(log.entries().last().map(String::as_str), Some("return"));
        assert!(!control.return_dropped());
    }

    #[test]
    fn a_closing_space_typed_past_a_suggestion_gives_up_the_return() {
        let (log, mut cursor, control) =
            streaming_at(OutputMode::Insert, Caret::between("", "notes"));
        cursor.segment(streamed("open")).unwrap();
        assert!(control.take_return());
        cursor.delivery.open_popup(true);
        cursor
            .completed(Utterance::anonymous("open"), &mut |_, _| {})
            .unwrap();

        assert!(!log.entries().iter().any(|entry| entry == "return"));
        assert!(control.return_dropped());
    }

    #[test]
    fn a_taken_return_survives_a_refused_lone_mark() {
        let (log, mut cursor, control) = typed(OutputMode::Insert, deferring("hello"));
        assert!(control.take_return());
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        assert!(matches!(
            cursor.close_sentence(opened_with_mark(".")),
            Err(DeliveryError::TargetChanged)
        ));
        cursor.delivery.come_back();
        cursor
            .completed(Utterance::anonymous("hello."), &mut |_, _| {})
            .unwrap();

        assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello", "return"]);
        assert!(!control.return_dropped());
    }

    #[test]
    fn losing_the_submission_target_at_the_lone_mark_drops_the_return() {
        let (log, mut cursor, control) = typed(OutputMode::InsertAndSubmit, deferring("hello"));
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        assert!(matches!(
            cursor.close_sentence(opened_with_mark(".")),
            Err(DeliveryError::TargetChanged)
        ));
        cursor.delivery.come_back();
        cursor
            .completed(Utterance::anonymous("hello."), &mut |_, _| {})
            .unwrap();

        assert_eq!(log.entries(), ["prepare:InsertAndSubmit", "deliver:hello"]);
        assert!(control.return_dropped());
    }

    #[test]
    fn a_refused_mark_stays_with_unsent_words() {
        let (log, mut cursor, _) = typed(OutputMode::Insert, streamed("hello"));
        cursor.delivery.set_pending(true);
        cursor.segment(deferring("there")).unwrap();
        cursor.delivery.select(true);
        cursor.close_sentence(opened_with_mark(".")).unwrap();
        assert_eq!(cursor.held(), Held::OnPerson);

        cursor.delivery.select(false);
        cursor.delivery.set_pending(false);
        cursor
            .completed(Utterance::anonymous("hello there."), &mut |_, _| {})
            .unwrap();
        assert_eq!(
            log.entries(),
            ["prepare:Insert", "deliver:hello", "deliver: there."]
        );
    }

    #[test]
    fn copied_text_drops_the_mark_owed_to_typed_text() {
        let (log, mut cursor) = left_after(OutputMode::InsertOrCopy, deferring("we should"));

        cursor.segment(opened_with_mark(". Ship it")).unwrap();
        cursor
            .completed(Utterance::anonymous("we should. Ship it"), &mut |_, _| {})
            .unwrap();

        assert_eq!(log.entries().last().unwrap(), "deliver:Ship it");
        assert_eq!(
            cursor.typed(),
            Some(Typed {
                outcome: TypingOutcome::Copied,
                words: Some(2)
            })
        );
    }

    #[test]
    fn a_caret_read_while_the_field_is_away_does_not_space_the_queue() {
        let (log, mut cursor, _) = streaming_at(OutputMode::Insert, Caret::default());
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        *cursor.delivery.caret.lock().unwrap() = Caret::between("Elsewhere.", "");

        cursor.segment(Utterance::anonymous("hello")).unwrap();
        cursor.delivery.come_back();
        *cursor.delivery.caret.lock().unwrap() = Caret::between("", "");
        cursor.segment(Utterance::anonymous("there")).unwrap();

        assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello there"]);
    }

    #[test]
    fn text_decoded_away_is_typed_with_the_next_segment_once_focus_returns() {
        let (log, mut cursor) = left_after(OutputMode::Insert, Utterance::anonymous("hello"));

        cursor.segment(Utterance::anonymous("there")).unwrap();
        assert_eq!(cursor.held(), Held::OnPerson);
        cursor.delivery.come_back();
        cursor.segment(Utterance::anonymous("again")).unwrap();

        assert_eq!(cursor.held(), Held::Nothing);
        assert_eq!(
            log.entries(),
            ["prepare:Insert", "deliver:hello", "deliver: there again"]
        );
    }

    #[test]
    fn queued_text_is_typed_when_focus_returns_before_the_press_ends() {
        let (log, mut cursor) = left_after(OutputMode::InsertOrCopy, Utterance::anonymous("hello"));

        cursor.segment(Utterance::anonymous("there")).unwrap();
        cursor.delivery.come_back();
        cursor
            .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            log.entries(),
            ["prepare:Insert", "deliver:hello", "deliver: there"]
        );
        assert_eq!(
            cursor.typed().map(|typed| typed.outcome),
            Some(TypingOutcome::Inserted)
        );
    }

    #[test]
    fn text_queued_when_the_press_ends_is_copied_under_insert_or_copy() {
        let (log, mut cursor) = left_after(OutputMode::InsertOrCopy, Utterance::anonymous("hello"));

        cursor.segment(Utterance::anonymous("over there")).unwrap();
        cursor
            .completed(Utterance::anonymous("hello over there"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            log.entries(),
            [
                "prepare:Insert",
                "deliver:hello",
                "prepare:Copy",
                "deliver:over there"
            ]
        );
        assert_eq!(
            cursor.typed(),
            Some(Typed {
                outcome: TypingOutcome::Copied,
                words: Some(2)
            })
        );
    }

    #[test]
    fn plain_insertion_reports_text_queued_at_the_end_as_not_typed() {
        for history in [true, false] {
            let log = CallLog::default();
            let mut cursor = Cursor::new(wandering(&log));
            let mut settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
            settings.history_enabled = history;
            cursor
                .start(&settings, &ExecutionControl::for_test())
                .unwrap();
            cursor.segment(Utterance::anonymous("hello")).unwrap();
            cursor.delivery.leave(|| DeliveryError::TargetChanged);

            cursor.segment(Utterance::anonymous("over there")).unwrap();
            cursor
                .completed(Utterance::anonymous("hello over there"), &mut |_, _| {})
                .unwrap();

            assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello"]);
            assert_eq!(
                cursor.typed(),
                Some(Typed {
                    outcome: TypingOutcome::NotTyped,
                    words: Some(2)
                })
            );
        }
    }

    fn started_in(
        front: &Application,
        delivery: DeliveryMode,
        output: OutputMode,
    ) -> Cursor<Wandering> {
        let mut cursor = Cursor::new(wandering(&CallLog::default()));
        *cursor.delivery.front.lock().unwrap() = Some(front.clone());
        cursor
            .start(&settings(delivery, output), &ExecutionControl::for_test())
            .unwrap();
        cursor
    }

    #[test]
    fn only_text_typed_whole_confirms_its_app() {
        let notes = app("Notes", "com.apple.Notes");
        for (delivery, output, leaves, typed_whole) in [
            (DeliveryMode::Complete, OutputMode::Insert, false, true),
            (DeliveryMode::Complete, OutputMode::Copy, false, false),
            (DeliveryMode::Streaming, OutputMode::Insert, false, true),
            (DeliveryMode::Streaming, OutputMode::Insert, true, false),
        ] {
            let mut cursor = started_in(&notes, delivery, output);
            cursor.segment(Utterance::anonymous("hello")).unwrap();
            if leaves {
                cursor.delivery.leave(|| DeliveryError::TargetChanged);
            }
            cursor.segment(Utterance::anonymous("there")).unwrap();
            cursor
                .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
                .unwrap();

            let target = if typed_whole {
                TargetApplication::TypedWhole(notes.clone())
            } else {
                TargetApplication::Intended(notes.clone())
            };
            assert_eq!(
                cursor.target_application(),
                Some(target),
                "{delivery:?} {output:?}, leaves: {leaves}"
            );
        }
    }

    #[test]
    fn switching_apps_keeps_the_target_but_cannot_confirm_delivery() {
        let notes = app("Notes", "com.apple.Notes");
        let mut cursor = started_in(&notes, DeliveryMode::Complete, OutputMode::Insert);
        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();

        *cursor.delivery.front.lock().unwrap() = Some(app("Slack", "com.tinyspeck.slackmacgap"));

        assert_eq!(
            cursor.target_application(),
            Some(TargetApplication::Intended(notes))
        );
    }

    #[test]
    fn a_press_that_fails_partway_still_names_its_target() {
        let notes = app("Notes", "com.apple.Notes");
        let mut cursor = started_in(&notes, DeliveryMode::Streaming, OutputMode::InsertAndSubmit);
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        cursor.delivery.leave(|| DeliveryError::TargetChanged);

        let error = cursor.segment(Utterance::anonymous("there")).unwrap_err();

        assert!(matches!(error, DeliveryError::TargetChanged));
        assert_eq!(
            cursor.target_application(),
            Some(TargetApplication::Intended(notes))
        );
    }

    #[test]
    fn an_app_with_aria_off_in_front_queues_the_text() {
        let log = CallLog::default();
        let mut cursor = Cursor::new(wandering(&log));
        let mut settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        settings.target.excluded = vec!["com.secret".into()];
        cursor
            .start(&settings, &ExecutionControl::for_test())
            .unwrap();
        *cursor.delivery.front.lock().unwrap() = Some(app("Vault", "com.secret"));

        cursor.segment(Utterance::anonymous("hello")).unwrap();

        assert_eq!(cursor.held(), Held::OnPerson);
        assert_eq!(log.entries(), ["prepare:Insert"]);
    }

    #[test]
    fn a_failed_stream_flushes_only_field_held_words_without_submitting() {
        let (log, mut cursor, control) =
            typed(OutputMode::InsertAndSubmit, Utterance::anonymous("first"));
        cursor.delivery.set_pending(true);
        cursor.segment(Utterance::anonymous("second")).unwrap();
        assert!(control.take_return());
        cursor.interrupt(&DictationError::Transcription(
            crate::stt::TranscriptionError::NoNativeStream,
        ));

        assert_eq!(
            log.entries(),
            [
                "prepare:InsertAndSubmit",
                "deliver:first",
                "deliver: second"
            ]
        );
        assert!(control.return_dropped());
    }

    #[test]
    fn failure_cleanup_lets_return_through_while_flushing_words() {
        let log = CallLog::default();
        let control = ExecutionControl::for_test();
        let active = ActiveDictation::new(Arc::clone(&control));
        let mut delivery = wandering(&log);
        delivery.prepared_caret = Some(Caret::default());
        delivery.on_bind = Some(Box::new(move |_| assert!(!active.take_return())));
        let mut cursor = Cursor::new(delivery);
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::Insert),
                &control,
            )
            .unwrap();
        cursor.delivery.set_pending(true);
        cursor.segment(streamed("first")).unwrap();
        assert_eq!(cursor.held(), Held::OnField);
        cursor.interrupt(&DictationError::DeliveryInterrupted);
        assert_eq!(log.entries(), ["prepare:Insert", "deliver:first"]);
    }

    #[test]
    fn cancelling_does_not_flush_field_held_words() {
        let (log, mut cursor, control) = typed(OutputMode::Insert, Utterance::anonymous("first"));
        cursor.delivery.set_pending(true);
        cursor.segment(Utterance::anonymous("second")).unwrap();
        assert!(control.cancel());
        cursor.interrupt(&DictationError::Cancelled);

        assert_eq!(log.entries(), ["prepare:Insert", "deliver:first"]);
    }

    #[test]
    fn a_slow_post_holds_only_unsent_words_then_follows_the_new_caret_once() {
        for mode in [OutputMode::Insert, OutputMode::InsertAndSubmit] {
            let (log, mut cursor, _) = typed(mode, Utterance::anonymous("hello"));
            cursor.delivery.set_pending(true);
            let now = Instant::now();
            for word in ["one", "two", "three", "four", "five", "six"] {
                cursor.segment(Utterance::anonymous(word)).unwrap();
                cursor.advance(now).unwrap();
            }
            assert_eq!(cursor.held(), Held::OnField);
            assert_eq!(
                log.entries(),
                [&format!("prepare:{mode:?}"), "deliver:hello"]
            );
            cursor.delivery.move_caret(Caret::between("(", ""));
            cursor.delivery.set_pending(false);
            cursor.advance(now).unwrap();
            cursor.advance(now + QUEUE_RETRY).unwrap();
            assert_eq!(cursor.held(), Held::Nothing);
            assert_eq!(
                log.entries(),
                [
                    &format!("prepare:{mode:?}"),
                    "deliver:hello",
                    "deliver:one two three four five six"
                ]
            );
        }
    }

    #[test]
    fn a_caret_the_person_moved_takes_the_next_words() {
        for mode in [OutputMode::Insert, OutputMode::InsertAndSubmit] {
            let (log, mut cursor, _) = typed(mode, Utterance::anonymous("hello"));
            cursor.delivery.move_caret(Caret::between("(", ""));

            cursor.segment(Utterance::anonymous("there")).unwrap();
            cursor.segment(Utterance::anonymous("again")).unwrap();

            assert_eq!(
                log.entries(),
                [
                    &format!("prepare:{mode:?}"),
                    "deliver:hello",
                    "deliver:there",
                    "deliver: again"
                ]
            );
        }
    }

    #[test]
    fn the_mark_owed_to_earlier_text_stays_with_it_when_the_caret_moves() {
        let (log, mut cursor, _) = typed(OutputMode::Insert, deferring("we should"));
        cursor.delivery.move_caret(Caret::between("(", ""));

        cursor.segment(opened_with_mark(". Ship it")).unwrap();

        assert_eq!(
            log.entries(),
            ["prepare:Insert", "deliver:we should", "deliver:Ship it"]
        );
    }

    #[test]
    fn a_moved_caret_keeps_a_leading_mark_the_text_before_never_owned() {
        let (log, mut cursor, _) = typed(OutputMode::Insert, deferring("rename it to main"));
        cursor.delivery.move_caret(Caret::between("(", ""));

        cursor.segment(Utterance::anonymous(".rs now")).unwrap();

        assert_eq!(
            log.entries(),
            [
                "prepare:Insert",
                "deliver:rename it to main",
                "deliver:.rs now"
            ]
        );
    }

    #[test]
    fn a_dropped_owed_mark_leaves_the_words_their_own_spacing() {
        let (log, mut cursor, _) = typed(OutputMode::Insert, deferring("okay"));
        cursor.delivery.move_caret(Caret::between("cd", ""));

        cursor
            .segment(Utterance {
                spacing: Spacing {
                    attachment: Attachment::Spaced,
                    lead: Lead::DeferredEnding,
                    ..Spacing::default()
                },
                ..Utterance::anonymous(". ../src now")
            })
            .unwrap();

        assert_eq!(
            log.entries(),
            ["prepare:Insert", "deliver:okay", "deliver: ../src now"]
        );
    }

    #[test]
    fn a_space_typed_by_hand_before_the_stop_keeps_the_return() {
        for output in [OutputMode::Insert, OutputMode::InsertAndSubmit] {
            let (log, mut cursor, control) = streaming_at(output, Caret::between("", "notes"));
            let active = ActiveDictation::new(Arc::clone(&control));
            if output == OutputMode::Insert {
                assert!(active.take_return());
            }
            cursor.segment(streamed("open")).unwrap();
            cursor.delivery.move_caret(Caret::between("open ", "notes"));

            cursor
                .completed(Utterance::anonymous("open"), &mut |_, _| {})
                .unwrap();

            let pressed = if output == OutputMode::Insert {
                "return"
            } else {
                "submit"
            };
            assert_eq!(
                log.entries(),
                [&format!("prepare:{output:?}"), "deliver:open", pressed]
            );
            assert!(!control.return_dropped());
        }
    }

    /// A streaming press in `output` that typed `first` into its field.
    fn typed(
        output: OutputMode,
        first: Utterance<'_>,
    ) -> (CallLog, Cursor<Wandering>, Arc<ExecutionControl>) {
        let log = CallLog::default();
        let mut cursor = Cursor::new(wandering(&log));
        let control = ExecutionControl::for_test();
        cursor
            .start(&settings(DeliveryMode::Streaming, output), &control)
            .unwrap();
        cursor.segment(first).unwrap();
        (log, cursor, control)
    }

    #[test]
    fn selected_text_holds_the_words_in_every_streaming_output() {
        for output in [OutputMode::Insert, OutputMode::InsertAndSubmit] {
            let (log, mut cursor, _) = typed(output, Utterance::anonymous("hello"));
            cursor.delivery.select(true);

            cursor.segment(Utterance::anonymous("there")).unwrap();
            assert_eq!(cursor.held(), Held::OnPerson);
            cursor.delivery.select(false);
            cursor.delivery.move_caret(Caret::between("(", ""));
            cursor.segment(Utterance::anonymous("again")).unwrap();

            assert_eq!(
                log.entries(),
                [
                    &format!("prepare:{output:?}"),
                    "deliver:hello",
                    "deliver:there again"
                ]
            );
        }
    }

    #[test]
    fn words_held_by_a_selection_to_the_end_are_reported_as_not_typed() {
        for output in [OutputMode::Insert, OutputMode::InsertAndSubmit] {
            let (log, mut cursor, control) = streaming_at(output, Caret::default());
            cursor.segment(Utterance::anonymous("hello")).unwrap();
            cursor.delivery.select(true);

            cursor.segment(Utterance::anonymous("over there")).unwrap();
            cursor
                .completed(Utterance::anonymous("hello over there"), &mut |_, _| {})
                .unwrap();

            assert_eq!(
                log.entries(),
                [&format!("prepare:{output:?}"), "deliver:hello"]
            );
            assert_eq!(
                cursor.typed(),
                Some(Typed {
                    outcome: TypingOutcome::NotTyped,
                    words: Some(2)
                })
            );
            assert_eq!(
                control.return_dropped(),
                output == OutputMode::InsertAndSubmit
            );
        }
    }

    #[test]
    fn the_owed_mark_follows_its_sentence_when_the_caret_comes_back() {
        let (log, mut cursor, _) = typed(OutputMode::Insert, deferring("we should"));
        cursor.delivery.select(true);

        cursor.segment(opened_with_mark(". Ship it")).unwrap();
        cursor.delivery.select(false);
        cursor.segment(Utterance::anonymous("now")).unwrap();

        assert_eq!(
            log.entries(),
            [
                "prepare:Insert",
                "deliver:we should",
                "deliver:. Ship it now"
            ]
        );
    }

    #[test]
    fn words_typed_at_a_followed_caret_restore_the_return_offer() {
        let (log, mut cursor, _) = typed(OutputMode::Insert, deferring("we should"));
        cursor.delivery.select(true);
        cursor.segment(opened_with_mark(". Ship it")).unwrap();
        cursor.delivery.select(false);
        cursor.delivery.move_caret(Caret::between("(", ""));
        cursor.advance(Instant::now()).unwrap();
        cursor
            .completed(Utterance::anonymous("we should. Ship it"), &mut |_, _| {})
            .unwrap();
        let return_offer = cursor.finish();

        let offer = return_offer.unwrap();
        offer
            .press(ReturnIntent::Asked, &aria_kit::cancel::CancelToken::new())
            .unwrap();
        assert_eq!(
            log.entries(),
            [
                "prepare:Insert",
                "deliver:we should",
                "deliver:Ship it",
                "return"
            ]
        );
    }

    #[test]
    fn a_moved_caret_still_gets_the_submission() {
        let (log, mut cursor, _) =
            typed(OutputMode::InsertAndSubmit, Utterance::anonymous("hello"));
        cursor.delivery.move_caret(Caret::between("x", ""));

        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            log.entries(),
            ["prepare:InsertAndSubmit", "deliver:hello", "submit"]
        );
    }

    #[test]
    fn a_lone_owed_mark_after_a_moved_caret_is_dropped_not_typed() {
        let (log, mut cursor, _) = typed(OutputMode::InsertAndSubmit, deferring("hello"));
        cursor.delivery.move_caret(Caret::between("x", ""));

        assert!(matches!(
            cursor.close_sentence(opened_with_mark(".")),
            Err(DeliveryError::CaretMoved)
        ));
        cursor
            .completed(Utterance::anonymous("hello."), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            log.entries(),
            ["prepare:InsertAndSubmit", "deliver:hello", "submit"]
        );
    }

    #[test]
    fn a_moved_caret_still_gets_the_persons_return() {
        let (log, mut cursor, control) = streaming_at(OutputMode::Insert, Caret::default());
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        let active = ActiveDictation::new(Arc::clone(&control));
        assert!(active.take_return());
        cursor.delivery.move_caret(Caret::between("x", ""));

        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();

        assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello", "return"]);
        assert!(!control.return_dropped());
    }

    #[test]
    fn a_hand_edit_after_open_text_still_gets_the_submission() {
        let (log, mut cursor, control) =
            streaming_at(OutputMode::InsertAndSubmit, Caret::between("", "notes"));
        cursor.segment(streamed("open")).unwrap();
        cursor.delivery.move_caret(Caret::between("open ", "notes"));

        cursor.segment(streamed("my")).unwrap();
        cursor
            .completed(Utterance::anonymous("open my"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            log.entries(),
            [
                "prepare:InsertAndSubmit",
                "deliver:open",
                "deliver:my",
                "deliver: ",
                "submit"
            ]
        );
        assert!(!control.return_dropped());
    }

    #[test]
    fn leaving_the_app_ends_a_submitting_press_whose_words_wait_on_a_selection() {
        let log = CallLog::default();
        let mut cursor = Cursor::new(wandering(&log));
        *cursor.delivery.front.lock().unwrap() = Some(app("Messages", "com.apple.MobileSMS"));
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::InsertAndSubmit),
                &control,
            )
            .unwrap();
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        cursor.delivery.select(true);
        cursor.segment(Utterance::anonymous("world")).unwrap();

        *cursor.delivery.front.lock().unwrap() = Some(app("Safari", "com.apple.Safari"));
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        assert!(matches!(
            cursor.advance(Instant::now()),
            Err(DeliveryError::TargetChanged)
        ));
        *cursor.delivery.front.lock().unwrap() = Some(app("Messages", "com.apple.MobileSMS"));
        cursor.delivery.come_back();
        cursor.delivery.select(false);
        cursor.advance(Instant::now()).unwrap();
        cursor
            .completed(Utterance::anonymous("hello world"), &mut |_, _| {})
            .unwrap();

        assert_eq!(log.entries(), ["prepare:InsertAndSubmit", "deliver:hello"]);
    }

    #[test]
    fn a_caret_followed_with_nothing_typed_there_offers_no_return() {
        let (log, mut cursor, _) = typed(OutputMode::Insert, deferring("hello"));
        cursor.delivery.move_caret(Caret::between("x", ""));

        assert!(matches!(
            cursor.close_sentence(opened_with_mark(".")),
            Err(DeliveryError::CaretMoved)
        ));
        cursor
            .completed(Utterance::anonymous("hello."), &mut |_, _| {})
            .unwrap();
        let return_offer = cursor.finish();

        assert!(return_offer.is_none());
        assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello"]);
    }

    #[test]
    fn an_unverified_field_or_submission_ends_typing_instead_of_queueing() {
        let cases: [(OutputMode, fn() -> DeliveryError); 2] = [
            (OutputMode::Insert, || DeliveryError::TargetUnverified),
            (OutputMode::InsertAndSubmit, || DeliveryError::TargetChanged),
        ];
        for (mode, refusal) in cases {
            let (log, mut cursor) = left_after(mode, Utterance::anonymous("hello"));
            cursor.delivery.leave(refusal);

            assert!(cursor.segment(Utterance::anonymous("there")).is_err());
            assert_eq!(cursor.held(), Held::Nothing);
            assert!(!cursor.session.as_ref().unwrap().insertion.is_queueing());
            cursor.delivery.come_back();
            cursor
                .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
                .unwrap();

            assert_eq!(
                log.entries(),
                [&format!("prepare:{mode:?}"), "deliver:hello"]
            );
        }
    }

    #[test]
    fn interrupted_typing_closes_the_last_word_without_pressing_return() {
        let (log, mut cursor, control) =
            streaming_at(OutputMode::InsertAndSubmit, Caret::between("", "notes"));
        cursor.segment(streamed("hello")).unwrap();
        assert!(control.take_return());
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        let error = cursor.segment(streamed("world")).unwrap_err();
        cursor.delivery.come_back();
        cursor
            .completed(Utterance::anonymous("hello world"), &mut |_, _| {})
            .unwrap();
        cursor.interrupt(&error.into());

        assert_eq!(
            log.entries(),
            ["prepare:InsertAndSubmit", "deliver:hello", "deliver: "]
        );
        assert!(control.return_dropped());
    }

    #[test]
    fn auto_submit_follows_complete_or_streaming_delivery_once() {
        for mode in [DeliveryMode::Complete, DeliveryMode::Streaming] {
            let (log, mut cursor) = cursor();
            let control = ExecutionControl::for_test();
            cursor
                .start(&settings(mode, OutputMode::InsertAndSubmit), &control)
                .unwrap();
            cursor.segment(Utterance::anonymous("hello")).unwrap();
            cursor.segment(Utterance::anonymous("there")).unwrap();
            assert!(!log.entries().iter().any(|entry| entry == "submit"));
            cursor
                .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
                .unwrap();
            cursor
                .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
                .unwrap();
            let expected = match mode {
                DeliveryMode::Complete => {
                    vec!["prepare:InsertAndSubmit", "deliver:hello there", "submit"]
                }
                DeliveryMode::Streaming => vec![
                    "prepare:InsertAndSubmit",
                    "deliver:hello",
                    "deliver: there",
                    "submit",
                ],
            };
            assert_eq!(log.entries(), expected);
        }
    }

    #[test]
    fn a_refused_space_keeps_the_joined_text_from_being_submitted() {
        let (log, mut cursor, control) =
            streaming_at(OutputMode::InsertAndSubmit, Caret::between("", "notes"));
        cursor.segment(streamed("hello")).unwrap();
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();
        assert_eq!(log.entries(), ["prepare:InsertAndSubmit", "deliver:hello"]);
        assert!(control.return_dropped());
    }

    #[test]
    fn nothing_is_typed_when_the_overridden_app_is_not_in_front() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        let settings = DictationSettings {
            target: aria_platform::delivery::TargetPolicy {
                overridden_for: Some("com.example.not-in-front".into()),
                excluded: Vec::new(),
            },
            ..settings(DeliveryMode::Complete, OutputMode::InsertAndSubmit)
        };

        let error = cursor
            .start(&settings, &control)
            .err()
            .expect("another app is in front");

        assert!(matches!(error, DeliveryError::TargetChanged));
        assert!(log.entries().is_empty());
    }

    #[test]
    fn failed_streaming_delivery_prevents_submission_at_completion() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::InsertAndSubmit),
                &control,
            )
            .unwrap();
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        Arc::get_mut(&mut cursor.delivery).unwrap().fail = true;
        assert!(cursor.segment(Utterance::anonymous("there")).is_err());
        cursor
            .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
            .unwrap();
        assert_eq!(
            log.entries(),
            ["prepare:InsertAndSubmit", "deliver:hello", "deliver: there"]
        );
    }

    #[test]
    fn a_refused_submission_keeps_the_text_and_drops_the_return() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::InsertAndSubmit),
                &control,
            )
            .unwrap();
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        Arc::get_mut(&mut cursor.delivery).unwrap().fail = true;

        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();
        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            log.entries(),
            ["prepare:InsertAndSubmit", "deliver:hello", "submit"]
        );
        assert_eq!(
            cursor.typed().map(|typed| typed.outcome),
            Some(TypingOutcome::Inserted)
        );
        assert!(control.return_dropped());
    }

    #[test]
    fn a_return_taken_mid_stream_is_pressed_after_the_last_text() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::Insert),
                &control,
            )
            .unwrap();
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        let active = ActiveDictation::new(Arc::clone(&control));
        assert_eq!(active.target_process(), Some(TYPED_PROCESS));

        assert!(active.take_return());
        cursor.segment(Utterance::anonymous("there")).unwrap();
        cursor
            .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            log.entries(),
            [
                "prepare:Insert",
                "deliver:hello",
                "deliver: there",
                "return"
            ]
        );
        assert!(
            !control.take_return(),
            "a finished press lets Return through"
        );
        assert!(!control.return_dropped());
    }

    #[test]
    fn failed_delivery_lets_the_next_return_through() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::Insert),
                &control,
            )
            .unwrap();
        assert!(control.take_return());
        Arc::get_mut(&mut cursor.delivery).unwrap().fail = true;
        assert!(cursor.segment(Utterance::anonymous("hello")).is_err());

        assert!(!control.take_return(), "typing ended with the failure");
        let _ = cursor.completed(Utterance::anonymous("hello"), &mut |_, _| {});
        assert!(!log.entries().iter().any(|entry| entry == "return"));
    }

    #[test]
    fn a_taken_return_under_submission_presses_return_once() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Complete, OutputMode::InsertAndSubmit),
                &control,
            )
            .unwrap();

        assert!(control.take_return());
        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            log.entries(),
            ["prepare:InsertAndSubmit", "deliver:hello", "submit"]
        );
        assert!(!control.return_dropped(), "submission pressed it");
    }

    #[test]
    fn a_refused_submission_leaves_only_the_persons_return_to_press() {
        for takes_return in [true, false] {
            let (log, mut cursor, control) =
                streaming_at(OutputMode::InsertAndSubmit, Caret::default());
            *cursor.delivery.submit_refusal.lock().unwrap() =
                Some(|| DeliveryError::TargetUnverified);
            cursor.segment(Utterance::anonymous("hello")).unwrap();

            assert!(!takes_return || control.take_return());
            cursor
                .completed(Utterance::anonymous("hello"), &mut |_, _| {})
                .unwrap();

            let returns = log.entries().iter().filter(|e| *e == "return").count();
            assert_eq!(returns, usize::from(takes_return));
            assert_eq!(control.return_dropped(), !takes_return);
        }
    }

    #[test]
    fn a_return_during_field_binding_stays_with_the_original_field() {
        for text in [None, Some("hello")] {
            let log = CallLog::default();
            let control = ExecutionControl::for_test();
            let active = ActiveDictation::new(Arc::clone(&control));
            let mut delivery = wandering(&log);
            delivery.on_bind = Some(Box::new(move |_| {
                assert_eq!(active.target_process(), None);
                assert!(!active.take_return());
            }));
            let mut cursor = Cursor::new(delivery);
            cursor
                .start(
                    &settings(DeliveryMode::Streaming, OutputMode::Insert),
                    &control,
                )
                .unwrap();

            if let Some(text) = text {
                cursor.segment(streamed(text)).unwrap();
                cursor
                    .completed(Utterance::anonymous(text), &mut |_, _| {})
                    .unwrap();
                cursor.finish();
                assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello"]);
            } else {
                cursor.interrupt(&DictationError::NoSpeech);
                assert_eq!(log.entries(), ["prepare:Insert"]);
            }
        }
    }

    #[test]
    fn a_return_taken_before_any_text_is_still_pressed() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::Insert),
                &control,
            )
            .unwrap();

        assert!(control.take_return());
        // No speech: the press ends without completing.
        cursor.interrupt(&DictationError::NoSpeech);

        assert_eq!(log.entries(), ["prepare:Insert", "return"]);
        assert!(!control.return_dropped());
    }

    fn start_press(
        delivery: Wandering,
        mode: DeliveryMode,
        output: OutputMode,
    ) -> (Cursor<Wandering>, Arc<ExecutionControl>) {
        let mut cursor = Cursor::new(delivery);
        let control = ExecutionControl::for_test();
        cursor.start(&settings(mode, output), &control).unwrap();
        (cursor, control)
    }

    #[test]
    fn a_prepared_caret_allows_only_the_persons_return_without_speech() {
        for (mode, output) in [
            (DeliveryMode::Complete, OutputMode::Insert),
            (DeliveryMode::Streaming, OutputMode::InsertAndSubmit),
        ] {
            let log = CallLog::default();
            let mut delivery = wandering(&log);
            delivery.prepared_caret = Some(Caret::default());
            let (mut cursor, control) = start_press(delivery, mode, output);
            assert!(control.take_return());
            cursor.interrupt(&DictationError::NoSpeech);
            assert_eq!(&log.entries()[1..], ["return"], "{mode:?} {output:?}");
            assert!(!control.return_dropped());
        }
    }

    #[test]
    fn a_single_post_can_offer_return_without_taking_a_key() {
        for mode in [DeliveryMode::Complete, DeliveryMode::Streaming] {
            let log = CallLog::default();
            let delivery = wandering(&log);
            *delivery.return_support.lock().unwrap() = ReturnSupport::OfferOnly;
            let (mut cursor, control) = start_press(delivery, mode, OutputMode::Insert);
            assert!(!control.take_return());
            cursor.segment(streamed("go")).unwrap();
            assert!(!control.take_return());
            cursor
                .completed(Utterance::anonymous("go"), &mut |_, _| {})
                .unwrap();
            let return_offer = cursor.finish();
            let offer = return_offer.unwrap();
            assert_eq!(log.entries(), ["prepare:Insert", "deliver:go"]);
            offer
                .press(ReturnIntent::Asked, &aria_kit::cancel::CancelToken::new())
                .unwrap();
            assert_eq!(log.entries(), ["prepare:Insert", "deliver:go", "return"]);
        }
    }

    #[test]
    fn a_return_only_the_keyboard_may_press_is_never_offered() {
        for takes_return in [true, false] {
            let log = CallLog::default();
            let delivery = wandering(&log);
            *delivery.return_support.lock().unwrap() = ReturnSupport::InterceptOnly;
            let (mut cursor, control) =
                start_press(delivery, DeliveryMode::Streaming, OutputMode::Insert);
            cursor.segment(streamed("go")).unwrap();
            assert!(!takes_return || control.take_return());
            cursor
                .completed(Utterance::anonymous("go"), &mut |_, _| {})
                .unwrap();
            let return_offer = cursor.finish();

            let pressed = log.entries().iter().any(|entry| entry == "return");
            assert_eq!(pressed, takes_return);
            assert!(return_offer.is_none());
        }
    }

    #[test]
    fn a_text_only_surface_neither_takes_nor_offers_return() {
        for moves in [false, true] {
            let log = CallLog::default();
            let delivery = wandering(&log);
            *delivery.return_support.lock().unwrap() = ReturnSupport::Unavailable;
            let (mut cursor, control) =
                start_press(delivery, DeliveryMode::Streaming, OutputMode::Insert);
            assert!(!control.take_return());
            cursor.segment(streamed("go")).unwrap();
            assert!(!control.take_return());
            if moves {
                *cursor.delivery.return_support.lock().unwrap() = ReturnSupport::OfferAndIntercept;
            }
            cursor.segment(streamed("now")).unwrap();
            assert_eq!(control.take_return(), moves);
            cursor
                .completed(Utterance::anonymous("go now"), &mut |_, _| {})
                .unwrap();
            let return_offer = cursor.finish();
            assert_eq!(
                &log.entries()[..3],
                ["prepare:Insert", "deliver:go", "deliver: now"]
            );
            assert_eq!(log.entries().iter().any(|entry| entry == "return"), moves);
            assert!(return_offer.is_none());
        }
    }

    #[test]
    fn a_return_is_dropped_when_text_was_left_behind() {
        let (log, mut cursor, control) = streaming_at(OutputMode::Insert, Caret::default());
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        assert!(control.take_return());
        cursor.segment(Utterance::anonymous("there")).unwrap();

        cursor
            .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
            .unwrap();

        assert!(
            !log.entries().iter().any(|entry| entry == "return"),
            "the focused field holds something else"
        );
        assert!(control.return_dropped(), "the person hears of it");
    }

    #[test]
    fn a_return_passes_while_words_wait_on_the_person_then_arms_once_flushed() {
        for paces in [None, Some(Input::Shell)] {
            for block in [DeliveryError::TargetChanged, DeliveryError::TextSelected] {
                let log = CallLog::default();
                let mut delivery = wandering(&log);
                delivery.paces = paces;
                let mut cursor = Cursor::new(delivery);
                let control = ExecutionControl::for_test();
                let _recording = control
                    .start_recording(
                        DeliveryMode::Streaming,
                        crate::dictation::TranscriptRoute::Deliver,
                        &crate::dictation::DictationEventEmitter::unsubscribed(),
                    )
                    .unwrap();
                let active = ActiveDictation::new(Arc::clone(&control));
                cursor
                    .start(
                        &settings(DeliveryMode::Streaming, OutputMode::Insert),
                        &control,
                    )
                    .unwrap();
                let start = Instant::now();
                cursor.set_post_time(start);
                match block {
                    DeliveryError::TextSelected => cursor.delivery.select(true),
                    _ => cursor.delivery.leave(|| DeliveryError::TargetChanged),
                }

                cursor.segment(streamed("hello")).unwrap();
                if paces.is_some() {
                    let due = cursor.next_due(start).unwrap();
                    cursor.set_post_time(due);
                    cursor.advance(due).unwrap();
                }
                assert_eq!(cursor.held(), Held::OnPerson);
                assert_eq!(active.target_process(), None);
                assert!(!active.take_return());
                assert!(active.is_recording());

                cursor.delivery.come_back();
                cursor.delivery.select(false);
                let retry_at = start + QUEUE_RETRY + Duration::from_secs(1);
                cursor.set_post_time(retry_at);
                cursor.advance(retry_at).unwrap();
                assert_eq!(cursor.held(), Held::Nothing);
                assert_eq!(active.target_process(), Some(TYPED_PROCESS));
                assert!(active.take_return());

                cursor
                    .completed(Utterance::anonymous("hello"), &mut |_, _| {})
                    .unwrap();
                assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello", "return"]);
                assert!(!control.return_dropped());
            }
        }
    }

    #[test]
    fn a_target_blocked_at_start_lets_return_pass_until_typing_lands() {
        let log = CallLog::default();
        let delivery = wandering(&log);
        delivery.leave(|| DeliveryError::TargetChanged);
        let mut cursor = Cursor::new(delivery);
        let control = ExecutionControl::for_test();
        let _recording = control
            .start_recording(
                DeliveryMode::Streaming,
                crate::dictation::TranscriptRoute::Deliver,
                &crate::dictation::DictationEventEmitter::unsubscribed(),
            )
            .unwrap();
        let active = ActiveDictation::new(Arc::clone(&control));

        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::Insert),
                &control,
            )
            .unwrap();
        assert_eq!(active.target_process(), None);
        assert!(!active.take_return());
        assert!(active.is_recording());

        cursor.delivery.come_back();
        cursor.segment(streamed("hello")).unwrap();
        assert_eq!(active.target_process(), Some(TYPED_PROCESS));
        assert!(active.take_return());

        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();
        assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello", "return"]);
        assert!(!control.return_dropped());
    }

    #[test]
    fn a_return_the_app_refuses_fails_nothing() {
        let (log, mut cursor, control) = streaming_at(OutputMode::Insert, Caret::default());
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        assert!(control.take_return());
        *cursor.delivery.return_refusal.lock().unwrap() = Some(|| DeliveryError::TargetChanged);

        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();

        assert!(!log.entries().iter().any(|entry| entry == "return"));
    }

    #[test]
    fn a_failed_transcription_drops_its_return() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::Insert),
                &control,
            )
            .unwrap();
        assert!(control.take_return());

        // The field holds the person's own text, which the Return would send
        // without the words they meant to add.
        cursor.interrupt(&DictationError::DeliveryInterrupted);

        assert_eq!(log.entries(), ["prepare:Insert"]);
        assert!(control.return_dropped());
    }

    #[test]
    fn a_complete_press_that_typed_nothing_drops_its_return() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Complete, OutputMode::Insert),
                &control,
            )
            .unwrap();
        assert!(control.take_return());

        // No speech, and no field bound to show where the Return went.
        cursor.interrupt(&DictationError::NoSpeech);

        assert_eq!(log.entries(), ["prepare:Insert"]);
    }

    #[test]
    fn a_cancelled_press_drops_its_return() {
        let (log, mut cursor) = cursor();
        let cancel = aria_kit::cancel::CancelToken::new();
        let control = ExecutionControl::for_test_with_cancellation(cancel.clone());
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::Insert),
                &control,
            )
            .unwrap();
        assert!(control.take_return());

        cancel.cancel();
        cursor.interrupt(&DictationError::Cancelled);

        assert!(!log.entries().iter().any(|entry| entry == "return"));
    }

    /// A complete press in `mode`, started under `control`.
    fn started(mode: OutputMode, control: &Arc<ExecutionControl>) -> (CallLog, Cursor<Wandering>) {
        let log = CallLog::default();
        let mut cursor = Cursor::new(wandering(&log));
        cursor
            .start(&settings(DeliveryMode::Complete, mode), control)
            .unwrap();
        (log, cursor)
    }

    #[test]
    fn text_typed_into_its_field_offers_return() {
        let (log, mut cursor) = started(OutputMode::Insert, &ExecutionControl::for_test());
        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();
        let return_offer = cursor.finish();

        let late = return_offer.expect("typed text offers one");
        late.press(ReturnIntent::Asked, &aria_kit::cancel::CancelToken::new())
            .expect("the field still holds the text");

        assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello", "return"]);
    }

    #[test]
    fn an_offer_tells_delivery_whether_the_person_asked() {
        for (intent, logged) in [
            (ReturnIntent::Asked, "return"),
            (ReturnIntent::Automatic, "automatic return"),
        ] {
            let (log, mut cursor) = cursor();
            cursor
                .start(
                    &settings(DeliveryMode::Complete, OutputMode::Insert),
                    &ExecutionControl::for_test(),
                )
                .unwrap();
            cursor
                .completed(Utterance::anonymous("hello"), &mut |_, _| {})
                .unwrap();
            let return_offer = cursor.finish();

            let offer = return_offer.unwrap();
            offer
                .press(intent, &aria_kit::cancel::CancelToken::new())
                .unwrap();
            assert_eq!(log.entries().last().unwrap(), logged);
        }
    }

    #[test]
    fn switching_apps_during_binding_preserves_the_retry_and_return_destination() {
        let log = CallLog::default();
        let mut delivery = wandering(&log);
        let notes = app("Notes", "com.notes");
        *delivery.front.lock().unwrap() = Some(notes.clone());
        delivery.on_bind = Some(Box::new(|delivery| {
            *delivery.front.lock().unwrap() = Some(app("Safari", "com.safari"));
            delivery.leave(|| DeliveryError::TargetChanged);
        }));
        let mut cursor = Cursor::new(delivery);
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::Insert),
                &ExecutionControl::for_test(),
            )
            .unwrap();
        cursor.segment(streamed("hello")).unwrap();
        assert_eq!(cursor.held(), Held::OnPerson);

        *cursor.delivery.front.lock().unwrap() = Some(notes.clone());
        cursor.delivery.come_back();
        cursor.advance(Instant::now()).unwrap();
        assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello"]);
        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();
        let return_offer = cursor.finish();

        let offer = return_offer.unwrap();
        assert_eq!(offer.application(), Some(&notes));
    }

    #[test]
    fn a_return_offer_names_the_app_the_text_went_to() {
        let log = CallLog::default();
        let mut cursor = Cursor::new(wandering(&log));
        *cursor.delivery.front.lock().unwrap() = Some(app("Messages", "com.apple.MobileSMS"));
        cursor
            .start(
                &settings(DeliveryMode::Complete, OutputMode::Insert),
                &ExecutionControl::for_test(),
            )
            .unwrap();
        // Where the text went, not where the person looks once it landed.
        *cursor.delivery.front.lock().unwrap() = Some(app("Safari", "com.apple.Safari"));
        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();
        let return_offer = cursor.finish();

        let late = return_offer.expect("typed text offers one");
        assert_eq!(
            late.application().map(|app| app.name.as_str()),
            Some("Messages")
        );
    }

    #[test]
    fn submission_copying_or_a_clipboard_fallback_offers_no_return() {
        for mode in [
            OutputMode::InsertAndSubmit,
            OutputMode::Copy,
            OutputMode::InsertOrCopy,
        ] {
            let (_log, mut cursor) = started(mode, &ExecutionControl::for_test());
            cursor
                .completed(Utterance::anonymous("hello"), &mut |_, _| {})
                .unwrap();
            let return_offer = cursor.finish();

            assert!(return_offer.is_none(), "{mode:?}");
        }
    }

    #[test]
    fn a_delivery_with_no_target_process_offers_no_return() {
        let mut cursor = Cursor::new(FieldWithText::new(CallLog::default(), Caret::default()));
        cursor
            .start(
                &settings(DeliveryMode::Complete, OutputMode::Insert),
                &ExecutionControl::for_test(),
            )
            .unwrap();
        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();
        let return_offer = cursor.finish();

        assert!(return_offer.is_none());
    }

    #[test]
    fn a_taken_return_leaves_no_return_offer() {
        let control = ExecutionControl::for_test();
        let (log, mut cursor) = started(OutputMode::Insert, &control);
        assert!(control.take_return());

        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();
        let return_offer = cursor.finish();

        assert!(return_offer.is_none());
        assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello", "return"]);
    }

    #[test]
    fn a_return_offer_after_the_field_left_is_refused() {
        let (log, mut cursor) = started(OutputMode::Insert, &ExecutionControl::for_test());
        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();
        let return_offer = cursor.finish();
        let late = return_offer.expect("typed text offers one");
        *cursor.delivery.return_refusal.lock().unwrap() = Some(|| DeliveryError::TargetChanged);

        let pressed = late.press(ReturnIntent::Asked, &aria_kit::cancel::CancelToken::new());

        assert!(matches!(
            pressed,
            Err(DictationError::DeliveryTargetChanged)
        ));
        assert!(!log.entries().iter().any(|entry| entry == "return"));
    }

    #[test]
    fn with_return_sends_off_return_reaches_the_app() {
        let (_log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        let off = DictationSettings {
            return_sends: false,
            ..settings(DeliveryMode::Streaming, OutputMode::Insert)
        };
        cursor.start(&off, &control).unwrap();

        assert!(!control.take_return());
    }

    #[test]
    fn a_press_that_only_copies_leaves_return_alone() {
        let (_log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Complete, OutputMode::Copy),
                &control,
            )
            .unwrap();

        assert!(!control.take_return());
    }

    #[test]
    fn clipboard_fallback_never_runs_submission() {
        struct ClipboardFallback;

        impl TextDelivery for ClipboardFallback {
            type Prepared = ();
            const DEFAULT_MODE: OutputMode = OutputMode::Copy;
            const OUTLIVES_PROCESS: bool = true;

            fn frontmost(&self) -> Option<aria_platform::delivery::Application> {
                None
            }

            fn prepare(
                &self,
                mode: OutputMode,
                _cancel: impl Fn() -> bool,
            ) -> Result<(), DeliveryError> {
                assert_eq!(mode, OutputMode::InsertOrCopy);
                Ok(())
            }

            fn press_return(
                &self,
                _prepared: &Self::Prepared,
                _intent: ReturnIntent,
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
                _cancel: impl Fn() -> bool,
            ) -> Result<Posted, DeliveryError> {
                Ok(Posted::Copied)
            }

            fn finish(
                &self,
                _prepared: &(),
                _cancel: impl Fn() -> bool,
            ) -> Result<Finished, DeliveryError> {
                panic!("clipboard fallback must not run submission");
            }
        }

        let mut cursor = Cursor::new(ClipboardFallback);
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Complete, OutputMode::InsertOrCopy),
                &control,
            )
            .unwrap();
        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();
        assert_eq!(
            cursor.typed(),
            Some(Typed {
                outcome: TypingOutcome::Copied,
                words: None
            })
        );
    }

    #[test]
    fn placement_is_reported_only_while_streaming() {
        let control = ExecutionControl::for_test();
        for (mode, placed) in [
            (DeliveryMode::Streaming, true),
            (DeliveryMode::Complete, false),
        ] {
            let mut cursor = Cursor::new(PlacedDelivery);
            cursor
                .start(&settings(mode, OutputMode::Insert), &control)
                .unwrap();
            assert_eq!(cursor.placement().is_some(), placed);
            cursor
                .completed(Utterance::anonymous("hello"), &mut |_, _| {})
                .unwrap();
            assert!(cursor.placement().is_none());
        }
    }

    #[test]
    fn unrestricted_typing_never_queries_the_frontmost_app() {
        use std::sync::atomic::Ordering;

        let (log, mut cursor, _) = typed(OutputMode::Insert, streamed("hello"));
        cursor.segment(streamed("there")).unwrap();
        cursor
            .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            log.entries(),
            ["prepare:Insert", "deliver:hello", "deliver: there"]
        );
        assert_eq!(cursor.delivery.front_reads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn queued_words_use_the_caret_that_accepts_them() {
        let (log, mut cursor, _) = streaming_at(OutputMode::Insert, Caret::default());
        cursor.delivery.select(true);
        *cursor.delivery.caret.lock().unwrap() = Caret::between("x", "notes");
        cursor.segment(streamed("hello")).unwrap();
        cursor.segment(streamed("there")).unwrap();
        let start = Instant::now();
        cursor.advance(start).unwrap();
        cursor.delivery.select(false);
        *cursor.delivery.caret.lock().unwrap() = Caret::between("(", "");
        cursor.advance(start + QUEUE_RETRY).unwrap();
        cursor.segment(streamed("again")).unwrap();
        cursor
            .completed(Utterance::anonymous("hello there again"), &mut |_, _| {})
            .unwrap();
        let return_offer = cursor.finish();

        assert_eq!(
            log.entries(),
            ["prepare:Insert", "deliver:hello there", "deliver: again"]
        );
        assert!(return_offer.is_some());
    }

    #[test]
    fn a_transcript_only_press_prepares_and_types_nothing() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        let mut settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        settings.route = crate::dictation::TranscriptRoute::TranscriptOnly;

        cursor.start(&settings, &control).unwrap();
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        cursor
            .completed(Utterance::anonymous("hello"), &mut |_, _| {})
            .unwrap();
        assert_eq!(cursor.typed(), None);
        cursor.finish();

        assert!(log.entries().is_empty());
    }

    #[test]
    fn streaming_types_each_segment_with_a_space_after_the_first() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();

        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::InsertOrCopy),
                &control,
            )
            .unwrap();
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        cursor.segment(Utterance::anonymous("there")).unwrap();
        cursor
            .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            log.entries(),
            ["prepare:Insert", "deliver:hello", "deliver: there"]
        );
    }

    #[test]
    fn complete_types_only_the_whole_transcript() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();

        cursor
            .start(
                &settings(DeliveryMode::Complete, OutputMode::InsertOrCopy),
                &control,
            )
            .unwrap();
        cursor.segment(Utterance::anonymous("hello")).unwrap();
        cursor
            .completed(Utterance::anonymous("hello there"), &mut |_, _| {})
            .unwrap();

        assert_eq!(
            cursor.typed(),
            Some(Typed {
                outcome: TypingOutcome::Inserted,
                words: None
            })
        );
        assert_eq!(
            log.entries(),
            ["prepare:InsertOrCopy", "deliver:hello there"]
        );
    }

    #[test]
    fn streaming_refuses_copy_mode_before_any_text() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();

        let started = cursor.start(
            &settings(DeliveryMode::Streaming, OutputMode::Copy),
            &control,
        );

        assert!(matches!(started, Err(DeliveryError::InsertionUnsupported)));
        assert!(log.entries().is_empty());
    }

    #[test]
    fn a_new_dictation_starts_without_a_space() {
        let (log, mut cursor) = cursor();
        let control = ExecutionControl::for_test();
        let streaming = settings(DeliveryMode::Streaming, OutputMode::Insert);

        cursor.start(&streaming, &control).unwrap();
        cursor.segment(Utterance::anonymous("one")).unwrap();
        cursor.finish();
        cursor.start(&streaming, &control).unwrap();
        cursor.segment(Utterance::anonymous("two")).unwrap();

        assert_eq!(
            log.entries(),
            [
                "prepare:Insert",
                "deliver:one",
                "prepare:Insert",
                "deliver:two"
            ]
        );
    }

    fn completes(cursor: &mut Cursor<FieldWithText>, _: &ExecutionControl) {
        cursor
            .completed(Utterance::anonymous(""), &mut |_, _| {})
            .unwrap();
        cursor.finish();
    }

    /// What streaming `utterances` between `before` and `after` types,
    /// once `end` ends the dictation.
    fn streamed_then<'a>(
        before: &str,
        after: &str,
        utterances: impl IntoIterator<Item = Utterance<'a>>,
        end: impl FnOnce(&mut Cursor<FieldWithText>, &ExecutionControl),
    ) -> Vec<String> {
        let log = CallLog::default();
        let mut cursor = Cursor::new(FieldWithText::new(
            log.clone(),
            Caret::between(before, after),
        ));
        let control = ExecutionControl::for_test();
        cursor
            .start(
                &settings(DeliveryMode::Streaming, OutputMode::Insert),
                &control,
            )
            .unwrap();
        for utterance in utterances {
            cursor.segment(utterance).unwrap();
        }
        end(&mut cursor, &control);
        log.entries()[1..].to_vec()
    }

    #[test]
    fn nothing_is_typed_into_an_app_with_aria_off() {
        let log = CallLog::default();
        let mut cursor = Cursor::new(FieldWithText {
            front: Some(app("Vault", "com.secret")),
            ..FieldWithText::new(log.clone(), Caret::between("", ""))
        });
        let mut settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        settings.target.excluded = vec!["com.secret".into()];

        let started = cursor.start(&settings, &ExecutionControl::for_test());

        assert!(matches!(started, Err(DeliveryError::ApplicationExcluded)));
        assert!(log.entries().is_empty());
    }

    #[test]
    fn streamed_text_owes_the_space_before_the_text_after_the_caret_until_it_ends() {
        let joined = Utterance {
            spacing: Spacing {
                attachment: Attachment::Joined,
                ending: Ending::Open,
                ..Spacing::default()
            },
            ..Utterance::anonymous("/main")
        };
        let typed = streamed_then("", "notes", [streamed("open src"), joined], completes);
        assert_eq!(typed, ["deliver:open src", "deliver:/main", "space: "]);
    }

    #[test]
    fn a_cancelled_dictation_still_types_the_space_its_text_owes() {
        let typed = streamed_then("", "notes", [streamed("open src")], |cursor, control| {
            assert!(control.cancel());
            cursor.interrupt(&DictationError::Cancelled);
        });
        assert_eq!(typed, ["deliver:open src", "space: "]);
    }

    #[test]
    fn text_after_a_sentence_starts_with_a_space() {
        assert_eq!(
            streamed_then(
                "Hello.",
                "",
                ["How are you"].map(Utterance::anonymous),
                |_, _| {}
            ),
            ["deliver: How are you"]
        );
    }

    #[test]
    fn later_segments_are_spaced_by_what_was_typed() {
        assert_eq!(
            streamed_then(
                "(",
                "",
                ["hello", "there"].map(Utterance::anonymous),
                |_, _| {}
            ),
            ["deliver:hello", "deliver: there"]
        );
        assert_eq!(
            streamed_then(
                "",
                "",
                ["你好", "世界"].map(Utterance::anonymous),
                |_, _| {}
            ),
            ["deliver:你好", "deliver:世界"]
        );
    }

    #[test]
    fn a_word_after_the_caret_keeps_its_distance() {
        assert_eq!(
            streamed_then("", "w", ["hello", "there"].map(streamed), completes),
            ["deliver:hello", "deliver: there", "space: "]
        );
    }

    #[test]
    fn a_deferred_period_attaches_before_the_text_after_the_caret() {
        let utterances = [
            deferring("we should"),
            deferring(". Ship it"),
            streamed("."),
        ];

        assert_eq!(
            streamed_then("foo", "bar", utterances, completes),
            [
                "deliver: we should",
                "deliver:. Ship it",
                "deliver:.",
                "space: "
            ]
        );
    }

    #[cfg(feature = "latency-bench")]
    mod watched {
        use crate::dictation::testing::{Seen, WatchLog};

        use super::*;

        struct Streamed {
            delivery: RecordingDelivery,
            pending: std::sync::atomic::AtomicBool,
        }

        impl TextDelivery for Streamed {
            type Prepared = OutputMode;
            const DEFAULT_MODE: OutputMode = OutputMode::Insert;
            const OUTLIVES_PROCESS: bool = true;

            fn frontmost(&self) -> Option<Application> {
                None
            }

            fn prepare(
                &self,
                mode: OutputMode,
                should_cancel: impl Fn() -> bool,
            ) -> Result<OutputMode, DeliveryError> {
                self.delivery.prepare(mode, should_cancel)
            }

            fn finish(
                &self,
                prepared: &OutputMode,
                should_cancel: impl Fn() -> bool,
            ) -> Result<Finished, DeliveryError> {
                self.delivery.finish(prepared, should_cancel)
            }

            fn press_return(
                &self,
                prepared: &OutputMode,
                intent: ReturnIntent,
                should_cancel: impl Fn() -> bool,
            ) -> Result<(), DeliveryError> {
                self.delivery.press_return(prepared, intent, should_cancel)
            }

            fn deliver(
                &self,
                prepared: &OutputMode,
                text: &str,
                should_cancel: impl Fn() -> bool,
            ) -> Result<Posted, DeliveryError> {
                self.delivery.deliver(prepared, text, should_cancel)
            }

            fn deliver_segment(
                &self,
                _prepared: &OutputMode,
                text: &str,
                _should_cancel: impl Fn() -> bool,
            ) -> Result<Posted, DeliveryError> {
                self.delivery.log.push(format!("segment:{text}"));
                Ok(Posted::Inserted)
            }

            fn insertion_pending(&self, _prepared: &OutputMode) -> bool {
                self.pending.load(std::sync::atomic::Ordering::Relaxed)
            }

            fn deliver_closing_space(
                &self,
                prepared: &OutputMode,
                space: &str,
                should_cancel: impl Fn() -> bool,
            ) -> Result<(), DeliveryError> {
                self.delivery
                    .deliver_closing_space(prepared, space, should_cancel)
            }

            fn target_process(&self, prepared: &OutputMode) -> Option<u32> {
                self.delivery.target_process(prepared)
            }

            fn return_support(&self, prepared: &OutputMode) -> ReturnSupport {
                self.delivery.return_support(prepared)
            }
        }

        fn piece(text: &str, piece: u64) -> Utterance<'_> {
            Utterance {
                piece: Some(piece),
                ..streamed(text)
            }
        }

        fn watched<D: TextDelivery>(delivery: D) -> (Cursor<D>, Arc<WatchLog>) {
            let watch = Arc::new(WatchLog::default());
            (Cursor::new(delivery).with_watch(watch.clone()), watch)
        }

        fn stream_through(cursor: &mut Cursor<Streamed>) {
            let control = ExecutionControl::for_test();
            cursor
                .start(
                    &settings(DeliveryMode::Streaming, OutputMode::Insert),
                    &control,
                )
                .unwrap();
            cursor.segment(piece("café", 0)).unwrap();
            let pending = |cursor: &Cursor<Streamed>, held| {
                cursor
                    .delivery
                    .pending
                    .store(held, std::sync::atomic::Ordering::Relaxed);
            };
            pending(cursor, true);
            cursor.segment(piece("naïve", 1)).unwrap();
            cursor.segment(piece("über", 2)).unwrap();
            cursor.advance(Instant::now()).unwrap();
            assert_eq!(cursor.held(), Held::OnField);
            pending(cursor, false);
            cursor.advance(Instant::now()).unwrap();
            cursor
                .completed(Utterance::anonymous("café naïve über"), &mut |_, _| {})
                .unwrap();
            cursor.finish();
        }

        #[test]
        fn a_watch_leaves_streamed_delivery_as_it_was() {
            let streamed = |log: &CallLog| Streamed {
                delivery: RecordingDelivery {
                    log: log.clone(),
                    fail: false,
                },
                pending: std::sync::atomic::AtomicBool::new(false),
            };
            let unwatched = CallLog::default();
            stream_through(&mut Cursor::new(streamed(&unwatched)));
            let log = CallLog::default();
            let (mut cursor, watch) = watched(streamed(&log));

            stream_through(&mut cursor);

            assert_eq!(
                unwatched.entries(),
                ["prepare:Insert", "segment:café", "segment: naïve über"]
            );
            assert_eq!(log.entries(), unwatched.entries());
            let seen = watch.seen();
            let placed = |piece, bytes| Placed { piece, bytes };
            assert_eq!(
                seen.iter()
                    .map(|seen| (seen.text.as_str(), seen.layout.clone()))
                    .collect::<Vec<_>>(),
                [
                    ("café", vec![placed(0, 0..5)]),
                    (" naïve über", vec![placed(1, 1..7), placed(2, 8..13)]),
                ]
            );
            let pieces: Vec<&str> = seen
                .iter()
                .flat_map(|seen| {
                    seen.layout
                        .iter()
                        .map(|placed| &seen.text[placed.bytes.clone()])
                })
                .collect();
            assert_eq!(pieces, ["café", "naïve", "über"]);
            assert!(seen.iter().all(|seen| seen.outcome == Ok(Posted::Inserted)));
            assert_eq!(watch.admitted(), [Some(TYPED_PROCESS); 3]);
        }

        #[test]
        fn a_watch_records_contiguous_piece_layouts_across_paced_attempts() {
            let log = CallLog::default();
            let mut delivery = wandering(&log);
            delivery.paces = Some(Input::Field);
            let (mut cursor, watch) = watched(delivery);
            let control = ExecutionControl::for_test();
            let mut settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
            settings.application = Some(app("Slack", "com.tinyspeck.slackmacgap"));
            cursor.start(&settings, &control).unwrap();

            cursor.segment(piece("hello", 0)).unwrap();
            let now = run_pacer(&mut cursor, Instant::now());
            cursor.segment(piece("world again", 1)).unwrap();
            run_pacer(&mut cursor, now);

            let seen = watch.seen();
            let mut joined = String::new();
            let mut piece_ranges: Vec<(u64, std::ops::Range<usize>)> = Vec::new();
            for attempt in &seen {
                let base = joined.len();
                joined.push_str(&attempt.text);
                for placed in &attempt.layout {
                    let range = base + placed.bytes.start..base + placed.bytes.end;
                    if let Some((last_piece, last_range)) = piece_ranges.last_mut()
                        && *last_piece == placed.piece
                        && last_range.end == range.start
                    {
                        last_range.end = range.end;
                    } else {
                        piece_ranges.push((placed.piece, range));
                    }
                }
            }
            assert_eq!(joined, "hello world again");
            assert_eq!(
                piece_ranges
                    .iter()
                    .map(|(id, range)| (*id, &joined[range.clone()]))
                    .collect::<Vec<_>>(),
                [(0, "hello"), (1, "world again")]
            );
        }

        #[test]
        fn text_the_watch_refuses_reaches_no_field_and_waits() {
            let log = CallLog::default();
            let (mut cursor, watch) = watched(wandering(&log));
            cursor
                .start(
                    &settings(DeliveryMode::Streaming, OutputMode::Insert),
                    &ExecutionControl::for_test(),
                )
                .unwrap();
            watch
                .refusing
                .store(true, std::sync::atomic::Ordering::SeqCst);

            cursor.segment(piece("hello", 0)).unwrap();

            assert_eq!(cursor.held(), Held::OnPerson);
            assert_eq!(log.entries(), ["prepare:Insert"]);
            assert_eq!(
                watch.seen(),
                [Seen {
                    text: "hello".to_owned(),
                    layout: vec![Placed {
                        piece: 0,
                        bytes: 0..5
                    }],
                    outcome: Err(DeliveryError::TargetChanged.to_string()),
                }]
            );
            watch
                .refusing
                .store(false, std::sync::atomic::Ordering::SeqCst);
            cursor.advance(Instant::now()).unwrap();
            assert_eq!(log.entries(), ["prepare:Insert", "deliver:hello"]);
        }

        #[test]
        fn each_attempt_at_a_moved_caret_carries_its_own_layout() {
            let log = CallLog::default();
            let (mut cursor, watch) = watched(wandering(&log));
            cursor
                .start(
                    &settings(DeliveryMode::Streaming, OutputMode::Insert),
                    &ExecutionControl::for_test(),
                )
                .unwrap();
            cursor.segment(piece("hello", 0)).unwrap();
            cursor.delivery.move_caret(Caret::between("(", ""));

            cursor.segment(piece("there", 1)).unwrap();

            assert_eq!(
                log.entries(),
                ["prepare:Insert", "deliver:hello", "deliver:there"]
            );
            let placed = |piece, bytes| Placed { piece, bytes };
            assert_eq!(
                watch.seen()[1..],
                [
                    Seen {
                        text: " there".to_owned(),
                        layout: vec![placed(1, 1..6)],
                        outcome: Err(DeliveryError::CaretMoved.to_string()),
                    },
                    Seen {
                        text: "there".to_owned(),
                        layout: vec![placed(1, 0..5)],
                        outcome: Ok(Posted::Inserted),
                    },
                ]
            );
        }

        #[test]
        fn leftover_text_copied_passes_the_watch_naming_no_process() {
            let log = CallLog::default();
            let (mut cursor, watch) = watched(wandering(&log));
            cursor
                .start(
                    &settings(DeliveryMode::Streaming, OutputMode::InsertOrCopy),
                    &ExecutionControl::for_test(),
                )
                .unwrap();
            cursor.delivery.leave(|| DeliveryError::TargetChanged);
            cursor.segment(piece("hello", 0)).unwrap();

            cursor
                .completed(Utterance::anonymous("hello"), &mut |_, _| {})
                .unwrap();

            assert_eq!(
                log.entries(),
                ["prepare:Insert", "prepare:Copy", "deliver:hello"]
            );
            assert_eq!(watch.admitted().last(), Some(&None));
            assert_eq!(
                watch.seen().last(),
                Some(&Seen {
                    text: "hello".to_owned(),
                    layout: Vec::new(),
                    outcome: Ok(Posted::Copied),
                })
            );
        }

        #[test]
        fn the_offered_return_passes_the_watch_and_its_cancel() {
            for (refusing, cancelled) in [(true, false), (false, true), (false, false)] {
                let log = CallLog::default();
                let (mut cursor, watch) = watched(wandering(&log));
                cursor
                    .start(
                        &settings(DeliveryMode::Streaming, OutputMode::Insert),
                        &ExecutionControl::for_test(),
                    )
                    .unwrap();
                cursor.segment(Utterance::anonymous("hello")).unwrap();
                cursor
                    .completed(Utterance::anonymous("hello"), &mut |_, _| {})
                    .unwrap();
                let return_offer = cursor.finish();
                let offer = return_offer.expect("typed text offers one");
                watch
                    .refusing
                    .store(refusing, std::sync::atomic::Ordering::SeqCst);
                let cancel = aria_kit::cancel::CancelToken::new();
                if cancelled {
                    cancel.cancel();
                }

                let pressed = offer.press(ReturnIntent::Asked, &cancel);

                let returned = log.entries().iter().any(|entry| entry == "return");
                assert_eq!(pressed.is_ok(), returned, "{refusing} {cancelled}");
                assert_eq!(returned, !refusing && !cancelled, "{refusing} {cancelled}");
                assert_eq!(watch.admitted().last(), Some(&Some(TYPED_PROCESS)));
            }
        }
    }

    fn pacing(input: Input, prose: bool) -> (CallLog, Cursor<Wandering>, Arc<ExecutionControl>) {
        let log = CallLog::default();
        let mut delivery = wandering(&log);
        delivery.paces = Some(input);
        let mut cursor = Cursor::new(delivery);
        let control = ExecutionControl::for_test();
        let mut settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        if prose {
            settings.application = Some(app("Slack", "com.tinyspeck.slackmacgap"));
        }
        cursor.start(&settings, &control).unwrap();
        (log, cursor, control)
    }

    fn posts(log: &CallLog) -> Vec<String> {
        log.entries()
            .iter()
            .filter_map(|entry| entry.strip_prefix("deliver:").map(str::to_owned))
            .collect()
    }

    fn run_pacer(cursor: &mut Cursor<Wandering>, from: Instant) -> Instant {
        let mut now = from;
        for _ in 0..1_000 {
            let Some(due) = cursor.next_due(now) else {
                return now;
            };
            now = due.max(now);
            cursor.advance(now).unwrap();
        }
        panic!("the pacer never settled");
    }

    #[test]
    fn paced_segments_type_in_pieces_that_join_to_the_same_text() {
        let (log, mut cursor, _) = pacing(Input::Field, true);
        cursor.segment(streamed("hello world")).unwrap();
        cursor.segment(streamed("again")).unwrap();
        assert_eq!(cursor.held(), Held::OnPacer);
        let backlog = cursor.backlog().unwrap();
        assert_eq!(backlog.text, "hello world again");

        run_pacer(&mut cursor, Instant::now());

        let posts = posts(&log);
        assert!(posts.len() > 3, "typed in pieces: {posts:?}");
        assert_eq!(posts.concat(), "hello world again");
        assert_eq!(cursor.held(), Held::Nothing);
        assert_eq!(cursor.backlog().unwrap().text, "");
    }

    #[test]
    fn a_pending_post_cannot_keep_the_preview_after_focus_loss() {
        let (_, mut cursor, _) = pacing(Input::Field, true);
        let now = Instant::now();
        cursor.segment(streamed("hello")).unwrap();
        let due = cursor.next_due(now).unwrap();
        cursor.advance(due).unwrap();
        cursor.delivery.set_pending(true);
        assert!(cursor.backlog().unwrap().keep_placement);
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        assert!(!cursor.backlog().unwrap().keep_placement);
        assert!(cursor.next_due(Instant::now()).is_some());
    }

    fn queue_closing_mark(cursor: &mut Cursor<Wandering>, words: &str, mark: &str) -> Instant {
        cursor.segment(deferring(words)).unwrap();
        let now = run_pacer(cursor, Instant::now());
        cursor.set_post_time(now);
        cursor.close_sentence(opened_with_mark(mark)).unwrap();
        now
    }

    #[test]
    fn cancelling_a_paced_closing_mark_still_cancels_the_press() {
        let (_, mut cursor, _) = pacing(Input::Field, true);
        queue_closing_mark(&mut cursor, "hello", ".");
        cursor.delivery.leave(|| DeliveryError::Cancelled);
        assert!(matches!(
            cursor.advance(Instant::now() + Duration::from_secs(1)),
            Err(DeliveryError::Cancelled)
        ));
    }

    #[test]
    fn pacing_diagnostics_omit_dictated_text() {
        let (_, mut cursor, _) = pacing(Input::Field, true);
        cursor.segment(streamed("private")).unwrap();
        let backlog = cursor.backlog().unwrap();
        let posted = cursor
            .advance(Instant::now() + Duration::from_secs(1))
            .unwrap();
        assert_eq!(posted.text, "private");
        assert!(!format!("{backlog:?} {posted:?}").contains("private"));
    }

    #[test]
    fn the_first_paced_post_matches_the_preview_after_existing_text() {
        let (log, mut cursor, _) = pacing(Input::Field, true);
        *cursor.delivery.caret.lock().unwrap() = Caret::between("Hello", "");
        cursor.segment(streamed("world")).unwrap();
        let shown = cursor.backlog().unwrap();
        let due = cursor.next_due(Instant::now()).unwrap();
        let first = cursor.advance(due).unwrap();
        assert_eq!(shown.text, " world");
        assert_eq!(first.text, " ");
        run_pacer(&mut cursor, due);
        assert_eq!(posts(&log).concat(), shown.text);
    }

    #[test]
    fn a_command_word_reads_the_field_only_when_it_can_post() {
        let (_, mut cursor, _) = pacing(Input::Field, false);
        cursor.segment(streamed("hello")).unwrap();
        let reads = || {
            cursor
                .delivery
                .caret_reads
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let before = reads();
        run_pacer(&mut cursor, Instant::now());
        assert_eq!(
            cursor
                .delivery
                .caret_reads
                .load(std::sync::atomic::Ordering::Relaxed),
            before + 1
        );
    }

    #[test]
    fn a_shell_paces_letters_in_any_app() {
        let (log, mut cursor, _) = pacing(Input::Shell, false);
        cursor.segment(streamed("git status")).unwrap();

        run_pacer(&mut cursor, Instant::now());

        let posts = posts(&log);
        assert!(posts.len() > 2, "typed by letter: {posts:?}");
        assert_eq!(posts.concat(), "git status");
    }

    #[test]
    fn following_that_drops_the_last_owed_mark_ends_pacing() {
        let (log, mut cursor, _) = pacing(Input::Field, true);
        let now = queue_closing_mark(&mut cursor, "we should", ".");

        cursor.delivery.move_caret(Caret::between("note", ""));
        cursor.advance(now + Duration::from_secs(1)).unwrap();

        assert_eq!(cursor.held(), Held::Nothing);
        assert_eq!(cursor.next_due(now), None, "nothing is left to wake for");
        assert!(cursor.backlog().is_none(), "following ends pacing");
        cursor
            .completed(Utterance::anonymous("we should."), &mut |_, _| {})
            .unwrap();
        assert_eq!(posts(&log).concat(), "we should");
    }

    #[test]
    fn a_caret_read_while_the_field_is_away_does_not_space_the_paced_queue() {
        let (log, mut cursor, _) = pacing(Input::Field, true);
        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        *cursor.delivery.caret.lock().unwrap() = Caret::between("Elsewhere.", "");
        cursor.segment(streamed("hello")).unwrap();
        let now = run_pacer(&mut cursor, Instant::now());
        assert_eq!(cursor.held(), Held::OnPerson);

        cursor.delivery.come_back();
        *cursor.delivery.caret.lock().unwrap() = Caret::between("", "");
        cursor.segment(streamed("there")).unwrap();
        cursor.advance(now + QUEUE_RETRY).unwrap();

        assert_eq!(posts(&log).concat(), "hello there");
    }

    #[test]
    fn a_paced_post_never_splits_a_letter() {
        let (log, mut cursor, _) = pacing(Input::Field, true);
        cursor.segment(streamed("e\u{301}🧑‍🧑‍🧒")).unwrap();

        run_pacer(&mut cursor, Instant::now());

        assert_eq!(posts(&log), ["e\u{301}", "🧑‍🧑‍🧒"]);
    }

    #[test]
    fn a_command_app_paces_whole_words() {
        let (log, mut cursor, _) = pacing(Input::Field, false);
        cursor
            .segment(streamed("git commit dash dash amend"))
            .unwrap();

        run_pacer(&mut cursor, Instant::now());

        let posts = posts(&log);
        assert!(posts.len() > 1, "typed in pieces: {posts:?}");
        assert_eq!(posts.concat(), "git commit dash dash amend");
        let words = ["git", "commit", "dash", "amend"];
        for post in &posts {
            assert!(
                post.split_whitespace().all(|word| words.contains(&word)),
                "{post:?} splits a word"
            );
        }
    }

    #[test]
    fn letters_due_while_the_field_applies_a_post_go_out_together() {
        let (log, mut cursor, _) = pacing(Input::Field, true);
        let start = Instant::now();
        cursor.segment(streamed("abcdefghij")).unwrap();
        cursor.delivery.set_pending(true);
        cursor.advance(start + Duration::from_millis(300)).unwrap();
        assert!(posts(&log).is_empty());

        cursor.delivery.set_pending(false);
        cursor.advance(start + Duration::from_millis(300)).unwrap();
        let posts = posts(&log);
        assert_eq!(posts.len(), 1);
        assert!(
            posts[0].len() >= 4,
            "one post took the due letters: {posts:?}"
        );
    }

    #[test]
    fn completion_types_the_backlog_before_the_closing_space() {
        let (log, mut cursor, _) = pacing(Input::Field, true);
        *cursor.delivery.caret.lock().unwrap() = Caret::between("", "next");
        let started = Instant::now();
        cursor.set_post_time(started);
        cursor.segment(streamed("hello world")).unwrap();

        cursor
            .completed(Utterance::anonymous("hello world"), &mut |_, _| {})
            .unwrap();

        let finished = cursor.session.as_ref().unwrap().clock.now();
        assert!(finished - started < Duration::from_millis(500));
        let posts = posts(&log);
        assert!(posts.len() > 2, "typed in pieces: {posts:?}");
        assert_eq!(posts.last().map(String::as_str), Some(" "));
        assert_eq!(posts.concat(), "hello world ");
    }

    #[test]
    fn a_cancelled_press_types_no_more_of_its_backlog() {
        let (log, mut cursor, control) = pacing(Input::Field, true);
        cursor.segment(streamed("hello world")).unwrap();
        control.cancel();

        let cancelled = cursor.completed(Utterance::anonymous("hello world"), &mut |_, _| {});
        cursor.interrupt(&DictationError::Cancelled);

        assert!(matches!(cancelled, Err(DeliveryError::Cancelled)));
        assert!(posts(&log).is_empty());
    }

    fn next_post_after_first_letter(
        cursor: &mut Cursor<Wandering>,
        words: Utterance<'_>,
    ) -> Instant {
        let start = Instant::now();
        cursor.set_post_time(start);
        cursor.segment(words).unwrap();
        let first = cursor.next_due(start).unwrap();
        cursor.advance(first).unwrap();
        let next = cursor.next_due(first).unwrap();
        cursor.set_post_time(next);
        next
    }

    #[test]
    fn focus_lost_mid_backlog_waits_on_the_person_then_types_the_rest() {
        let (log, mut cursor, _) = pacing(Input::Field, true);
        let next = next_post_after_first_letter(&mut cursor, streamed("hello world"));
        assert_eq!(posts(&log), ["h"]);

        cursor.delivery.leave(|| DeliveryError::TargetChanged);
        let blocked = cursor.advance(next).unwrap();
        assert!(blocked.text.is_empty());
        assert_eq!(blocked.segments, 0);
        assert_eq!(posts(&log), ["h"]);
        assert_eq!(cursor.backlog().unwrap().text, "ello world");
        assert_eq!(cursor.held(), Held::OnPerson);
        assert_eq!(cursor.next_due(next), None);

        cursor.delivery.come_back();
        let retried = cursor.advance(next + QUEUE_RETRY).unwrap();
        assert_eq!(retried.text, "ello world");
        assert_eq!(retried.segments, 1);
        assert_eq!(cursor.held(), Held::Nothing);
        assert_eq!(posts(&log), ["h", "ello world"]);
    }

    #[test]
    fn a_moved_caret_ends_pacing_and_types_the_rest_there() {
        let (log, mut cursor, _) = pacing(Input::Field, true);
        let next = next_post_after_first_letter(&mut cursor, streamed("I agree"));
        assert_eq!(posts(&log), ["I"]);

        cursor.delivery.move_caret(Caret::between("we", ""));
        let posted = cursor.advance(next).unwrap();
        assert!(posted.moved);
        assert_eq!(posted.text, " agree");
        assert_eq!(posted.segments, 1);
        assert_eq!(posts(&log), ["I", " agree"]);
        assert_eq!(cursor.held(), Held::Nothing);

        cursor.segment(streamed("again")).unwrap();
        assert_eq!(posts(&log), ["I", " agree", " again"]);
        assert_eq!(cursor.next_due(next), None);
    }

    #[test]
    fn a_paced_closing_period_is_due_at_the_next_post() {
        let (log, mut cursor, _) = pacing(Input::Field, true);
        let last_post = queue_closing_mark(&mut cursor, "hello world", ".");

        assert_eq!(
            cursor.next_due(last_post),
            Some(last_post + pacer::POST_INTERVAL)
        );
        cursor
            .completed(Utterance::anonymous("hello world."), &mut |_, _| {})
            .unwrap();
        assert_eq!(posts(&log).concat(), "hello world.");
    }

    #[test]
    fn a_paced_closing_mark_failure_under_submit_drops_return_without_failing() {
        let log = CallLog::default();
        let mut delivery = wandering(&log);
        delivery.paces = Some(Input::Field);
        let mut cursor = Cursor::new(delivery);
        let control = ExecutionControl::for_test();
        let mut settings = settings(DeliveryMode::Streaming, OutputMode::InsertAndSubmit);
        settings.application = Some(app("Slack", "com.tinyspeck.slackmacgap"));
        cursor.start(&settings, &control).unwrap();

        queue_closing_mark(&mut cursor, "ship it", ".");
        cursor.delivery.leave(|| DeliveryError::TargetChanged);

        let mut dropped = false;
        cursor
            .completed(Utterance::anonymous("ship it."), &mut |paced, _| {
                dropped |= paced.dropped_mark;
            })
            .unwrap();
        assert!(dropped);
        assert!(control.return_dropped());
        assert_eq!(posts(&log).concat(), "ship it");
    }

    #[test]
    fn an_empty_paced_segment_does_not_spin_the_pacer() {
        let (log, mut cursor, _) = pacing(Input::Field, true);
        cursor.segment(streamed("")).unwrap();
        assert_eq!(cursor.held(), Held::Nothing);
        assert_eq!(cursor.next_due(Instant::now()), None);
        cursor
            .completed(Utterance::anonymous(""), &mut |_, _| {})
            .unwrap();
        assert!(posts(&log).is_empty());
    }

    #[test]
    fn a_split_segment_takes_its_trailing_space_from_the_new_caret() {
        for (old_right, new_right, queued, rest) in [
            ("next", "", "ello world ", "ello world"),
            ("", "next", "ello world", "ello world "),
        ] {
            let (log, mut cursor, _) = pacing(Input::Field, true);
            *cursor.delivery.caret.lock().unwrap() = Caret::between("", old_right);
            let mut spaced = streamed("hello world");
            spaced.spacing.ending = Ending::Spaced;
            let next = next_post_after_first_letter(&mut cursor, spaced);
            assert_eq!(posts(&log), ["h"]);
            assert_eq!(cursor.backlog().unwrap().text, queued);

            cursor.delivery.move_caret(Caret::between("H", new_right));
            let posted = cursor.advance(next).unwrap();
            assert_eq!(posted.text, rest);
            assert_eq!(posts(&log), ["h", rest]);
            cursor
                .completed(Utterance::anonymous("hello world"), &mut |_, _| {})
                .unwrap();
            assert_eq!(posts(&log), ["h", rest]);
        }
    }

    #[test]
    fn a_command_word_wakes_once_for_a_long_word() {
        let (_, mut cursor, _) = pacing(Input::Field, false);
        cursor.segment(streamed("supercalifragilistic")).unwrap();
        let mut now = Instant::now();
        let mut wakes = 0;
        while let Some(due) = cursor.next_due(now) {
            wakes += 1;
            now = due.max(now);
            cursor.advance(now).unwrap();
            assert!(wakes <= 2, "too many wakes for one word: {wakes}");
        }
        assert_eq!(wakes, 1);
    }
}
