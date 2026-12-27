//! Takes back what your microphone recorded in a session: its audio, its words,
//! and what was made from them. A note of what must go is written first and
//! removed last, and the catalog keeps the lines until the file is without
//! them. So a crash or a failure only delays it.

use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use aria_primitives::error_chain;

use super::audio::{ALL, AudioFile};
use super::catalog::{Keeping, Removing, Session, State};
use super::document::Document;
use super::keeper::LiveTranscript;
use super::{SaveHistory, SessionError, SessionId, SessionsFolder, Unnoted, Work};
use super::{is_due, merge};
use crate::history::{HistoryError, Store};
use crate::transcript_file;

impl SessionsFolder {
    /// Takes your side out of `span` of a session, in samples, whether it still
    /// records or ended. Once this returns `Ok`, a crash or a failure only
    /// delays it.
    pub fn erase_yours(
        self: &Arc<Self>,
        session_id: &str,
        span: Range<u64>,
        history: &Store,
        save: SaveHistory,
    ) -> Result<(), SessionError> {
        let session_id = SessionId::parse(session_id).ok_or(SessionError::Missing)?;
        let session = self
            .catalog
            .get(&session_id)?
            .ok_or(SessionError::Missing)?;
        // Once it ended, its lines tell.
        let takes_words = session.state == State::Recording
            && LiveTranscript::at(session.path).has_yours_in(&span);
        if !self
            .catalog
            .start_erasing_yours(&session_id, &[span], takes_words)?
        {
            return Err(SessionError::Missing);
        }
        // While it records, its end finishes this: see `settle`.
        if let Ok(_claim) = self.claim_from_finish(&session_id) {
            self.end_pass(&session_id);
            if let Err(error) = self.finish_erasing(&session_id, history, save) {
                tracing::warn!(session = session_id.0, error = %error_chain(&error), "a part of your side waits to be erased");
            }
        }
        self.remove_damaged_copy()
    }

    /// Finishes what waited for the end of a recording: erases what must go,
    /// and writes a text that isn't out yet. The caller holds the recording's
    /// claim.
    pub(super) fn settle(
        &self,
        session_id: &SessionId,
        history: &Store,
    ) -> Result<(), SessionError> {
        // Whoever notes more to erase from here on waits for the claim, and
        // finishes it. What was noted before is seen here.
        self.works()
            .under_way
            .insert(session_id.clone(), Work::Changing);
        match self.catalog.get(session_id)? {
            Some(session) if session.removing == Removing::Deleted => {
                self.remove(&session, history)
            }
            Some(session) if session.is_erasing_yours => {
                self.finish_erasing(session_id, history, SaveHistory::Off)
            }
            Some(session) if session.state == State::Ended && session.is_unpublished => {
                self.publish(&session, history, SaveHistory::Off)
            }
            _ => Ok(()),
        }
    }

    /// Erases what was noted of a session. The caller holds its claim. Every
    /// step can run again.
    pub(super) fn finish_erasing(
        &self,
        session_id: &SessionId,
        history: &Store,
        save: SaveHistory,
    ) -> Result<(), SessionError> {
        if let Some(session) = self.catalog.get(session_id)?
            && session.state == State::Recording
        {
            // Its end couldn't be saved.
            let (from_ms, retention) = (session.started_at_ms, session.retention);
            self.interrupt(session_id, from_ms, retention, std::time::Duration::ZERO)?;
        }
        let session = self.catalog.get(session_id)?;
        let Some(mut session) = session.filter(|session| session.removing == Removing::No) else {
            return Ok(());
        };
        let is_due = is_due(&session);
        if is_due {
            self.remove_audio(session_id)?;
        }
        let erased = self.catalog.erasing_yours(session_id)?;
        let [saved, _] = self.transcripts_of(session_id);
        let is_done = history.take_erased_live(&saved, &erased);
        if is_done && session.owes_quotes {
            self.catalog.set_owes_quotes(session_id, false)?;
            session.owes_quotes = false;
        }
        // Checked later, so audio that can't be opened doesn't keep the words
        // in the file.
        let audio = self.erase_your_audio(session_id, &erased);
        if !is_done && self.is_away(&session) {
            self.erase_quotes_of_away(&session, &erased, history)?;
        }
        match session.state {
            State::Ended => self.erase_final_text(session_id, &erased, history, save)?,
            State::Interrupted | State::Recording => {
                self.erase_live_text(&session, &erased, history)?;
                if is_due {
                    return self.forget(session_id);
                }
            }
        }
        audio?;
        self.catalog.yours_erased(session_id, &erased)?;
        if session.state == State::Interrupted && !self.has_saved_audio(session_id)? {
            return self.forget(session_id);
        }
        Ok(())
    }

    /// Whether the session's file is in a folder that isn't there now, as on a
    /// drive that isn't connected.
    fn is_away(&self, session: &Session) -> bool {
        session.keeping != Keeping::Output
            && matches!(session.path.symlink_metadata(),
                Err(error) if error.kind() == io::ErrorKind::NotFound)
            && self.folders.check().is_err()
    }

    /// The file waits for its folder. What quotes it doesn't have to.
    fn erase_quotes_of_away(
        &self,
        session: &Session,
        erased: &[Range<u64>],
        history: &Store,
    ) -> Result<(), SessionError> {
        let session_id = &session.id;
        let ended = match session.state {
            State::Ended => {
                let document = self.catalog.document(session_id)?.unwrap_or_default();
                let stored = self.catalog.text(session_id)?.unwrap_or_default();
                let left = document.without_yours_in(erased);
                let text = without_words(&stored, &stored, erased, (&document, &left));
                if left == document && text == stored && !session.owes_quotes {
                    return Ok(());
                }
                Some(text)
            }
            State::Interrupted | State::Recording => None,
        };
        // Once the file is there, the excerpt comes from it again.
        self.catalog.set_owes_quotes(session_id, true)?;
        history.change_excerpt(&session.path, |excerpt| match ended {
            Some(text) => text,
            None => merge::without_yours_live(excerpt, erased, &Document::default()),
        })?;
        Ok(history.delete_made_from(&session.path)?)
    }

    pub(super) fn erase_your_audio(
        &self,
        session_id: &SessionId,
        erased: &[Range<u64>],
    ) -> Result<(), SessionError> {
        let path = self.audio_path(session_id);
        if path.exists() {
            AudioFile::open(&path, &self.at_rest)?.erase_yours(erased)?;
        }
        Ok(())
    }

    /// Whether your side has any sound outside `erased`, where the rest of an
    /// erased line can be. Audio that can't be read counts as having some.
    fn has_yours_outside(&self, session_id: &SessionId, erased: &[Range<u64>]) -> bool {
        let path = self.audio_path(session_id);
        if erased.contains(&ALL) || !path.exists() {
            return false;
        }
        AudioFile::open(&path, &self.at_rest)
            .and_then(|mut audio| {
                audio.erase_yours(erased)?;
                Ok(!audio.are_yours_silent()?)
            })
            .unwrap_or(true)
    }

    /// Takes the excerpt from the file again, and deletes what was made from
    /// the words that went. Call it once the file is without them, or something
    /// new could still quote them.
    pub(super) fn erase_quotes(
        transcript: &Path,
        left: &str,
        history: &Store,
    ) -> Result<(), SessionError> {
        history.transcript_erased(transcript, left)?;
        Ok(history.delete_made_from(transcript)?)
    }

    fn has_saved_audio(&self, session_id: &SessionId) -> Result<bool, SessionError> {
        let path = self.audio_path(session_id);
        Ok(path.exists() && AudioFile::open(&path, &self.at_rest)?.length()? > 0)
    }

    fn erase_final_text(
        &self,
        session_id: &SessionId,
        erased: &[Range<u64>],
        history: &Store,
        save: SaveHistory,
    ) -> Result<(), SessionError> {
        let mut session = self.ended(session_id)?;
        if session.is_unpublished {
            // Its last text goes out first, or the file would look changed by
            // someone else.
            self.publish(&session, history, save)?;
            session = self.ended(session_id)?;
        }
        let document = self.catalog.document(session_id)?.unwrap_or_default();
        let left = document.without_yours_in(erased);
        let stored = self.catalog.text(session_id)?.unwrap_or_default();
        let written = match transcript_file::read_whole(&session.path) {
            Ok(written) => Some(written),
            // Whoever removed the file doesn't get it back. A folder that is
            // away can still have it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.folders.check()?;
                None
            }
            Err(error) => return Err(error.into()),
        };
        let before = written.as_deref().unwrap_or(&stored);
        let text = without_words(before, &stored, erased, (&document, &left));

        let has_words = !text.trim().is_empty();
        let can_hear_more = session.has_audio
            && (session.is_undecided || self.has_yours_outside(session_id, erased));
        if left.lines.is_empty() && !has_words && !can_hear_more {
            return self.remove_marked(&session, history);
        }
        if left == document && text == before && !session.owes_quotes {
            if written.is_some() {
                // The session took them out while it ran, and nothing made sure
                // of it.
                transcript_file::sync_folder(&session.path)?;
            }
            return Ok(());
        }
        if written.is_some() && text != before {
            self.folders.check()?;
            // Noted first, since the lines may not tell once it is written.
            self.catalog.set_owes_quotes(session_id, true)?;
            transcript_file::replace(&session.path, text.as_bytes())?;
        }
        let synced = match written {
            Some(_) => transcript_file::sync_folder(&session.path),
            None => Ok(()),
        };
        // A folder that can't be synced keeps no quotes.
        Self::erase_quotes(&session.path, &text, history)?;
        synced?;
        if session.keeping == Keeping::Unsaved && !has_words {
            transcript_file::unlink(&session.path)?;
        }
        if left.lines.is_empty() && has_words && written.is_some() {
            // Only what the person wrote is left, and Aria never writes over
            // that.
            return self.forget(session_id);
        }
        Ok(self.catalog.erased(session_id, &left, &text)?)
    }

    /// Takes `erased` out of what a cut-short session wrote so far. No document
    /// has its lines yet, and only their stamps say when they were said.
    fn erase_live_text(
        &self,
        session: &Session,
        erased: &[Range<u64>],
        history: &Store,
    ) -> Result<(), SessionError> {
        let session_id = &session.id;
        let mut owes_quotes = session.owes_quotes;
        let mut synced = Ok(());
        if session.keeping == Keeping::Output {
            // The person owns a file they named, so it stays as it is.
        } else {
            match self.live_text(&session.path)? {
                // Nothing says which words its entry still has.
                None => owes_quotes = true,
                Some(live) => {
                    let text = merge::without_yours_live(&live, erased, &Document::default());
                    if text != live {
                        // Noted first, since the file can't tell once it is
                        // written.
                        self.catalog.set_owes_quotes(session_id, true)?;
                        owes_quotes = true;
                        transcript_file::replace(&session.path, text.as_bytes())?;
                    }
                    synced = transcript_file::sync_folder(&session.path);
                }
            }
        }
        if owes_quotes {
            Self::erase_quotes(&session.path, "", history)?;
            self.catalog.set_owes_quotes(session_id, false)?;
        }
        Ok(synced?)
    }

    /// `None` once the file is gone. Fails while its folder is away.
    pub(super) fn live_text(&self, transcript: &Path) -> Result<Option<String>, SessionError> {
        match transcript_file::read_whole(transcript) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.folders.check()?;
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// An ended session without the words that wait to be erased. The rest of
    /// their erasure stays with whoever noted it.
    pub(super) fn without_erased_words(
        &self,
        session: Session,
        history: &Store,
        save: SaveHistory,
    ) -> Result<Session, SessionError> {
        if !session.is_erasing_yours {
            return Ok(session);
        }
        let erased = self.catalog.erasing_yours(&session.id)?;
        self.erase_final_text(&session.id, &erased, history, save)?;
        self.ended(&session.id)
    }

    /// Erases words of a session that just ended while the catalog can't note
    /// them.
    pub(super) fn erase_unnoted(
        &self,
        session_id: &SessionId,
        unnoted: &Unnoted,
        history: Option<&Store>,
    ) -> Result<(), SessionError> {
        let [saved, unsaved] = self.transcripts_of(session_id);
        if history.is_some_and(|store| store.take_erased_live(&saved, &unnoted.spans)) {
            // The live transcript knew each word's time, and here the text could
            // lose more than what must go.
            return Ok(());
        }
        let mut owes_quotes = unnoted.takes_words;
        for transcript in [&saved, &unsaved] {
            let Some(live) = self.live_text(transcript)? else {
                continue;
            };
            let text = merge::without_yours_live(&live, &unnoted.spans, &Document::default());
            if text != live {
                transcript_file::replace(transcript, text.as_bytes())?;
                owes_quotes = true;
            }
        }
        if owes_quotes {
            let history = history.ok_or(HistoryError::Unavailable)?;
            Self::erase_quotes(&saved, "", history)?;
        }
        Ok(())
    }

    /// Tries again what [`Self::erase_unnoted`] couldn't erase. What the catalog
    /// can note by now is finished as any other erasure.
    pub(super) fn retry_unnoted(self: &Arc<Self>, history: &Store) {
        let waiting = std::mem::take(&mut self.works().unnoted);
        for (session_id, unnoted) in waiting {
            let erased = self.claim(&session_id, Work::Changing).and_then(|_claim| {
                match self
                    .catalog
                    .start_erasing_yours(&session_id, &unnoted.spans, true)
                {
                    Ok(true) => Ok(()),
                    Ok(false) | Err(_) => self.erase_unnoted(&session_id, &unnoted, Some(history)),
                }
            });
            if let Err(error) = erased {
                tracing::warn!(session = session_id.0, error = %error_chain(&error), "a part of your side waits to be erased");
                self.works().unnoted.insert(session_id, unnoted);
            }
        }
    }
}

/// `text` without what `left` lacks of `document`. `stored` is the text the
/// catalog has.
fn without_words(
    text: &str,
    stored: &str,
    erased: &[Range<u64>],
    (document, left): (&Document, &Document),
) -> String {
    let text = merge::without_erased(text, document, left);
    if stored == document.text() {
        return text;
    }
    // Someone wrote into an older text, whose lines nobody has.
    merge::without_yours_live(&text, erased, document)
}
