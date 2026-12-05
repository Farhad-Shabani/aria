//! The transcript file a system transcription writes as it hears.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use aria_kit::audio::canonical_duration;
use time::OffsetDateTime;

use super::event::ParagraphJoin;
use super::paragraphs::{GAP_BREAK, Paragraphs, Segment};
use crate::dictation::{TranscriptSink, Utterance};
use crate::history::{CreateError, Store};
use crate::speaker::Label;
use crate::transcript_file::{self, Creation};

/// One transcript file per session: timestamped paragraphs, broken on pauses
/// and speaker changes. A paragraph is flushed whole when it closes. With a
/// voice track, a timed segment reaches it once the track has walked past it,
/// so a crash also loses those still waiting, up to the track's lag.
/// [`TranscriptFile::rebuild`] writes a file Aria owns again when the track
/// changes its answer for a segment in it, and [`TranscriptFile::relabel`]
/// once at the end without a track.
pub struct TranscriptFile {
    file: File,
    path: PathBuf,
    owner: Owner,
    paragraphs: Paragraphs,
    /// How many closed paragraphs are on disk.
    written: usize,
    last_segment: Instant,
    separate: bool,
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
        history: &Store,
    ) -> Result<(Self, PathBuf, u64), CreateError> {
        let (file, path, id) = history.create_transcript(directory)?;
        Ok((Self::opened(file, path.clone(), Owner::Aria), path, id))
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

    fn opened(file: File, path: PathBuf, owner: Owner) -> Self {
        let now = Instant::now();
        Self {
            file,
            path,
            owner,
            paragraphs: Paragraphs::default(),
            written: 0,
            last_segment: now,
            separate: false,
        }
    }

    /// Rewrites every paragraph written so far under `labels`, one for each.
    /// A missing label takes a neighbour's, and neighbours left with one
    /// label and no real pause between them read back as one. Rename-atomic:
    /// the streamed file stands until the replacement is whole. A caller's
    /// file keeps the labels given while listening.
    fn rewrite(&mut self, mut labels: Vec<Option<Label>>) -> io::Result<()> {
        self.flush_paragraph()?;
        let history = self.paragraphs.closed();
        if history.is_empty() || self.owner == Owner::Caller {
            return Ok(());
        }
        crate::speaker::settle(&mut labels, |index| {
            history.get(index + 1).is_some_and(|next| {
                next.at.saturating_sub(history[index].ended) < GAP_BREAK.as_secs()
            })
        });
        labels.resize(history.len(), None);

        struct Block {
            at: u64,
            ended: u64,
            label: Option<Label>,
            text: String,
        }
        let mut blocks: Vec<Block> = Vec::new();
        for (paragraph, label) in history.iter().zip(labels) {
            match blocks.last_mut() {
                Some(last)
                    if last.label == label
                        && !paragraph.after_break
                        && paragraph.at.saturating_sub(last.ended) <= 1 =>
                {
                    last.text.push(' ');
                    last.text.push_str(&paragraph.text);
                    last.ended = paragraph.ended;
                }
                _ => blocks.push(Block {
                    at: paragraph.at,
                    ended: paragraph.ended,
                    label,
                    text: paragraph.text.clone(),
                }),
            }
        }

        let mut contents = Vec::new();
        for (index, block) in blocks.iter().enumerate() {
            if index > 0 {
                contents.push(b'\n');
            }
            contents
                .extend_from_slice(render(block.at, block.label.as_ref(), &block.text).as_bytes());
        }
        self.file = transcript_file::rewrite(&self.path, &self.file, &contents)?;
        Ok(())
    }

    /// Closes the last paragraph and rewrites every paragraph under the
    /// labels `relabel` gives each one's embedding.
    pub(crate) fn relabel(
        &mut self,
        relabel: impl FnOnce(&[Option<Vec<f32>>]) -> Vec<Option<Label>>,
    ) -> io::Result<()> {
        self.flush_paragraph()?;
        let embeddings: Vec<Option<Vec<f32>>> = self
            .paragraphs
            .closed()
            .iter()
            .map(|paragraph| paragraph.embedding())
            .collect();
        self.rewrite(relabel(&embeddings))
    }

    pub(super) fn flush_paragraph(&mut self) -> io::Result<()> {
        self.paragraphs.close();
        self.write_closed()
    }

    /// Appends the paragraphs that closed since the last write.
    fn write_closed(&mut self) -> io::Result<()> {
        for paragraph in &self.paragraphs.closed()[self.written..] {
            if self.separate {
                self.file.write_all(b"\n")?;
            }
            self.file.write_all(
                render(paragraph.at, paragraph.label.as_ref(), &paragraph.text).as_bytes(),
            )?;
            self.separate = true;
        }
        self.file.flush()?;
        self.written = self.paragraphs.closed().len();
        Ok(())
    }
}

/// The transcript file is the delivery, not a record of one: a paragraph is
/// on disk the moment it closes. So `completed` has nothing left to write —
/// the whole transcript it would hand over is already there.
impl TranscriptSink for TranscriptFile {
    type Error = std::io::Error;

    fn segment(&mut self, utterance: Utterance<'_>) -> io::Result<()> {
        self.add(utterance, None, None).map(drop)
    }

    fn completed(&mut self, _whole: Utterance<'_>) -> io::Result<()> {
        Ok(())
    }
}

impl TranscriptFile {
    fn add(
        &mut self,
        utterance: Utterance<'_>,
        sentence_ended_before: Option<bool>,
        embedding: Option<&[f32]>,
    ) -> io::Result<ParagraphJoin> {
        let label = utterance.speaker.cloned();
        let segment = self.arrive(utterance, sentence_ended_before, embedding);
        self.push(&segment, label.as_ref())
    }

    /// The segment an utterance makes, read as it arrives.
    pub(super) fn arrive(
        &mut self,
        utterance: Utterance<'_>,
        sentence_ended_before: Option<bool>,
        embedding: Option<&[f32]>,
    ) -> Segment {
        let now = Instant::now();
        let segment = Segment {
            text: utterance.text.to_owned(),
            // One clock for the file, the follower and the speaker timeline:
            // the recording's own. A wall clock would drift from the audio
            // the speaker timeline is read on.
            at: canonical_duration(utterance.at).as_secs(),
            span: utterance.span,
            arrived_after: now.duration_since(self.last_segment),
            sentence_ended_before,
            embedding: embedding.map(<[f32]>::to_vec),
        };
        self.last_segment = now;
        segment
    }

    /// Adds a segment under the speaker it settled on. Its paragraph reaches
    /// the file once it closes.
    pub(super) fn push(
        &mut self,
        segment: &Segment,
        label: Option<&Label>,
    ) -> io::Result<ParagraphJoin> {
        let joined = self.paragraphs.add(segment, label);
        self.write_closed()?;
        Ok(joined)
    }

    /// Whether the file may be written again, rather than only appended to.
    #[allow(dead_code, reason = "prototype")]
    pub(super) fn rewrites(&self) -> bool {
        self.owner == Owner::Aria
    }

    /// Writes the paragraphs of the settled segments again, each segment
    /// under its label. The last paragraph stays open. Rename-atomic, as
    /// [`Self::rewrite`] is. Only for a file that [`Self::rewrites`].
    #[allow(dead_code, reason = "prototype")]
    pub(super) fn rebuild(
        &mut self,
        settled: &[Segment],
        labels: &[Option<Label>],
    ) -> io::Result<()> {
        let mut paragraphs = Paragraphs::default();
        for (segment, label) in settled.iter().zip(labels) {
            paragraphs.add(segment, label.as_ref());
        }
        let mut contents = Vec::new();
        for (index, paragraph) in paragraphs.closed().iter().enumerate() {
            if index > 0 {
                contents.push(b'\n');
            }
            contents.extend_from_slice(
                render(paragraph.at, paragraph.label.as_ref(), &paragraph.text).as_bytes(),
            );
        }
        self.file = transcript_file::rewrite(&self.path, &self.file, &contents)?;
        self.written = paragraphs.closed().len();
        self.separate = self.written > 0;
        self.paragraphs = paragraphs;
        Ok(())
    }
}

/// The tail paragraph reaches the file however the session ends.
impl Drop for TranscriptFile {
    fn drop(&mut self) {
        if let Err(error) = self.flush_paragraph() {
            tracing::warn!(%error, "failed to flush the final transcript paragraph");
        }
    }
}

pub fn stamp(at_seconds: u64) -> String {
    format!(
        "[{:02}:{:02}:{:02}]",
        at_seconds / 3600,
        at_seconds % 3600 / 60,
        at_seconds % 60
    )
}

fn render(at: u64, label: Option<&Label>, text: &str) -> String {
    let stamp = stamp(at);
    match label {
        Some(label) => format!("{stamp} {label}: {text}\n"),
        None => format!("{stamp} {text}\n"),
    }
}

#[cfg(test)]
mod tests {
    fn heard<'a>(speaker: Option<&'a Label>, text: &'a str) -> Utterance<'a> {
        Utterance {
            text,
            speaker,
            at: 0,
            span: None,
            spacing: Default::default(),
        }
    }

    /// An utterance running from `at` for `seconds`.
    fn spanning<'a>(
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

    use super::*;
    use crate::speaker::SpeakerName;
    use aria_kit::audio::CANONICAL_SAMPLE_RATE;
    use aria_platform::sqlite::AtRest;
    use std::fs;
    use std::time::Duration;

    fn enrolled(name: &str) -> Label {
        Label::Enrolled(SpeakerName::new(name).expect("a usable name"))
    }

    #[test]
    fn a_line_another_writer_appends_after_a_rewrite_stays() {
        let directory = tempfile::tempdir().unwrap();
        let history = Store::open(&directory.path().join("history"), &AtRest::for_tests()).unwrap();
        let (mut sink, path, _id) =
            TranscriptFile::create_recorded(&directory.path().join("transcripts"), &history)
                .unwrap();
        sink.segment(spanning(0, 2, Some(&Label::Anonymous(1)), "heard"))
            .unwrap();
        sink.segment(heard(None, "first")).unwrap();
        sink.flush_paragraph().unwrap();
        sink.rewrite(vec![Some(Label::Anonymous(2))]).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\nsomeone else's line")
            .unwrap();

        sink.segment(heard(None, "second")).unwrap();
        sink.flush_paragraph().unwrap();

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
        sink.segment(heard(Some(&Label::Anonymous(1)), "heard"))
            .unwrap();
        sink.flush_paragraph().unwrap();
        drop(sink);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "earlier\n[00:00:00] Speaker 1: heard\n"
        );
    }

    #[test]
    fn a_note_appended_to_the_output_file_survives_speaker_correction() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("meeting.txt");
        let (mut sink, _) = TranscriptFile::append_to(path.clone()).unwrap();
        sink.segment(heard(Some(&Label::Anonymous(1)), "heard"))
            .unwrap();
        sink.flush_paragraph().unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\na note\n")
            .unwrap();

        sink.rewrite(vec![Some(Label::Anonymous(2))]).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: heard\n\na note\n"
        );
    }

    fn open_in_tempdir() -> (tempfile::TempDir, TranscriptFile, PathBuf) {
        let directory = tempfile::tempdir().expect("test directory is created");
        let (sink, path) = TranscriptFile::create(&directory.path().join("transcripts"))
            .expect("the transcript file is created");
        (directory, sink, path)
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

        // Live labels flapped mid-utterance, which split one turn in
        // two. The rewrite agrees they are one voice.
        sink.segment(spanning(
            10,
            4,
            Some(&Label::Anonymous(1)),
            "the first half",
        ))
        .expect("the write succeeds");
        sink.segment(spanning(
            14,
            2,
            Some(&Label::Anonymous(2)),
            "and the second",
        ))
        .expect("the write succeeds");
        sink.rewrite(Vec::from([
            Some(Label::Anonymous(1)),
            Some(Label::Anonymous(1)),
        ]))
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
    fn quick_segments_merge_into_one_timestamped_paragraph() {
        let (_directory, mut sink, path) = open_in_tempdir();

        sink.segment(heard(None, "hello there"))
            .expect("the write succeeds");
        sink.segment(heard(None, "general kenobi"))
            .expect("the write succeeds");
        drop(sink);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(written, "[00:00:00] hello there general kenobi\n");
    }

    #[test]
    fn a_speaker_change_breaks_the_paragraph_and_labels_both() {
        let (_directory, mut sink, path) = open_in_tempdir();

        sink.segment(heard(Some(&Label::Anonymous(1)), "hello"))
            .expect("the write succeeds");
        sink.segment(heard(Some(&Label::Anonymous(2)), "hi back"))
            .expect("the write succeeds");
        drop(sink);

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

        sink.segment(spanning(0, 1, Some(&Label::Anonymous(1)), "hello"))
            .expect("the write succeeds");
        sink.segment(spanning(3_671, 1, Some(&Label::Anonymous(2)), "much later"))
            .expect("the write succeeds");
        drop(sink);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(
            written,
            "[00:00:00] Speaker 1: hello\n\n[01:01:11] Speaker 2: much later\n"
        );
    }

    /// An utterance from an engine that times nothing: the decoder still
    /// knows where it had reached, and only that reaches the stamp.
    fn untimed<'a>(at: u64, speaker: Option<&'a Label>, text: &'a str) -> Utterance<'a> {
        Utterance {
            at: at * u64::from(CANONICAL_SAMPLE_RATE),
            span: None,
            ..heard(speaker, text)
        }
    }

    #[test]
    fn an_engine_that_times_no_words_still_stamps_by_the_recording() {
        // Moonshine is a recognition backend that times no words.
        let (_directory, mut sink, path) = open_in_tempdir();

        sink.segment(untimed(0, Some(&Label::Anonymous(1)), "hello"))
            .expect("the write succeeds");
        sink.segment(untimed(3_671, Some(&Label::Anonymous(2)), "much later"))
            .expect("the write succeeds");
        drop(sink);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(
            written,
            "[00:00:00] Speaker 1: hello\n\n[01:01:11] Speaker 2: much later\n"
        );
    }

    #[test]
    fn a_rewrite_mid_session_leaves_later_paragraphs_writable() {
        // The rewrite replaces the file by rename, which unlinks the inode
        // the sink was holding. A session that corrects itself while it runs
        // keeps writing afterwards, so the handle has to follow the path.
        let (_directory, mut sink, path) = open_in_tempdir();

        let (first, second) = (Label::Anonymous(1), Label::Anonymous(2));
        let hello = sink.arrive(heard(Some(&first), "hello"), None, None);
        let reply = sink.arrive(heard(Some(&second), "hi"), None, None);
        sink.push(&hello, Some(&first)).expect("the write succeeds");
        sink.push(&reply, Some(&second))
            .expect("the write succeeds");
        sink.rebuild(
            &[hello, reply],
            &[Some(second.clone()), Some(second.clone())],
        )
        .expect("the rebuild succeeds");
        let later = sink.arrive(heard(Some(&first), "still here"), None, None);
        sink.push(&later, Some(&first)).expect("the write succeeds");
        drop(sink);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(
            written,
            "[00:00:00] Speaker 2: hello hi\n\n[00:00:00] Speaker 1: still here\n"
        );
    }

    #[test]
    fn a_relabel_reads_each_paragraphs_voice_from_every_segment_in_it() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let speaker = Label::Anonymous(1);

        sink.add(
            spanning(0, 1, Some(&speaker), "hello"),
            None,
            Some(&[0.6, 0.8]),
        )
        .expect("the write succeeds");
        sink.add(
            spanning(1, 1, Some(&speaker), "there"),
            None,
            Some(&[0.6, -0.8]),
        )
        .expect("the write succeeds");
        sink.add(
            spanning(9, 1, Some(&Label::Anonymous(2)), "hi back"),
            None,
            Some(&[0.0, 1.0]),
        )
        .expect("the write succeeds");
        sink.relabel(|embeddings| {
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
    fn a_rewrite_folds_an_unnamed_fragment_into_the_utterance_it_opens() {
        let (_directory, mut sink, path) = open_in_tempdir();

        sink.segment(heard(None, "Well I"))
            .expect("the write succeeds");
        sink.segment(heard(Some(&Label::Anonymous(2)), "disagree."))
            .expect("the write succeeds");
        sink.rewrite(vec![None, Some(Label::Anonymous(2))])
            .expect("the rewrite succeeds");
        drop(sink);

        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(written, "[00:00:00] Speaker 2: Well I disagree.\n");
    }

    #[test]
    fn a_pause_is_read_off_the_recording_not_off_arrival() {
        let (_directory, mut sink, _path) = open_in_tempdir();
        let late = |sink: &mut TranscriptFile| {
            sink.last_segment = Instant::now() - GAP_BREAK;
        };
        let mut starts = Vec::new();
        for (at, seconds, text) in [
            (0, 2, "One sentence."),
            // Said right after it, and decoded late.
            (2, 1, "Another."),
            // Said after a long pause, and decoded at once.
            (7, 1, "much later"),
        ] {
            starts.push(
                sink.add(spanning(at, seconds, None, text), None, None)
                    .expect("the write succeeds")
                    == ParagraphJoin::Starts,
            );
            if at == 0 {
                late(&mut sink);
            }
        }

        assert_eq!(starts, [true, false, true]);
    }

    #[test]
    fn a_closing_mark_the_next_decode_took_back_comes_out_and_ends_no_paragraph() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let mut add = |at, text, sentence_ended_before| {
            sink.add(spanning(at, 1, None, text), sentence_ended_before, None)
                .expect("the write succeeds")
        };
        let segments = [
            add(0, "the report came in late.", None),
            add(2, "when the review ended.", Some(false)),
            add(4, "This recording", Some(true)),
            add(5, "was taken", Some(false)),
        ];
        drop(sink);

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

    #[test]
    fn a_dot_that_closes_no_sentence_is_not_taken_back() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let mut add = |at, text, sentence_ended_before| {
            sink.add(spanning(at, 1, None, text), sentence_ended_before, None)
                .expect("the write succeeds")
        };

        let joins = [
            add(0, "They moved to the U.S.", None),
            add(1, "and stayed, etc.", Some(false)),
            add(2, "and so on...", Some(false)),
            add(3, "until now", Some(false)),
        ];
        drop(sink);

        assert_eq!(joins[1..], [ParagraphJoin::Continues; 3]);
        let written = fs::read_to_string(&path).expect("the transcript file is readable");
        assert_eq!(
            written,
            "[00:00:00] They moved to the U.S. and stayed, etc. and so on... until now\n"
        );
    }

    #[test]
    fn a_rewrite_keeps_the_paragraphs_a_pause_or_the_cap_parted() {
        let (_directory, mut sink, path) = open_in_tempdir();
        let speaker = Label::Anonymous(1);
        // Long enough that the size cap closes it at its sentence end.
        let full = format!("{}.", "x".repeat(1_000));

        for (at, text) in [
            (0, full.as_str()),
            (1, "Said at once."),
            (3, "After a pause."),
        ] {
            sink.segment(spanning(at, 1, Some(&speaker), text))
                .expect("the write succeeds");
        }
        sink.rewrite(vec![Some(Label::Anonymous(1)); 3])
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
