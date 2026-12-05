//! What a session's followers see, and what its file holds.
//!
//! Followers see each segment at once, under the speaker tracker's guess. It
//! sets under the voice track's answer once the track names its voice. After
//! that, only the open line's end can change: text that moves under a reader
//! loses them their place.
//!
//! The file takes each segment once the track has walked past it. A file Aria
//! owns is written again when the track changes an answer.

use std::collections::VecDeque;
use std::io;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use aria_kit::audio::canonical_duration;

use super::event::{ParagraphJoin, TranscriptLine};
use super::labels::{Numbers, Speakers};
use super::paragraphs::{GAP_BREAK, Paragraph, Paragraphs, Segment};
use super::sink::TranscriptFile;
use super::track::Answer;
use crate::dictation::Utterance;
use crate::speaker::{Label, Merged};

/// How much later audio a segment waits through for the track to name its
/// voice. The track names a voice it keeps hearing within this. Every label on
/// screen can be this late, so the hold is no longer.
const NAMING_HOLD: Duration = Duration::from_secs(30);

pub(super) struct Live<'a> {
    file: &'a mut TranscriptFile,
    naming: Naming,
    segments: Vec<Segment>,
    speakers: Speakers,
    /// The numbers the file shows voices under.
    numbers: Numbers,
    /// The label each filed segment went into the file under.
    filed: Vec<Option<Label>>,
    view: View,
    /// Every segment as it arrived, under the label it was first shown
    /// with. A follower that can't revise lines breaks them here.
    heard: Paragraphs,
}

/// Who names each segment's speaker.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Naming {
    /// The speaker tracker, as each segment arrives.
    AsHeard,
    /// The voice track, once it walks past the segment.
    ByTrack,
}

pub(super) struct Shown {
    pub(super) join: ParagraphJoin,
    pub(super) line: u32,
    pub(super) label: Option<Label>,
    pub(super) tentative_speaker: bool,
}

/// Lines that replace every line a follower holds from `from` on.
pub(super) struct Revised {
    pub(super) from: u32,
    pub(super) lines: Vec<TranscriptLine>,
}

impl<'a> Live<'a> {
    pub(super) fn new(file: &'a mut TranscriptFile, naming: Naming) -> Self {
        Self {
            file,
            naming,
            segments: Vec::new(),
            speakers: Speakers::default(),
            numbers: Numbers::default(),
            filed: Vec::new(),
            view: View::default(),
            heard: Paragraphs::default(),
        }
    }

    pub(super) fn push(
        &mut self,
        utterance: Utterance<'_>,
        sentence_ended_before: Option<bool>,
        embedding: Option<&[f32]>,
    ) -> io::Result<Shown> {
        let heard = utterance.speaker.cloned();
        let segment = self
            .file
            .arrive(utterance, sentence_ended_before, embedding);
        // An untimed segment gives the track no audio to answer for, so the
        // file takes it as heard unless timed segments still wait before it.
        let untimed_and_next = segment.span.is_none() && self.filed.len() == self.segments.len();
        self.segments.push(segment);
        self.speakers.push(heard);
        if self.naming == Naming::AsHeard || untimed_and_next {
            self.file_waiting()?;
        }
        if self.naming == Naming::AsHeard {
            let index = self.segments.len() - 1;
            let label = self.speakers.reader().label(index);
            let (join, label) = self.view.add(&self.segments[index], label.as_ref());
            return Ok(Shown {
                join,
                line: line_number(self.view.paragraphs.all().count() - 1),
                label,
                tentative_speaker: false,
            });
        }
        let guess = self.guess();
        self.view.guessed.push_back(guess.clone());
        let waiting = self.view.waiting(&self.segments);
        let lines = self.view.paragraphs.all().count() + waiting.all().count();
        let segment = &self.segments[self.segments.len() - 1];
        Ok(Shown {
            join: self.heard.add(segment, guess.as_ref()),
            line: line_number(lines - 1),
            label: guess,
            tentative_speaker: true,
        })
    }

    /// The newest segment's guess: the tracker's label, in the numbers
    /// followers see. A voice no set line shows takes the next number. The
    /// guess stays as first shown, so a waiting line changes once, when it
    /// sets.
    fn guess(&self) -> Option<Label> {
        let reader = self.speakers.reader();
        let mut numbers = self.view.numbers.clone();
        let mut guess = None;
        for index in self.view.set..self.segments.len() {
            guess = reader.label(index).map(|label| numbers.keep(&label));
        }
        guess
    }

    /// Takes the track's answer after a chunk. Files the segments it
    /// settles, and returns the lines that set.
    pub(super) fn name(&mut self, answer: Answer) -> io::Result<Option<Revised>> {
        let Answer {
            mut from,
            mut labels,
            numbers_issued,
            ..
        } = answer;
        // An answer lost to a failed write leaves a gap these labels would
        // land past. The track's next full answer, or its last, fills it.
        if from > self.speakers.named() {
            from = self.speakers.named();
            labels.clear();
        }
        let segments = &self.segments;
        self.speakers.name(from, labels, numbers_issued, |index| {
            opens_utterance(segments, index)
        });
        let settled = self.filed.len().max(self.speakers.named());
        let (labels, numbers) = self.settled_labels(settled);
        if labels[..self.filed.len()] != self.filed[..] {
            self.file.rebuild(&self.segments[..settled], &labels)?;
            self.filed = labels;
        } else {
            let from = self.filed.len();
            for (segment, label) in self.segments[from..settled].iter().zip(&labels[from..]) {
                self.file.push(segment, label.as_ref())?;
                self.filed.push(label.clone());
            }
        }
        self.numbers = numbers;
        Ok(self.set_through(self.settable(), Naming::ByTrack))
    }

    /// The label each of the first `settled` segments belongs in the file
    /// under now, and the numbers those labels use.
    ///
    /// A file Aria can write again is numbered afresh, in the order voices
    /// first speak, so a voice the track took back leaves no gap. A file it
    /// only appends to keeps what it holds, and its numbers with it.
    fn settled_labels(&self, settled: usize) -> (Vec<Option<Label>>, Numbers) {
        let reader = self.speakers.reader();
        let (mut labels, mut numbers) = if self.file.rewrites() {
            (Vec::new(), Numbers::default())
        } else {
            (self.filed.clone(), self.numbers.clone())
        };
        for index in labels.len()..settled {
            labels.push(reader.label(index).map(|label| numbers.keep(&label)));
        }
        (labels, numbers)
    }

    /// How many segments, from the first, may set. A walked-past segment sets
    /// once the track itself names its voice, or [`NAMING_HOLD`] later. A new
    /// voice goes unnamed at first, and setting it then would show a
    /// neighbour's name.
    fn settable(&self) -> usize {
        let Some(newest) = self.segments.last() else {
            return self.view.set;
        };
        let walked = &self.segments[..self.filed.len()];
        let waiting = walked.iter().enumerate().skip(self.view.set);
        let set = waiting.take_while(|(index, segment)| {
            self.speakers.names(*index) || segment.at + NAMING_HOLD.as_secs() <= newest.at
        });
        self.view.set + set.count()
    }

    /// Follows the track's merges, so a shown voice keeps its number. Returns
    /// the merges that join two shown voices, in shown numbers. Set lines don't
    /// change.
    pub(super) fn merge(&mut self, merges: &[Merged]) -> Vec<Merged> {
        let numbers = &mut self.view.numbers;
        merges
            .iter()
            .filter_map(|merge| numbers.merge(merge))
            .collect()
    }

    /// Where the track has not answered yet: the first segment, and the
    /// spans from there on.
    pub(super) fn unanswered(&self) -> (usize, Vec<Option<Range<u64>>>) {
        let from = self.speakers.named();
        let spans = self.segments[from..]
            .iter()
            .map(|segment| segment.span.clone())
            .collect();
        (from, spans)
    }

    /// The track stopped answering while the session goes on. Every segment
    /// waiting, and every one after, settles as heard.
    pub(super) fn stop_waiting(&mut self) -> io::Result<Option<Revised>> {
        self.naming = Naming::AsHeard;
        self.file_waiting()?;
        Ok(self.set_through(self.segments.len(), Naming::AsHeard))
    }

    pub(super) fn finish(&mut self) -> io::Result<Option<Revised>> {
        self.file_waiting()?;
        self.file.flush_paragraph()?;
        Ok(self.set_through(self.segments.len(), Naming::AsHeard))
    }

    fn file_waiting(&mut self) -> io::Result<()> {
        let reader = self.speakers.reader();
        for index in self.filed.len()..self.segments.len() {
            let label = reader.label(index).map(|label| self.numbers.keep(&label));
            self.file.push(&self.segments[index], label.as_ref())?;
            self.filed.push(label);
        }
        Ok(())
    }

    /// Sets the waiting segments before `through`, under the track's answer or
    /// as heard. Returns the last set line, if still open, and every line after
    /// it.
    fn set_through(&mut self, through: usize, naming: Naming) -> Option<Revised> {
        let waiting = self.view.set..through;
        if waiting.is_empty() {
            return None;
        }
        let labels: Vec<Option<Label>> = match naming {
            Naming::ByTrack => waiting.map(|index| self.speakers.answer(index)).collect(),
            Naming::AsHeard => {
                let reader = self.speakers.reader();
                waiting.map(|index| reader.label(index)).collect()
            }
        };
        let from = self.view.paragraphs.closed().len();
        for label in labels {
            self.view.add(&self.segments[self.view.set], label.as_ref());
        }
        Some(Revised {
            from: line_number(from),
            lines: self.view.lines_from(from, &self.segments),
        })
    }
}

/// What followers hold: the lines that have set, then the text waiting.
#[derive(Default)]
struct View {
    /// The lines that have set. Only the open one can still change: it
    /// grows, and may lose the mark that closed it.
    paragraphs: Paragraphs,
    /// The numbers set lines show voices under. They stay with their
    /// voices, whatever the file renumbers.
    numbers: Numbers,
    /// How many segments have set, from the first.
    set: usize,
    /// The guess each waiting segment was first shown under.
    guessed: VecDeque<Option<Label>>,
}

impl View {
    fn add(&mut self, segment: &Segment, label: Option<&Label>) -> (ParagraphJoin, Option<Label>) {
        let label = label.map(|label| self.numbers.keep(label));
        self.set += 1;
        self.guessed.pop_front();
        (self.paragraphs.add(segment, label.as_ref()), label)
    }

    /// The waiting segments as lines of their own, each under the guess it
    /// was first shown with.
    fn waiting(&self, segments: &[Segment]) -> Paragraphs {
        let mut waiting = Paragraphs::default();
        for (segment, guess) in segments[self.set..].iter().zip(&self.guessed) {
            waiting.add(segment, guess.as_ref());
        }
        waiting
    }

    /// The lines from `from` on: the set ones, then the waiting.
    fn lines_from(&self, from: usize, segments: &[Segment]) -> Vec<TranscriptLine> {
        let waiting = self.waiting(segments);
        let set = self.paragraphs.all().skip(from);
        set.map(|paragraph| line(paragraph, false))
            .chain(waiting.all().map(|paragraph| line(paragraph, true)))
            .collect()
    }
}

/// Whether the segment after `index` follows it closely enough to be one
/// utterance.
fn opens_utterance(segments: &[Segment], index: usize) -> bool {
    let Some(next) = segments.get(index + 1) else {
        return false;
    };
    let segment = &segments[index];
    let ended = segment
        .span
        .as_ref()
        .map_or(segment.at, |span| canonical_duration(span.end).as_secs());
    next.at.saturating_sub(ended) < GAP_BREAK.as_secs()
}

fn line(paragraph: &Paragraph, tentative: bool) -> TranscriptLine {
    TranscriptLine {
        at_seconds: paragraph.at,
        label: paragraph
            .label
            .as_ref()
            .map(|label| Arc::from(label.to_string())),
        text: Arc::from(paragraph.text.as_str()),
        tentative_speaker: tentative,
    }
}

fn line_number(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use aria_kit::audio::CANONICAL_SAMPLE_RATE;

    use super::*;
    use crate::speaker::Revision;

    fn push(live: &mut Live<'_>, at: u64, text: &str, speaker: u32) -> Shown {
        let rate = u64::from(CANONICAL_SAMPLE_RATE);
        let heard = Label::Anonymous(speaker);
        live.push(
            Utterance {
                text,
                speaker: Some(&heard),
                at: at * rate,
                span: Some(at * rate..(at + 1) * rate),
                spacing: Default::default(),
            },
            None,
            None,
        )
        .unwrap()
    }

    fn answer(from: usize, labels: &[u32]) -> Answer {
        Answer {
            from,
            labels: labels
                .iter()
                .map(|&number| Some(Label::Anonymous(number)))
                .collect(),
            ..Answer::default()
        }
    }

    fn texts(revised: &Revised) -> Vec<(Option<&str>, &str, bool)> {
        revised
            .lines
            .iter()
            .map(|line| (line.label.as_deref(), &*line.text, line.tentative_speaker))
            .collect()
    }

    #[test]
    fn turns_the_tracker_heard_as_one_voice_come_apart_once_the_track_names_them() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        for (at, text) in [(8, "I think so"), (9, "Do you?"), (10, "of course")] {
            let waiting = push(&mut live, at, text, 3);
            assert!(waiting.tentative_speaker);
            assert_eq!(waiting.label, Some(Label::Anonymous(1)), "the guess");
        }

        let revised = live
            .name(answer(0, &[2, 1, 2]))
            .unwrap()
            .expect("the lines changed");

        assert_eq!(revised.from, 0);
        assert_eq!(
            texts(&revised),
            [
                (Some("Speaker 1"), "I think so", false),
                (Some("Speaker 2"), "Do you?", false),
                (Some("Speaker 1"), "of course", false),
            ]
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:08] Speaker 1: I think so\n\n[00:00:09] Speaker 2: Do you?\n",
            "the last paragraph is still open"
        );
    }

    #[test]
    fn a_segment_the_track_has_not_reached_waits_off_disk_under_a_guess() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Hello.", 1);
        let waiting = push(&mut live, 5, "Hi back.", 2);
        assert_eq!(
            (waiting.line, waiting.label),
            (1, Some(Label::Anonymous(2)))
        );

        let revised = live
            .name(answer(0, &[4]))
            .unwrap()
            .expect("the first line set");
        live.file.flush_paragraph().unwrap();

        assert_eq!(
            texts(&revised),
            [
                (Some("Speaker 1"), "Hello.", false),
                (Some("Speaker 2"), "Hi back.", true),
            ],
            "the tracker's other voice waits as a voice of its own"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: Hello.\n"
        );
    }

    #[test]
    fn a_revision_writes_the_file_again_and_leaves_the_lines_that_set() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        push(&mut live, 10, "Three.", 2);
        live.name(answer(0, &[1, 2])).unwrap();

        // The track found its Speaker 2 was its Speaker 1.
        let mut revision = Revision::default();
        revision.merges.push(Merged {
            from: Label::Anonymous(2),
            into: Label::Anonymous(1),
        });
        let revised = live
            .name(Answer {
                revision,
                ..answer(0, &[1, 1, 1])
            })
            .unwrap()
            .expect("the last line set");

        assert_eq!(revised.from, 1, "the line that was still open");
        assert_eq!(
            texts(&revised),
            [
                (Some("Speaker 2"), "Two.", false),
                (Some("Speaker 1"), "Three.", false),
            ],
            "followers keep the speaker they read \"Two.\" under"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: One.\n\n[00:00:05] Speaker 1: Two.\n"
        );
    }

    #[test]
    fn a_merge_reaches_followers_in_the_numbers_they_were_shown() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, _) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        live.name(answer(0, &[1, 5])).unwrap();

        let merged = |from, into| Merged {
            from: Label::Anonymous(from),
            into: Label::Anonymous(into),
        };
        assert_eq!(
            live.merge(&[merged(5, 1), merged(3, 1)]),
            [merged(2, 1)],
            "no line showed the track's voice 3"
        );
    }

    #[test]
    fn a_voice_merged_into_one_never_shown_keeps_its_number() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, _) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        push(&mut live, 10, "Three.", 2);
        live.name(answer(0, &[3, 4])).unwrap();

        // The track's voice 4 was its voice 2, opened earlier and never
        // named until now.
        let merge = Merged {
            from: Label::Anonymous(4),
            into: Label::Anonymous(2),
        };
        assert_eq!(live.merge(std::slice::from_ref(&merge)), []);
        let revised = live
            .name(answer(0, &[3, 2, 2]))
            .unwrap()
            .expect("the last line set");

        assert_eq!(
            texts(&revised),
            [
                (Some("Speaker 2"), "Two.", false),
                (Some("Speaker 2"), "Three.", false),
            ]
        );
    }

    #[test]
    fn a_rewritten_file_numbers_its_voices_from_the_first_again() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        live.name(answer(0, &[3, 4])).unwrap();

        // The track's voice 3 turned out to be its voice 5.
        let mut revision = Revision::default();
        revision.named.push(Label::Anonymous(5));
        live.name(Answer {
            revision,
            ..answer(0, &[5, 4])
        })
        .unwrap();
        live.finish().unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: One.\n\n[00:00:05] Speaker 2: Two.\n"
        );
    }

    #[test]
    fn an_answer_that_moves_a_filed_label_writes_the_file_again() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Zero.", 1);
        push(&mut live, 10, "One.", 1);
        push(&mut live, 11, "Two.", 1);
        // The track cannot name "One." yet, so it takes the voice before it.
        live.name(Answer {
            labels: Vec::from([Some(Label::Anonymous(1)), None]),
            ..Answer::default()
        })
        .unwrap();

        // "Two." follows it closely, so its voice is the one "One." opened.
        live.name(answer(2, &[2])).unwrap();
        live.finish().unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: Zero.\n\n[00:00:10] Speaker 2: One. Two.\n"
        );
    }

    #[test]
    fn a_revision_that_moves_no_filed_label_leaves_the_file_alone() {
        use std::os::unix::fs::MetadataExt;

        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        live.name(answer(0, &[1, 2])).unwrap();
        let written = fs::metadata(&path).unwrap().ino();

        let mut revision = Revision::default();
        revision.named.push(Label::Anonymous(9));
        live.name(Answer {
            revision,
            ..answer(0, &[1, 2])
        })
        .unwrap();

        assert_eq!(
            fs::metadata(&path).unwrap().ino(),
            written,
            "a rewrite replaces the file"
        );
    }

    #[test]
    fn a_callers_file_keeps_what_it_was_given_through_a_revision() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("meeting.txt");
        let (mut file, _) = TranscriptFile::append_to(path.clone()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        push(&mut live, 10, "Three.", 3);
        live.name(answer(0, &[1, 2])).unwrap();

        let mut revision = Revision::default();
        revision.named.push(Label::Anonymous(3));
        live.name(Answer {
            revision,
            ..answer(0, &[1, 1, 3])
        })
        .unwrap();
        live.finish().unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: One.\n\n[00:00:05] Speaker 2: Two.\n\n\
             [00:00:10] Speaker 3: Three.\n",
            "what it was given stays, and the rest is added"
        );
    }

    #[test]
    fn a_voice_only_in_lines_a_callers_file_keeps_takes_no_number() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("meeting.txt");
        let (mut file, _) = TranscriptFile::append_to(path.clone()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 1);
        push(&mut live, 10, "Three.", 2);
        live.name(answer(0, &[1, 1])).unwrap();

        // The track now hears a voice 2 in "Two.", which the file keeps as
        // it was given.
        let mut revision = Revision::default();
        revision.named.push(Label::Anonymous(2));
        live.name(Answer {
            revision,
            ..answer(0, &[1, 2, 3])
        })
        .unwrap();
        live.finish().unwrap();

        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .ends_with("Speaker 2: Three.\n")
        );
    }

    #[test]
    fn an_answer_past_a_lost_one_names_nothing_until_the_track_answers_again() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, _) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 1);

        assert!(live.name(answer(1, &[2])).unwrap().is_none());
        assert_eq!(live.unanswered().0, 0, "the gap is asked about again");
    }

    #[test]
    fn without_a_track_a_segment_settles_as_heard() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::AsHeard);

        let first = push(&mut live, 0, "One.", 1);
        let second = push(&mut live, 5, "Two.", 2);

        assert_eq!((first.line, second.line), (0, 1));
        assert!(!second.tentative_speaker);
        assert_eq!(second.label, Some(Label::Anonymous(2)));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: One.\n"
        );
    }

    #[test]
    fn an_untimed_segment_is_filed_at_once_when_nothing_waits_before_it() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        let heard = Label::Anonymous(1);
        let untimed = |text| Utterance {
            text,
            speaker: Some(&heard),
            at: 0,
            span: None,
            spacing: Default::default(),
        };

        let shown = live
            .push(untimed("Nothing timed this."), None, None)
            .unwrap();
        live.file.flush_paragraph().unwrap();

        assert!(shown.tentative_speaker, "followers wait on the track");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: Nothing timed this.\n"
        );
    }

    #[test]
    fn a_track_that_stops_answering_leaves_every_segment_to_settle_as_heard() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Waiting.", 1);

        let revised = live.stop_waiting().unwrap().expect("the line settled");
        let after = push(&mut live, 5, "Later.", 2);
        assert!(
            live.stop_waiting().unwrap().is_none(),
            "asked again every turn, with nothing waiting"
        );
        live.file.flush_paragraph().unwrap();

        assert_eq!(texts(&revised), [(Some("Speaker 1"), "Waiting.", false)]);
        assert!(!after.tentative_speaker);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: Waiting.\n\n[00:00:05] Speaker 2: Later.\n"
        );
    }

    #[test]
    fn a_voice_keeps_the_number_followers_saw_when_the_file_counts_again() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        push(&mut live, 10, "Three.", 2);
        live.name(answer(0, &[3, 4])).unwrap();

        // The track now hears its voice 4 in "One." too, so the file's
        // first voice is the one followers know as Speaker 2.
        let revised = live
            .name(answer(0, &[4, 4, 4]))
            .unwrap()
            .expect("the last line set");
        live.finish().unwrap();

        assert_eq!(
            texts(&revised),
            [
                (Some("Speaker 2"), "Two.", false),
                (Some("Speaker 2"), "Three.", false),
            ]
        );
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .ends_with("Speaker 1: Three.\n")
        );
    }

    /// Holds lines the way a follower does, from the events alone.
    #[derive(Default)]
    struct ScriptedFollower {
        lines: Vec<(Option<String>, String, bool)>,
    }

    impl ScriptedFollower {
        fn hear(&mut self, text: &str, shown: &Shown) {
            let label = shown.label.as_ref().map(ToString::to_string);
            match shown.join {
                ParagraphJoin::Starts => {
                    self.lines
                        .push((label, text.to_owned(), shown.tentative_speaker));
                }
                ParagraphJoin::Continues | ParagraphJoin::TakesBackClosingMark => {
                    let line = &mut self.lines[shown.line as usize];
                    line.1 = format!("{} {text}", line.1);
                }
            }
            assert_eq!(shown.line as usize, self.lines.len() - 1);
        }

        /// Fails if the revision starts before the last set line.
        fn revise(&mut self, revised: &Revised) {
            let from = revised.from as usize;
            let set = self.lines.iter().filter(|line| !line.2).count();
            assert!(from + 1 >= set, "line {from} changed, of {set} set");
            self.lines.truncate(from);
            self.lines.extend(
                texts(revised)
                    .into_iter()
                    .map(|line| (line.0.map(str::to_owned), line.1.to_owned(), line.2)),
            );
        }
    }

    #[test]
    fn a_follower_never_sees_a_closed_line_that_set_change() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, _) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        let mut follower = ScriptedFollower::default();
        let spoken = ["One.", "Two.", "Three.", "Four.", "Five."];
        let hear = |live: &mut Live<'_>, follower: &mut ScriptedFollower, index: usize| {
            let shown = push(live, index as u64 * 5, spoken[index], 1);
            follower.hear(spoken[index], &shown);
        };
        hear(&mut live, &mut follower, 0);
        hear(&mut live, &mut follower, 1);
        follower.revise(&live.name(answer(0, &[1])).unwrap().unwrap());
        hear(&mut live, &mut follower, 2);
        follower.revise(&live.name(answer(1, &[1, 2])).unwrap().unwrap());
        hear(&mut live, &mut follower, 3);
        hear(&mut live, &mut follower, 4);

        // The track takes back its first voice: every line belongs to 2.
        follower.revise(&live.name(answer(0, &[2, 2, 2, 2])).unwrap().unwrap());
        follower.revise(&live.finish().unwrap().unwrap());

        let labels: Vec<_> = follower
            .lines
            .iter()
            .map(|line| line.0.as_deref())
            .collect();
        assert_eq!(
            labels,
            [
                "Speaker 1",
                "Speaker 1",
                "Speaker 2",
                "Speaker 2",
                "Speaker 2"
            ]
            .map(Some),
            "the first two lines stay as they set"
        );
    }

    #[test]
    fn an_answer_that_sets_nothing_changes_no_line_a_follower_holds() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, _) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        let mut follower = ScriptedFollower::default();
        follower.hear("One.", &push(&mut live, 0, "One.", 1));
        follower.hear("Two.", &push(&mut live, 5, "Two.", 2));

        // The track names only "Two.", so the tracker's two voices now
        // read as one. "One." still waits for its own.
        let revised = live
            .name(Answer {
                labels: Vec::from([None, Some(Label::Anonymous(4))]),
                ..Answer::default()
            })
            .unwrap();
        assert!(revised.is_none());
        follower.hear("Three.", &push(&mut live, 6, "Three.", 2));

        let shown = Revised {
            from: 0,
            lines: live.view.lines_from(0, &live.segments),
        };
        let held: Vec<_> = follower
            .lines
            .iter()
            .map(|line| (line.0.as_deref(), line.1.as_str(), line.2))
            .collect();
        assert_eq!(
            held,
            texts(&shown),
            "each waiting line keeps its first guess"
        );
    }

    #[test]
    fn text_the_track_walked_past_waits_while_it_names_nobody() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, _) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);

        let revised = live
            .name(Answer {
                labels: Vec::from([None, None]),
                numbers_issued: 2,
                ..Answer::default()
            })
            .unwrap();

        assert!(revised.is_none(), "no line set under the tracker's label");
        assert!(push(&mut live, 10, "Three.", 1).tentative_speaker);
    }

    #[test]
    fn text_the_track_leaves_unnamed_sets_once_the_hold_is_over() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, _) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Early.", 1);
        push(&mut live, NAMING_HOLD.as_secs(), "Late.", 1);

        let revised = live
            .name(Answer {
                labels: Vec::from([None, None]),
                numbers_issued: 1,
                ..Answer::default()
            })
            .unwrap()
            .expect("the early line set");

        assert_eq!(
            texts(&revised),
            [(None, "Early.", false), (Some("Speaker 1"), "Late.", true)],
            "it set with no speaker, never the tracker's"
        );
    }

    #[test]
    fn a_segment_the_track_has_not_named_holds_back_the_ones_after_it() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, _) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Zero.", 1);
        push(&mut live, 10, "One.", 1);
        push(&mut live, 11, "Two.", 1);

        let first = live
            .name(Answer {
                labels: Vec::from([Some(Label::Anonymous(1)), None, Some(Label::Anonymous(1))]),
                ..Answer::default()
            })
            .unwrap()
            .expect("the first line set");
        // The track has now heard enough of the new voice to name it.
        let second = live
            .name(answer(0, &[1, 2, 1]))
            .unwrap()
            .expect("the rest set");

        assert_eq!(
            texts(&first),
            [
                (Some("Speaker 1"), "Zero.", false),
                (Some("Speaker 1"), "One. Two.", true),
            ],
            "\"One.\" waits rather than set under a voice beside it"
        );
        assert_eq!(
            texts(&second),
            [
                (Some("Speaker 1"), "Zero.", false),
                (Some("Speaker 2"), "One.", false),
                (Some("Speaker 1"), "Two.", false),
            ]
        );
    }

    #[test]
    fn a_waiting_segment_joins_the_paragraph_heard_before_it() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, _) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Hello", 1);
        live.name(answer(0, &[1])).unwrap().expect("the line set");

        let shown = push(&mut live, 1, "there.", 1);

        assert_eq!(shown.line, 1, "waiting text has a line of its own");
        assert_eq!(
            shown.join,
            ParagraphJoin::Continues,
            "a follower that can't revise lines keeps one going"
        );
    }

    #[test]
    fn the_end_sets_what_waits_as_heard() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, _) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        live.name(answer(0, &[1])).unwrap();

        let revised = live.finish().unwrap().expect("the waiting line set");

        assert_eq!(
            texts(&revised),
            [
                (Some("Speaker 1"), "One.", false),
                (Some("Speaker 2"), "Two.", false),
            ]
        );
        assert!(live.finish().unwrap().is_none(), "nothing waits now");
    }
}
