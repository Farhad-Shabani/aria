//! A session's transcript as lines and speakers. What Aria called a voice stays
//! beside the name the person gave it, so the name can be taken back.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::Duration;

use aria_kit::audio::canonical_duration;

use super::super::lines::HeardLine;
use super::super::side::Side;
use super::super::sink::render;
use crate::speaker::Label;

const MAX_NAME_CHARS: usize = 64;
const NO_AUDIO: &str = "[no audio]";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Place {
    pub(super) side: Side,
    pub(super) span: Range<Duration>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Document {
    pub(super) lines: Vec<Line>,
    pub(super) speakers: Vec<Speaker>,
    /// The highest line and speaker IDs ever used, so none is used again.
    pub(super) last_line: u32,
    pub(super) last_speaker: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub id: u32,
    pub(super) side: Side,
    pub from: Duration,
    pub(super) to: Duration,
    pub text: String,
    pub speaker: Option<u32>,
    pub(super) is_timed: bool,
    pub(super) has_audio: bool,
    pub(super) is_live: bool,
    /// It only repeats the others, whom the microphone heard from the
    /// loudspeakers. The transcript's file and search leave it out.
    pub is_repeat: bool,
}

impl Line {
    pub(super) fn new(id: u32, heard: HeardLine, speaker: Option<u32>, is_repeat: bool) -> Self {
        Self {
            id,
            side: heard.side,
            from: heard.from,
            to: heard.to,
            text: heard.text,
            speaker,
            is_timed: heard.is_timed,
            has_audio: heard.has_audio,
            is_live: heard.is_live,
            is_repeat,
        }
    }

    /// Its text as the transcript's file has it.
    pub(super) fn marked(&self) -> Cow<'_, str> {
        if self.is_live {
            Cow::Owned(format!("{NO_AUDIO} {}", self.text))
        } else {
            Cow::Borrowed(&self.text)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Speaker {
    pub id: u32,
    pub(super) side: Side,
    /// What Aria called the voice.
    pub label: String,
    pub(super) origin: Origin,
    pub(super) given_name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    Voice,
    Profile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameSource {
    Number,
    Person,
    VoiceProfile,
}

impl Speaker {
    pub fn name(&self) -> &str {
        self.given_name.as_deref().unwrap_or(&self.label)
    }

    pub fn source(&self) -> NameSource {
        match (&self.given_name, self.origin) {
            (Some(_), _) => NameSource::Person,
            (None, Origin::Profile) => NameSource::VoiceProfile,
            (None, Origin::Voice) => NameSource::Number,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RenameError {
    #[error("that speaker isn't in the transcript")]
    UnknownSpeaker,
    #[error("a name needs at most {MAX_NAME_CHARS} characters and no line break")]
    InvalidName,
}

impl Document {
    pub(crate) fn new(heard: &[HeardLine]) -> Self {
        let mut document = Self::default();
        // Nobody else says who is at the microphone.
        let unknown = Label::Anonymous(1);
        let mut speakers: HashMap<(Side, &Label), u32> = HashMap::new();
        for line in heard {
            let side = line.side;
            let label = line
                .label
                .as_ref()
                .or((side == Side::Yours).then_some(&unknown));
            let speaker = label.map(|label| {
                *speakers
                    .entry((side, label))
                    .or_insert_with(|| document.add_voice(side, label))
            });
            document.push(line.clone(), speaker, false);
        }
        document
    }

    pub(super) fn push(&mut self, heard: HeardLine, speaker: Option<u32>, is_repeat: bool) {
        self.last_line += 1;
        self.lines
            .push(Line::new(self.last_line, heard, speaker, is_repeat));
    }

    /// Adds the lines of yours that only repeat theirs, in order of time. Their
    /// labels must name the same voices as in this document.
    pub(super) fn with_repeats(mut self, repeats: Vec<HeardLine>) -> Self {
        for line in repeats {
            let speaker = line.label.as_ref().map(|label| {
                let shown = label_on(line.side, label);
                self.speakers
                    .iter()
                    .find(|speaker| speaker.side == line.side && speaker.label == shown)
                    .map(|speaker| speaker.id)
                    .unwrap_or_else(|| self.add_voice(line.side, label))
            });
            self.push(line, speaker, true);
        }
        // Stable, because stamps from a file drop the part of a second. Lines
        // within one second must stay in the file's order.
        self.lines.sort_by_key(|line| line.from.as_secs());
        self
    }

    /// This document without the lines of yours that have audio in one of
    /// `spans`, in samples. A speaker of yours goes with their last line.
    pub(super) fn without_yours_in(&self, spans: &[Range<u64>]) -> Self {
        // The catalog saves lines to the millisecond.
        let millis = |at| canonical_duration(at).as_millis();
        let is_erased = |line: &Line| {
            let (from, to) = (line.from.as_millis(), line.to.as_millis());
            line.side == Side::Yours
                && spans
                    .iter()
                    .any(|span| from < millis(span.end) && millis(span.start) < to.max(from + 1))
        };
        let mut left = self.clone();
        left.lines.retain(|line| !is_erased(line));
        if left.lines.len() < self.lines.len() {
            let used = left.used_speakers();
            left.speakers
                .retain(|speaker| speaker.side == Side::Theirs || used.contains(&speaker.id));
        }
        left
    }

    pub(super) fn used_speakers(&self) -> HashSet<u32> {
        self.lines.iter().filter_map(|line| line.speaker).collect()
    }

    pub(super) fn add_voice(&mut self, side: Side, label: &Label) -> u32 {
        self.last_speaker += 1;
        self.speakers.push(Speaker {
            id: self.last_speaker,
            side,
            label: label_on(side, label),
            origin: origin_of(label),
            given_name: None,
        });
        self.last_speaker
    }

    /// An empty `name` brings back what Aria called the speaker.
    pub(super) fn rename_speaker(&mut self, id: u32, name: &str) -> Result<(), RenameError> {
        let name = name.trim();
        let breaks_line =
            |letter: char| letter.is_control() || matches!(letter, '\u{2028}' | '\u{2029}');
        if name.contains(breaks_line) || name.chars().count() > MAX_NAME_CHARS {
            return Err(RenameError::InvalidName);
        }
        let speaker = self
            .speakers
            .iter_mut()
            .find(|speaker| speaker.id == id)
            .ok_or(RenameError::UnknownSpeaker)?;
        // The label itself is kept as a name too, since it confirms the one Aria
        // gave.
        speaker.given_name = (!name.is_empty()).then(|| name.to_owned());
        Ok(())
    }

    pub(super) fn speaker(&self, id: u32) -> Option<&Speaker> {
        self.speakers.iter().find(|speaker| speaker.id == id)
    }

    /// In the order they were said, with those that only repeat the others.
    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    pub(super) fn visible_lines(&self) -> impl Iterator<Item = &Line> {
        self.lines.iter().filter(|line| !line.is_repeat)
    }

    pub fn speakers(&self) -> &[Speaker] {
        &self.speakers
    }

    pub(super) fn name_of(&self, line: &Line) -> Option<&str> {
        Some(self.speaker(line.speaker?)?.name())
    }

    pub(crate) fn text(&self) -> String {
        self.visible_lines()
            .map(|line| render(line.from.as_secs(), self.name_of(line), &line.marked()))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub(super) fn label_on(side: Side, label: &Label) -> String {
    side.name_of(Some(label))
        .map_or_else(|| label.to_string(), Cow::into_owned)
}

pub(super) fn origin_of(label: &Label) -> Origin {
    match label {
        Label::Anonymous(_) => Origin::Voice,
        Label::Enrolled(_) => Origin::Profile,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::speaker::SpeakerName;

    fn heard(from: u64, label: Option<Label>, text: &str) -> HeardLine {
        HeardLine {
            side: Side::Theirs,
            from: Duration::from_secs(from),
            to: Duration::from_secs(from + 1),
            label,
            text: text.to_owned(),
            is_timed: true,
            has_audio: true,
            is_live: false,
        }
    }

    fn call() -> Document {
        let maya = Label::Enrolled(SpeakerName::new("Maya").unwrap());
        Document::new(&[
            heard(1, Some(Label::Anonymous(1)), "one"),
            heard(5, Some(Label::Anonymous(2)), "two"),
            heard(7, Some(Label::Anonymous(1)), "three"),
            heard(9, Some(maya), "four"),
            heard(12, None, "five"),
        ])
    }

    #[test]
    fn a_name_applies_to_every_line_of_its_voice_and_can_be_taken_back() {
        let mut document = call();

        document.rename_speaker(1, " Ana ").unwrap();

        assert_eq!(
            document.text(),
            "[00:00:01] Ana: one\n\n[00:00:05] Speaker 2: two\n\n[00:00:07] Ana: three\n\n\
             [00:00:09] Maya: four\n\n[00:00:12] five\n"
        );
        document.rename_speaker(1, "").unwrap();
        assert_eq!(document, call());
    }

    #[test]
    fn a_persons_name_wins_over_a_voice_profiles() {
        let mut document = call();
        let source = |document: &Document| document.speakers()[2].source();
        assert_eq!(source(&document), NameSource::VoiceProfile);

        document.rename_speaker(3, "Maja").unwrap();
        assert!(document.text().contains("Maja: four"));
        assert_eq!(source(&document), NameSource::Person);
        document.rename_speaker(3, "Maya").unwrap();
        assert_eq!(source(&document), NameSource::Person, "it is confirmed");
    }

    #[test]
    fn a_name_that_would_break_the_file_or_names_nobody_is_refused() {
        let mut document = call();
        for (speaker, name, error) in [
            (1, "a\nb", RenameError::InvalidName),
            (1, "a\u{2028}b", RenameError::InvalidName),
            (1, &*"a".repeat(65), RenameError::InvalidName),
            (9, "a", RenameError::UnknownSpeaker),
        ] {
            assert_eq!(document.rename_speaker(speaker, name), Err(error));
        }
        assert_eq!(document, call());
    }
}
