use std::io;
use std::sync::Arc;
use std::time::Duration;

use aria_kit::audio::canonical_duration;
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;
use aria_primitives::cancel::CancelToken;
use aria_primitives::error_chain;

use super::super::SpeakerModel;
use super::super::lines::HeardLine;
use super::super::side::Side;
use super::audio::{AudioFile, Cause};
use super::catalog::{Ended, FinalFile, Keeping, Removing, Session};
use super::document::{Document, Place};
use super::whole::Heard;
use super::{Claim, SaveHistory, SessionError, merge, whole};
use crate::config::{SpeakerConfig, SystemTranscriptionConfig};
use crate::history::Store;
use crate::stt::Language;
use crate::transcript_file;

pub struct Decoder {
    pub config: SystemTranscriptionConfig,
    pub speaker: SpeakerConfig,
    pub speaker_model: SpeakerModel,
    pub vocabulary: Arc<VocabularyMatcher>,
}

pub struct Finishing {
    pub(super) claim: Claim,
    pub(super) language: Language,
    pub(super) cancel: CancelToken,
}

impl Finishing {
    pub fn language(&self) -> &Language {
        &self.language
    }

    /// Transcribes the saved audio, which can take minutes.
    pub fn run(self, decoder: &Decoder, history: &Store, save: SaveHistory) {
        let finished = self.finish(decoder, history, save);
        let Claim { folder, session_id } = &self.claim;
        if self.cancel.is_cancelled() {
            tracing::info!(session = session_id.0, "finishing a session was called off");
        } else if let Err(error) = finished {
            tracing::warn!(session = session_id.0, error = %error_chain(&error), "a session could not be finished");
            folder.works().failed.insert(session_id.clone());
        }
    }

    fn finish(
        &self,
        decoder: &Decoder,
        history: &Store,
        save: SaveHistory,
    ) -> Result<(), SessionError> {
        let Claim { folder, session_id } = &self.claim;
        let audio = AudioFile::open(&folder.audio_path(session_id), &folder.at_rest)?;
        let unsaved = unsaved_spans(&audio)?;

        let heard = whole::transcribe(&audio, decoder, self.language(), &self.cancel, || true)?;
        self.keep(&heard, &unsaved, history, save)
    }

    pub(super) fn keep(
        &self,
        heard: &Heard,
        unsaved: &[Place],
        history: &Store,
        save: SaveHistory,
    ) -> Result<(), SessionError> {
        let Claim { folder, session_id } = &self.claim;
        let session = folder
            .catalog
            .get(session_id)?
            .ok_or(SessionError::Missing)?;
        let live = match session.keeping {
            // The person has its words already, in a file Aria only adds to.
            Keeping::Output => None,
            Keeping::History | Keeping::Unsaved => live_transcript(&session)?,
        };
        let live_text = live.as_deref().unwrap_or_default();
        let repeated = heard.repeated_lines(&[]);
        let lines = merge::with_unsaved(heard.lines(&[]), &repeated, live_text, unsaved);
        let mut document = Document::new(&lines).with_repeats(repeated);
        document.renumber();
        if document.lines.is_empty() {
            folder.catalog.set_removing(session_id, Removing::Deleted)?;
            return folder.remove(&session, history);
        }
        let text = document.text();
        let (pass, due) = super::after_pass(heard, session.retention);
        if !folder.catalog.end(
            session_id,
            &Ended {
                duration_ms: session.duration_ms,
                text: &text,
                due_at_ms: due,
                pass,
                file: FinalFile::Waits {
                    holds: live.as_deref(),
                },
                ended_at_ms: None,
                is_undecided: false,
            },
            &document,
        )? {
            return Err(SessionError::Missing);
        }
        folder.expire_final(session_id, pass, session.retention);
        folder.publish(&session, history, save)
    }
}

/// Where the saved audio lacks what Aria heard, with an end of
/// `Duration::MAX` where a side stops short of its session.
pub(super) fn unsaved_spans(audio: &AudioFile) -> Result<Vec<Place>, SessionError> {
    let is_whole = audio.is_whole()?;
    let mut unsaved = Vec::new();
    for side in Side::BOTH {
        let missing = audio
            .missing(side)?
            .into_iter()
            .filter(|missing| missing.cause == Cause::NotSaved)
            .map(|missing| {
                canonical_duration(missing.span.start)..canonical_duration(missing.span.end)
            });
        unsaved.extend(missing.map(|span| Place { side, span }));
        if !is_whole {
            let span = canonical_duration(audio.saved_to(side)?)..Duration::MAX;
            unsaved.push(Place { side, span });
        }
    }
    Ok(unsaved)
}

pub(super) fn audio_marked(
    lines: Vec<HeardLine>,
    unsaved: &[Place],
) -> impl Iterator<Item = HeardLine> {
    lines.into_iter().map(|mut line| {
        line.has_audio = !unsaved.iter().any(|Place { side, span }| {
            *side == line.side && line.from < span.end && span.start < line.to
        });
        line
    })
}

pub(super) fn live_transcript(session: &Session) -> io::Result<Option<String>> {
    match transcript_file::read_whole(&session.path) {
        Ok(text) => Ok(Some(text).filter(|text| !text.trim().is_empty())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
