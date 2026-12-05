//! The transcript file a system transcription writes as it hears.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use time::OffsetDateTime;

use super::paragraphs::{GAP_BREAK, Paragraph};
use crate::history::{CreateError, Store};
use crate::speaker::Label;
use crate::transcript_file::{self, Creation};

/// One transcript file per session: timestamped paragraphs, each appended
/// whole as the transcript closes it. A crash loses the open paragraph and
/// the text still waiting. Without a voice track,
/// [`TranscriptFile::relabel`] writes a file Aria owns again at the end.
pub struct TranscriptFile {
    file: File,
    path: PathBuf,
    owner: Owner,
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
        Self {
            file,
            path,
            owner,
            separate: false,
        }
    }

    /// Appends `paragraphs`, each after the ones written before.
    pub(super) fn append(&mut self, paragraphs: &[Paragraph]) -> io::Result<()> {
        for paragraph in paragraphs {
            if self.separate {
                self.file.write_all(b"\n")?;
            }
            self.file.write_all(
                render(paragraph.at, paragraph.label.as_ref(), &paragraph.text).as_bytes(),
            )?;
            self.separate = true;
        }
        self.file.flush()
    }

    /// Rewrites `history`, every paragraph written so far, under `labels`, one for each.
    /// A missing label takes a neighbour's, and neighbours left with one
    /// label and no real pause between them read back as one. Rename-atomic:
    /// the streamed file stands until the replacement is whole. A caller's
    /// file keeps the labels given while listening.
    fn rewrite(&mut self, history: &[Paragraph], mut labels: Vec<Option<Label>>) -> io::Result<()> {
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

    /// Rewrites `history`, every paragraph written so far, under the labels
    /// `relabel` gives each one's embedding.
    pub(super) fn relabel(
        &mut self,
        history: &[Paragraph],
        relabel: impl FnOnce(&[Option<Vec<f32>>]) -> Vec<Option<Label>>,
    ) -> io::Result<()> {
        let embeddings: Vec<Option<Vec<f32>>> = history.iter().map(Paragraph::embedding).collect();
        self.rewrite(history, relabel(&embeddings))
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
    use super::super::transcript::Transcript;
    use super::super::transcript::testing::{hear, hear_with, heard, open_in_tempdir, spanning};
    use super::*;
    use crate::speaker::SpeakerName;
    use aria_platform::sqlite::AtRest;
    use std::fs;
    use std::time::{Duration, Instant};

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
        let mut transcript = Transcript::new(&mut sink);
        hear(
            &mut transcript,
            spanning(0, 2, Some(&Label::Anonymous(1)), "heard"),
        );
        hear(&mut transcript, heard(None, "first"));
        let lines = transcript.finish().unwrap();
        sink.rewrite(&lines, vec![Some(Label::Anonymous(2))])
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
        let mut transcript = Transcript::new(&mut sink);
        hear(&mut transcript, heard(Some(&Label::Anonymous(1)), "heard"));
        let lines = transcript.finish().unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\na note\n")
            .unwrap();

        sink.rewrite(&lines, vec![Some(Label::Anonymous(2))])
            .unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: heard\n\na note\n"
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
            &lines,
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
        sink.relabel(&lines, |embeddings| {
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
        let mut transcript = Transcript::new(&mut sink);

        hear(&mut transcript, heard(None, "Well I"));
        hear(
            &mut transcript,
            heard(Some(&Label::Anonymous(2)), "disagree."),
        );
        let lines = transcript.finish().expect("the write succeeds");
        sink.rewrite(&lines, vec![None, Some(Label::Anonymous(2))])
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
        sink.rewrite(&lines, vec![Some(Label::Anonymous(1)); 3])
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
