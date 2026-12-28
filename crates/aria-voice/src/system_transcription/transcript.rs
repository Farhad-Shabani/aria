//! The lines of one session's transcript, which followers and the file share.
//!
//! Segments arrive in order and wait. Each sets in turn and joins the lines.
//! A closed line goes to the file and its text never changes again, since text
//! that moves under a reader loses their place. Only taking back your side
//! removes one. The open line still changes: it grows, and may lose the mark
//! that closed it.

use std::io;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use aria_kit::transcription::SentenceBoundary;

use super::event::{LinePlacement, ParagraphJoin, TranscriptLine};
use super::labels::Numbers;
use super::paragraphs::{Paragraph, Paragraphs, Segment};
use super::side::Side;
use super::sink::TranscriptFile;
use crate::dictation::Utterance;
use crate::speaker::{Label, Merged};

/// Lines that replace every line a follower holds from `from` on.
pub(super) struct Revised {
    pub(super) from: u32,
    pub(super) lines: Vec<TranscriptLine>,
}

pub(super) struct Transcript<'a> {
    file: &'a mut TranscriptFile,
    segments: Vec<Segment>,
    /// When the newest segment arrived.
    arrived: Instant,
    /// How many segments have set, from the first.
    set_to: usize,
    /// The lines the set segments make.
    lines: Paragraphs,
    /// The numbers lines show voices under. A number stays with its voice.
    numbers: Numbers,
    /// How many closed lines the file holds.
    filed: usize,
    /// The first line followers may not hold as set. A failed write ends a
    /// call before its lines reach them, so the next call sends them too.
    sent: usize,
    /// Whether a segment set since `sent`.
    unsent: bool,
}

impl<'a> Transcript<'a> {
    pub(super) fn new(file: &'a mut TranscriptFile) -> Self {
        Self {
            file,
            segments: Vec::new(),
            arrived: Instant::now(),
            set_to: 0,
            lines: Paragraphs::default(),
            numbers: Numbers::default(),
            filed: 0,
            sent: 0,
            unsent: false,
        }
    }

    /// Adds the segment an utterance makes, to wait until it sets. The audio it
    /// was decoded from ends at `until`.
    pub(super) fn push(
        &mut self,
        side: Side,
        utterance: Utterance<'_>,
        until: u64,
        sentence_ended_before: Option<bool>,
        closing: SentenceBoundary,
        embedding: Option<&[f32]>,
    ) {
        let now = Instant::now();
        self.segments.push(Segment {
            side,
            label: utterance.speaker.filter(|_| side == Side::Yours).cloned(),
            text: utterance.text.to_owned(),
            // One clock for the file, the follower and the speaker timeline:
            // the recording's own. A wall clock would drift from the audio
            // the speaker timeline is read on.
            from: utterance.at,
            until,
            span: utterance.span,
            arrived_after: now.duration_since(self.arrived),
            sentence_ended_before,
            closing,
            embedding: embedding.map(<[f32]>::to_vec),
        });
        self.arrived = now;
    }

    pub(super) fn segments(&self) -> &[Segment] {
        &self.segments
    }

    pub(super) fn set_to(&self) -> usize {
        self.set_to
    }

    pub(super) fn numbers(&self) -> &Numbers {
        &self.numbers
    }

    /// Whether the session has no words.
    pub(super) fn is_empty(&self) -> bool {
        let mut waiting = self.segments[self.set_to..].iter();
        self.lines.all().next().is_none() && waiting.all(|segment| segment.text.is_empty())
    }

    /// Sets the first waiting segment under `label`, in the track's numbers,
    /// and files the lines that closed. Returns where it shows, and the label
    /// it shows under.
    pub(super) fn set_next(
        &mut self,
        label: Option<&Label>,
    ) -> io::Result<(LinePlacement, Option<Label>)> {
        let label = label.map(|label| self.numbers.keep(label));
        let join = self.lines.add(&self.segments[self.set_to], label.as_ref());
        self.set_to += 1;
        self.unsent = true;
        self.file_closed()?;
        let placement = LinePlacement {
            number: line_number(self.lines.all().count() - 1),
            join,
        };
        Ok((placement, label))
    }

    /// Skips the first waiting segment if it was erased, which leaves nothing
    /// to set. Returns whether it did.
    pub(super) fn skip_erased(&mut self) -> bool {
        let is_erased = self.segments[self.set_to].text.is_empty();
        self.set_to += usize::from(is_erased);
        is_erased
    }

    /// Takes back what your side said in `range`, from the file too when Aria
    /// made it.
    pub(super) fn erase_yours(&mut self, range: &Range<u64>) -> io::Result<()> {
        let waits = self.segments[self.set_to..].iter_mut();
        for segment in waits.filter(|segment| segment.side == Side::Yours) {
            if segment.from < range.end && range.start < segment.until {
                segment.text.clear();
                self.unsent = true;
            }
        }
        let first = self.lines.erase_yours(range);
        if let Some(first) = first {
            self.sent = self.sent.min(first);
            self.unsent = true;
        }
        let had_words = first.is_some_and(|first| first < self.filed);
        if had_words {
            self.filed = self.lines.closed().len();
            self.file.replace(self.lines.closed())?;
        }
        self.file.erased(range.clone(), had_words);
        Ok(())
    }

    /// Follows the track's merges, so a shown voice keeps its number. Returns
    /// the merges that join two shown voices, in shown numbers. Set lines
    /// don't change.
    pub(super) fn merge(&mut self, merges: &[Merged]) -> Vec<Merged> {
        merges
            .iter()
            .filter_map(|merge| self.numbers.merge(merge))
            .collect()
    }

    /// Where the newest segment shows while it waits.
    pub(super) fn waiting_tail(&self) -> LinePlacement {
        let (waiting, join) = self.waiting();
        let lines = self.lines.all().count() + waiting.all().count();
        LinePlacement {
            number: line_number(lines.saturating_sub(1)),
            join,
        }
    }

    /// Marks the closed lines as held by followers.
    pub(super) fn mark_sent(&mut self) {
        self.sent = self.lines.closed().len();
        self.unsent = false;
    }

    /// The lines followers have not seen set, and the waiting text after
    /// them, once a segment set since the last time.
    pub(super) fn revised(&mut self) -> Option<Revised> {
        if !self.unsent {
            return None;
        }
        let revised = Revised {
            from: line_number(self.sent),
            lines: self.lines_from(self.sent),
        };
        self.mark_sent();
        Some(revised)
    }

    pub(super) fn is_filed(&self) -> bool {
        self.set_to == self.segments.len() && self.filed == self.lines.all().count()
    }

    pub(super) fn close_line(&mut self) -> io::Result<()> {
        self.lines.close();
        self.file_closed()
    }

    /// Closes the last line and files it. Returns every line, for a rewrite.
    pub(super) fn finish(mut self) -> io::Result<Vec<Paragraph>> {
        self.close_line()?;
        let lines = std::mem::take(&mut self.lines);
        // Nothing is left for the drop to file.
        self.filed = 0;
        Ok(lines.into_closed())
    }

    /// The lines from `from` on: the set ones, then the waiting.
    fn lines_from(&self, from: usize) -> Vec<TranscriptLine> {
        let (waiting, _) = self.waiting();
        let set = self.lines.all().skip(from);
        set.chain(waiting.all())
            .map(|paragraph| TranscriptLine {
                at_seconds: paragraph.at,
                label: shown_name(paragraph.side, paragraph.label.as_ref()),
                text: Arc::from(paragraph.text.as_str()),
            })
            .collect()
    }

    /// The waiting segments as lines of their own, cut by pause and size
    /// only, and how the newest of them joined.
    fn waiting(&self) -> (Paragraphs, ParagraphJoin) {
        let mut waiting = Paragraphs::default();
        let mut join = ParagraphJoin::Starts;
        let waits = self.segments[self.set_to..].iter();
        for segment in waits.filter(|segment| !segment.text.is_empty()) {
            join = waiting.add(segment, segment.label.as_ref());
        }
        (waiting, join)
    }

    /// Appends the lines that closed since the last call.
    fn file_closed(&mut self) -> io::Result<()> {
        self.file.append(&self.lines.closed()[self.filed..])?;
        self.filed = self.lines.closed().len();
        Ok(())
    }
}

pub(super) fn shown_name(side: Side, label: Option<&Label>) -> Option<Arc<str>> {
    side.name_of(label).map(Arc::from)
}

fn line_number(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// The open line reaches the file however the session ends.
impl Drop for Transcript<'_> {
    fn drop(&mut self) {
        self.lines.close();
        if let Err(error) = self.file_closed() {
            tracing::warn!(%error, "failed to flush the final transcript paragraph");
        }
    }
}

#[cfg(test)]
pub(super) mod testing {
    use std::path::PathBuf;

    use aria_kit::audio::CANONICAL_SAMPLE_RATE;
    use aria_kit::transcription::SentenceBoundary;

    use super::super::event::ParagraphJoin;
    use super::super::sink::TranscriptFile;
    use super::Transcript;
    use crate::dictation::Utterance;
    use crate::speaker::Label;

    pub(in super::super) fn heard<'a>(speaker: Option<&'a Label>, text: &'a str) -> Utterance<'a> {
        Utterance::new(text, speaker, 0, None)
    }

    /// An utterance running from `at` for `seconds`.
    pub(in super::super) fn spanning<'a>(
        at: u64,
        seconds: u64,
        speaker: Option<&'a Label>,
        text: &'a str,
    ) -> Utterance<'a> {
        let rate = u64::from(CANONICAL_SAMPLE_RATE);
        Utterance {
            at: at * rate,
            span: Some(at * rate..(at + seconds) * rate),
            ..heard(speaker, text)
        }
    }

    /// An utterance from an engine that times nothing: the decoder still
    /// knows where it had reached, and only that reaches the stamp.
    pub(in super::super) fn untimed<'a>(
        at: u64,
        speaker: Option<&'a Label>,
        text: &'a str,
    ) -> Utterance<'a> {
        Utterance {
            at: at * u64::from(CANONICAL_SAMPLE_RATE),
            span: None,
            ..heard(speaker, text)
        }
    }

    pub(in super::super) fn open_in_tempdir() -> (tempfile::TempDir, TranscriptFile, PathBuf) {
        let directory = tempfile::tempdir().expect("test directory is created");
        let (sink, path) = TranscriptFile::create(&directory.path().join("transcripts"))
            .expect("the transcript file is created");
        (directory, sink, path)
    }

    /// Sets an utterance under its own speaker as it arrives, as a session
    /// without a voice track does.
    pub(in super::super) fn hear(transcript: &mut Transcript<'_>, utterance: Utterance<'_>) {
        hear_with(transcript, utterance, None, None);
    }

    pub(in super::super) fn hear_with(
        transcript: &mut Transcript<'_>,
        utterance: Utterance<'_>,
        sentence_ended_before: Option<bool>,
        embedding: Option<&[f32]>,
    ) -> ParagraphJoin {
        let label = utterance.speaker.cloned();
        let closing = SentenceBoundary::after(utterance.text);
        let until = utterance.at;
        transcript.push(
            crate::system_transcription::Side::Theirs,
            utterance,
            until,
            sentence_ended_before,
            closing,
            embedding,
        );
        transcript
            .set_next(label.as_ref())
            .expect("the write succeeds")
            .0
            .join
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Instant;

    use super::super::paragraphs::GAP_BREAK;
    use super::testing::{hear, hear_with, heard, open_in_tempdir, spanning, untimed};
    use super::*;

    #[test]
    fn quick_segments_merge_into_one_timestamped_paragraph() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let mut transcript = Transcript::new(&mut sink);

        hear(&mut transcript, heard(None, "hello there"));
        hear(&mut transcript, heard(None, "general kenobi"));
        drop(transcript);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(written, "[00:00:00] hello there general kenobi\n");
    }

    #[test]
    fn a_speaker_change_breaks_the_paragraph_and_labels_both() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let mut transcript = Transcript::new(&mut sink);

        hear(&mut transcript, heard(Some(&Label::Anonymous(1)), "hello"));
        hear(
            &mut transcript,
            heard(Some(&Label::Anonymous(2)), "hi back"),
        );
        drop(transcript);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(
            written,
            "[00:00:00] Speaker 1: hello\n\n[00:00:00] Speaker 2: hi back\n"
        );
    }

    #[test]
    fn a_paragraph_is_stamped_by_the_recording_not_the_wall() {
        // The follower reads these same seconds off the event stream, so a
        // clock of its own here is a clock the two disagree on.
        let (_directory, mut sink, path) = open_in_tempdir();
        let mut transcript = Transcript::new(&mut sink);

        hear(
            &mut transcript,
            spanning(0, 1, Some(&Label::Anonymous(1)), "hello"),
        );
        hear(
            &mut transcript,
            spanning(3_671, 1, Some(&Label::Anonymous(2)), "much later"),
        );
        drop(transcript);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(
            written,
            "[00:00:00] Speaker 1: hello\n\n[01:01:11] Speaker 2: much later\n"
        );
    }

    #[test]
    fn an_engine_that_times_no_words_still_stamps_by_the_recording() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let mut transcript = Transcript::new(&mut sink);

        hear(
            &mut transcript,
            untimed(0, Some(&Label::Anonymous(1)), "hello"),
        );
        hear(
            &mut transcript,
            untimed(3_671, Some(&Label::Anonymous(2)), "much later"),
        );
        drop(transcript);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(
            written,
            "[00:00:00] Speaker 1: hello\n\n[01:01:11] Speaker 2: much later\n"
        );
    }

    #[test]
    fn a_pause_is_read_off_the_recording_not_off_arrival() {
        let (_directory, mut sink, _path) = open_in_tempdir();
        let mut transcript = Transcript::new(&mut sink);
        let mut starts = Vec::new();
        for (at, seconds, text) in [
            (0, 2, "One sentence."),
            // Said right after it, and decoded late.
            (2, 1, "Another."),
            // Said after a long pause, and decoded at once.
            (7, 1, "much later"),
        ] {
            starts.push(
                hear_with(
                    &mut transcript,
                    spanning(at, seconds, None, text),
                    None,
                    None,
                ) == ParagraphJoin::Starts,
            );
            if at == 0 {
                transcript.arrived = Instant::now() - GAP_BREAK;
            }
        }

        assert_eq!(starts, [true, false, true]);
    }

    #[test]
    fn a_closing_mark_the_next_decode_took_back_comes_out_and_ends_no_paragraph() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let mut transcript = Transcript::new(&mut sink);
        let mut add = |at, text, sentence_ended_before| {
            hear_with(
                &mut transcript,
                spanning(at, 1, None, text),
                sentence_ended_before,
                None,
            )
        };
        let segments = [
            add(0, "the report came in late.", None),
            add(2, "when the review ended.", Some(false)),
            add(4, "This recording", Some(true)),
            add(5, "was taken", Some(false)),
        ];
        drop(transcript);

        assert_eq!(
            segments,
            [
                ParagraphJoin::Starts,
                ParagraphJoin::TakesBackClosingMark,
                ParagraphJoin::Starts,
                ParagraphJoin::Continues,
            ]
        );
        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(
            written,
            "[00:00:00] the report came in late when the review ended.\n\n\
             [00:00:04] This recording was taken\n"
        );
    }
}
