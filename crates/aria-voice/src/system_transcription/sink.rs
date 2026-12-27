//! The transcript file a system transcription writes as it hears.

use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use aria_primitives::error_chain;
use time::OffsetDateTime;
use time::macros::format_description;

use super::paragraphs::{Paragraph, relabeled};
use super::side::Side;
use crate::history::{CreateError, Store};
use crate::speaker::Label;
use crate::transcript_file::{self, Creation};

/// One transcript file per session: timestamped paragraphs, each appended
/// whole as the transcript closes it. A crash loses the open paragraph and
/// the text still waiting.
pub struct TranscriptFile {
    file: File,
    path: PathBuf,
    owner: Owner,
    /// Has the file's entry, when there is one.
    history: Option<Arc<Store>>,
    separate: bool,
    started: OffsetDateTime,
    wrote: Wrote,
}

/// Whether the transcript has any words, whatever became of its file.
#[derive(Clone, Default)]
pub struct Wrote(Arc<AtomicBool>);

impl Wrote {
    pub fn words(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn words_for_tests() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }
}

/// Whose path a session's file sits at, which decides whether a rewrite may
/// replace the file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    /// Aria made the file in its own folder, so its path is the session's.
    Aria,
    /// The caller named the file, and any program may append to it while the
    /// session runs. Aria only appends to it and never rewrites it.
    Caller,
}

impl TranscriptFile {
    /// A new file in `directory`, under a name no session had before.
    pub(crate) fn create(directory: &Path) -> io::Result<(Self, PathBuf)> {
        for name in transcript_file::names_at(OffsetDateTime::now_utc()) {
            let path = directory.join(name?);
            match transcript_file::create(&path, Creation::New) {
                Ok(file) => return Ok((Self::opened(file, path.clone(), Owner::Aria), path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(transcript_file::taken())
    }

    /// A new file in `directory` that `history` names from its start, under
    /// a name nothing has on disk or in history. Returns the entry's id.
    pub(crate) fn create_recorded(
        directory: &Path,
        history: &Arc<Store>,
    ) -> Result<(Self, PathBuf, u64), CreateError> {
        let (file, path, id) = history.create_transcript(directory)?;
        let file = Self {
            history: Some(Arc::clone(history)),
            ..Self::opened(file, path.clone(), Owner::Aria)
        };
        Ok((file, path, id))
    }

    /// The caller's exact file, appended to when it already exists. A file or
    /// folder this creates is private to its owner. An existing file keeps
    /// its mode.
    pub(crate) fn append_to(path: PathBuf) -> io::Result<(Self, PathBuf)> {
        let file = transcript_file::create(&path, Creation::Append)?;
        Ok((Self::opened(file, path.clone(), Owner::Caller), path))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn wrote(&self) -> Wrote {
        self.wrote.clone()
    }

    fn opened(file: File, path: PathBuf, owner: Owner) -> Self {
        Self {
            file,
            path,
            owner,
            history: None,
            separate: false,
            started: OffsetDateTime::now_utc(),
            wrote: Wrote::default(),
        }
    }

    pub(super) fn append(&mut self, paragraphs: &[Paragraph]) -> io::Result<()> {
        // Nothing else dates a file the caller named, and the clock in it
        // starts with the session, not the call.
        if self.owner == Owner::Caller && !self.separate && !paragraphs.is_empty() {
            self.file.write_all(start_line(self.started)?.as_bytes())?;
        }
        for paragraph in paragraphs {
            if self.separate {
                self.file.write_all(b"\n")?;
            }
            self.file
                .write_all(render_paragraph(paragraph).as_bytes())?;
            self.separate = true;
            self.wrote.0.store(true, Ordering::Release);
        }
        self.file.flush()
    }

    /// Rewrites `history`, every paragraph so far, as [`relabeled`] groups it
    /// under `labels`. The file on disk stands until the replacement is whole.
    fn rewrite(
        &mut self,
        history: Vec<Paragraph>,
        labels: Vec<Option<Label>>,
    ) -> io::Result<Vec<Paragraph>> {
        if history.is_empty() || self.owner == Owner::Caller {
            return Ok(history);
        }
        let relabeled = relabeled(&history, labels);
        self.replace(&relabeled)?;
        Ok(relabeled)
    }

    /// One side can come out late, when it waited until the call was proven.
    pub(super) fn sorted(&mut self, mut paragraphs: Vec<Paragraph>) -> io::Result<Vec<Paragraph>> {
        if self.owner == Owner::Aria && !paragraphs.is_sorted_by_key(|line| line.span.start) {
            paragraphs.sort_by_key(|line| line.span.start);
            self.replace(&paragraphs)?;
        }
        Ok(paragraphs)
    }

    /// Replaces every paragraph. A file the caller named only grows, so it stays
    /// as it is.
    pub(super) fn replace(&mut self, paragraphs: &[Paragraph]) -> io::Result<()> {
        if self.owner == Owner::Caller {
            return Ok(());
        }
        let mut contents = Vec::new();
        for paragraph in paragraphs {
            if !contents.is_empty() {
                contents.push(b'\n');
            }
            contents.extend_from_slice(render_paragraph(paragraph).as_bytes());
        }
        self.file = transcript_file::rewrite(&self.path, &self.file, &contents)?;
        self.separate = !contents.is_empty();
        self.wrote.0.store(self.separate, Ordering::Release);
        Ok(())
    }

    /// Call it once the file is without the words of `span`, in samples. When
    /// it `had_words` of it, what was made from them goes too.
    pub(super) fn erased(&self, span: Range<u64>, had_words: bool) {
        if let Some(history) = &self.history
            && let Err(error) = history.erased_live(&self.path, span, had_words)
        {
            // The end of the session does it again.
            tracing::warn!(error = %error_chain(&error), "what was made from erased words waits to be deleted");
        }
    }

    /// Rewrites `history`, every paragraph so far, under the labels that
    /// `relabel` gives the embeddings. Returns the paragraphs as the file has
    /// them.
    pub(super) fn relabel(
        &mut self,
        history: Vec<Paragraph>,
        relabel: impl FnOnce(&[Option<Vec<f32>>]) -> Vec<Option<Label>>,
    ) -> io::Result<Vec<Paragraph>> {
        let embeddings: Vec<Option<Vec<f32>>> = history
            .iter()
            .map(|paragraph| match paragraph.side {
                Side::Theirs => paragraph.embedding(),
                Side::Yours => None,
            })
            .collect();
        let labels = relabel(&embeddings)
            .into_iter()
            .zip(&history)
            .map(|(label, paragraph)| match label {
                _ if paragraph.side == Side::Yours => paragraph.label.clone(),
                _ => label,
            })
            .collect();
        self.rewrite(history, labels)
    }
}

fn start_line(at: OffsetDateTime) -> io::Result<String> {
    let at = at
        .format(format_description!(
            "[year]-[month]-[day] [hour]:[minute] UTC"
        ))
        .map_err(io::Error::other)?;
    Ok(format!("Transcription started {at}\n\n"))
}

pub fn stamp(at_seconds: u64) -> String {
    format!(
        "[{:02}:{:02}:{:02}]",
        at_seconds / 3600,
        at_seconds % 3600 / 60,
        at_seconds % 60
    )
}

fn render_paragraph(paragraph: &Paragraph) -> String {
    let label = paragraph.side.name_of(paragraph.label.as_ref());
    render(paragraph.at, label.as_deref(), &paragraph.text)
}

/// `at` is in whole seconds.
pub(super) fn render(at: u64, label: Option<&str>, text: &str) -> String {
    let stamp = stamp(at);
    match label {
        Some(label) => format!("{stamp} {label}: {text}\n"),
        None => format!("{stamp} {text}\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::transcript::Transcript;
    use super::super::transcript::testing::{hear, hear_with, heard, open_in_tempdir, spanning};
    use super::*;
    use crate::speaker::SpeakerName;
    use aria_kit::transcription::SentenceBoundary;
    use aria_platform::sqlite::AtRest;
    use std::fs;
    use std::time::{Duration, Instant};

    fn enrolled(name: &str) -> Label {
        Label::Enrolled(SpeakerName::new(name).expect("a usable name"))
    }

    #[test]
    fn lines_that_came_out_late_end_up_where_they_were_said() {
        let directory = tempfile::tempdir().unwrap();
        let (mut sink, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut transcript = Transcript::new(&mut sink);
        hear(&mut transcript, spanning(0, 1, None, "one"));
        hear(&mut transcript, spanning(20, 1, None, "three"));
        let late = spanning(10, 1, None, "two");
        let until = late.at + 1;
        transcript.push(
            Side::Yours,
            late,
            until,
            None,
            SentenceBoundary::GoesOn,
            None,
        );
        transcript.set_next(None).unwrap();
        let lines = transcript.finish().unwrap();

        let sorted = sink.sorted(lines).unwrap();

        assert!(sorted.is_sorted_by_key(|line| line.span.start));
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "[00:00:00] one\n\n[00:00:10] Your Microphone: two\n\n[00:00:20] three\n"
        );
    }

    #[test]
    fn a_line_another_writer_appends_after_a_rewrite_stays() {
        let directory = tempfile::tempdir().unwrap();
        let history = Store::open(&directory.path().join("history"), &AtRest::for_tests()).unwrap();
        let (mut sink, path, _id) =
            TranscriptFile::create_recorded(&directory.path().join("transcripts"), &history)
                .unwrap();
        let mut transcript = Transcript::new(&mut sink);
        hear(
            &mut transcript,
            spanning(0, 2, Some(&Label::Anonymous(1)), "heard"),
        );
        hear(&mut transcript, heard(None, "first"));
        let lines = transcript.finish().unwrap();
        sink.rewrite(lines, vec![Some(Label::Anonymous(2))])
            .unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\nsomeone else's line")
            .unwrap();

        let mut transcript = Transcript::new(&mut sink);
        hear(&mut transcript, heard(None, "second"));
        transcript.finish().unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("someone else's line"), "{text}");
        assert!(text.trim_end().ends_with("second"), "{text}");
    }

    #[test]
    fn a_write_only_output_file_opens_and_gets_the_session_after_its_text() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("meeting.txt");
        fs::write(&path, "earlier\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o200)).unwrap();

        let (mut sink, _) = TranscriptFile::append_to(path.clone()).unwrap();

        let mut transcript = Transcript::new(&mut sink);
        hear(&mut transcript, heard(Some(&Label::Anonymous(1)), "heard"));
        transcript.finish().unwrap();
        drop(sink);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("earlier\nTranscription started 2"),
            "{text}"
        );
        assert!(
            text.ends_with(" UTC\n\n[00:00:00] Speaker 1: heard\n"),
            "{text}"
        );
    }

    #[test]
    fn a_note_appended_to_the_output_file_survives_speaker_correction() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("meeting.txt");
        let (mut sink, _) = TranscriptFile::append_to(path.clone()).unwrap();
        let mut transcript = Transcript::new(&mut sink);
        hear(&mut transcript, heard(Some(&Label::Anonymous(1)), "heard"));
        let lines = transcript.finish().unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\na note\n")
            .unwrap();

        sink.rewrite(lines, vec![Some(Label::Anonymous(2))])
            .unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.ends_with("[00:00:00] Speaker 1: heard\n\na note\n"),
            "{text}"
        );
    }

    #[test]
    fn a_planted_link_or_second_name_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target.txt");
        fs::write(&target, "").unwrap();

        let link = directory.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(TranscriptFile::append_to(link).is_err());

        let second = directory.path().join("second.txt");
        fs::hard_link(&target, &second).unwrap();
        assert!(TranscriptFile::append_to(second).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "");

        let fifo = directory.path().join("fifo.txt");
        let mut mkfifo = std::process::Command::new("mkfifo");
        mkfifo.arg(&fifo);
        let outcome = aria_primitives::process::ChildProcess::spawn(&mut mkfifo)
            .unwrap()
            .wait_until(Instant::now() + Duration::from_secs(5), || false)
            .unwrap();
        assert!(matches!(
            outcome,
            aria_primitives::process::WaitOutcome::Exited(status) if status.success()
        ));
        assert!(TranscriptFile::append_to(fifo).is_err());
    }

    #[test]
    fn sessions_started_in_the_same_second_get_files_of_their_own() {
        let directory = tempfile::tempdir().unwrap();
        let (_first, first) = TranscriptFile::create(directory.path()).unwrap();
        let (_second, second) = TranscriptFile::create(directory.path()).unwrap();

        assert_ne!(first, second);
    }

    #[test]
    fn a_new_transcript_and_its_folder_are_private_and_an_existing_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().join("transcripts");
        let (_sink, path) = TranscriptFile::create(&folder).unwrap();
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&path), 0o600);

        let shared = directory.path().join("shared.txt");
        fs::write(&shared, "").unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o644)).unwrap();
        drop(TranscriptFile::append_to(shared.clone()).unwrap());
        assert_eq!(mode(&shared), 0o644);
    }

    #[test]
    fn a_long_paragraph_rejoins_the_one_that_follows_it_without_a_pause() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let mut transcript = Transcript::new(&mut sink);

        // Live labels flapped mid-utterance, which split one turn in
        // two. The rewrite agrees they are one voice.
        hear(
            &mut transcript,
            spanning(10, 4, Some(&Label::Anonymous(1)), "the first half"),
        );
        hear(
            &mut transcript,
            spanning(14, 2, Some(&Label::Anonymous(2)), "and the second"),
        );
        let lines = transcript.finish().expect("the write succeeds");
        sink.rewrite(
            lines,
            Vec::from([Some(Label::Anonymous(1)), Some(Label::Anonymous(1))]),
        )
        .expect("the rewrite succeeds");
        drop(sink);

        let written = std::fs::read_to_string(path).expect("the transcript file is readable");
        assert_eq!(
            written.trim(),
            "[00:00:10] Speaker 1: the first half and the second",
            "measuring the gap from the paragraph's start leaves these apart"
        );
    }

    #[test]
    fn a_relabel_reads_each_paragraphs_voice_from_every_segment_in_it() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let speaker = Label::Anonymous(1);
        let mut transcript = Transcript::new(&mut sink);

        hear_with(
            &mut transcript,
            spanning(0, 1, Some(&speaker), "hello"),
            None,
            Some(&[0.6, 0.8]),
        );
        hear_with(
            &mut transcript,
            spanning(1, 1, Some(&speaker), "there"),
            None,
            Some(&[0.6, -0.8]),
        );
        hear_with(
            &mut transcript,
            spanning(9, 1, Some(&Label::Anonymous(2)), "hi back"),
            None,
            Some(&[0.0, 1.0]),
        );
        let lines = transcript.finish().expect("the write succeeds");
        sink.relabel(lines, |embeddings| {
            assert_eq!(embeddings, [Some(vec![1.0, 0.0]), Some(vec![0.0, 1.0])]);
            vec![Some(enrolled("alex")), Some(Label::Anonymous(1))]
        })
        .expect("the relabel succeeds");
        drop(sink);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(
            written,
            "[00:00:00] alex: hello there\n\n[00:00:09] Speaker 1: hi back\n"
        );
    }

    #[test]
    fn a_relabel_leaves_your_side_out_and_gives_it_nobodys_name() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let mut transcript = Transcript::new(&mut sink);
        let voice = Some(&[1.0, 0.0][..]);
        hear_with(&mut transcript, spanning(0, 1, None, "Well I"), None, voice);
        let mine = spanning(1, 1, None, "mine");
        let until = mine.at + 1;
        transcript.push(
            Side::Yours,
            mine,
            until,
            None,
            SentenceBoundary::GoesOn,
            voice,
        );
        transcript.set_next(None).unwrap();
        hear_with(&mut transcript, spanning(2, 1, None, "agree"), None, voice);
        let lines = transcript.finish().unwrap();

        sink.relabel(lines, |embeddings| {
            assert_eq!(embeddings[1], None);
            vec![None, None, Some(enrolled("Maya"))]
        })
        .unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Maya: Well I\n\n[00:00:01] Your Microphone: mine\n\n\
             [00:00:02] Maya: agree\n"
        );
    }

    #[test]
    fn a_rewrite_folds_an_unnamed_fragment_into_the_utterance_it_opens() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let mut transcript = Transcript::new(&mut sink);

        hear(&mut transcript, heard(None, "Well I"));
        hear(
            &mut transcript,
            heard(Some(&Label::Anonymous(2)), "disagree."),
        );
        let lines = transcript.finish().expect("the write succeeds");
        sink.rewrite(lines, vec![None, Some(Label::Anonymous(2))])
            .expect("the rewrite succeeds");
        drop(sink);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(written, "[00:00:00] Speaker 2: Well I disagree.\n");
    }

    #[test]
    fn a_rewrite_keeps_the_paragraphs_a_pause_or_the_cap_parted() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let speaker = Label::Anonymous(1);
        let mut transcript = Transcript::new(&mut sink);
        // Long enough that the size cap closes it at its sentence end.
        let full = format!("{}.", "x".repeat(1_000));

        for (at, text) in [
            (0, full.as_str()),
            (1, "Said at once."),
            (3, "After a pause."),
        ] {
            hear(&mut transcript, spanning(at, 1, Some(&speaker), text));
        }
        let lines = transcript.finish().expect("the write succeeds");
        sink.rewrite(lines, vec![Some(Label::Anonymous(1)); 3])
            .expect("the rewrite succeeds");
        drop(sink);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(
            written,
            format!(
                "[00:00:00] Speaker 1: {full}\n\n[00:00:01] Speaker 1: Said at once.\n\n\
                 [00:00:03] Speaker 1: After a pause.\n"
            )
        );
    }
}
