//! Carries the names the person gave over to a better transcript of the same
//! recording.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use super::super::side::Side;
use super::document::{Document, Line, Origin, Place, Speaker, label_on, origin_of};
use super::finish::audio_marked;
use super::whole::Heard;
use crate::speaker::Label;

/// How much of a voice's time one speaker must have to be that voice.
const MOSTLY: f64 = 0.6;

/// `heard` as the next version of `old`. A line the saved audio lacks stays as
/// it is. So does every line of a speaker the person named that no voice turned
/// out to be, and of a side without a word in `heard`. `unsaved` is what the
/// audio lacks.
pub(super) fn carried(old: &Document, heard: &Heard, unsaved: &[Place]) -> Document {
    let mut document = Document {
        lines: Vec::new(),
        speakers: Vec::new(),
        last_line: old.last_line,
        last_speaker: old.last_speaker,
    };
    let voices = document.voices(old, heard);
    let kept: Vec<Line> = old
        .lines
        .iter()
        .filter(|line| {
            let is_left = line
                .speaker
                .is_some_and(|id| old.is_named(id) && document.speaker(id).is_none());
            is_left || !line.has_audio || line.is_live || !heard.has_words(line.side)
        })
        .cloned()
        .collect();
    let taken = places(old, &kept);
    for (lines, is_repeat) in [
        (heard.lines(&taken), false),
        (heard.repeated_lines(&taken), true),
    ] {
        for line in audio_marked(lines, unsaved) {
            let speaker = line
                .label
                .as_ref()
                .and_then(|label| voices.get(&(line.side, label)).copied());
            document.push(line, speaker, is_repeat);
        }
    }
    document.lines.extend(kept);
    document.lines.sort_by_key(|line| line.from);
    document.keep_used_speakers(old);
    document.renumber();
    document
}

/// Where the `kept` lines of `old` are. One without word times ends where the
/// next line on its side starts, because its own end is only a bound.
fn places(old: &Document, kept: &[Line]) -> Vec<Place> {
    kept.iter()
        .map(|line| {
            let after = old.lines.partition_point(|next| next.from <= line.from);
            let next = old.lines[after..]
                .iter()
                .find(|next| next.side == line.side)
                .map(|next| next.from);
            let end = match next {
                Some(next) if !line.is_timed => next.min(line.to),
                _ => line.to,
            };
            Place {
                side: line.side,
                span: line.from..end.max(line.from),
            }
        })
        .collect()
}

/// How many seconds of each voice on one side fall where each old speaker of
/// that side spoke.
#[derive(Default)]
struct Overlaps<'a> {
    shared: HashMap<(u32, &'a Label), f64>,
    /// All the time each voice speaks, whoever had it before.
    spoken: HashMap<&'a Label, f64>,
}

impl<'a> Overlaps<'a> {
    fn between(old: &Document, heard: &'a Heard, side: Side) -> Self {
        // A repeat has the others' words, so it says nothing about a voice.
        let places: Vec<_> = old
            .visible_lines()
            .filter(|line| line.side == side)
            .filter_map(|line| Some((line.from..line.to, line.speaker?)))
            .collect();
        let mut overlaps = Self::default();
        // Both are in order of time, so no later word needs a line that ended
        // before this one.
        let mut first = 0;
        for (span, label) in heard.said(side) {
            while places
                .get(first)
                .is_some_and(|(place, _)| place.end <= span.start)
            {
                first += 1;
            }
            let Some(label) = label else { continue };
            *overlaps.spoken.entry(label).or_default() += (span.end - span.start).as_secs_f64();
            let near = places[first..]
                .iter()
                .take_while(|(place, _)| place.start < span.end);
            for (place, speaker) in near {
                let shared = shared(place, &span);
                if shared > 0.0 {
                    *overlaps.shared.entry((*speaker, label)).or_default() += shared;
                }
            }
        }
        overlaps
    }

    /// The old speaker who is `label`: one with most of its time, and most of
    /// whose own time it has. When a speaker split into several voices, only
    /// the voice with most of their time is still them. Lines can overlap, so
    /// two can fit, and then a name the person gave decides.
    fn speaker(&self, old: &Document, label: &Label) -> Option<u32> {
        let spoken = self.spoken.get(label)?;
        self.shared
            .iter()
            .filter(|((id, voice), seconds)| {
                *voice == label
                    && **seconds >= MOSTLY * spoken
                    && self.main_voice(*id) == Some(label)
            })
            .max_by(|((a, _), a_seconds), ((b, _), b_seconds)| {
                old.is_named(*a)
                    .cmp(&old.is_named(*b))
                    .then(a_seconds.total_cmp(b_seconds))
                    .then(Reverse(a).cmp(&Reverse(b)))
            })
            .map(|((id, _), _)| *id)
    }

    fn main_voice(&self, speaker: u32) -> Option<&Label> {
        self.shared
            .iter()
            .filter(|((id, _), _)| *id == speaker)
            .max_by(|((_, a), a_seconds), ((_, b), b_seconds)| {
                a_seconds.total_cmp(b_seconds).then(b.cmp(a))
            })
            .map(|((_, label), _)| *label)
    }
}

fn shared(a: &Range<Duration>, b: &Range<Duration>) -> f64 {
    a.end
        .min(b.end)
        .saturating_sub(a.start.max(b.start))
        .as_secs_f64()
}

impl Document {
    fn is_named(&self, id: u32) -> bool {
        self.speaker(id)
            .is_some_and(|speaker| speaker.given_name.is_some())
    }

    /// Adds a speaker for each voice of each side, and returns whose it is. A
    /// voice that is clearly an old speaker keeps their name.
    fn voices<'a>(&mut self, old: &Self, heard: &'a Heard) -> HashMap<(Side, &'a Label), u32> {
        let mut voices = HashMap::new();
        for side in Side::BOTH {
            let overlaps = Overlaps::between(old, heard, side);
            for label in heard.voices(side) {
                voices.entry((side, label)).or_insert_with(|| {
                    let was = overlaps.speaker(old, label).and_then(|id| old.speaker(id));
                    let Some(was) = was else {
                        return self.add_voice(side, label);
                    };
                    self.speakers.push(Speaker {
                        label: label_on(side, label),
                        origin: origin_of(label),
                        ..was.clone()
                    });
                    was.id
                });
            }
        }
        voices
    }

    /// Drops the speakers no line has, and brings back those that kept lines
    /// have.
    fn keep_used_speakers(&mut self, old: &Self) {
        let missing: Vec<Speaker> = old
            .speakers
            .iter()
            .filter(|speaker| self.speaker(speaker.id).is_none())
            .cloned()
            .collect();
        self.speakers.extend(missing);
        let used = self.used_speakers();
        self.speakers.retain(|speaker| used.contains(&speaker.id));
    }

    /// Numbers every speaker who has no voice profile. Theirs go in the order
    /// they first show. Yours go by who speaks most, so a voice that only
    /// repeats have comes last.
    pub(super) fn renumber(&mut self) {
        let repeats = self.lines.iter().filter(|line| line.is_repeat);
        let order: Vec<u32> = self
            .visible_lines()
            .chain(repeats)
            .filter_map(|line| line.speaker)
            .collect();
        self.speakers
            .sort_by_cached_key(|speaker| order.iter().position(|&id| id == speaker.id));
        // At the microphone, whoever speaks most is the person whose it is.
        let mut spoken: HashMap<u32, Duration> = HashMap::new();
        for line in self.visible_lines() {
            if let Some(speaker) = line.speaker {
                *spoken.entry(speaker).or_default() += line.to.saturating_sub(line.from);
            }
        }
        let (mut yours, mut theirs): (Vec<_>, Vec<_>) = self
            .speakers
            .iter_mut()
            .filter(|speaker| speaker.origin == Origin::Voice)
            .partition(|speaker| speaker.side == Side::Yours);
        yours.sort_by_key(|speaker| Reverse(spoken.get(&speaker.id).copied()));
        for voices in [&mut yours, &mut theirs] {
            for (speaker, number) in voices.iter_mut().zip(1..) {
                speaker.label = label_on(speaker.side, &Label::Anonymous(number));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::whole::tests::{both, heard, said, side};
    use super::*;
    use crate::system_transcription::HeardLine;

    /// Two-second lines on `side`, each by a numbered voice.
    fn lines(side: Side, lines: &[(u64, u32, &str)]) -> Vec<HeardLine> {
        lines
            .iter()
            .map(|&(at, voice, text)| HeardLine {
                side,
                from: Duration::from_secs(at),
                to: Duration::from_secs(at + 2),
                label: Some(Label::Anonymous(voice)),
                text: text.to_owned(),
                is_timed: true,
                has_audio: true,
                is_live: false,
            })
            .collect()
    }

    fn live(theirs: &[(u64, u32, &str)]) -> Document {
        Document::new(&lines(Side::Theirs, theirs))
    }

    fn live_with_yours(theirs: &[(u64, u32, &str)], yours: &[(u64, u32, &str)]) -> Document {
        let mut heard = lines(Side::Theirs, theirs);
        heard.extend(lines(Side::Yours, yours));
        heard.sort_by_key(|line| line.from);
        Document::new(&heard)
    }

    fn whole(lines: &[(u64, u32, &str)]) -> Heard {
        let mut words = Vec::new();
        let mut speakers = Vec::new();
        for &(at, voice, text) in lines {
            let line = said(at, text);
            speakers.extend(vec![Some(Label::Anonymous(voice)); line.len()]);
            words.extend(line);
        }
        heard(words, speakers, Vec::new())
    }

    fn voice(number: u32) -> Option<Label> {
        Some(Label::Anonymous(number))
    }

    fn names(document: &Document) -> Vec<Option<&str>> {
        document
            .lines
            .iter()
            .map(|line| document.name_of(line))
            .collect()
    }

    #[test]
    fn a_name_follows_the_voice_it_was_given_to() {
        let mut old = live(&[(0, 1, "a"), (10, 2, "b"), (20, 1, "c")]);
        old.rename_speaker(1, "Maya").unwrap();
        let pass = whole(&[
            (0, 7, "one two three four"),
            (10, 8, "one two three four"),
            (20, 7, "one two three four"),
        ]);

        let document = carried(&old, &pass, &[]);

        assert_eq!(
            names(&document),
            [Some("Maya"), Some("Speaker 2"), Some("Maya")]
        );
        assert_eq!(document.speakers.len(), 2);
    }

    #[test]
    fn a_name_on_a_few_words_never_spreads_to_a_whole_voice() {
        let mut old = live(&[(0, 1, "a"), (10, 1, "b"), (20, 1, "c")]);
        for line in &mut old.lines[1..] {
            line.speaker = None;
        }
        old.rename_speaker(1, "Maya").unwrap();
        let pass = whole(&[
            (0, 1, "one two three four"),
            (10, 1, "one two three four"),
            (20, 1, "one two three four"),
        ]);

        let text = carried(&old, &pass, &[]).text();

        assert_eq!(text.matches("Maya").count(), 1, "{text}");
    }

    #[test]
    fn a_second_voice_of_a_named_speaker_does_not_get_the_name() {
        let mut old = live(&[(0, 1, "a"), (10, 1, "b"), (20, 1, "c")]);
        old.rename_speaker(1, "Maya").unwrap();
        let pass = whole(&[
            (0, 1, "one two three four"),
            (10, 1, "one two three four"),
            (20, 2, "one two three four"),
        ]);

        let document = carried(&old, &pass, &[]);

        assert_eq!(
            names(&document),
            [Some("Maya"), Some("Maya"), Some("Speaker 2")]
        );
    }

    #[test]
    fn a_name_no_voice_takes_stays_on_its_lines() {
        let mut old = live(&[(0, 1, "a"), (10, 2, "b"), (20, 2, "c"), (30, 2, "d")]);
        old.rename_speaker(1, "Maya").unwrap();
        old.rename_speaker(2, "Omar").unwrap();
        let pass = whole(&[
            (0, 1, "one two three four"),
            (10, 1, "one two three four"),
            (20, 1, "one two three four"),
            (30, 1, "one two three four"),
        ]);

        let text = carried(&old, &pass, &[]).text();

        assert!(text.starts_with("[00:00:00] Maya: a\n"), "{text}");
        assert_eq!(text.matches("Omar: one").count(), 3, "{text}");
    }

    #[test]
    fn a_line_without_saved_audio_stays_as_the_live_transcript_had_it() {
        let mut old = live(&[(0, 1, "a"), (10, 1, "only heard live")]);
        old.lines[1].has_audio = false;
        old.lines[1].is_live = true;
        let pass = whole(&[(0, 1, "one two three four")]);

        let document = carried(&old, &pass, &[]);

        assert!(
            document
                .text()
                .ends_with("Speaker 1: [no audio] only heard live\n")
        );
    }

    #[test]
    fn a_pass_over_its_own_result_changes_no_word_and_reuses_no_id() {
        let mut old = live(&[(0, 1, "a"), (10, 2, "b")]);
        old.rename_speaker(2, "Omar").unwrap();
        let pass = whole(&[
            (0, 1, "one two three four"),
            (10, 1, "x"),
            (20, 2, "new voice"),
        ]);

        let first = carried(&old, &pass, &[]);
        let second = carried(&first, &pass, &[]);

        assert!(
            first.text().contains("[00:00:10] Omar: b"),
            "{}",
            first.text()
        );
        assert_eq!(first.text(), second.text());
        assert_eq!(first.last_speaker, 3, "a new voice got a new ID");
        assert_eq!(first.lines.iter().map(|line| line.id).min(), Some(2));
        assert!(second.last_line > first.last_line);
    }

    #[test]
    fn a_name_never_goes_to_a_voice_on_the_other_side() {
        let mut old = live_with_yours(&[(0, 1, "a")], &[(0, 1, "b")]);
        old.rename_speaker(1, "Maya").unwrap();
        let words = "one two three four";
        let pass = both(
            side(&[(0, voice(1), words)]),
            side(&[(0, voice(1), "red green blue pink"), (4, voice(2), words)]),
        );

        let new = carried(&old, &pass, &[]);

        let speakers: Vec<_> = new
            .speakers
            .iter()
            .map(|speaker| (speaker.side, speaker.name()))
            .collect();
        assert_eq!(
            speakers,
            [
                (Side::Theirs, "Maya"),
                (Side::Yours, "Your Microphone"),
                (Side::Yours, "Your Microphone 2")
            ]
        );
    }

    #[test]
    fn whoever_speaks_most_at_the_microphone_has_no_number() {
        let pass = both(
            side(&[(0, voice(1), "a")]),
            side(&[
                (4, voice(1), "hi"),
                (8, voice(2), "one two three four five"),
            ]),
        );

        let new = carried(&live(&[(0, 1, "a")]), &pass, &[]);

        assert_eq!(
            new.text(),
            "[00:00:00] Speaker 1: a\n\n\
             [00:00:04] Your Microphone 2: hi\n\n\
             [00:00:08] Your Microphone: one two three four five\n"
        );
    }

    #[test]
    fn a_voice_only_repeats_have_is_numbered_last() {
        let echo = "one two three four five six";
        let pass = both(
            side(&[(0, voice(1), echo)]),
            side(&[(0, voice(1), echo), (8, voice(2), "mine")]),
        );

        let new = carried(&live(&[(0, 1, "a")]), &pass, &[]);

        assert_eq!(
            new.text(),
            "[00:00:00] Speaker 1: one two three four five six\n\n[00:00:08] Your Microphone: mine\n"
        );
        assert_eq!(new.lines.iter().filter(|line| line.is_repeat).count(), 1);
    }

    #[test]
    fn a_side_without_a_decoded_word_stays_as_it_was() {
        let old = live_with_yours(&[(0, 1, "a")], &[(0, 1, "mine")]);
        let words = side(&[(0, voice(1), "better")]);

        let new = carried(&old, &both(words, side(&[])), &[]);

        assert_eq!(
            new.text(),
            "[00:00:00] Speaker 1: better\n\n[00:00:00] Your Microphone: mine\n"
        );
    }

    #[test]
    fn no_pass_loses_a_name() {
        let mut state = 11_u32;
        let mut next = move |most: u32| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) % most
        };
        for round in 0..300 {
            let count = 1 + next(8);
            let spoken: Vec<_> = (0..count)
                .map(|index| (u64::from(index) * 5, 1 + next(3), "live"))
                .collect();
            let mut old = live(&spoken);
            for id in 1..=old.last_speaker {
                if next(2) == 0 {
                    old.rename_speaker(id, &format!("name{id}")).unwrap();
                }
            }
            let pass: Vec<_> = (0..count)
                .map(|index| (u64::from(index) * 5, 1 + next(4), "one two three four"))
                .collect();

            let new = carried(&old, &whole(&pass), &[]);

            for name in old
                .speakers
                .iter()
                .filter_map(|speaker| speaker.given_name.as_deref())
            {
                assert!(
                    names(&new).contains(&Some(name)),
                    "round {round}: {name} is gone"
                );
            }
            assert!(
                new.lines
                    .iter()
                    .all(|line| line.speaker.is_none() || new.name_of(line).is_some()),
                "round {round}: a line names nobody"
            );
        }
    }
}
