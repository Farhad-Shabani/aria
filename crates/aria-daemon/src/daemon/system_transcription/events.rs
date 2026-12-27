use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use aria_settings::event::EventEmitter;
use aria_voice::system_transcription::sessions::SessionId;
use aria_voice::system_transcription::{
    CallAlert, FlowSnapshot, SessionStage, SideLevel, SystemTranscriptionEvent,
    SystemTranscriptionEventEmitter, SystemTranscriptionStage,
};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SessionEvent {
    Stage(SessionStage),
    /// One that arrives late is worth less than none, so whoever wires the
    /// emitter drops levels a full queue can't take.
    Level(SideLevel),
    /// `None` once the alert is gone.
    CallAlert(Option<CallAlert>),
    /// The saved transcript of a session changed or went. `None` when it can
    /// be any session's.
    TranscriptChanged(Option<Arc<str>>),
}

impl SessionEvent {
    /// For the transcript at `path`. A file outside Aria's folders has no
    /// session to name.
    pub(in crate::daemon) fn changed(path: &Path) -> Self {
        let session = SessionId::of(path).map(|name| Arc::from(name.as_str()));
        Self::TranscriptChanged(session)
    }
}

pub(in crate::daemon) type SessionEventEmitter = EventEmitter<SessionEvent>;

/// Followers hear a session's start first and its end last. Another session's
/// stages can come in between, while one still writes its last words.
#[derive(Clone)]
pub(super) struct SessionEvents {
    session_id: Arc<str>,
    forward: SessionEventEmitter,
    told: Arc<Mutex<Told>>,
}

enum Told {
    /// Not even the start. Holds the flow to tell right after it.
    Nothing(Option<FlowSnapshot>),
    Started,
    Ended,
}

impl SessionEvents {
    pub(super) fn new(session_id: Arc<str>, forward: SessionEventEmitter) -> Self {
        Self {
            session_id,
            forward,
            told: Arc::new(Mutex::new(Told::Nothing(None))),
        }
    }

    pub(super) fn session_id(&self) -> &Arc<str> {
        &self.session_id
    }

    pub(super) fn emit(&self, stage: SystemTranscriptionStage) {
        // Held until the stage is out, so nothing follows the end.
        let mut told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
        let mut follows = None;
        match (&mut *told, &stage) {
            (Told::Ended, _) => return,
            (
                _,
                SystemTranscriptionStage::Stopped { .. } | SystemTranscriptionStage::Failed { .. },
            ) => *told = Told::Ended,
            (Told::Nothing(flow), SystemTranscriptionStage::FlowChanged(now)) => {
                *flow = Some(now.clone());
                return;
            }
            (Told::Nothing(flow), SystemTranscriptionStage::Started { .. }) => {
                follows = flow.take().map(SystemTranscriptionStage::FlowChanged);
                *told = Told::Started;
            }
            (Told::Nothing(_) | Told::Started, _) => {}
        }
        for stage in std::iter::once(stage).chain(follows) {
            self.forward.emit(SessionEvent::Stage(SessionStage {
                session_id: Arc::clone(&self.session_id),
                stage,
            }));
        }
    }

    pub(super) fn level(&self, level: SideLevel) {
        self.forward.emit(SessionEvent::Level(level));
    }

    pub(super) fn emitter(&self) -> SystemTranscriptionEventEmitter {
        let events = self.clone();
        SystemTranscriptionEventEmitter::forwarded_by(move |event| match event {
            SystemTranscriptionEvent::Stage(stage) => events.emit(stage),
            SystemTranscriptionEvent::Level(level) => events.level(level),
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::path::Path;

    use aria_voice::system_transcription::{MicrophoneState, SpeakerModel, StopReason};

    use super::*;

    pub(in super::super) fn unheard() -> SessionEvents {
        SessionEvents::new(Arc::from("s"), SessionEventEmitter::unsubscribed())
    }

    /// Returns the stages told so far, whichever session's.
    pub(in super::super) fn heard() -> (SessionEvents, Arc<Mutex<Vec<SystemTranscriptionStage>>>) {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let events = SessionEvents::new(
            Arc::from("s"),
            SessionEventEmitter::forwarded_by({
                let heard = Arc::clone(&heard);
                move |event| {
                    if let SessionEvent::Stage(SessionStage { stage, .. }) = event {
                        heard.lock().unwrap().push(stage);
                    }
                }
            }),
        );
        (events, heard)
    }

    #[test]
    fn followers_hear_nothing_of_a_session_after_its_end() {
        let (events, heard) = heard();
        let late = events.emitter();
        let stopped = || SystemTranscriptionStage::Stopped {
            reason: StopReason::Asked,
            transcript: None,
            entry: None,
            note_pending: false,
            transcript_empty: true,
        };

        events.emit(stopped());
        late.emit(SystemTranscriptionStage::LinesRevised {
            from: 0,
            lines: Vec::new(),
        });
        late.emit(stopped());

        assert_eq!(heard.lock().unwrap().len(), 1);
    }

    #[test]
    fn followers_hear_the_flow_right_after_the_start_however_early_it_changed() {
        let (events, heard) = heard();
        let flow = |is_paused| {
            SystemTranscriptionStage::FlowChanged(FlowSnapshot {
                microphone: MicrophoneState::Off,
                session_id: Arc::from("s"),
                app: None,
                call: None,
                has_microphone_audio: false,
                is_blind: false,
                is_mac_audio_failing: false,
                is_paused,
                question: None,
                has_ended: false,
            })
        };
        let started = SystemTranscriptionStage::Started {
            transcript: Arc::from(Path::new("/tmp/transcript.txt")),
            speaker_model: SpeakerModel::Installed,
        };

        events.emit(flow(false));
        events.emit(flow(true));
        events.emit(started.clone());
        events.emit(flow(false));

        assert_eq!(*heard.lock().unwrap(), [started, flow(true), flow(false)]);
    }
}
