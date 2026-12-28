//! Saves a session's audio while it records, without ever making the
//! recording wait for the disk.

use std::collections::VecDeque;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aria_kit::audio::{RecordingReader, canonical_samples, pcm16_from_f32};
use aria_primitives::error_chain;

use super::super::session::silence;
use super::super::side::Side;
use super::super::tap::{Gap, GapKind, Gaps};
use super::super::your_side::{self, YourRecording};
use super::audio::{AudioFile, Batch, Cause, Missing, Piece, overlap, without};
use super::merge;
use crate::transcript_file;

/// Each save rewrites a few pages besides the audio's own, so saving more
/// often would write more than twice the audio.
const SAVE_EVERY: Duration = Duration::from_secs(2);
const RETRY_AFTER: Duration = Duration::from_secs(1);
const LATE: Duration = Duration::from_secs(5);
const MAX_LAG: Duration = Duration::from_secs(60);
const MAX_WAITING: u64 = canonical_samples(MAX_LAG);
const MAX_BURST: u64 = canonical_samples(your_side::MAX_WAITING);
pub(super) const MAX_SAVED: u64 = canonical_samples(Duration::from_secs(24 * 60 * 60));
const CHECK_SPACE_EVERY: Duration = Duration::from_secs(60);
const LOW_SPACE: u64 = 1024 * 1024 * 1024;
/// The last of the disk is for the transcript.
const NO_SPACE: u64 = 200 * 1024 * 1024;
/// How often a save is tried again once the session has ended.
const LAST_TRIES: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioSaving {
    OnTime,
    /// Nothing was written for [`LATE`]. The audio waits in memory.
    Late,
    /// Some audio is lost, or saving stopped.
    Incomplete,
}

pub(super) struct AudioKeeper {
    waiting: Arc<Waiting>,
    collector: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<bool>>,
}

#[derive(Clone)]
pub struct SavingWatch(Arc<Waiting>);

impl SavingWatch {
    pub fn now(&self) -> AudioSaving {
        self.0.lock().saving(Instant::now())
    }
}

/// The file a session writes its transcript to while it records.
pub(super) struct LiveTranscript {
    path: PathBuf,
    lost_words: AtomicBool,
}

impl LiveTranscript {
    pub(super) fn at(path: PathBuf) -> Self {
        Self {
            path,
            lost_words: AtomicBool::new(false),
        }
    }

    /// Whether an erasure took words that were in the file.
    pub(super) fn lost_words(&self) -> bool {
        self.lost_words.load(Ordering::Acquire)
    }

    pub(super) fn has_yours_in(&self, span: &Range<u64>) -> bool {
        match transcript_file::read_whole(&self.path) {
            Ok(text) => merge::has_yours_in(&text, span),
            Err(error) => error.kind() != io::ErrorKind::NotFound,
        }
    }
}

/// The last save of a session's audio.
pub(super) struct LastSave {
    /// The recording reaches its session's end.
    pub(super) is_whole: bool,
    /// The places of your side that the disk may still have.
    pub(super) unerased: Vec<Range<u64>>,
}

/// Your side of a running session. Any thread can use it.
#[derive(Clone)]
pub struct YourAudio {
    waiting: Arc<Waiting>,
    live: Arc<LiveTranscript>,
}

impl YourAudio {
    /// Saves what the recording holds and will hear, without waiting for the
    /// disk. The recording must start past any earlier one of your side, and
    /// end before its session does. Its `gaps` leave out the session's own
    /// pauses.
    pub fn record(&self, YourRecording { reader, gaps }: YourRecording) {
        let mut state = self.waiting.lock();
        if !state.has_ended {
            state.added.push(Source {
                recording: reader,
                gaps,
            });
            self.waiting.changed.notify_all();
        }
    }

    /// Takes your side out of `span`, including audio that still waits or
    /// arrives late. Returns `false` once the session has saved its last audio,
    /// because nothing is erased after that.
    pub fn erase(&self, span: Range<u64>) -> bool {
        // Asked before the live transcript hears of it, and takes them out.
        if self.live.has_yours_in(&span) {
            self.live.lost_words.store(true, Ordering::Release);
        }
        let mut state = self.waiting.lock();
        if state.is_closed {
            return false;
        }
        state.erase_yours(span);
        self.waiting.changed.notify_all();
        true
    }
}

struct Waiting {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    theirs: Track,
    yours: Track,
    added: Vec<Source>,
    /// Every place your side was taken out of.
    erased: Vec<Range<u64>>,
    /// Those the disk may still have audio of.
    erasing: Vec<Range<u64>>,
    /// When the oldest audio not yet written arrived, or earlier. Audio that is
    /// being written counts too.
    since: Option<Instant>,
    /// The session ended, so the collector stops once every recording has.
    is_finishing: bool,
    /// Nothing more arrives.
    has_ended: bool,
    /// Nothing more is written.
    is_closed: bool,
    is_incomplete: bool,
    free: Option<u64>,
}

#[derive(Default)]
struct Track {
    pieces: VecDeque<Piece>,
    samples: u64,
    lost: Vec<Range<u64>>,
}

impl Track {
    fn has_work(&self) -> bool {
        !self.pieces.is_empty() || !self.lost.is_empty()
    }

    fn has_audio(&self) -> bool {
        self.pieces
            .iter()
            .any(|piece| matches!(piece, Piece::Audio { .. }))
    }

    fn trim(&mut self, limit: u64) -> Option<Range<u64>> {
        if self.samples <= limit {
            return None;
        }
        let oldest = self
            .pieces
            .iter()
            .position(|piece| matches!(piece, Piece::Audio { .. }))?;
        let Some(Piece::Audio { at, samples }) = self.pieces.remove(oldest) else {
            return None;
        };
        let count = samples.len() as u64;
        self.samples -= count;
        Some(at..at + count)
    }

    fn take(&mut self) -> Vec<Piece> {
        self.samples = 0;
        let lost = self.lost.drain(..).map(|span| {
            Piece::Missing(Missing {
                span,
                cause: Cause::NotSaved,
            })
        });
        self.pieces.drain(..).chain(lost).collect()
    }

    /// Puts back what a failed save took, ahead of what arrived since.
    fn put_back(&mut self, taken: Vec<Piece>) {
        for piece in taken.into_iter().rev() {
            match piece {
                Piece::Missing(Missing {
                    span,
                    cause: Cause::NotSaved,
                }) => self.lost.insert(0, span),
                piece => {
                    if let Piece::Audio { samples, .. } = &piece {
                        self.samples += samples.len() as u64;
                    }
                    self.pieces.push_front(piece);
                }
            }
        }
    }

    fn erase(&mut self, span: &Range<u64>) {
        for piece in &mut self.pieces {
            if let Piece::Audio { at, samples } = piece {
                mute(*at, samples, span);
            }
        }
        self.lost = std::mem::take(&mut self.lost)
            .into_iter()
            .flat_map(|lost| without(lost, std::slice::from_ref(span)))
            .collect();
    }
}

fn mute(at: u64, samples: &mut [i16], span: &Range<u64>) {
    let places = overlap(at, samples.len(), span);
    samples[places].fill(0);
}

impl State {
    fn track(&mut self, side: Side) -> &mut Track {
        match side {
            Side::Theirs => &mut self.theirs,
            Side::Yours => &mut self.yours,
        }
    }

    fn erased(&self, side: Side) -> &[Range<u64>] {
        match side {
            Side::Theirs => &[],
            Side::Yours => &self.erased,
        }
    }

    fn push(&mut self, side: Side, piece: Piece, now: Instant) {
        match piece {
            Piece::Audio { at, mut samples } => {
                let count = samples.len() as u64;
                if self.is_full() || at >= MAX_SAVED {
                    self.lose(side, at..at + count);
                    return;
                }
                for span in self.erased(side) {
                    mute(at, &mut samples, span);
                }
                self.since.get_or_insert(now);
                let track = self.track(side);
                track.samples += count;
                track.pieces.push_back(Piece::Audio { at, samples });
                self.trim(side, now);
            }
            Piece::Missing(Missing { span, cause }) => {
                let left = without(span, self.erased(side));
                self.track(side).pieces.extend(
                    left.into_iter()
                        .map(|span| Piece::Missing(Missing { span, cause })),
                );
            }
            Piece::Paused { .. } => self.track(side).pieces.push_back(piece),
        }
    }

    fn is_full(&self) -> bool {
        self.free.is_some_and(|free| free < NO_SPACE)
    }

    fn trim(&mut self, side: Side, now: Instant) {
        // Time held at the microphone isn't disk lag. Its whole release can
        // arrive under this lock before the writer can take a single piece.
        let mut limit = MAX_WAITING;
        if side == Side::Yours
            && self
                .since
                .is_some_and(|since| now.duration_since(since) < MAX_LAG)
        {
            limit += MAX_BURST;
        }
        while let Some(span) = self.track(side).trim(limit) {
            self.lose(side, span);
        }
    }

    fn lose(&mut self, side: Side, span: Range<u64>) {
        for span in without(span, self.erased(side)) {
            self.is_incomplete = true;
            let lost = &mut self.track(side).lost;
            match lost.last_mut() {
                Some(last) if last.end == span.start => last.end = span.end,
                _ => lost.push(span),
            }
        }
    }

    fn erase_yours(&mut self, span: Range<u64>) {
        self.yours.erase(&span);
        self.erased.push(span.clone());
        self.erasing.push(span);
    }

    fn take(&mut self) -> Batch {
        Batch {
            theirs: self.theirs.take(),
            yours: self.yours.take(),
            erased: std::mem::take(&mut self.erasing),
        }
    }

    fn put_back(&mut self, batch: Batch) {
        self.theirs.put_back(batch.theirs);
        self.yours.put_back(batch.yours);
        // Some of it can have been erased since it was taken.
        for span in &self.erasing {
            self.yours.erase(span);
        }
        self.erasing.extend(batch.erased);
        let now = Instant::now();
        for side in Side::BOTH {
            self.trim(side, now);
        }
    }

    fn has_work(&self) -> bool {
        self.theirs.has_work() || self.yours.has_work() || !self.erasing.is_empty()
    }

    /// While the disk is full only gaps wait, and even they need room.
    fn must_wait_for_space(&self) -> bool {
        self.is_full()
            && !self.has_ended
            && self.theirs.pieces.is_empty()
            && self.yours.pieces.is_empty()
            && self.erasing.is_empty()
    }

    fn saving(&self, now: Instant) -> AudioSaving {
        if self.is_incomplete {
            AudioSaving::Incomplete
        } else if self
            .since
            .is_some_and(|since| now.duration_since(since) >= LATE)
        {
            AudioSaving::Late
        } else {
            AudioSaving::OnTime
        }
    }
}

impl Waiting {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn end(&self) {
        self.lock().has_ended = true;
        self.changed.notify_all();
    }
}

impl AudioKeeper {
    /// Saves everything `recording` holds and will hear into `file`. `note`
    /// learns which parts of your side go before they do. When it fails, the
    /// save fails.
    pub(super) fn spawn(
        mut file: AudioFile,
        folder: &Path,
        recording: RecordingReader,
        gaps: Gaps,
        note: impl Fn(&[Range<u64>]) -> rusqlite::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        let folder = folder.to_path_buf();
        Self::spawn_with(
            move |batch| {
                let noted = match &*batch.erased {
                    [] => Ok(()),
                    erased => note(erased),
                };
                noted.and_then(|()| file.save(batch)).map_err(|error| {
                    tracing::warn!(error = %error_chain(&error), "a session's audio could not be saved");
                })
            },
            move || free_space(&folder),
            recording,
            gaps,
        )
    }

    fn spawn_with(
        save: impl FnMut(&Batch) -> Result<(), ()> + Send + 'static,
        free: impl Fn() -> Option<u64> + Send + 'static,
        recording: RecordingReader,
        gaps: Gaps,
    ) -> io::Result<Self> {
        let waiting = Arc::new(Waiting {
            state: Mutex::new(State {
                free: free(),
                ..State::default()
            }),
            changed: Condvar::new(),
        });
        let mut keeper = Self {
            waiting: Arc::clone(&waiting),
            collector: None,
            writer: None,
        };
        let writing = Arc::clone(&waiting);
        keeper.writer = Some(
            thread::Builder::new()
                .name("aria-session-disk".into())
                .spawn(move || write(&writing, save, free))?,
        );
        let collector = thread::Builder::new()
            .name("aria-session-audio".into())
            .spawn(move || collect(&waiting, Source { recording, gaps }));
        match collector {
            Ok(collector) => keeper.collector = Some(collector),
            Err(error) => {
                keeper.waiting.end();
                return Err(error);
            }
        }
        Ok(keeper)
    }

    pub(super) fn watch(&self) -> SavingWatch {
        SavingWatch(Arc::clone(&self.waiting))
    }

    pub(super) fn yours(&self, live: Arc<LiveTranscript>) -> YourAudio {
        YourAudio {
            waiting: Arc::clone(&self.waiting),
            live,
        }
    }

    /// Waits for the last save. Capture must have ended, on your side too.
    pub(super) fn finish(mut self) -> LastSave {
        let is_whole = self.join();
        LastSave {
            is_whole,
            unerased: std::mem::take(&mut self.waiting.lock().erasing),
        }
    }

    fn join(&mut self) -> bool {
        self.waiting.lock().is_finishing = true;
        self.waiting.changed.notify_all();
        let collected = self
            .collector
            .take()
            .is_none_or(|collector| collector.join().is_ok());
        let written = self
            .writer
            .take()
            .is_some_and(|writer| writer.join().unwrap_or(false));
        collected && written
    }
}

impl Drop for AudioKeeper {
    fn drop(&mut self) {
        self.join();
    }
}

fn free_space(path: &Path) -> Option<u64> {
    let disk = rustix::fs::statvfs(path).ok()?;
    Some(disk.f_bavail.saturating_mul(disk.f_frsize))
}

pub fn is_low_on_space(path: &Path) -> bool {
    free_space(path).is_some_and(|free| free < LOW_SPACE)
}

struct EndsWaiting<'a>(&'a Waiting);

impl Drop for EndsWaiting<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

struct Source {
    recording: RecordingReader,
    gaps: Gaps,
}

impl Source {
    /// Returns whether the recording is over.
    fn collect(&mut self, pieces: &mut Vec<Piece>) -> bool {
        let ended = self.recording.wait_for_end(Duration::ZERO);
        // A capture that failed still hands over what it heard first.
        let _ = self.recording.fill_available();
        while let Some(gap) = self.gaps.next_through(u64::MAX) {
            pieces.push(piece_of(gap));
        }
        let mut at = self.recording.held_from();
        for samples in self
            .recording
            .samples()
            .chunks(canonical_samples(SAVE_EVERY) as usize)
        {
            let samples: Vec<i16> = samples.iter().copied().map(pcm16_from_f32).collect();
            let count = samples.len() as u64;
            pieces.push(Piece::Audio { at, samples });
            at += count;
        }
        self.recording.release_before(at);
        ended && self.recording.written() == at
    }
}

fn piece_of(gap: Gap) -> Piece {
    match gap.kind {
        GapKind::Missing => Piece::Missing(Missing {
            span: silence(gap),
            cause: Cause::NotHeard,
        }),
        GapKind::Paused => Piece::Paused {
            at: gap.at,
            lasted: gap.lasted,
        },
    }
}

fn collect(waiting: &Waiting, theirs: Source) {
    let _ends = EndsWaiting(waiting);
    let mut theirs = Some(theirs);
    let mut yours: Vec<Source> = Vec::new();
    loop {
        if let Some(source) = theirs.as_ref().or(yours.first()) {
            let _ = source.recording.wait_for_end(SAVE_EVERY);
        } else {
            // Your side can go on, or start, once theirs is lost.
            let mut state = waiting
                .changed
                .wait_while(waiting.lock(), |state| {
                    state.added.is_empty() && !state.is_finishing
                })
                .unwrap_or_else(PoisonError::into_inner);
            if state.added.is_empty() {
                state.has_ended = true;
                return;
            }
        }
        yours.append(&mut waiting.lock().added);
        let mut heard = Batch::default();
        if theirs
            .as_mut()
            .is_some_and(|source| source.collect(&mut heard.theirs))
        {
            theirs = None;
        }
        yours.retain_mut(|source| !source.collect(&mut heard.yours));

        let now = Instant::now();
        let mut state = waiting.lock();
        // Together, so one save has both.
        for (side, pieces) in [(Side::Theirs, heard.theirs), (Side::Yours, heard.yours)] {
            for piece in pieces {
                state.push(side, piece, now);
            }
        }
        drop(state);
        waiting.changed.notify_all();
    }
}

/// Returns whether everything was saved.
fn write(
    waiting: &Waiting,
    mut save: impl FnMut(&Batch) -> Result<(), ()>,
    free: impl Fn() -> Option<u64>,
) -> bool {
    let mut checked = Instant::now();
    let mut tries = 0;
    loop {
        if checked.elapsed() >= CHECK_SPACE_EVERY {
            checked = Instant::now();
            let free = free();
            waiting.lock().free = free;
        }
        let batch = {
            let state = waiting.lock();
            let (mut state, _) = waiting
                .changed
                .wait_timeout_while(state, CHECK_SPACE_EVERY, |state| {
                    !state.has_work() && !state.has_ended
                })
                .unwrap_or_else(PoisonError::into_inner);
            if !state.has_work() {
                if state.has_ended {
                    state.is_closed = true;
                    return true;
                }
                continue;
            }
            if state.must_wait_for_space() {
                drop(state);
                thread::sleep(RETRY_AFTER);
                continue;
            }
            state.take()
        };
        let taken = Instant::now();
        let saved = save(&batch);
        let mut state = waiting.lock();
        if saved.is_ok() {
            tries = 0;
            state.since = (state.theirs.has_audio() || state.yours.has_audio()).then_some(taken);
            continue;
        }
        state.put_back(batch);
        if state.has_ended {
            tries += 1;
            if tries >= LAST_TRIES {
                state.is_incomplete = true;
                state.is_closed = true;
                return false;
            }
        }
        drop(state);
        thread::sleep(RETRY_AFTER);
    }
}

#[cfg(test)]
mod tests {
    use aria_kit::audio::Recording;

    use super::*;

    const PIECE: u64 = canonical_samples(SAVE_EVERY);

    fn piece(index: u64) -> Piece {
        Piece::Audio {
            at: index * PIECE,
            samples: vec![1; PIECE as usize],
        }
    }

    fn theirs(state: &mut State, index: u64, now: Instant) {
        state.push(Side::Theirs, piece(index), now);
    }

    #[test]
    fn audio_waits_a_minute_for_a_disk_that_does_not_answer() {
        let mut state = State::default();
        let start = Instant::now();
        for side in Side::BOTH {
            state.push(side, piece(0), start);
        }
        assert_eq!(state.saving(start), AudioSaving::OnTime);
        assert_eq!(state.saving(start + LATE), AudioSaving::Late);
        for index in 1..32 {
            for side in Side::BOTH {
                state.push(side, piece(index), start + SAVE_EVERY * index as u32);
            }
        }

        assert_eq!(
            state.saving(start + SAVE_EVERY * 31),
            AudioSaving::Incomplete
        );
        assert_eq!(state.theirs.samples, MAX_WAITING);
        assert_eq!(state.yours.samples, MAX_WAITING);
        let batch = state.take();
        for pieces in [batch.theirs, batch.yours] {
            assert_eq!(pieces.first(), Some(&piece(2)));
            assert_eq!(
                pieces.last(),
                Some(&Piece::Missing(Missing {
                    span: 0..2 * PIECE,
                    cause: Cause::NotSaved,
                }))
            );
        }
    }

    #[test]
    fn a_failed_save_goes_back_ahead_of_newer_audio() {
        let mut state = State::default();
        let now = Instant::now();
        theirs(&mut state, 0, now);
        theirs(&mut state, 1, now);
        let batch = state.take();
        theirs(&mut state, 2, now);

        state.put_back(batch);

        assert_eq!(state.take().theirs, [piece(0), piece(1), piece(2)]);
    }

    #[test]
    fn a_full_disk_costs_audio_and_never_the_session() {
        let mut state = State {
            free: Some(NO_SPACE - 1),
            ..State::default()
        };
        theirs(&mut state, 0, Instant::now());

        assert_eq!(state.saving(Instant::now()), AudioSaving::Incomplete);
        assert_eq!(state.theirs.samples, 0);
    }

    #[test]
    fn everything_heard_is_saved_once_the_disk_answers() {
        let (mut recording, mut capture) = Recording::open();
        capture.push(&vec![0.5; PIECE as usize]);
        let saved = Arc::new(Mutex::new(Vec::new()));
        let answers = Arc::new(AtomicBool::new(false));
        let keeper = AudioKeeper::spawn_with(
            {
                let (saved, answers) = (Arc::clone(&saved), Arc::clone(&answers));
                move |batch: &Batch| {
                    if !answers.swap(true, Ordering::SeqCst) {
                        return Err(());
                    }
                    saved.lock().unwrap().extend_from_slice(&batch.theirs);
                    Ok(())
                }
            },
            || None,
            recording.fork_window(),
            Gaps::default(),
        )
        .unwrap();
        capture.push(&vec![0.5; PIECE as usize / 2]);
        capture.finish();

        assert!(keeper.finish().is_whole);

        let saved: u64 = saved
            .lock()
            .unwrap()
            .iter()
            .map(|piece| match piece {
                Piece::Audio { samples, .. } => samples.len() as u64,
                Piece::Missing(_) | Piece::Paused { .. } => 0,
            })
            .sum();
        assert_eq!(saved, PIECE + PIECE / 2);
    }

    #[test]
    fn a_disk_that_never_answers_does_not_hold_the_session() {
        let (mut recording, mut capture) = Recording::open();
        let keeper = AudioKeeper::spawn_with(
            |_| Err(()),
            || None,
            recording.fork_window(),
            Gaps::default(),
        )
        .unwrap();
        let watch = keeper.watch();
        capture.push(&vec![0.5; PIECE as usize]);
        capture.finish();

        assert!(!keeper.finish().is_whole);
        assert_eq!(watch.now(), AudioSaving::Incomplete);
    }

    const SECOND: u64 = canonical_samples(Duration::from_secs(1));

    fn yours(from: u64, to: u64) -> Piece {
        Piece::Audio {
            at: from * SECOND,
            samples: vec![1; ((to - from) * SECOND) as usize],
        }
    }

    fn is_quiet(piece: &Piece, at: u64) -> bool {
        let Piece::Audio { at: from, samples } = piece else {
            panic!("not audio");
        };
        samples[(at - from) as usize] == 0
    }

    #[test]
    fn what_is_erased_is_silent_wherever_it_waits_and_never_counts_as_lost() {
        let now = Instant::now();
        let mut state = State::default();
        state.push(Side::Yours, yours(0, 2), now);
        let taken = state.take();
        state.push(Side::Yours, yours(2, 4), now);
        state.push(Side::Theirs, yours(2, 4), now);
        state.lose(Side::Yours, 0..2 * SECOND);

        state.erase_yours(SECOND..5 * SECOND);
        state.put_back(taken);
        state.push(Side::Yours, yours(4, 6), now);
        state.lose(Side::Yours, 3 * SECOND..5 * SECOND);

        let batch = state.take();
        let half = SECOND / 2;
        let quiet: Vec<_> = batch.yours[..3]
            .iter()
            .zip([0, 2 * SECOND, 4 * SECOND])
            .flat_map(|(piece, at)| [is_quiet(piece, at + half), is_quiet(piece, at + 3 * half)])
            .collect();
        assert_eq!(quiet, [false, true, true, true, true, false]);
        assert!(!is_quiet(&batch.theirs[0], 2 * SECOND + half));
        assert_eq!(
            batch.yours[3..],
            [Piece::Missing(Missing {
                span: 0..SECOND,
                cause: Cause::NotSaved,
            })]
        );
        assert_eq!(batch.erased, vec![SECOND..5 * SECOND]);
    }

    #[test]
    fn one_keeper_saves_a_side_that_starts_after_theirs_was_lost() {
        let (mut recording, mut capture) = Recording::open();
        let from = 2 * SECOND;
        let saved = Arc::new(Mutex::new((0, from)));
        let keeper = AudioKeeper::spawn_with(
            {
                let saved = Arc::clone(&saved);
                move |batch: &Batch| {
                    let mut saved = saved.lock().unwrap();
                    let (theirs, yours) = &mut *saved;
                    for (pieces, to) in [(&batch.theirs, theirs), (&batch.yours, yours)] {
                        for piece in pieces {
                            let Piece::Audio { at, samples } = piece else {
                                panic!("unexpected gap in the recording");
                            };
                            assert_eq!(*at, *to);
                            *to += samples.len() as u64;
                        }
                    }
                    Ok(())
                }
            },
            || None,
            recording.fork_window(),
            Gaps::default(),
        )
        .unwrap();
        let yours = keeper.yours(Arc::new(LiveTranscript::at(PathBuf::from("/no/file"))));
        capture.push(&vec![0.5; 3 * SECOND as usize]);
        capture.finish();
        while saved.lock().unwrap().0 == 0 {
            thread::yield_now();
        }
        let (reader, mut microphone) = Recording::open_at(from as usize);
        let second = vec![0.5; SECOND as usize];
        for _ in 0..120 {
            microphone.push(&second);
        }
        yours.record(YourRecording {
            reader,
            gaps: Gaps::default(),
        });
        microphone.push(&second);
        microphone.finish();

        assert!(keeper.finish().is_whole);
        assert_eq!(*saved.lock().unwrap(), (3 * SECOND, from + 121 * SECOND));
        assert!(!yours.erase(0..SECOND), "it is over");
    }
}
