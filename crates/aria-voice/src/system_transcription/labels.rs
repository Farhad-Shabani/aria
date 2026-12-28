//! Who spoke each segment.
//!
//! The voice track names voices. Until it reaches a segment, the speaker
//! tracker's label stands in, translated into the track's numbering: two
//! numberings shown side by side would call one voice by two names.
//!
//! The track's numbers tell its voices apart and are never shown as they
//! are. [`Numbers`] gives each voice the number a reader sees.

use super::side::Side;
use crate::speaker::{self, Attribution, Label, Merged};

/// Each segment's speaker, by its place in the session.
#[derive(Debug, Default)]
pub(super) struct Speakers {
    /// The speaker tracker's label for each segment.
    heard: Vec<Option<Label>>,
    /// The voice track hears only their side, so your segments keep the speaker
    /// tracker's label.
    sides: Vec<Side>,
    /// Whether each segment follows the one before it closely enough to be
    /// one utterance.
    follows: Vec<bool>,
    /// The track's answer for each segment it reached, from the first.
    answered: Vec<Attribution>,
    /// The voices `answered` names, with each segment it names nobody for
    /// given a neighbour's voice.
    settled: Vec<Option<Label>>,
    numbers_issued: u32,
}

impl Speakers {
    pub(super) fn push(&mut self, side: Side, heard: Option<Label>, follows: bool) {
        self.sides.push(side);
        self.heard.push(heard);
        self.follows.push(follows);
    }

    /// How many segments, from the first, the track has answered for.
    pub(super) fn answered(&self) -> usize {
        self.answered.len()
    }

    /// The track's answers for the segments from `from` on, replacing any
    /// it gave before. A segment the track names nobody for takes the voice
    /// of the one that follows it closely.
    pub(super) fn name(&mut self, from: usize, answers: Vec<Attribution>, numbers_issued: u32) {
        self.answered.truncate(from);
        self.answered.extend(answers);
        self.numbers_issued = self.numbers_issued.max(numbers_issued);
        self.settled = self
            .answered
            .iter()
            .map(|answer| answer.clone().into_label())
            .collect();
        let follows = &self.follows;
        speaker::settle(&mut self.settled, |index| {
            follows.get(index + 1).copied().unwrap_or(false)
        });
    }

    /// Whether the segment's label is settled, even when it names nobody.
    pub(super) fn is_named(&self, index: usize) -> bool {
        self.is_yours(index)
            || self
                .answered
                .get(index)
                .is_some_and(|answer| *answer != Attribution::Pending)
    }

    fn is_yours(&self, index: usize) -> bool {
        self.sides.get(index) == Some(&Side::Yours)
    }

    /// The voice the track names for a segment it answered, or a
    /// neighbour's where it names nobody. `None` while it names no one near.
    pub(super) fn answer(&self, index: usize) -> Option<Label> {
        self.settled.get(index).cloned().flatten()
    }

    /// Reads every segment's speaker under one translation of the tracker's
    /// numbers.
    pub(super) fn reader(&self) -> Reader<'_> {
        Reader {
            speakers: self,
            translation: self.translation(),
        }
    }

    /// Which track voice each tracker number stands for: the one most of
    /// its answered segments went to. A number the track has not answered
    /// for yet takes a number past every one the track has issued, in the
    /// order the tracker numbers were first heard.
    fn translation(&self) -> Vec<(u32, Label)> {
        let mut tally: Vec<((u32, &Label), usize)> = Vec::new();
        let answered = self.heard.iter().zip(&self.sides).zip(&self.answered);
        for ((heard, side), answer) in answered {
            let (Some(Label::Anonymous(number)), Side::Theirs, Attribution::Named(named)) =
                (heard, side, answer)
            else {
                continue;
            };
            match tally.iter_mut().find(|(pair, _)| *pair == (*number, named)) {
                Some((_, count)) => *count += 1,
                None => tally.push(((*number, named), 1)),
            }
        }
        let mut translation: Vec<(u32, Label)> = Vec::new();
        for ((number, named), count) in &tally {
            let best = tally
                .iter()
                .filter(|((other, _), _)| other == number)
                .map(|(_, count)| *count)
                .max();
            if Some(*count) == best && !translation.iter().any(|(mapped, _)| mapped == number) {
                translation.push((*number, (*named).clone()));
            }
        }
        let mut next = self
            .answered
            .iter()
            .filter_map(|answer| match answer {
                Attribution::Named(Label::Anonymous(number)) => Some(*number),
                Attribution::Named(Label::Enrolled(_))
                | Attribution::Pending
                | Attribution::Unnamed => None,
            })
            .fold(self.numbers_issued, u32::max);
        for (heard, side) in self.heard.iter().zip(&self.sides) {
            let (Some(Label::Anonymous(number)), Side::Theirs) = (heard, side) else {
                continue;
            };
            if !translation.iter().any(|(mapped, _)| mapped == number) {
                next += 1;
                translation.push((*number, Label::Anonymous(next)));
            }
        }
        translation
    }
}

/// The numbers voices are shown under: from 1, in the order voices are kept.
/// The track cannot count them, since it numbers every voice it opens, and only
/// a transcript knows which of them reach a line.
///
/// A number once kept stays with its voice.
#[derive(Debug, Default, Clone)]
pub(super) struct Numbers {
    /// Each track number kept, and the number it is shown as, in order.
    kept: Vec<(u32, u32)>,
}

impl Numbers {
    /// How `label` is shown, kept from now on.
    pub(super) fn keep(&mut self, label: &Label) -> Label {
        let Label::Anonymous(track) = label else {
            return label.clone();
        };
        if let Some(shown) = self.find(*track) {
            return Label::Anonymous(shown);
        }
        let shown = self.kept.last().map_or(1, |(_, last)| last + 1);
        self.kept.push((*track, shown));
        Label::Anonymous(shown)
    }

    /// How `label` is shown, if it was kept.
    pub(super) fn get(&self, label: &Label) -> Option<Label> {
        match label {
            Label::Enrolled(_) => Some(label.clone()),
            Label::Anonymous(track) => self.find(*track).map(Label::Anonymous),
        }
    }

    /// Follows a merge the track made. A voice shown that goes on under a
    /// track number never shown keeps the number it has. Returns the merge
    /// as shown, when it joins two voices that both are.
    pub(super) fn merge(&mut self, merge: &Merged) -> Option<Merged> {
        let from = self.get(&merge.from)?;
        if let Some(into) = self.get(&merge.into) {
            return (from != into).then_some(Merged { from, into });
        }
        if let (Label::Anonymous(from), Label::Anonymous(into)) = (&merge.from, &merge.into)
            && let Some(kept) = self.kept.iter_mut().find(|(kept, _)| kept == from)
        {
            kept.0 = *into;
        }
        None
    }

    fn find(&self, track: u32) -> Option<u32> {
        self.kept
            .iter()
            .find(|(kept, _)| *kept == track)
            .map(|(_, shown)| *shown)
    }
}

pub(super) struct Reader<'a> {
    speakers: &'a Speakers,
    translation: Vec<(u32, Label)>,
}

impl Reader<'_> {
    /// The track's answer, or else the tracker's label in the track's
    /// numbers.
    pub(super) fn label(&self, index: usize) -> Option<Label> {
        if self.speakers.is_yours(index) {
            return self.speakers.heard[index].clone();
        }
        let answer = self.speakers.answer(index);
        answer.or_else(|| self.translated(self.speakers.heard.get(index)?.as_ref()?))
    }

    /// The track's answer for a segment it reached, even when that is
    /// nobody. The tracker's label, in the track's numbers, for one it has
    /// not.
    pub(super) fn label_by_track(&self, index: usize) -> Option<Label> {
        if self.speakers.is_yours(index) {
            return self.speakers.heard[index].clone();
        }
        if index < self.speakers.answered() {
            return self.speakers.answer(index);
        }
        self.translated(self.speakers.heard.get(index)?.as_ref()?)
    }

    fn translated(&self, heard: &Label) -> Option<Label> {
        match heard {
            Label::Enrolled(_) => Some(heard.clone()),
            Label::Anonymous(number) => self
                .translation
                .iter()
                .find(|(mapped, _)| mapped == number)
                .map(|(_, label)| label.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::speaker::SpeakerName;

    fn speakers(heard: &[Option<u32>], named: &[Option<u32>]) -> Speakers {
        let mut speakers = Speakers::default();
        for heard in heard {
            speakers.push(Side::Theirs, heard.map(Label::Anonymous), false);
        }
        speakers.name(
            0,
            named
                .iter()
                .map(|named| match named {
                    Some(number) => Attribution::Named(Label::Anonymous(*number)),
                    None => Attribution::Unnamed,
                })
                .collect(),
            0,
        );
        speakers
    }

    fn labels(speakers: &Speakers) -> Vec<Option<Label>> {
        let reader = speakers.reader();
        (0..speakers.heard.len())
            .map(|index| reader.label(index))
            .collect()
    }

    #[test]
    fn a_segment_the_track_reached_takes_its_answer_over_the_trackers() {
        // The tracker heard one voice throughout. The track heard two.
        let speakers = speakers(&[Some(3), Some(3), Some(3)], &[Some(1), Some(2), Some(1)]);

        assert_eq!(
            labels(&speakers),
            [1, 2, 1].map(|number| Some(Label::Anonymous(number)))
        );
    }

    #[test]
    fn an_unreached_segment_takes_the_track_voice_its_tracker_number_mostly_was() {
        let speakers = speakers(
            &[Some(7), Some(7), Some(7), Some(9), Some(7), Some(9)],
            &[Some(2), Some(2), Some(1), Some(1)],
        );

        assert_eq!(
            labels(&speakers)[4..],
            [Some(Label::Anonymous(2)), Some(Label::Anonymous(1))]
        );
    }

    #[test]
    fn a_tracker_number_the_track_never_answered_for_takes_a_number_past_the_tracks() {
        let speakers = speakers(&[Some(1), Some(4), Some(2)], &[Some(3)]);

        assert_eq!(
            labels(&speakers)[1..],
            [Some(Label::Anonymous(4)), Some(Label::Anonymous(5))],
            "in the order first heard, past the track's 3"
        );
    }

    #[test]
    fn a_stand_in_number_skips_every_number_the_track_issued() {
        let mut speakers = Speakers::default();
        speakers.push(Side::Theirs, Some(Label::Anonymous(1)), false);
        speakers.push(Side::Theirs, Some(Label::Anonymous(2)), false);
        // The track opened voices 2 and 3, too rarely heard to name yet.
        speakers.name(0, Vec::from([Attribution::Named(Label::Anonymous(1))]), 3);

        assert_eq!(speakers.reader().label(1), Some(Label::Anonymous(4)));
    }

    #[test]
    fn a_reached_segment_the_track_could_not_name_takes_its_neighbours_voice() {
        let speakers = speakers(&[Some(1), Some(7)], &[Some(2), None]);

        assert_eq!(labels(&speakers)[1], Some(Label::Anonymous(2)));
    }

    #[test]
    fn voices_are_shown_in_the_order_they_first_speak() {
        let mut numbers = Numbers::default();

        // The track spent 2 to 4 on voices it never named.
        assert_eq!(numbers.keep(&Label::Anonymous(5)), Label::Anonymous(1));
        assert_eq!(numbers.keep(&Label::Anonymous(1)), Label::Anonymous(2));
        assert_eq!(numbers.keep(&Label::Anonymous(5)), Label::Anonymous(1));
    }

    #[test]
    fn a_merge_is_told_in_shown_numbers_and_moves_no_number_a_voice_has() {
        let merged = |from, into| Merged {
            from: Label::Anonymous(from),
            into: Label::Anonymous(into),
        };
        let mut numbers = Numbers::default();
        numbers.keep(&Label::Anonymous(5));
        numbers.keep(&Label::Anonymous(7));

        assert_eq!(numbers.merge(&merged(7, 5)), Some(merged(2, 1)));
        assert_eq!(
            numbers.merge(&merged(3, 5)),
            None,
            "voice 3 was never shown"
        );
        // The track keeps the voice it opened first, which no line showed.
        assert_eq!(numbers.merge(&merged(5, 2)), None);
        assert_eq!(numbers.keep(&Label::Anonymous(2)), Label::Anonymous(1));
    }

    #[test]
    fn an_enrolled_name_stands_for_itself() {
        let alex = Label::Enrolled(SpeakerName::new("alex").expect("a usable name"));
        let mut speakers = Speakers::default();
        speakers.push(Side::Theirs, Some(alex.clone()), false);

        assert_eq!(speakers.reader().label(0), Some(alex));
    }
}
