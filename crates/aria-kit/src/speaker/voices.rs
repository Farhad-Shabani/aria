//! Who spoke when, read from the audio rather than from the transcript.
//!
//! Per-segment labels depend on transcription boundaries, which can contain
//! too little speech or several voices. A voice track instead analyzes audio
//! independently and assigns labels by each paragraph's audio span.

mod clustering;
mod grid;
mod pyannote;
#[cfg(test)]
mod testing;
mod timeline;

use std::ops::Range;

use super::Label;

pub use pyannote::{Chunk, Grouping, PyannoteVoices, Standing, Voiceprint};

/// A running account of who is speaking in a recording.
///
/// Only the question the transcript asks. How a track hears the audio is its
/// own business, and it hears it on its own thread.
pub trait Voices {
    /// Who owns each span, as far as the track has heard.
    fn attribute(&self, spans: &[Range<u64>]) -> Vec<Attribution>;
}

/// A track's answer for one span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attribution {
    /// A voice the track names holds most of the span.
    Named(Label),
    /// Asking again later may name it: the voice holding most of the span is
    /// not named yet, or audio still to come may show who spoke.
    Pending,
    /// The track will never name anyone here, such as over audio nobody
    /// could embed.
    Unnamed,
}

impl Attribution {
    pub fn into_label(self) -> Option<Label> {
        match self {
            Self::Named(label) => Some(label),
            Self::Pending | Self::Unnamed => None,
        }
    }
}

/// Asks a track who owned each paragraph, skipping the ones nobody timed.
///
/// A paragraph without a span has no audio to point at. Passing some other
/// span in its place would still get a confident answer, about somebody
/// else's audio, so it is left `None` for the settling pass to fill from a
/// neighbour.
pub fn attribute_spans(voices: &impl Voices, spans: &[Option<Range<u64>>]) -> Vec<Attribution> {
    let timed: Vec<Range<u64>> = spans.iter().flatten().cloned().collect();
    let mut answers = voices.attribute(&timed).into_iter();
    spans
        .iter()
        .map(|span| match span {
            Some(_) => answers.next().unwrap_or(Attribution::Unnamed),
            None => Attribution::Unnamed,
        })
        .collect()
}

/// One stretch of the recording, and whose voice was in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spoken {
    pub span: Range<u64>,
    pub speaker: Label,
}

/// What an observation changed about audio the track already heard.
///
/// A voice opening changes nothing yet: it names no audio until it is heard
/// often enough. Crossing that bar names audio from its first voiceprint on,
/// which a reader saw under another name. Two voices turning out to be one
/// renames everything the loser owned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Revision {
    pub merges: Vec<Merged>,
    /// Voices this chunk made heard often enough to name audio.
    pub named: Vec<Label>,
}

impl Revision {
    pub fn revised(&self) -> bool {
        !self.merges.is_empty() || !self.named.is_empty()
    }
}

/// A voice that turned out to be one already heard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub from: Label,
    pub into: Label,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Names each span after where it starts, and records what it was asked.
    struct Positional(std::cell::RefCell<Vec<Range<u64>>>);

    impl Voices for Positional {
        fn attribute(&self, spans: &[Range<u64>]) -> Vec<Attribution> {
            self.0.borrow_mut().extend_from_slice(spans);
            spans
                .iter()
                .map(|span| Attribution::Named(Label::Anonymous(span.start as u32)))
                .collect()
        }
    }

    #[test]
    fn a_paragraph_with_no_span_is_never_asked_about() {
        let voices = Positional(Vec::new().into());
        let named = attribute_spans(&voices, &[Some(10..20), None, Some(30..40)]);

        assert_eq!(
            voices.0.borrow().as_slice(),
            [10..20, 30..40],
            "the track hears only the spans somebody measured"
        );
        assert_eq!(
            named,
            [
                Attribution::Named(Label::Anonymous(10)),
                Attribution::Unnamed,
                Attribution::Named(Label::Anonymous(30))
            ],
            "and its answers land back on the paragraphs they were about"
        );
    }

    #[test]
    fn a_track_that_answers_short_leaves_the_rest_unnamed() {
        struct Silent;
        impl Voices for Silent {
            fn attribute(&self, _spans: &[Range<u64>]) -> Vec<Attribution> {
                Vec::new()
            }
        }
        assert_eq!(
            attribute_spans(&Silent, &[Some(0..10), None]),
            [Attribution::Unnamed, Attribution::Unnamed]
        );
    }
}
