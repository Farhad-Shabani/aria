//! Who each segment of a session's transcript is shown under, and when it
//! sets.
//!
//! With a voice track, each segment shows at once as waiting text, then sets
//! under the track's answer. A follower that prints segments as they arrive can't take
//! a line back, so it gets the speaker tracker's label with each one.

use std::io;
use std::ops::Range;
use std::time::Duration;

use aria_kit::audio::canonical_samples;
use aria_kit::transcription::SentenceBoundary;

use super::event::{LinePlacement, ParagraphJoin, SegmentSpeaker};
use super::labels::Speakers;
use super::paragraphs::{Paragraph, Paragraphs};
use super::side::Side;
use super::sink::TranscriptFile;
use super::track::Answer;
use super::transcript::{Revised, Transcript, shown_name};
use crate::dictation::Utterance;
use crate::speaker::{Label, Merged};

/// How much later audio the track hears before a segment stops waiting for
/// its voice to be named. A voice that keeps speaking is named within it. A
/// voice heard too briefly takes a neighbour's name. Text the track can't
/// place in time takes the speaker tracker's.
pub(super) const NAMING_HOLD: Duration = Duration::from_secs(12);

pub(super) struct Live<'a> {
    naming: Naming,
    transcript: Transcript<'a>,
    speakers: Speakers,
    answers_to: u64,
    /// The paragraphs as heard, under each waiting segment's provisional label. A
    /// follower that prints segments as they arrive splits them this way.
    heard: Paragraphs,
}

/// When a segment sets, and under whose label.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Naming {
    /// Each segment sets as it arrives, under the track's answer if it has
    /// one, else the speaker tracker's.
    AsHeard,
    /// Each segment waits for the voice track's answer.
    ByTrack,
}

/// How a segment shows to followers as it arrives.
pub(super) struct Shown {
    pub(super) speaker: SegmentSpeaker,
    /// How it joins the segment before it, as heard.
    pub(super) join: ParagraphJoin,
    pub(super) line: LinePlacement,
}

impl<'a> Live<'a> {
    pub(super) fn new(file: &'a mut TranscriptFile, naming: Naming) -> Self {
        Self {
            naming,
            transcript: Transcript::new(file),
            speakers: Speakers::default(),
            answers_to: 0,
            heard: Paragraphs::default(),
        }
    }

    pub(super) fn push(
        &mut self,
        side: Side,
        utterance: Utterance<'_>,
        until: u64,
        sentence_ended_before: Option<bool>,
        closing: SentenceBoundary,
        embedding: Option<&[f32]>,
    ) -> io::Result<Shown> {
        let heard = utterance.speaker.cloned();
        self.transcript.push(
            side,
            utterance,
            until,
            sentence_ended_before,
            closing,
            embedding,
        );
        let segments = self.transcript.segments();
        let index = segments.len() - 1;
        let follows = index
            .checked_sub(1)
            .is_some_and(|before| segments[index].follows(&segments[before]));
        self.speakers.push(side, heard, follows);
        if self.naming == Naming::AsHeard {
            let label = self.speakers.reader().label(index);
            let (line, label) = self.transcript.set_next(label.as_ref())?;
            self.transcript.mark_sent();
            return Ok(Shown {
                speaker: SegmentSpeaker::Set(shown_name(side, label.as_ref())),
                join: line.join,
                line,
            });
        }
        let provisional = self.provisional_label();
        let join = self
            .heard
            .add(&self.transcript.segments()[index], provisional.as_ref());
        Ok(Shown {
            speaker: SegmentSpeaker::Tentative(shown_name(side, provisional.as_ref())),
            join,
            line: self.transcript.waiting_tail(),
        })
    }

    /// The newest segment's label from the tracker, in the numbers
    /// followers see. A voice no set line shows takes the next number.
    fn provisional_label(&self) -> Option<Label> {
        let reader = self.speakers.reader();
        let mut numbers = self.transcript.numbers().clone();
        let mut provisional = None;
        for index in self.transcript.set_to()..self.transcript.segments().len() {
            provisional = reader.label(index).map(|label| numbers.keep(&label));
        }
        provisional
    }

    /// Takes the track's answer after a chunk, and returns the lines that set.
    /// `merged` hears each merge that joins two shown voices, before any line
    /// sets.
    pub(super) fn name(
        &mut self,
        answer: Answer,
        mut merged: impl FnMut(Merged),
    ) -> io::Result<Option<Revised>> {
        let Answer {
            revision,
            mut from,
            mut attributions,
            numbers_issued,
            answers_to,
        } = answer;
        self.answers_to = self.answers_to.max(answers_to);
        self.transcript
            .merge(&revision.merges)
            .into_iter()
            .for_each(&mut merged);
        // An answer lost to a failed write leaves a gap these answers would
        // land past. The track's next full answer, or its last, fills it.
        if from > self.speakers.answered() {
            from = self.speakers.answered();
            attributions.clear();
        }
        self.speakers.name(from, attributions, numbers_issued);
        self.set_through(self.settable(), Naming::ByTrack)
    }

    /// How many segments, from the first, may set. Each sets in order, once
    /// the track's answer for it is final or the track has heard
    /// [`NAMING_HOLD`] past it. Setting a new voice's text before the track
    /// names it would show a neighbour's voice.
    fn settable(&self) -> usize {
        let set_to = self.transcript.set_to();
        let waiting = self.transcript.segments().iter().enumerate().skip(set_to);
        let set = waiting.take_while(|(index, segment)| {
            self.speakers.is_named(*index)
                || segment.ended_at() + canonical_samples(NAMING_HOLD) <= self.answers_to
        });
        set_to + set.count()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.transcript.is_empty()
    }

    /// Where the track has not answered yet: the first segment, and the
    /// spans from there on.
    pub(super) fn unanswered(&self) -> (usize, Vec<Option<Range<u64>>>) {
        let from = self.speakers.answered();
        let spans = self.transcript.segments()[from..]
            .iter()
            .map(|segment| segment.span.clone())
            .collect();
        (from, spans)
    }

    pub(super) fn erase_yours(&mut self, range: &Range<u64>) -> io::Result<Option<Revised>> {
        self.transcript.erase_yours(range)?;
        self.heard.erase_yours(range);
        Ok(self.transcript.revised())
    }

    pub(super) fn is_filed(&self) -> bool {
        self.transcript.is_filed()
    }

    /// For when no audio arrives, as during a pause, so nothing will name the
    /// waiting segments soon. They set as the track has them, and every line
    /// goes to the file, so a crash loses none.
    pub(super) fn file_waiting(&mut self) -> io::Result<Option<Revised>> {
        if self.is_filed() {
            return Ok(None);
        }
        let revised = self.set_through(self.transcript.segments().len(), Naming::ByTrack)?;
        self.transcript.close_line()?;
        self.heard.close();
        Ok(revised)
    }

    /// The track stopped answering while the session goes on. Every segment
    /// waiting, and every one after, sets as heard.
    pub(super) fn stop_waiting(&mut self) -> io::Result<Option<Revised>> {
        self.naming = Naming::AsHeard;
        self.set_through(self.transcript.segments().len(), Naming::AsHeard)
    }

    /// Sets every segment still waiting as heard, and files the last line.
    /// Returns the lines that set, and every line, for a rewrite.
    pub(super) fn finish(mut self) -> io::Result<(Option<Revised>, Vec<Paragraph>)> {
        let revised = self.set_through(self.transcript.segments().len(), Naming::AsHeard)?;
        Ok((revised, self.transcript.finish()?))
    }

    /// Sets the waiting segments before `through`, under the track's answer or
    /// as heard. Returns every line followers have not seen set.
    fn set_through(&mut self, through: usize, naming: Naming) -> io::Result<Option<Revised>> {
        let waiting = self.transcript.set_to()..through;
        let labels: Vec<Option<Label>> = match naming {
            Naming::ByTrack => {
                let reader = self.speakers.reader();
                waiting.map(|index| reader.label_by_track(index)).collect()
            }
            Naming::AsHeard => {
                let reader = self.speakers.reader();
                waiting.map(|index| reader.label(index)).collect()
            }
        };
        for label in labels {
            if !self.transcript.skip_erased() {
                self.transcript.set_next(label.as_ref())?;
            }
        }
        Ok(self.transcript.revised())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use aria_kit::audio::CANONICAL_SAMPLE_RATE;
    use aria_platform::sqlite::AtRest;

    use super::super::transcript::testing::open_in_tempdir;
    use super::super::{Kept, SaveHistory, TranscriptFolders};
    use super::*;
    use crate::history::Store;
    use crate::speaker::{Attribution, Revision};

    fn tentative(number: u32) -> SegmentSpeaker {
        SegmentSpeaker::Tentative(Some(Arc::from(format!("Speaker {number}"))))
    }

    /// How many lines the file holds.
    fn filed(path: &std::path::Path) -> usize {
        let text = fs::read_to_string(path).unwrap();
        text.split("\n\n")
            .filter(|line| !line.trim().is_empty())
            .count()
    }

    fn push(live: &mut Live<'_>, at: u64, text: &str, speaker: u32) -> Shown {
        let rate = u64::from(CANONICAL_SAMPLE_RATE);
        let heard = Label::Anonymous(speaker);
        live.push(
            Side::Theirs,
            Utterance::new(
                text,
                Some(&heard),
                at * rate,
                Some(at * rate..(at + 1) * rate),
            ),
            (at + 1) * rate,
            None,
            SentenceBoundary::after(text),
            None,
        )
        .unwrap()
    }

    fn named(number: u32) -> Attribution {
        Attribution::Named(Label::Anonymous(number))
    }

    fn answer(from: usize, labels: &[u32]) -> Answer {
        Answer {
            from,
            attributions: labels.iter().map(|&number| named(number)).collect(),
            ..Answer::default()
        }
    }

    fn attributed(attributions: Vec<Attribution>) -> Answer {
        Answer {
            attributions,
            ..Answer::default()
        }
    }

    fn texts(revised: &Revised) -> Vec<(Option<&str>, &str)> {
        revised
            .lines
            .iter()
            .map(|line| (line.label.as_deref(), &*line.text))
            .collect()
    }

    #[test]
    fn waiting_words_are_filed_when_no_audio_comes_and_the_session_goes_on() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        assert_eq!(filed(&path), 0);

        let revised = live.file_waiting().unwrap().expect("the line set");

        assert_eq!(texts(&revised), [(Some("Speaker 1"), "One.")]);
        assert_eq!(filed(&path), 1);
        assert!(live.file_waiting().unwrap().is_none());
        push(&mut live, 20, "Two.", 1);
        live.name(answer(0, &[1, 1]), |_| {}).unwrap();
        live.finish().unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: One.\n\n[00:00:20] Speaker 1: Two.\n"
        );
    }

    fn push_yours(live: &mut Live<'_>, at: u64, text: &str) -> Shown {
        let rate = u64::from(CANONICAL_SAMPLE_RATE);
        let span = at * rate..(at + 1) * rate;
        let end = span.end;
        let said = Utterance::new(text, None, at * rate, Some(span));
        live.push(
            Side::Yours,
            said,
            end,
            None,
            SentenceBoundary::after(text),
            None,
        )
        .unwrap()
    }

    #[test]
    fn your_words_need_no_answer_from_the_track_and_take_no_number() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Hello.", 1);
        let shown = push_yours(&mut live, 1, "Hi.");
        assert_eq!(
            shown.speaker,
            SegmentSpeaker::Tentative(Some(Arc::from("Your Microphone")))
        );
        push(&mut live, 2, "Bye.", 2);
        let answers = attributed(vec![named(7), Attribution::Unnamed, named(9)]);

        let revised = live.name(answers, |_| {}).unwrap().expect("lines set");

        assert_eq!(
            texts(&revised),
            [
                (Some("Speaker 1"), "Hello."),
                (Some("Your Microphone"), "Hi."),
                (Some("Speaker 2"), "Bye."),
            ]
        );
        live.finish().unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("[00:00:01] Your Microphone: Hi.")
        );
    }

    #[test]
    fn words_after_erased_ones_start_a_paragraph() {
        let rate = u64::from(CANONICAL_SAMPLE_RATE);
        for naming in [Naming::AsHeard, Naming::ByTrack] {
            let (_directory, mut file, _path) = open_in_tempdir();
            let mut live = Live::new(&mut file, naming);
            push_yours(&mut live, 0, "Secret");
            assert_eq!(
                push_yours(&mut live, 1, "one").join,
                ParagraphJoin::Continues
            );

            live.erase_yours(&(0..2 * rate)).unwrap();

            assert_eq!(push_yours(&mut live, 2, "more").join, ParagraphJoin::Starts);
        }
    }

    #[test]
    fn what_is_erased_leaves_the_file_and_the_lines_whether_it_had_set_or_not() {
        let rate = u64::from(CANONICAL_SAMPLE_RATE);
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Kept.", 1);
        push_yours(&mut live, 1, "Secret one.");
        push(&mut live, 2, "Kept too.", 1);
        live.name(answer(0, &[1, 1, 1]), |_| {}).unwrap();
        live.file_waiting().unwrap();
        push(&mut live, 3, "Waits.", 1);
        push_yours(&mut live, 4, "Secret two.");
        assert!(fs::read_to_string(&path).unwrap().contains("Secret one."));

        let revised = live.erase_yours(&(rate..5 * rate)).unwrap();

        let revised = revised.expect("lines changed");
        assert_eq!(revised.from, 1);
        assert_eq!(
            texts(&revised),
            [(Some("Speaker 1"), "Kept too."), (None, "Waits.")]
        );
        assert!(!fs::read_to_string(&path).unwrap().contains("Secret"));
        push_yours(&mut live, 6, "Said later.");
        live.finish().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("Secret"), "{text}");
        assert!(text.ends_with("Your Microphone: Said later.\n"), "{text}");
    }

    #[test]
    fn what_was_made_goes_as_soon_as_the_file_lost_your_words() {
        let rate = u64::from(CANONICAL_SAMPLE_RATE);
        let home = tempfile::tempdir().unwrap();
        let history = Store::open(&home.path().join("history"), &AtRest::for_tests()).unwrap();
        let (mut file, kept) = TranscriptFolders::at(home.path())
            .start(None, Some(Arc::clone(&history)), SaveHistory::On)
            .unwrap();
        let Kept::History { id, .. } = kept else {
            panic!("history is on");
        };
        let mut live = Live::new(&mut file, Naming::AsHeard);
        push(&mut live, 0, "Kept.", 1);
        push_yours(&mut live, 1, "Secret.");
        live.file_waiting().unwrap();
        let before = history.mark(id);
        history.save_result(before, "Polish", "Secret.", 1).unwrap();

        push_yours(&mut live, 6, "Not in the file yet.");
        live.erase_yours(&(6 * rate..7 * rate)).unwrap();
        assert_eq!(history.results(id).unwrap().len(), 1);

        live.erase_yours(&(rate..2 * rate)).unwrap();
        assert!(history.results(id).unwrap().is_empty());
        assert!(history.save_result(before, "Polish", "Secret.", 1).is_err());
    }

    #[test]
    fn a_session_all_of_which_is_erased_has_no_words() {
        let directory = tempfile::tempdir().unwrap();
        let (mut file, path) = TranscriptFile::create(directory.path()).unwrap();
        let wrote = file.wrote();
        let mut live = Live::new(&mut file, Naming::AsHeard);
        push_yours(&mut live, 0, "Secret.");
        live.file_waiting().unwrap();
        push_yours(&mut live, 9, "Secret too.");
        assert!(wrote.words() && !live.is_empty());

        live.erase_yours(&(0..u64::MAX)).unwrap();

        assert!(!wrote.words() && live.is_empty());
        live.finish().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
    }

    #[test]
    fn turns_the_tracker_heard_as_one_voice_come_apart_once_the_track_names_them() {
        let (_directory, mut file, path) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        for (at, text) in [(8, "I think so"), (9, "Do you?"), (10, "of course")] {
            let waiting = push(&mut live, at, text, 3);
            assert_eq!(waiting.speaker, tentative(1), "the provisional label");
        }

        let revised = live
            .name(answer(0, &[2, 1, 2]), |_| {})
            .unwrap()
            .expect("the lines changed");

        assert_eq!(revised.from, 0);
        assert_eq!(
            texts(&revised),
            [
                (Some("Speaker 1"), "I think so"),
                (Some("Speaker 2"), "Do you?"),
                (Some("Speaker 1"), "of course"),
            ]
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:08] Speaker 1: I think so\n\n[00:00:09] Speaker 2: Do you?\n",
            "the last paragraph is still open"
        );
    }

    #[test]
    fn a_segment_the_track_has_not_reached_waits_off_disk_with_no_speaker() {
        let (_directory, mut file, path) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Hello.", 1);
        let waiting = push(&mut live, 5, "Hi back.", 2);
        assert_eq!(
            (waiting.line.number, waiting.speaker),
            (1, tentative(2)),
            "a follower printing as it hears gets the provisional label"
        );

        let revised = live
            .name(answer(0, &[4]), |_| {})
            .unwrap()
            .expect("the first line set");
        drop(live);

        assert_eq!(
            texts(&revised),
            [(Some("Speaker 1"), "Hello."), (None, "Hi back."),]
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: Hello.\n"
        );
    }

    #[test]
    fn a_revision_leaves_what_set_in_the_lines_and_the_file() {
        let (_directory, mut file, path) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        push(&mut live, 10, "Three.", 2);
        live.name(answer(0, &[1, 2]), |_| {}).unwrap();

        // The track found its Speaker 2 was its Speaker 1.
        let mut revision = Revision::default();
        revision.merges.push(Merged {
            from: Label::Anonymous(2),
            into: Label::Anonymous(1),
        });
        let revised = live
            .name(
                Answer {
                    revision,
                    ..answer(0, &[1, 1, 1])
                },
                |_| {},
            )
            .unwrap()
            .expect("the last line set");
        live.finish().unwrap();

        assert_eq!(revised.from, 1, "the line that was still open");
        assert_eq!(
            texts(&revised),
            [(Some("Speaker 2"), "Two."), (Some("Speaker 1"), "Three."),],
            "followers keep the speaker they read \"Two.\" under"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: One.\n\n[00:00:05] Speaker 2: Two.\n\n\
             [00:00:10] Speaker 1: Three.\n",
            "the file holds what followers saw"
        );
    }

    #[test]
    fn no_answer_writes_the_file_again() {
        use std::os::unix::fs::MetadataExt;

        let (_directory, mut file, path) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        live.name(answer(0, &[1, 2]), |_| {}).unwrap();
        let written = fs::metadata(&path).unwrap().ino();

        let mut revision = Revision::default();
        revision.named.push(Label::Anonymous(2));
        live.name(
            Answer {
                revision,
                ..answer(0, &[2, 2])
            },
            |_| {},
        )
        .unwrap();

        assert_eq!(
            fs::metadata(&path).unwrap().ino(),
            written,
            "a rewrite replaces the file"
        );
    }

    #[test]
    fn a_merge_reaches_followers_in_the_numbers_they_were_shown() {
        let (_directory, mut file, _) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        live.name(answer(0, &[1, 5]), |_| {}).unwrap();

        let merged = |from, into| Merged {
            from: Label::Anonymous(from),
            into: Label::Anonymous(into),
        };
        let mut revision = Revision::default();
        revision.merges = Vec::from([merged(5, 1), merged(3, 1)]);
        let mut heard = Vec::new();
        live.name(
            Answer {
                revision,
                from: 2,
                ..Answer::default()
            },
            |merge| heard.push(merge),
        )
        .unwrap();

        assert_eq!(heard, [merged(2, 1)], "no line showed the track's voice 3");
    }

    #[test]
    fn a_voice_merged_into_one_never_shown_keeps_its_number() {
        let (_directory, mut file, _) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        push(&mut live, 10, "Three.", 2);
        live.name(answer(0, &[3, 4]), |_| {}).unwrap();

        // The track's voice 4 was its voice 2, opened earlier and never
        // named until now.
        let merge = Merged {
            from: Label::Anonymous(4),
            into: Label::Anonymous(2),
        };
        let mut revision = Revision::default();
        revision.merges.push(merge);
        let mut heard = Vec::new();
        let revised = live
            .name(
                Answer {
                    revision,
                    ..answer(0, &[3, 2, 2])
                },
                |merge| heard.push(merge),
            )
            .unwrap()
            .expect("the last line set");

        assert_eq!(heard, []);
        assert_eq!(
            texts(&revised),
            [(Some("Speaker 2"), "Two."), (Some("Speaker 2"), "Three."),]
        );
    }

    #[test]
    fn a_voice_keeps_its_number_when_the_track_hears_it_earlier_too() {
        let (_directory, mut file, path) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        push(&mut live, 10, "Three.", 2);
        live.name(answer(0, &[3, 4]), |_| {}).unwrap();

        // The track now hears its voice 4 in "One." too.
        let revised = live
            .name(answer(0, &[4, 4, 4]), |_| {})
            .unwrap()
            .expect("the last line set");
        live.finish().unwrap();

        assert_eq!(
            texts(&revised),
            [(Some("Speaker 2"), "Two."), (Some("Speaker 2"), "Three."),]
        );
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .ends_with("Speaker 2: Three.\n")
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
        live.name(answer(0, &[1, 2]), |_| {}).unwrap();

        let mut revision = Revision::default();
        revision.named.push(Label::Anonymous(3));
        live.name(
            Answer {
                revision,
                ..answer(0, &[1, 1, 3])
            },
            |_| {},
        )
        .unwrap();
        live.finish().unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.ends_with(
                "\n\n[00:00:00] Speaker 1: One.\n\n[00:00:05] Speaker 2: Two.\n\n\
                 [00:00:10] Speaker 3: Three.\n"
            ),
            "what it was given stays, and the rest is added: {text}"
        );
    }

    #[test]
    fn an_answer_past_a_lost_one_names_nothing_until_the_track_answers_again() {
        let (_directory, mut file, _) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 1);

        assert!(live.name(answer(1, &[2]), |_| {}).unwrap().is_none());
        assert_eq!(live.unanswered().0, 0, "the gap is asked about again");
    }

    #[test]
    fn without_a_track_a_segment_sets_as_heard() {
        let (_directory, mut file, path) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::AsHeard);

        let first = push(&mut live, 0, "One.", 1);
        let second = push(&mut live, 5, "Two.", 2);

        assert_eq!((first.line.number, second.line.number), (0, 1));
        assert_eq!(
            second.speaker,
            SegmentSpeaker::Set(Some(Arc::from("Speaker 2")))
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: One.\n"
        );
    }

    #[test]
    fn an_untimed_segment_sets_under_the_voice_beside_it() {
        let (_directory, mut file, _) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Timed.", 1);
        let heard = Label::Anonymous(1);
        live.push(
            Side::Theirs,
            Utterance::new("Untimed.", Some(&heard), 0, None),
            0,
            None,
            SentenceBoundary::after("Untimed."),
            None,
        )
        .unwrap();

        let revised = live
            .name(
                attributed(Vec::from([named(4), Attribution::Unnamed])),
                |_| {},
            )
            .unwrap()
            .expect("both set");

        assert_eq!(texts(&revised), [(Some("Speaker 1"), "Timed. Untimed.")]);
    }

    #[test]
    fn a_track_that_stops_answering_leaves_every_segment_to_set_as_heard() {
        let (_directory, mut file, path) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Waiting.", 1);

        let revised = live.stop_waiting().unwrap().expect("the line set");
        let after = push(&mut live, 5, "Later.", 2);
        assert!(
            live.stop_waiting().unwrap().is_none(),
            "asked again every turn, with nothing waiting"
        );
        drop(live);

        assert_eq!(texts(&revised), [(Some("Speaker 1"), "Waiting.")]);
        assert!(matches!(after.speaker, SegmentSpeaker::Set(_)));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[00:00:00] Speaker 1: Waiting.\n\n[00:00:05] Speaker 2: Later.\n"
        );
    }

    /// Holds lines the way the app does, from the events alone: by line
    /// number, with no speaker on a tentative line.
    #[derive(Default)]
    struct ScriptedFollower {
        lines: Vec<(Option<String>, String)>,
    }

    impl ScriptedFollower {
        fn hear(&mut self, text: &str, shown: &Shown) {
            let label = match &shown.speaker {
                SegmentSpeaker::Set(label) => label.as_deref().map(str::to_owned),
                SegmentSpeaker::Tentative(_) => None,
            };
            let line = shown.line.number as usize;
            if line == self.lines.len() {
                self.lines.push((label, text.to_owned()));
            } else {
                assert_eq!(line + 1, self.lines.len(), "only the last line grows");
                let held = &mut self.lines[line];
                held.1 = format!("{} {text}", held.1);
            }
        }

        /// Fails if the revision reaches back into the `filed` lines the
        /// file held before it.
        fn revise(&mut self, revised: &Revised, filed: usize) {
            let from = revised.from as usize;
            assert!(from >= filed, "line {from} changed, of {filed} filed");
            self.lines.truncate(from);
            self.lines.extend(
                texts(revised)
                    .into_iter()
                    .map(|line| (line.0.map(str::to_owned), line.1.to_owned())),
            );
        }
    }

    #[test]
    fn a_follower_never_sees_a_closed_line_that_set_change() {
        let (_directory, mut file, path) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        let mut follower = ScriptedFollower::default();
        let spoken = ["One.", "Two.", "Three.", "Four.", "Five."];
        let hear = |live: &mut Live<'_>, follower: &mut ScriptedFollower, index: usize| {
            let shown = push(live, index as u64 * 5, spoken[index], 1);
            follower.hear(spoken[index], &shown);
        };
        hear(&mut live, &mut follower, 0);
        hear(&mut live, &mut follower, 1);
        let filed_before = filed(&path);
        let revised = live.name(answer(0, &[1]), |_| {}).unwrap().unwrap();
        follower.revise(&revised, filed_before);
        hear(&mut live, &mut follower, 2);
        let filed_before = filed(&path);
        let revised = live.name(answer(1, &[1, 2]), |_| {}).unwrap().unwrap();
        follower.revise(&revised, filed_before);
        hear(&mut live, &mut follower, 3);
        hear(&mut live, &mut follower, 4);

        // The track takes back its first voice: every line belongs to 2.
        let filed_before = filed(&path);
        let revised = live
            .name(answer(0, &[2, 2, 2, 2]), |_| {})
            .unwrap()
            .unwrap();
        follower.revise(&revised, filed_before);
        let filed_before = filed(&path);
        let revised = live.finish().unwrap().0.unwrap();
        follower.revise(&revised, filed_before);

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
    fn a_follower_holds_the_lines_live_would_send_it() {
        let (_directory, mut file, _) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        let mut follower = ScriptedFollower::default();
        follower.hear("One.", &push(&mut live, 0, "One.", 1));
        follower.hear("Two.", &push(&mut live, 5, "Two.", 2));

        // The track names "Two." but not yet the voice of "One.", so nothing
        // sets.
        let revised = live
            .name(
                attributed(Vec::from([Attribution::Pending, named(4)])),
                |_| {},
            )
            .unwrap();
        assert!(revised.is_none());
        follower.hear("Three.", &push(&mut live, 6, "Three.", 2));

        let held: Vec<_> = follower
            .lines
            .iter()
            .map(|line| (line.0.as_deref(), line.1.as_str()))
            .collect();
        assert_eq!(
            held,
            [(None, "One."), (None, "Two. Three.")],
            "a pause parts the waiting text, and nothing else"
        );
    }

    fn waiting(answers_to: Duration) -> Answer {
        Answer {
            attributions: Vec::from([Attribution::Pending]),
            numbers_issued: 1,
            answers_to: canonical_samples(answers_to),
            ..Answer::default()
        }
    }

    #[test]
    fn text_still_pending_sets_once_the_track_hears_past_the_hold_through_silence() {
        let (_directory, mut file, _) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Early.", 1);
        let ended = Duration::from_secs(1);

        let short = live.name(waiting(ended + NAMING_HOLD / 2), |_| {});
        let revised = live
            .name(waiting(ended + NAMING_HOLD), |_| {})
            .unwrap()
            .expect("the line set with nobody speaking after it");

        assert!(
            short.unwrap().is_none(),
            "the track has not heard enough past it"
        );
        assert_eq!(
            texts(&revised),
            [(None, "Early.")],
            "it set with no speaker, never the tracker's"
        );
    }

    #[test]
    fn text_the_track_cannot_place_sets_under_the_trackers_voice_once_the_hold_is_over() {
        let (_directory, mut file, _) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        // An engine that times no words leaves the track nothing to place.
        let heard = Label::Anonymous(1);
        live.push(
            Side::Theirs,
            Utterance::new("Untimed.", Some(&heard), 0, None),
            0,
            None,
            SentenceBoundary::after("Untimed."),
            None,
        )
        .unwrap();
        let reaching = |answers_to| Answer {
            answers_to: canonical_samples(answers_to),
            ..Answer::default()
        };

        let short = live.name(reaching(NAMING_HOLD / 2), |_| {});
        let revised = live
            .name(reaching(NAMING_HOLD), |_| {})
            .unwrap()
            .expect("the line set");

        assert!(short.unwrap().is_none());
        assert_eq!(texts(&revised), [(Some("Speaker 1"), "Untimed.")]);
    }

    #[test]
    fn a_waiting_segment_takes_the_mark_back_as_its_line_does_not_as_it_was_heard() {
        let (_directory, mut file, _) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "It came in late.", 1);
        let rate = u64::from(CANONICAL_SAMPLE_RATE);
        let heard = Label::Anonymous(2);

        let shown = live
            .push(
                Side::Theirs,
                Utterance::new("when it ended", Some(&heard), rate, Some(rate..2 * rate)),
                2 * rate,
                Some(false),
                SentenceBoundary::GoesOn,
                None,
            )
            .unwrap();

        assert_eq!(
            shown.join,
            ParagraphJoin::Starts,
            "heard under another provisional label"
        );
        assert_eq!(
            shown.line,
            LinePlacement {
                number: 0,
                join: ParagraphJoin::TakesBackClosingMark
            }
        );
    }

    #[test]
    fn a_segment_the_track_may_still_name_holds_back_the_ones_after_it() {
        let (_directory, mut file, _) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Zero.", 1);
        push(&mut live, 10, "One.", 1);
        push(&mut live, 11, "Two.", 1);

        let first = live
            .name(
                attributed(Vec::from([named(1), Attribution::Pending, named(1)])),
                |_| {},
            )
            .unwrap()
            .expect("the first line set");
        // The track has now heard enough of the new voice to name it.
        let second = live
            .name(answer(0, &[1, 2, 1]), |_| {})
            .unwrap()
            .expect("the rest set");

        assert_eq!(
            texts(&first),
            [(Some("Speaker 1"), "Zero."), (None, "One. Two."),],
            "\"One.\" waits rather than set under a voice beside it"
        );
        assert_eq!(
            texts(&second),
            [
                (Some("Speaker 1"), "Zero."),
                (Some("Speaker 2"), "One."),
                (Some("Speaker 1"), "Two."),
            ]
        );
    }

    #[test]
    fn a_waiting_segment_joins_the_paragraph_heard_before_it() {
        let (_directory, mut file, _) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "Hello", 1);
        live.name(answer(0, &[1]), |_| {})
            .unwrap()
            .expect("the line set");

        let shown = push(&mut live, 1, "there.", 1);

        assert_eq!(
            shown.line,
            LinePlacement {
                number: 1,
                join: ParagraphJoin::Starts
            },
            "waiting text has a line of its own"
        );
        assert_eq!(
            shown.join,
            ParagraphJoin::Continues,
            "a follower that can't revise lines keeps one going"
        );
    }

    #[test]
    fn the_end_sets_what_waits_as_heard() {
        let (_directory, mut file, _) = open_in_tempdir();
        let mut live = Live::new(&mut file, Naming::ByTrack);
        push(&mut live, 0, "One.", 1);
        push(&mut live, 5, "Two.", 2);
        live.name(answer(0, &[1]), |_| {}).unwrap();

        let revised = live.finish().unwrap().0.expect("the waiting line set");

        assert_eq!(
            texts(&revised),
            [(Some("Speaker 1"), "One."), (Some("Speaker 2"), "Two."),]
        );
    }
}
