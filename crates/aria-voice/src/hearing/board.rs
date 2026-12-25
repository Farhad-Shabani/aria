//! What one hearing's threads tell each other: the decoder's updates, the
//! walk's snapshots, and when either ends or nobody will listen. Every
//! change rings one condvar, so no wait needs a timeout to notice it. Only
//! the caller's own clock, such as typing that falls due, sets a deadline.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use aria_kit::audio::RecordingWaker;
use aria_kit::cancel::CancelToken;
#[cfg(feature = "latency-bench")]
use aria_kit::marks;
use aria_kit::transcription::{Heard, HeardUpdate};

use super::turns::{Snapshot, TrackingError};

/// Updates in flight before the decoder waits for the caller's thread.
const UPDATES_KEPT: usize = 64;

pub(crate) struct Board {
    state: Mutex<State>,
    changed: Condvar,
    pub(super) pause: Option<Duration>,
    /// Set once nobody will read another update or snapshot. Kept outside
    /// the lock so the engines' cancel checks stay cheap; it is only ever
    /// set under the lock, so a waiter cannot miss it.
    abandoned: AtomicBool,
}

#[derive(Default)]
struct State {
    decoded: VecDeque<Decoded>,
    decoder_done: bool,
    /// `None` until a walk starts, and in a hearing without one.
    walk: Option<Walk>,
}

struct Walk {
    /// Rings the walk awake while it waits for audio.
    bell: RecordingWaker,
    snapshot: Snapshot,
    /// Published since the caller last woke for it.
    unread: bool,
    ended: Option<Ending>,
    /// The caller needs only the rest of the speech, not voices.
    untracked: bool,
    /// Nothing before this is asked about again, so the walk forgets it.
    decided_to: u64,
}

pub(super) struct Decoded {
    /// `None` when the decoder only skipped audio, advancing `decoded_to`.
    pub(super) update: Option<HeardUpdate>,
    pub(super) decoded_to: u64,
    pub(super) pending: bool,
    /// The earliest audio a later segment can come from.
    pub(super) retained_from: u64,
}

#[cfg(feature = "latency-bench")]
impl Decoded {
    fn segment(&self) -> Option<u64> {
        match &self.update {
            Some(HeardUpdate::Finalized(heard)) => Some(heard.segment.ordinal()),
            Some(HeardUpdate::Provisional { .. }) | None => None,
        }
    }
}

/// What the caller's thread woke for.
#[cfg_attr(
    feature = "latency-bench",
    expect(
        clippy::large_enum_variant,
        reason = "word ordinals grow segments only in benchmark builds"
    )
)]
pub(super) enum Wake {
    Decoded(Decoded),
    /// The walk published a snapshot, or ended.
    Snapshot,
    DecoderDone,
    /// The caller's deadline passed first.
    Due,
}

/// How the walk ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ending {
    /// It heard the whole recording.
    Heard,
    /// It stopped early: cancelled, or abandoned by its reader.
    Stopped,
    /// Nothing after its broken snapshot can be trusted.
    Panicked,
}

/// Nobody will read another update.
#[derive(Debug)]
pub(super) struct Abandoned;

impl Board {
    pub(crate) fn new() -> Arc<Self> {
        Self::with_pause(None)
    }

    pub(crate) fn with_pause(pause: Option<Duration>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            pause,
            abandoned: AtomicBool::new(false),
        })
    }

    pub(crate) fn for_each_phrase<E>(
        &self,
        heard: Heard,
        previous: &mut Option<Range<u64>>,
        mut deliver: impl FnMut(Heard, bool) -> Result<(), E>,
    ) -> Result<(), E> {
        let Some(wait) = self.pause else {
            return deliver(heard, false);
        };
        let Some(speech) = self
            .lock()
            .walk
            .as_ref()
            .map(|walk| Arc::clone(&walk.snapshot.speech))
        else {
            return deliver(heard, false);
        };
        let separates = |left: &Range<u64>, right: &Range<u64>| {
            let end = |window: &Range<u64>| window.end.max(window.start.saturating_add(1));
            let window = left.start.min(right.start).saturating_add(1)..end(left).max(end(right));
            super::resumptions(&speech, window, wait).next().is_some()
        };
        let mut publish = |heard: Heard, split: bool| {
            let last = previous.replace(heard.window.clone());
            let after_pause = split || last.is_some_and(|last| separates(&last, &heard.window));
            deliver(heard, after_pause)
        };
        let mut window = heard.window.clone();
        if heard.segment.word_spans().is_some() {
            // An instantaneous last word can sit exactly at the span's end.
            window.end = window.end.saturating_add(1);
        }
        if !separates(&window, &window) {
            return publish(heard, false);
        }
        // A delayed update can contain both sides, even when the decoder
        // never saw the detector's map (for example, on a server).
        for (index, segment) in heard.segment.split_by_source(separates).enumerate() {
            let span = segment.span().filter(|_| heard.span.is_some());
            let window = span.clone().unwrap_or_else(|| heard.window.clone());
            publish(
                Heard {
                    segment,
                    span,
                    window,
                },
                index != 0,
            )?;
        }
        Ok(())
    }

    /// The token a hearing's engines and walk check: it stops once the
    /// hearing is abandoned, or whenever `stop` says so.
    pub(crate) fn token(
        self: &Arc<Self>,
        stop: impl Fn() -> bool + Send + Sync + 'static,
    ) -> CancelToken {
        let board = Arc::clone(self);
        CancelToken::from_fn(move || stop() || board.abandoned())
    }

    pub(super) fn abandon(&self) {
        let state = self.lock();
        self.abandoned.store(true, Ordering::Release);
        let bell = state.walk.as_ref().map(|walk| walk.bell.clone());
        drop(state);
        self.changed.notify_all();
        if let Some(bell) = bell {
            bell.wake();
        }
    }

    pub(super) fn abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Acquire)
    }

    /// Waits for room. Once the hearing is abandoned, the update is dropped.
    pub(super) fn push_decoded(&self, decoded: Decoded) -> Result<(), Abandoned> {
        let mut state = self.wait_while(self.lock(), |state| state.decoded.len() >= UPDATES_KEPT);
        if self.abandoned() {
            return Err(Abandoned);
        }
        state.decoded.push_back(decoded);
        self.notify(state);
        Ok(())
    }

    pub(super) fn decoder_done(&self) {
        let mut state = self.lock();
        state.decoder_done = true;
        self.notify(state);
    }

    /// The next thing the caller's thread acts on, in the order the threads
    /// produced it: updates first, then a fresh snapshot, then the decoder's
    /// end once no update is left. [`Wake::Due`] once `deadline` passes
    /// with none of them.
    pub(super) fn next_wake(&self, deadline: Option<Instant>) -> Wake {
        let waiting = |state: &mut State| {
            state.decoded.is_empty()
                && !state.walk.as_ref().is_some_and(|walk| walk.unread)
                && !state.decoder_done
        };
        let mut state = match deadline {
            None => self.wait_while(self.lock(), waiting),
            Some(deadline) => {
                let (state, due) = self.wait_until(self.lock(), deadline, waiting);
                if due {
                    return Wake::Due;
                }
                state
            }
        };
        if let Some(decoded) = state.decoded.pop_front() {
            drop(state);
            #[cfg(feature = "latency-bench")]
            if let Some(segment) = decoded.segment() {
                marks::dequeued(segment);
            }
            // A decoder waiting for room can go on.
            self.changed.notify_all();
            return Wake::Decoded(decoded);
        }
        if let Some(walk) = state.walk.as_mut().filter(|walk| walk.unread) {
            walk.unread = false;
            return Wake::Snapshot;
        }
        Wake::DecoderDone
    }

    pub(super) fn start_walk(&self, bell: RecordingWaker, snapshot: Snapshot) {
        self.lock().walk = Some(Walk {
            bell,
            snapshot,
            unread: false,
            ended: None,
            untracked: false,
            decided_to: 0,
        });
    }

    pub(super) fn publish(&self, snapshot: Snapshot) {
        let mut state = self.lock();
        let walk = walk_mut(&mut state);
        walk.snapshot = snapshot;
        walk.unread = true;
        self.notify(state);
    }

    /// A walk that panicked leaves a broken snapshot: speech counts as
    /// unjudged, and no voice passes.
    pub(super) fn end_walk(&self, ending: Ending) {
        let mut state = self.lock();
        let walk = walk_mut(&mut state);
        if ending == Ending::Panicked {
            walk.snapshot = walk.snapshot.broken();
        }
        walk.ended = Some(ending);
        walk.unread = true;
        self.notify(state);
    }

    /// Waits for a fresh snapshot or the walk's end, and returns the
    /// snapshot with the ending. Both are read under one lock, so a
    /// snapshot that comes with an ending is the walk's last.
    pub(super) fn next_snapshot(&self) -> (Snapshot, Option<Ending>) {
        let mut state = self.wait_while(self.lock(), |state| !walk(state).unread);
        let walk = walk_mut(&mut state);
        walk.unread = false;
        (walk.snapshot.clone(), walk.ended)
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        walk(&self.lock()).snapshot.clone()
    }

    pub(super) fn walk_ending(&self) -> Option<Ending> {
        walk(&self.lock()).ended
    }

    /// Says nothing before `at` is asked about again, so the walk can
    /// forget it.
    pub(super) fn decided_before(&self, at: u64) {
        let mut state = self.lock();
        let walk = walk_mut(&mut state);
        walk.decided_to = walk.decided_to.max(at);
    }

    pub(super) fn decided_to(&self) -> u64 {
        walk(&self.lock()).decided_to
    }

    pub(super) fn untrack(&self) {
        walk_mut(&mut self.lock()).untracked = true;
    }

    pub(super) fn untracked(&self) -> bool {
        walk(&self.lock()).untracked
    }

    /// Whether [`Self::wait_walk`] with `until` would return now, told
    /// without waiting.
    pub(super) fn walk_done(
        self: &Arc<Self>,
        until: impl Fn(&Snapshot) -> bool + Send + Sync + 'static,
    ) -> impl Fn() -> bool + Send + Sync + 'static {
        let board = Arc::clone(self);
        move || {
            let state = board.lock();
            let walk = walk(&state);
            board.abandoned() || walk.ended.is_some() || until(&walk.snapshot)
        }
    }

    /// The snapshot once `until` holds for it, or as far as the walk got
    /// before it ended.
    pub(super) fn wait_walk(
        &self,
        until: impl Fn(&Snapshot) -> bool,
    ) -> Result<Snapshot, TrackingError> {
        let state = self.wait_while(self.lock(), |state| {
            let walk = walk(state);
            walk.ended.is_none() && !until(&walk.snapshot)
        });
        let walk = walk(&state);
        if until(&walk.snapshot) {
            return Ok(walk.snapshot.clone());
        }
        match walk.ended {
            Some(Ending::Heard | Ending::Panicked) => Ok(walk.snapshot.clone()),
            Some(Ending::Stopped) | None => Err(TrackingError::Cancelled),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Waits while `pending` holds and nobody abandoned the hearing.
    fn wait_while<'a>(
        &self,
        state: MutexGuard<'a, State>,
        mut pending: impl FnMut(&mut State) -> bool,
    ) -> MutexGuard<'a, State> {
        self.changed
            .wait_while(state, |state| !self.abandoned() && pending(state))
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Like [`Self::wait_while`], giving up at `deadline`. True when it gave
    /// up with `pending` still holding.
    fn wait_until<'a>(
        &self,
        state: MutexGuard<'a, State>,
        deadline: Instant,
        mut pending: impl FnMut(&mut State) -> bool,
    ) -> (MutexGuard<'a, State>, bool) {
        let timeout = deadline.saturating_duration_since(Instant::now());
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |state| !self.abandoned() && pending(state))
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let due = !self.abandoned() && pending(&mut state);
        (state, due)
    }

    fn notify(&self, state: MutexGuard<'_, State>) {
        drop(state);
        self.changed.notify_all();
    }
}

fn walk(state: &State) -> &Walk {
    state
        .walk
        .as_ref()
        .expect("a turn thread starts its walk on the board")
}

fn walk_mut(state: &mut State) -> &mut Walk {
    state
        .walk
        .as_mut()
        .expect("a turn thread starts its walk on the board")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use aria_kit::audio::RecordingReader;
    use aria_kit::voice_activity::SpeechMap;

    use super::*;

    fn snapshot() -> Snapshot {
        Snapshot {
            speech: Arc::new(SpeechMap::default()),
            timeline: None,
        }
    }

    fn update() -> Decoded {
        Decoded {
            update: Some(HeardUpdate::Provisional {
                text: String::new(),
                source_window: None,
            }),
            decoded_to: 0,
            pending: false,
            retained_from: 0,
        }
    }

    #[test]
    fn two_publishes_wake_the_caller_once_and_a_later_one_again() {
        let board = Board::new();
        let recording = RecordingReader::from_samples(&[]);
        board.start_walk(recording.waker(), snapshot());
        board.publish(snapshot());
        board.publish(snapshot());
        board.decoder_done();

        assert!(matches!(board.next_wake(None), Wake::Snapshot));
        assert!(matches!(board.next_wake(None), Wake::DecoderDone));
        board.publish(snapshot());
        assert!(matches!(board.next_wake(None), Wake::Snapshot));
    }

    #[test]
    fn a_deadline_wakes_the_caller_with_nothing_else_to_act_on() {
        let board = Board::new();
        let recording = RecordingReader::from_samples(&[]);
        board.start_walk(recording.waker(), snapshot());
        let deadline = Instant::now() + std::time::Duration::from_millis(20);

        assert!(matches!(board.next_wake(Some(deadline)), Wake::Due));
        assert!(Instant::now() >= deadline);
        board.publish(snapshot());
        assert!(matches!(board.next_wake(Some(deadline)), Wake::Snapshot));
    }

    #[test]
    fn an_abandoned_hearing_frees_a_decoder_waiting_for_room() {
        let board = Board::new();
        for _ in 0..UPDATES_KEPT {
            board.push_decoded(update()).expect("there is room");
        }
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| board.push_decoded(update()));
            std::thread::sleep(Duration::from_millis(20));
            assert!(
                !waiting.is_finished(),
                "a full board makes the decoder wait"
            );

            board.abandon();

            assert!(waiting.join().unwrap().is_err());
        });
    }
}
