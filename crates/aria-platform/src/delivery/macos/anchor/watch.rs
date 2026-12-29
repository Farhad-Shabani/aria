use std::cell::LazyCell;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use cidre::{arc, ax, cf};

use super::super::{front_process_id, secure_input_enabled};
use super::{CATCH_UP_BUDGET, FocusLoss, POLL_INTERVAL, PopupFocus, element, units_of};

/// How long after a post a field must still read as empty to count as hiding its
/// text. Before that, the app may not have handled the keys yet.
const HIDDEN_AFTER: Duration = Duration::from_millis(500);
/// Looks end this long before the wait does, so the last answer arrives in time.
const REPLY_MARGIN: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Evidence {
    Landed(Seen),
    Unsettable,
    /// Every look that could read the field found it empty, the last one at least
    /// [`HIDDEN_AFTER`] after the post. VS Code's editor reads so by default.
    StillEmpty,
    FocusLost,
    /// Lack of confirmation doesn't mean the insertion failed.
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Seen {
    Caret,
    /// The typed ending appeared, but the watch didn't see the caret reach it.
    Ending,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FirstCheck {
    EndsUnsettable,
    Replacing(cf::Range),
    KeepsPolling,
}

struct Request {
    expected: cf::Index,
    ending: String,
    first_check: FirstCheck,
    deadline: Instant,
    cancel: CancelToken,
    reply: Sender<Evidence>,
}

impl Request {
    fn is_active(&self) -> bool {
        !self.cancel.is_cancelled() && Instant::now() < self.last_look()
    }

    fn last_look(&self) -> Instant {
        self.deadline - REPLY_MARGIN
    }

    fn read<T>(&self, read: impl FnOnce(Instant) -> Option<T>) -> Option<T> {
        if !self.is_active() {
            return None;
        }
        let value = read(self.last_look())?;
        self.is_active().then_some(value)
    }
}

enum State {
    Waiting(Receiver<Evidence>, CancelToken),
    Done(Evidence),
}

impl Drop for State {
    fn drop(&mut self) {
        if let Self::Waiting(_, cancel) = self {
            cancel.cancel();
        }
    }
}

pub(super) struct Watch {
    pending: Weak<Mutex<Option<Request>>>,
    wake: Option<SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
    state: State,
    deadline: Instant,
}

impl Watch {
    pub(super) fn spawn(field: &ax::UiElement, on_loss: FocusLoss) -> std::io::Result<Self> {
        let field = field.retained();
        Self::spawn_with(move |requests| Observer::run(field, on_loss, requests))
    }

    #[cfg(test)]
    pub(super) fn finished(evidence: Evidence) -> Self {
        Self {
            pending: Weak::new(),
            wake: None,
            thread: None,
            state: State::Done(evidence),
            deadline: Instant::now(),
        }
    }

    fn spawn_with(run: impl FnOnce(Requests) + Send + 'static) -> std::io::Result<Self> {
        let (wake, receive) = mpsc::sync_channel(1);
        let requests = Requests {
            pending: Arc::default(),
            wake: receive,
        };
        let pending = Arc::downgrade(&requests.pending);
        let thread = thread::Builder::new()
            .name("aria-caret".into())
            .spawn(move || run(requests))?;
        Ok(Self {
            pending,
            wake: Some(wake),
            thread: Some(thread),
            state: State::Done(Evidence::Unconfirmed),
            deadline: Instant::now(),
        })
    }

    pub(super) fn start(&mut self, expected: cf::Index, ending: &str, first_check: FirstCheck) {
        self.deadline = Instant::now() + CATCH_UP_BUDGET;
        let (Some(pending), Some(wake)) = (self.pending.upgrade(), &self.wake) else {
            tracing::warn!("caret observer stopped");
            self.state = State::Done(Evidence::Unconfirmed);
            return;
        };
        let (reply, result) = mpsc::channel();
        let cancel = CancelToken::new();
        self.state = State::Waiting(result, cancel.clone());
        let request = Request {
            expected,
            ending: ending.to_owned(),
            first_check,
            deadline: self.deadline,
            cancel,
            reply,
        };
        // Replacing a queued post reuses its wake, even if the worker has
        // already received it but hasn't taken the post yet.
        let replaced = pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(request);
        if replaced.is_none() && wake.try_send(()).is_err() {
            tracing::warn!("caret observer stopped");
            self.state = State::Done(Evidence::Unconfirmed);
        }
    }

    pub(super) fn poll_pending(&mut self) -> bool {
        let State::Waiting(result, _) = &self.state else {
            return false;
        };
        let evidence = match result.try_recv() {
            Ok(evidence) => evidence,
            Err(TryRecvError::Empty) if Instant::now() < self.deadline => return true,
            Err(_) => Evidence::Unconfirmed,
        };
        self.state = State::Done(evidence);
        false
    }

    pub(super) fn finish(&mut self) -> (Evidence, Instant) {
        let evidence = match &self.state {
            State::Done(evidence) => *evidence,
            State::Waiting(result, _) => {
                let evidence = result
                    .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or(Evidence::Unconfirmed);
                self.state = State::Done(evidence);
                evidence
            }
        };
        (evidence, self.deadline)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.state = State::Done(Evidence::Unconfirmed);
        drop(self.wake.take());
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!("caret observer panicked");
        }
    }
}

struct Requests {
    pending: Arc<Mutex<Option<Request>>>,
    wake: Receiver<()>,
}

impl Requests {
    fn take(&self) -> Option<Request> {
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    fn run(self, mut check: impl FnMut(&Request, &mut Landing<'_>) -> Option<Evidence>) {
        let mut wake = self.wake.recv().ok();
        while let Some(request) = wake.and_then(|()| self.take()) {
            let mut landing = Landing::new(request.expected, &request.ending, request.first_check);
            wake = loop {
                let evidence = request.read(|_| check(&request, &mut landing));
                if evidence.is_some() || !request.is_active() {
                    let _ = request
                        .reply
                        .send(evidence.unwrap_or_else(|| landing.unconfirmed()));
                    drop(request);
                    break self.wake.recv().ok();
                }
                let remaining = request
                    .last_look()
                    .saturating_duration_since(Instant::now());
                match self.wake.recv_timeout(POLL_INTERVAL.min(remaining)) {
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                    Ok(()) => break Some(()),
                }
            };
        }
    }
}

struct Observer {
    bound: arc::R<ax::UiElement>,
    /// AX timeouts belong to the handle. Never change the posting thread's timeout.
    app: arc::R<ax::UiElement>,
    pid: i32,
    on_loss: FocusLoss,
}

impl Observer {
    fn run(bound: arc::R<ax::UiElement>, on_loss: FocusLoss, requests: Requests) {
        let observer = LazyCell::new(|| {
            let pid = bound.pid().ok()?;
            Some(Self {
                app: ax::UiElement::with_app_pid(pid),
                bound,
                pid,
                on_loss,
            })
        });
        requests.run(|request, landing| {
            let Some(observer) = observer.as_ref() else {
                return Some(Evidence::Unconfirmed);
            };
            observer.check_with(
                request,
                landing,
                front_process_id,
                secure_input_enabled,
                |deadline| {
                    let focused = element::focus_in(&observer.app, PopupFocus::Field, deadline)?;
                    Ok(focused.map(|focused| focused.element))
                },
            )
        });
    }

    fn check_with(
        &self,
        request: &Request,
        landing: &mut Landing<'_>,
        front: impl FnOnce() -> Option<i32>,
        secure: impl FnOnce() -> bool,
        focus: impl FnOnce(Instant) -> Result<Option<arc::R<ax::UiElement>>, &'static str>,
    ) -> Option<Evidence> {
        let Some(pid) = request.read(|_| front()) else {
            return Some(Evidence::Unconfirmed);
        };
        if pid != self.pid {
            return Some(self.lost_focus());
        }
        if request.read(|_| Some(secure())) != Some(false) {
            return Some(Evidence::Unconfirmed);
        }
        let field = request.read(|deadline| focus(deadline).ok())?;
        let Some(field) = field.filter(|field| field.equal(&self.bound)) else {
            return Some(self.lost_focus());
        };
        landing.check(&Accessible {
            field: &field,
            request,
        })
    }

    fn lost_focus(&self) -> Evidence {
        match self.on_loss {
            FocusLoss::Stop => Evidence::FocusLost,
            FocusLoss::Recheck => Evidence::Unconfirmed,
        }
    }
}

/// `None` means no answer, which keeps polling.
/// Reads stay lazy: under load one read can use most of the budget.
trait FieldView {
    fn selection(&self) -> Option<cf::Range>;
    fn is_selection_settable(&self) -> Option<bool>;
    fn length(&self) -> Option<i64>;
    fn text(&self, range: cf::Range) -> Option<String>;
}

struct Accessible<'a> {
    field: &'a ax::UiElement,
    request: &'a Request,
}

impl FieldView for Accessible<'_> {
    fn selection(&self) -> Option<cf::Range> {
        self.request
            .read(|deadline| element::selection(self.field, deadline).ok())
    }

    fn is_selection_settable(&self) -> Option<bool> {
        self.request
            .read(|deadline| element::is_selection_settable(self.field, deadline).ok())
    }

    fn length(&self) -> Option<i64> {
        self.request
            .read(|deadline| element::field_length(self.field, deadline).ok())
    }

    fn text(&self, range: cf::Range) -> Option<String> {
        self.request.read(|deadline| {
            element::limit(self.field, deadline).ok()?;
            element::string_for_range(self.field, range.loc, range.len)
        })
    }
}

struct Landing<'r> {
    expected: cf::Index,
    ending: &'r str,
    first_check: FirstCheck,
    /// The field was once shorter than `expected`. A matching ending seen
    /// after that can't predate the insertion.
    seen_short: bool,
    started: Instant,
    shows_text: bool,
    latest_empty: Option<Instant>,
}

impl<'r> Landing<'r> {
    fn new(expected: cf::Index, ending: &'r str, first_check: FirstCheck) -> Self {
        Self {
            expected,
            ending,
            first_check,
            seen_short: false,
            started: Instant::now(),
            shows_text: first_check != FirstCheck::EndsUnsettable,
            latest_empty: None,
        }
    }

    fn check<F: FieldView>(&mut self, field: &F) -> Option<Evidence> {
        let selection = field.selection()?;
        if selection.len > 0 {
            // A posted key can still be waiting in the app's event queue.
            return (self.first_check != FirstCheck::Replacing(selection))
                .then_some(Evidence::Unconfirmed);
        }
        if selection.loc == self.expected {
            return Some(Evidence::Landed(Seen::Caret));
        }
        if self.first_check == FirstCheck::EndsUnsettable
            && field.is_selection_settable() == Some(false)
        {
            return Some(Evidence::Unsettable);
        }
        self.first_check = FirstCheck::KeepsPolling;
        if selection.loc >= self.expected || self.ending.is_empty() {
            self.shows_text = true;
            return None;
        }
        let length = field.length()?;
        if selection.loc == 0 && length == 0 {
            self.latest_empty = Some(Instant::now());
        } else {
            self.shows_text = true;
        }
        if length < self.expected as i64 {
            self.seen_short = true;
            return None;
        }
        (self.seen_short && self.ending_landed(field)).then_some(Evidence::Landed(Seen::Ending))
    }

    fn unconfirmed(&self) -> Evidence {
        let hides_text = !self.shows_text
            && self
                .latest_empty
                .is_some_and(|look| look.duration_since(self.started) >= HIDDEN_AFTER);
        if hides_text {
            Evidence::StillEmpty
        } else {
            Evidence::Unconfirmed
        }
    }

    fn ending_landed<F: FieldView>(&self, field: &F) -> bool {
        let len = units_of(self.ending);
        self.expected >= len
            && field
                .text(cf::Range {
                    loc: self.expected - len,
                    len,
                })
                .as_deref()
                == Some(self.ending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_an_idle_watch_disconnects_and_joins_its_worker() {
        let (stopped, exit) = mpsc::channel();
        let watch = Watch::spawn_with(move |requests| {
            stopped
                .send(requests.wake.recv_timeout(CATCH_UP_BUDGET))
                .unwrap();
        })
        .unwrap();

        drop(watch);
        assert_eq!(exit.try_recv(), Ok(Err(RecvTimeoutError::Disconnected)));
    }

    #[test]
    fn dropping_during_a_read_discards_the_answer_and_prevents_another_read() {
        let (reading, started) = mpsc::channel();
        let (stopped, exit) = mpsc::channel();
        let mut watch = Watch::spawn_with(move |requests| {
            requests.wake.recv_timeout(CATCH_UP_BUDGET).unwrap();
            let request = requests.take().unwrap();
            let answer = request.read(|deadline| {
                reading.send(deadline).unwrap();
                assert_eq!(
                    requests.wake.recv_timeout(CATCH_UP_BUDGET),
                    Err(RecvTimeoutError::Disconnected)
                );
                Some(Evidence::Landed(Seen::Caret))
            });
            let second = request.read::<()>(|_| panic!("read after cancellation"));
            stopped
                .send((request.cancel.is_cancelled(), answer, second))
                .unwrap();
        })
        .unwrap();
        watch.start(1, "a", FirstCheck::KeepsPolling);
        assert_eq!(
            started.recv_timeout(CATCH_UP_BUDGET).unwrap(),
            watch.deadline - REPLY_MARGIN,
            "a slow look still leaves time for its answer"
        );
        drop(watch);
        assert_eq!(exit.try_recv(), Ok((true, None, None)));
    }

    #[test]
    fn only_the_latest_queued_post_is_checked_after_a_slow_read() {
        let (checked, checks) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let mut watch = Watch::spawn_with(move |requests| {
            requests.run(|request, _| {
                checked.send(request.expected).unwrap();
                if request.expected == 1 {
                    resume.recv_timeout(CATCH_UP_BUDGET).unwrap();
                    return Some(Evidence::Landed(Seen::Ending));
                }
                Some(Evidence::Landed(Seen::Caret))
            });
        })
        .unwrap();
        watch.start(1, "a", FirstCheck::KeepsPolling);
        assert_eq!(checks.recv_timeout(CATCH_UP_BUDGET).unwrap(), 1);
        watch.start(2, "b", FirstCheck::KeepsPolling);
        watch.start(3, "c", FirstCheck::KeepsPolling);
        release.send(()).unwrap();
        assert_eq!(watch.finish().0, Evidence::Landed(Seen::Caret));
        assert_eq!(checks.try_recv(), Ok(3));
    }

    fn posted_requests() -> (Watch, impl Fn() -> Request) {
        let (posted, receive) = mpsc::channel();
        let watch = Watch::spawn_with(move |requests| {
            while requests.wake.recv().is_ok() {
                posted.send(requests.take().unwrap()).unwrap();
            }
        })
        .unwrap();
        (watch, move || {
            receive.recv_timeout(CATCH_UP_BUDGET).unwrap()
        })
    }

    #[test]
    fn only_a_confirmed_focus_change_stops_a_submitting_press() {
        let (mut watch, next_request) = posted_requests();
        watch.start(5, "hello", FirstCheck::KeepsPolling);
        let request = next_request();
        let mut landing = Landing::new(5, "hello", FirstCheck::KeepsPolling);
        for (on_loss, expected) in [
            (FocusLoss::Stop, Evidence::FocusLost),
            (FocusLoss::Recheck, Evidence::Unconfirmed),
        ] {
            let observer = Observer {
                bound: ax::UiElement::with_app_pid(1),
                app: ax::UiElement::with_app_pid(1),
                pid: 1,
                on_loss,
            };
            let mut check = |front, field| {
                observer.check_with(&request, &mut landing, || front, || false, |_| field)
            };
            assert_eq!(check(Some(2), Err("away")), Some(expected));
            assert_eq!(check(Some(1), Ok(None)), Some(expected));
            let other = ax::UiElement::with_app_pid(2);
            assert_eq!(check(Some(1), Ok(Some(other))), Some(expected));
            if matches!(on_loss, FocusLoss::Stop) {
                assert_eq!(check(None, Err("unknown")), Some(Evidence::Unconfirmed));
                assert_eq!(check(Some(1), Err("unreadable")), None);
            }
        }
    }

    #[test]
    fn restoring_focus_does_not_rearm_automatic_submission() {
        use super::super::{CaretTrack, Observation, Post, tests::anchor_with};
        use crate::delivery::DeliveryError;

        let (watch, next_request) = posted_requests();
        let mut anchor = anchor_with(CaretTrack::new(0));
        anchor.watch = Some(watch);
        anchor.after_typing("hello", Observation::Background(FocusLoss::Stop));
        let request = next_request();
        request.reply.send(Evidence::FocusLost).unwrap();
        assert!(!anchor.watch.as_mut().unwrap().poll_pending());

        for post in [Post::Segment, Post::ClosingSpace, Post::Return] {
            assert!(matches!(
                anchor.check(post),
                Err(DeliveryError::TargetChanged)
            ));
        }
    }

    #[test]
    fn late_evidence_cannot_confirm_the_next_post() {
        use super::super::{CaretTrack, Observation, Tracking, tests::anchor_with};

        let (watch, next_request) = posted_requests();
        let mut anchor = anchor_with(CaretTrack::new(0));
        anchor.watch = Some(watch);
        let streaming = Observation::Background(FocusLoss::Recheck);
        anchor.after_typing("hello", streaming);
        let previous = next_request();
        assert_eq!(previous.expected, 5);
        assert_eq!(previous.ending, "hello");
        assert_eq!(previous.first_check, FirstCheck::EndsUnsettable);
        assert!(anchor.watch.as_mut().unwrap().poll_pending());
        anchor.caret.as_mut().unwrap().tracking = Tracking::Caret;
        anchor.after_typing(" there", streaming);
        let current = next_request();
        assert_eq!(current.expected, 11);
        assert_eq!(current.ending, " there");
        assert_eq!(current.first_check, FirstCheck::KeepsPolling);
        assert!(previous.cancel.is_cancelled());
        assert!(previous.reply.send(Evidence::Landed(Seen::Caret)).is_err());
        let watch = anchor.watch.as_mut().unwrap();
        assert!(watch.poll_pending());
        current.reply.send(Evidence::Landed(Seen::Caret)).unwrap();
        assert!(!watch.poll_pending());
        assert_eq!(
            watch.finish(),
            (Evidence::Landed(Seen::Caret), current.deadline)
        );
    }

    #[test]
    fn the_closing_space_watches_its_own_ending_after_the_words() {
        use super::super::{Anchoring, CaretTrack, Tracking, tests::anchor_with};

        let replaced = cf::Range { loc: 0, len: 3 };
        for (tracking, first_check) in [
            (Tracking::Caret, Some(FirstCheck::KeepsPolling)),
            (Tracking::Untested(0), Some(FirstCheck::EndsUnsettable)),
            (
                Tracking::Replacing(replaced),
                Some(FirstCheck::Replacing(replaced)),
            ),
            (Tracking::Field, None),
        ] {
            let (watch, next_request) = posted_requests();
            let mut track = CaretTrack::new(0);
            track.after_typing("hello there");
            track.tracking = tracking;
            let mut anchor = anchor_with(track);
            anchor.watch = Some(watch);
            let mut anchoring = Anchoring::Anchored(anchor);
            anchoring.after_closing_space(" ");
            if let Some(first_check) = first_check {
                let space = next_request();
                assert_eq!(space.expected, 12);
                assert_eq!(space.ending, " ");
                assert_eq!(space.first_check, first_check);
            } else {
                assert!(!anchoring.insertion_pending());
            }
        }
    }

    #[test]
    fn an_expired_post_never_gets_another_wait() {
        for polled in [false, true] {
            let (mut watch, next_request) = posted_requests();
            watch.start(1, "a", FirstCheck::KeepsPolling);
            let request = next_request();
            let deadline = Instant::now();
            watch.deadline = deadline;
            if polled {
                assert!(!watch.poll_pending());
            }
            assert_eq!(watch.finish(), (Evidence::Unconfirmed, deadline));
            assert!(request.cancel.is_cancelled());
            assert!(request.reply.send(Evidence::Landed(Seen::Caret)).is_err());
            assert_eq!(watch.finish(), (Evidence::Unconfirmed, deadline));
        }
    }

    /// A field whose text ends with `tail` at `length`.
    #[derive(Clone, Copy, Default)]
    struct FakeField {
        selection: Option<cf::Range>,
        settable: Option<bool>,
        length: Option<i64>,
        tail: &'static str,
    }

    impl FakeField {
        fn caret(loc: cf::Index, len: cf::Index) -> Self {
            Self {
                selection: Some(cf::Range { loc, len }),
                settable: Some(true),
                ..Self::default()
            }
        }

        fn unsettable(self) -> Self {
            Self {
                settable: Some(false),
                ..self
            }
        }

        fn text(self, length: i64, tail: &'static str) -> Self {
            Self {
                length: Some(length),
                tail,
                ..self
            }
        }
    }

    impl FieldView for FakeField {
        fn selection(&self) -> Option<cf::Range> {
            self.selection
        }

        fn is_selection_settable(&self) -> Option<bool> {
            self.settable
        }

        fn length(&self) -> Option<i64> {
            self.length
        }

        fn text(&self, range: cf::Range) -> Option<String> {
            let ends_at_length = self.length == i64::try_from(range.loc + range.len).ok();
            (ends_at_length && range.len == units_of(self.tail)).then(|| self.tail.to_owned())
        }
    }

    #[test]
    fn a_post_lands_by_its_caret_or_by_an_ending_typed_after_a_short_field() {
        use FirstCheck::{EndsUnsettable, KeepsPolling};

        let caret = Some(Evidence::Landed(Seen::Caret));
        let ending = Some(Evidence::Landed(Seen::Ending));
        let unsettable = Some(Evidence::Unsettable);
        let cases: [(&str, FirstCheck, &[FakeField], Option<Evidence>); 10] = [
            (
                "the chosen selection stays pending until the bare caret lands",
                FirstCheck::Replacing(cf::Range { loc: 2, len: 4 }),
                &[FakeField::caret(2, 4), FakeField::caret(5, 0)],
                caret,
            ),
            (
                "a different selection ends the wait for replacement",
                FirstCheck::Replacing(cf::Range { loc: 2, len: 4 }),
                &[FakeField::caret(2, 5)],
                Some(Evidence::Unconfirmed),
            ),
            (
                "caret at the end",
                KeepsPolling,
                &[FakeField::caret(5, 0)],
                caret,
            ),
            (
                "a selection to the end does not confirm a landing",
                KeepsPolling,
                &[FakeField::caret(5, 3).text(8, "")],
                Some(Evidence::Unconfirmed),
            ),
            (
                "unsettable caret on the first check",
                EndsUnsettable,
                &[FakeField::caret(2, 0).unsettable()],
                unsettable,
            ),
            (
                "an unreadable selection keeps the first check",
                EndsUnsettable,
                &[FakeField::default(), FakeField::caret(2, 0).unsettable()],
                unsettable,
            ),
            (
                "unsettable caret after the first check",
                EndsUnsettable,
                &[FakeField::caret(2, 0), FakeField::caret(2, 0).unsettable()],
                None,
            ),
            (
                "an ending that could predate the post",
                KeepsPolling,
                &[FakeField::caret(2, 0).text(5, "hello")],
                None,
            ),
            (
                "the ending typed after a short field",
                KeepsPolling,
                &[
                    FakeField::caret(2, 0).text(2, ""),
                    FakeField::caret(2, 0).text(5, "hello"),
                ],
                ending,
            ),
            (
                "another ending after a short field",
                KeepsPolling,
                &[
                    FakeField::caret(2, 0).text(2, ""),
                    FakeField::caret(2, 0).text(5, "world"),
                ],
                None,
            ),
        ];
        for (case, first_check, polls, expected) in cases {
            let mut landing = Landing::new(5, "hello", first_check);
            let (last, earlier) = polls.split_last().unwrap();
            for poll in earlier {
                assert_eq!(landing.check(poll), None, "{case}");
            }
            assert_eq!(landing.check(last), expected, "{case}");
        }
    }

    #[test]
    fn only_a_field_empty_at_every_look_hides_its_text() {
        use FirstCheck::{EndsUnsettable, KeepsPolling};

        let empty = FakeField::caret(0, 0).text(0, "");
        let typed = FakeField::caret(0, 0).text(5, "hello");
        let moved = FakeField::caret(7, 0).text(7, "");
        let unread = FakeField::default();
        for (polls, first_check, expected) in [
            (
                &[empty, unread, empty][..],
                EndsUnsettable,
                Evidence::StillEmpty,
            ),
            (
                &[empty, typed, empty],
                EndsUnsettable,
                Evidence::Unconfirmed,
            ),
            (
                &[empty, moved, empty],
                EndsUnsettable,
                Evidence::Unconfirmed,
            ),
            (&[unread], EndsUnsettable, Evidence::Unconfirmed),
            // The caret already moved with earlier text, so the app shows it.
            (&[empty, empty], KeepsPolling, Evidence::Unconfirmed),
        ] {
            let mut landing = Landing::new(5, "other", first_check);
            for poll in polls {
                assert_eq!(landing.check(poll), None);
            }
            assert_eq!(
                landing.unconfirmed(),
                Evidence::Unconfirmed,
                "the app may not have handled the keys yet"
            );
            landing.started -= HIDDEN_AFTER;
            assert_eq!(landing.unconfirmed(), expected);
        }
    }
}
