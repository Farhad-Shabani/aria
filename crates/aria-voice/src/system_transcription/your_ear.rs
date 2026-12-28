//! Hears your side of a running session, on threads of its own.

use std::ops::Range;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{Scope, ScopedJoinHandle};
use std::time::Duration;

use aria_kit::speaker::{Admission, TurnFeed};
use aria_kit::voice_activity::{SpeechDetector, VoiceActivityDetector};
use aria_primitives::error_chain;
use aria_speaker::wespeaker::WeSpeaker;

use super::session::LiveSegment;
use super::tap::Gaps;
use super::your_side::{Erased, YourRecording};
use super::{SessionLanguage, SystemTranscriptionError};
use crate::hearing::{Board, Decoding, Event, Hearing, LeadingSilence};
use crate::speaker::{Diarizer, VoiceprintTracker};
use crate::stt::{Recognizer, Streaming, Transcription};

const LOOK_EVERY: Duration = Duration::from_millis(200);

pub struct YourSideFeed {
    pub recordings: Receiver<YourRecording>,
    pub erased: Erased,
    /// Whether a final pass reads the recording again, which brings back what
    /// the live text hid by mistake.
    pub is_read_again: bool,
}

pub(super) struct YourListening<V> {
    pub(super) vad: Option<V>,
    pub(super) diarizer: Option<Diarizer<WeSpeaker>>,
}

pub(super) enum YourSaid {
    Began {
        at: u64,
        gaps: Gaps,
    },
    Segment(LiveSegment),
    /// No later segment starts before `to`. The last words so far ended at
    /// `spoken_to`.
    Reached {
        to: u64,
        spoken_to: u64,
    },
    /// Some of what was decoded is in no segment.
    DroppedWords,
    /// Decodes disagreed about some words to the end.
    DisputedWords,
    /// Always comes last, also after an error or a panic.
    Ended,
}

struct SaysEnd(Sender<YourSaid>);

impl Drop for SaysEnd {
    fn drop(&mut self) {
        let _ = self.0.send(YourSaid::Ended);
    }
}

pub(super) struct YourEar<'scope> {
    said: Receiver<YourSaid>,
    erased: Erased,
    taken: usize,
    thread: Option<ScopedJoinHandle<'scope, ()>>,
}

impl<'scope> YourEar<'scope> {
    /// `load` is called once there is a recording, so a session without your
    /// side loads no second set of models.
    pub(super) fn spawn<'env, T, V>(
        scope: &'scope Scope<'scope, 'env>,
        audio: YourSideFeed,
        transcription: &'env Transcription<T, Streaming>,
        language: &'env SessionLanguage,
        load: impl FnOnce() -> YourListening<V> + Send + 'scope,
    ) -> std::io::Result<Self>
    where
        T: Recognizer,
        V: VoiceActivityDetector + Send,
    {
        let YourSideFeed {
            recordings, erased, ..
        } = audio;
        let (say, said) = channel();
        let thread = std::thread::Builder::new()
            .name("aria-your-hearing".into())
            .spawn_scoped(scope, move || {
                let _end = SaysEnd(say.clone());
                let Ok(recording) = recordings.recv() else {
                    return;
                };
                if let Err(error) = hear(recording, transcription, language, load(), &say) {
                    tracing::warn!(error = %error_chain(&error), "your side has no more live text");
                }
            })?;
        Ok(Self {
            said,
            erased,
            taken: 0,
            thread: Some(thread),
        })
    }

    pub(super) fn said(&self) -> Option<YourSaid> {
        self.said.try_recv().ok()
    }

    /// Blocks until your side says more. `None` once it has ended.
    pub(super) fn last_said(&self) -> Option<YourSaid> {
        self.said.recv().ok()
    }

    pub(super) fn erased(&mut self) -> Vec<Range<u64>> {
        let new = self.erased.all().split_off(self.taken);
        self.taken += new.len();
        new
    }

    pub(super) fn finish(&mut self) {
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("hearing your side panicked; the other side goes on");
        }
    }
}

fn hear<T, V>(
    recording: YourRecording,
    transcription: &Transcription<T, Streaming>,
    language: &SessionLanguage,
    mut listening: YourListening<V>,
    say: &Sender<YourSaid>,
) -> Result<(), SystemTranscriptionError>
where
    T: Recognizer,
    V: VoiceActivityDetector + Send,
{
    let YourRecording {
        reader: mut recording,
        gaps,
    } = recording;
    let from = recording.held_from();
    // A send fails only once the session is over, and then nobody needs it.
    let _ = say.send(YourSaid::Began { at: from, gaps });
    let board = Board::new();
    let cancel = board.token(|| false);
    let mut operation = language
        .or_detected(|language| transcription.start_with(language, &cancel))
        .map_err(SystemTranscriptionError::from)?;
    operation.continue_after_conflicts();
    operation
        .skip_before(&mut recording, from)
        .map_err(SystemTranscriptionError::from)?;
    let tracker = listening
        .diarizer
        .as_mut()
        .map(|diarizer| VoiceprintTracker::numbering(diarizer, from));
    let feed = listening
        .vad
        .as_mut()
        .map(|vad| SpeechDetector::new(vad, from))
        .map(|speech| TurnFeed::start(&mut recording, speech, tracker));
    std::thread::scope(|scope| {
        let decoding = Decoding {
            operation,
            recording: &mut recording,
            previews: false,
            leading: LeadingSilence::Skip,
        };
        let mut hearing = Hearing::start(scope, decoding, feed, Admission::Spoken, &board, &cancel)
            .map_err(super::session::system_transcription_error)?;
        loop {
            let due = std::time::Instant::now() + LOOK_EVERY;
            match hearing
                .next_until(Some(due))
                .map_err(super::session::system_transcription_error)?
            {
                Some(Event::Released(released)) => {
                    let _ = say.send(YourSaid::Segment(released.into()));
                }
                Some(Event::Timeline(_) | Event::Preview(_) | Event::Idle) => {}
                None => break,
            }
            let _ = say.send(YourSaid::Reached {
                to: hearing.settled_to(),
                spoken_to: hearing.spoken_to().unwrap_or(from),
            });
        }
        match hearing.finish() {
            Ok(ended) => {
                for event in ended.events {
                    if let Event::Released(released) = event {
                        let _ = say.send(YourSaid::Segment(released.into()));
                    }
                }
                if ended.has_dropped_words {
                    let _ = say.send(YourSaid::DroppedWords);
                }
                if super::session::left_disputed(ended.transcript)? {
                    let _ = say.send(YourSaid::DisputedWords);
                }
                Ok(())
            }
            Err(error) => super::session::system_transcription_ended(error),
        }
    })
}
