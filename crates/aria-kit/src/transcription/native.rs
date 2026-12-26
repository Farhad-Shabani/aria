//! Streaming through an engine whose encoder streams on its own: audio in
//! by the chunk, final words out. Nothing is revised, so there is no second
//! decode to wait for.

use std::collections::VecDeque;

use crate::audio::{RecordingReader, canonical_duration};
use crate::cancel::CancelToken;
use crate::primitives::error_chain;

use super::{
    ChunkStep, ChunkStream, Emitted, Ordinals, Transcript, TranscriptSegment, TranscriptUpdate,
    TranscriptionError, check_cancelled,
};

/// Silence fed once the audio has ended, in chunks. The model holds a word
/// back until it has heard its right context, and one chunk covers that:
/// on the corpus a second one changes nothing.
const FLUSH_CHUNKS: usize = 1;

/// Drives a [`ChunkStream`] over a recording, one chunk per step.
pub struct NativeState {
    stream: Box<dyn ChunkStream>,
    /// Stream position the decoder's first chunk starts at.
    read_from: u64,
    /// Stream position handed to the decoder so far.
    fed: u64,
    /// A chunk's last word, kept until the next chunk shows whether it
    /// opens with the rest of it.
    held: Option<Word>,
    pending: VecDeque<Pending>,
    transcript: Vec<String>,
    finished: bool,
}

struct Word {
    text: String,
    window: std::ops::Range<u64>,
    timed: bool,
}

struct Pending {
    segment: TranscriptSegment,
    retained_from: u64,
}

impl NativeState {
    pub(super) fn new(stream: Box<dyn ChunkStream>) -> Self {
        Self {
            stream,
            read_from: 0,
            fed: 0,
            held: None,
            pending: VecDeque::new(),
            transcript: Vec::new(),
            finished: false,
        }
    }

    /// Starts the stream at `at` rather than at the recording's start. Only
    /// a state that has fed nothing is asked to.
    pub(super) fn skip_before(&mut self, at: u64) {
        self.read_from = at;
        self.fed = at;
    }

    pub(super) fn decoded_to(&self) -> u64 {
        self.fed
    }

    pub(super) fn has_pending_words(&self) -> bool {
        self.held.is_some() || !self.pending.is_empty()
    }

    pub(super) fn retained_from(&self) -> u64 {
        let last_chunk = self.fed.saturating_sub(self.chunk()).max(self.read_from);
        self.pending
            .iter()
            .map(|pending| pending.retained_from)
            .chain(self.held.iter().map(|held| held.window.start))
            .fold(last_chunk, u64::min)
    }

    fn chunk(&self) -> u64 {
        self.stream.chunk_samples() as u64
    }

    /// With `previews`, a chunk that completes no words can return an empty preview.
    pub(super) fn next_finalized_with(
        &mut self,
        recording: &mut RecordingReader,
        ordinals: &mut Ordinals,
        cancel: &CancelToken,
        previews: bool,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        if !self.pending.is_empty() {
            check_cancelled(cancel)?;
            return Ok(Some(ChunkStep {
                update: self
                    .pending
                    .pop_front()
                    .map(|p| TranscriptUpdate::Finalized(p.segment)),
                transcript: None,
            }));
        }
        if self.finished {
            return Ok(None);
        }
        let chunk = self.chunk();
        loop {
            check_cancelled(cancel)?;
            let whole_chunk = recording
                .fill_through(self.fed + chunk)
                .map_err(TranscriptionError::Capture)?;
            check_cancelled(cancel)?;
            if !whole_chunk {
                return self.finish(recording, ordinals, cancel);
            }
            let at = self.fed;
            let emitted = self.stream.feed(recording.span(at..at + chunk))?;
            check_cancelled(cancel)?;
            self.fed = at + chunk;
            tracing::debug!(
                fed_ms = canonical_duration(self.fed).as_millis(),
                words = emitted.words.as_str().split_whitespace().count(),
                "native decode step"
            );
            let words = self.absorb(&emitted, at, chunk);
            if let Some(segment) = self.finalize(&words, ordinals) {
                return Ok(Some(ChunkStep {
                    update: Some(TranscriptUpdate::Finalized(segment)),
                    transcript: None,
                }));
            }
            if previews {
                let text = self
                    .held
                    .as_ref()
                    .map_or_else(String::new, |held| held.text.clone());
                let source_window = self.held.as_ref().map(|held| {
                    if held.timed {
                        held.window.clone()
                    } else {
                        // An untimed word may come from any earlier chunk.
                        self.read_from..held.window.end
                    }
                });
                return Ok(Some(ChunkStep {
                    update: Some(TranscriptUpdate::Provisional {
                        text,
                        source_window,
                    }),
                    transcript: None,
                }));
            }
        }
    }

    fn finalize(&mut self, words: &[Word], ordinals: &mut Ordinals) -> Option<TranscriptSegment> {
        // One segment has either a timing per word or one source window.
        // A later emission must not widen the window of an earlier held word.
        let groups = words.chunk_by(|left, right| {
            left.timed == right.timed && (left.timed || left.window.end == right.window.end)
        });
        let mut first = None;
        for group in groups {
            let mut segment = segment(group, self.read_from)?;
            ordinals.number(&mut segment);
            self.transcript.push(segment.as_str().to_owned());
            if first.is_none() {
                first = Some(segment);
            } else {
                // The decoder retains chunks, not the entire possible source
                // of an untimed word on an indefinitely running stream.
                self.pending.push_back(Pending {
                    segment,
                    retained_from: group.iter().map(|word| word.window.start).min()?,
                });
            }
        }
        first
    }

    /// Takes in what a chunk let go of and returns the words now complete,
    /// pinned to the audio they came from. The chunk's last word stays
    /// held: the next chunk may open with the rest of it.
    fn absorb(&mut self, emitted: &Emitted, at: u64, chunk: u64) -> Vec<Word> {
        let heard = &emitted.words;
        let mut windows = chunk_windows(heard, at, chunk).map(Vec::into_iter);
        let mut words: Vec<Word> = heard
            .as_str()
            .split_whitespace()
            .map(|text| match windows.as_mut().and_then(Iterator::next) {
                Some(window) => Word {
                    text: text.to_owned(),
                    window,
                    timed: true,
                },
                None => Word {
                    text: text.to_owned(),
                    window: at..at + chunk,
                    timed: false,
                },
            })
            .collect();
        if words.is_empty() {
            return Vec::new();
        }

        let mut complete = Vec::new();
        if let Some(held) = self.held.take() {
            if emitted.joins_previous {
                let first = &mut words[0];
                if first.text.chars().all(super::sentence_punctuation)
                    && held
                        .text
                        .chars()
                        .any(|character| !super::sentence_punctuation(character))
                {
                    first.window.end = held.window.end;
                }
                first.text.insert_str(0, &held.text);
                first.window.start = held.window.start;
                first.timed &= held.timed;
            } else {
                complete.push(held);
            }
        }
        self.held = words.pop();
        complete.extend(words);
        complete
    }

    fn finish(
        &mut self,
        recording: &RecordingReader,
        ordinals: &mut Ordinals,
        cancel: &CancelToken,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        self.finished = true;
        let chunk = self.chunk();
        let audio_end = recording.held_to();
        let tail_start = self.fed;
        let mut parts = Vec::new();
        if audio_end > tail_start {
            let mut tail = recording.span(tail_start..audio_end).to_vec();
            // A short chunk is dropped by the model, not decoded.
            tail.resize(chunk as usize, 0.0);
            let emitted = self.stream.feed(&tail)?;
            parts.extend(self.absorb(&emitted, tail_start, chunk));
        }
        self.fed = self.fed.max(audio_end);
        if audio_end > self.read_from {
            let silence = vec![0.0; chunk as usize];
            for _ in 0..FLUSH_CHUNKS {
                check_cancelled(cancel)?;
                let emitted = self.stream.feed(&silence)?;
                check_cancelled(cancel)?;
                parts.extend(self.absorb(&emitted, audio_end, chunk));
            }
        }
        parts.extend(self.held.take());
        let retained = tail_start.saturating_sub(chunk).max(self.read_from)..audio_end;
        for word in &mut parts {
            if word.window.start >= audio_end {
                // A word emitted in synthetic padding has no real timestamp.
                word.window = retained.clone();
                word.timed = false;
            } else {
                word.window.end = word.window.end.min(audio_end);
            }
        }
        let segment = self.finalize(&parts, ordinals);
        let text = std::mem::take(&mut self.transcript).join(" ");
        let transcript = (!text.is_empty())
            .then(|| Transcript::new(text))
            .transpose()?;
        Ok(Some(ChunkStep {
            update: segment.map(TranscriptUpdate::Finalized),
            transcript,
        }))
    }
}

/// Where each word of a chunk sits in the stream. A chunk with any
/// impossible timing counts as untimed: its words still go out.
fn chunk_windows(
    heard: &super::Hypothesis,
    at: u64,
    chunk: u64,
) -> Option<Vec<std::ops::Range<u64>>> {
    if heard.words().is_empty() {
        return None;
    }
    let windows: Result<Vec<_>, TranscriptionError> = heard
        .words()
        .iter()
        .map(|timing| timing.span_in(at..at + chunk))
        .collect();
    windows
        .inspect_err(|error| {
            tracing::debug!(error = %error_chain(error), "chunk timings are impossible; heard untimed");
        })
        .ok()
}

fn segment(words: &[Word], read_from: u64) -> Option<TranscriptSegment> {
    let first = words.first()?;
    if first.timed {
        let timed: Vec<_> = words
            .iter()
            .map(|word| (word.text.clone(), word.window.clone()))
            .collect();
        let mut segment = TranscriptSegment::timed(&timed)?;
        segment.source_window = segment.span();
        return Some(segment);
    }
    let text: Vec<_> = words.iter().map(|word| word.text.clone()).collect();
    let mut segment = TranscriptSegment::spanned(&text, None)?;
    // A native stream may emit untimed words from any earlier chunk.
    segment.source_window = Some(read_from..first.window.end);
    Some(segment)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::audio::testing::{Pace, paced, recorded};
    use crate::transcription::{Hypothesis, TimedWord};

    /// 100 ms, the batch a test recording is fed in.
    const CHUNK: usize = 1_600;

    /// Answers each chunk with the next entry of its script, recording how
    /// long each fed chunk was and releasing the next paced batch. A script
    /// entry opening with `+` continues the previous chunk's last word.
    struct Scripted {
        answers: VecDeque<Emitted>,
        fed: Arc<Mutex<Vec<usize>>>,
        pace: Option<Pace>,
    }

    fn emitted(script: &str) -> Emitted {
        match script.strip_prefix('+') {
            Some(rest) => Emitted {
                words: Hypothesis::new(rest),
                joins_previous: true,
            },
            None => Emitted {
                words: Hypothesis::new(script),
                joins_previous: false,
            },
        }
    }

    impl Scripted {
        fn new(answers: &[&str]) -> (Self, Arc<Mutex<Vec<usize>>>) {
            let fed = Arc::new(Mutex::new(Vec::new()));
            let stream = Self {
                answers: answers.iter().map(|script| emitted(script)).collect(),
                fed: Arc::clone(&fed),
                pace: None,
            };
            (stream, fed)
        }

        fn timed(answers: Vec<Hypothesis>) -> Self {
            Self {
                answers: answers
                    .into_iter()
                    .map(|words| Emitted {
                        words,
                        joins_previous: false,
                    })
                    .collect(),
                fed: Arc::new(Mutex::new(Vec::new())),
                pace: None,
            }
        }
    }

    impl ChunkStream for Scripted {
        fn chunk_samples(&self) -> usize {
            CHUNK
        }

        fn feed(&mut self, chunk: &[f32]) -> Result<Emitted, TranscriptionError> {
            self.fed.lock().expect("no poison").push(chunk.len());
            if let Some(pace) = &self.pace {
                pace.advance();
            }
            Ok(self.answers.pop_front().unwrap_or_else(|| emitted("")))
        }
    }

    fn state(stream: Scripted) -> NativeState {
        NativeState::new(Box::new(stream))
    }

    fn segments(state: &mut NativeState, recording: &mut RecordingReader) -> Vec<String> {
        let cancel = CancelToken::never();
        let mut texts = Vec::new();
        while let Some(step) = state
            .next_finalized_with(recording, &mut Ordinals::default(), &cancel, false)
            .expect("the step succeeds")
        {
            if let Some(TranscriptUpdate::Finalized(segment)) = step.update {
                texts.push(segment.as_str().to_owned());
            }
        }
        texts
    }

    #[test]
    fn a_chunks_last_word_waits_for_the_next_chunk() {
        let mut recording = recorded(&vec![0_i16; 3 * CHUNK]);
        let (stream, _) = Scripted::new(&["one two", "three", "four five"]);
        let mut state = state(stream);

        assert_eq!(
            segments(&mut state, &mut recording),
            ["one", "two", "three", "four", "five"]
        );
    }

    #[test]
    fn a_word_split_across_chunks_is_joined() {
        let mut recording = recorded(&vec![0_i16; 3 * CHUNK]);
        let (stream, _) = Scripted::new(&["thrown into pris", "+on for this", "+ness"]);
        let mut state = state(stream);

        assert_eq!(
            segments(&mut state, &mut recording),
            ["thrown into", "prison for", "thisness"]
        );
    }

    #[test]
    fn a_held_untimed_word_does_not_erase_the_timings_that_follow() {
        let mut recording = recorded(&vec![0_i16; 2 * CHUNK]);
        let mut state = state(Scripted::timed(vec![
            Hypothesis::new("twenty"),
            Hypothesis::with_words(
                "one more thing",
                vec![
                    TimedWord {
                        start: 0.0,
                        end: 0.0,
                    },
                    TimedWord {
                        start: 0.02,
                        end: 0.04,
                    },
                    TimedWord {
                        start: 0.05,
                        end: 0.09,
                    },
                ],
            ),
        ]));
        assert_eq!(
            segments(&mut state, &mut recording),
            ["twenty", "one more", "thing"]
        );
    }

    #[test]
    fn a_flush_keeps_the_held_words_emission_bound() {
        let mut recording = recorded(&vec![0_i16; 2 * CHUNK]);
        let (stream, _) = Scripted::new(&["twenty", "", "one more"]);
        let mut state = state(stream);
        let mut ordinals = Ordinals::default();
        let step = state
            .next_finalized_with(&mut recording, &mut ordinals, &CancelToken::never(), false)
            .unwrap()
            .unwrap();
        assert_eq!(step.transcript.unwrap().as_str(), "twenty one more");
        let Some(TranscriptUpdate::Finalized(first)) = step.update else {
            panic!("expected a finalized word");
        };
        assert_eq!(first.as_str(), "twenty");
        assert_eq!(first.source_window(), Some(0..CHUNK as u64));
        assert!(first.word_spans().is_none());
        assert_eq!(segments(&mut state, &mut recording), ["one more"]);
    }

    #[test]
    fn queued_flush_words_keep_the_last_real_chunk_until_the_queue_drains() {
        let mut recording = recorded(&vec![0_i16; 2 * CHUNK + CHUNK / 2]);
        let point = |text| {
            Hypothesis::with_words(
                text,
                vec![TimedWord {
                    start: 0.0,
                    end: 0.01,
                }],
            )
        };
        let mut state = state(Scripted::timed(vec![
            Hypothesis::new(""),
            point("earlier"),
            point("later"),
            point("still"),
        ]));
        let step = state
            .next_finalized_with(
                &mut recording,
                &mut Ordinals::default(),
                &CancelToken::never(),
                false,
            )
            .unwrap()
            .unwrap();
        let Some(TranscriptUpdate::Finalized(segment)) = step.update else {
            panic!("a timed segment");
        };
        assert_eq!(segment.as_str(), "earlier later");
        assert_eq!(
            segment.word_spans(),
            Some(&[1_600..1_760, 3_200..3_360][..])
        );
        assert_eq!(step.transcript.unwrap().as_str(), "earlier later still");
        assert!(state.has_pending_words());
        assert_eq!(state.retained_from(), CHUNK as u64);
        recording.release_before(state.retained_from());
        assert_eq!(segments(&mut state, &mut recording), ["still"]);
        assert!(!state.has_pending_words());
        assert_eq!(state.retained_from(), (CHUNK + CHUNK / 2) as u64);
    }

    #[test]
    fn a_silent_chunk_waits_for_the_next() {
        let (mut recording, pace) = paced(vec![
            vec![0_i16; CHUNK],
            vec![0_i16; CHUNK],
            vec![0_i16; CHUNK],
        ]);
        let (mut stream, _) = Scripted::new(&["", "late one", ""]);
        stream.pace = Some(pace);
        let mut state = state(stream);

        let first = state
            .next_finalized_with(
                &mut recording,
                &mut Ordinals::default(),
                &CancelToken::never(),
                false,
            )
            .expect("the step succeeds")
            .expect("a segment arrives");

        let Some(TranscriptUpdate::Finalized(segment)) = first.update else {
            panic!("a segment");
        };
        assert_eq!(segment.as_str(), "late");
        assert_eq!(state.fed, 2 * CHUNK as u64);
    }

    #[test]
    fn the_last_partial_chunk_is_padded_and_flushed() {
        let mut recording = recorded(&vec![0_i16; CHUNK + CHUNK / 2]);
        let (stream, fed) = Scripted::new(&["one", "two", "three"]);
        let mut state = state(stream);

        let texts = segments(&mut state, &mut recording);

        assert_eq!(texts, ["one", "two three"]);
        assert_eq!(*fed.lock().expect("no poison"), [CHUNK; 3]);
    }

    #[test]
    fn a_chunk_with_impossible_timings_is_heard_untimed() {
        let mut recording = RecordingReader::from_samples(&[0.5; CHUNK]);
        let mut state = state(Scripted::timed(vec![Hypothesis::with_words(
            "hello",
            vec![TimedWord {
                start: f32::NAN,
                end: 0.05,
            }],
        )]));

        let mut finalized = Vec::new();
        while let Some(step) = state
            .next_finalized_with(
                &mut recording,
                &mut Ordinals::default(),
                &CancelToken::never(),
                false,
            )
            .expect("an impossible timing does not fail the chunk")
        {
            if let Some(TranscriptUpdate::Finalized(segment)) = step.update {
                finalized.push(segment);
            }
        }
        let [segment] = finalized.as_slice() else {
            panic!("one segment goes out: {finalized:?}");
        };
        assert_eq!(segment.as_str(), "hello");
        assert!(segment.word_spans().is_none());
    }

    #[test]
    fn frames_become_absolute_stream_spans() {
        let mut recording = recorded(&vec![0_i16; 3 * CHUNK]);
        let timed = Hypothesis::with_words(
            "hello world",
            vec![
                TimedWord {
                    start: 0.01,
                    end: 0.05,
                },
                TimedWord {
                    start: 0.06,
                    end: 0.09,
                },
            ],
        );
        let mut state = state(Scripted::timed(vec![
            Hypothesis::new(""),
            Hypothesis::new(""),
            timed,
        ]));

        let step = state
            .next_finalized_with(
                &mut recording,
                &mut Ordinals::default(),
                &CancelToken::never(),
                false,
            )
            .expect("the step succeeds")
            .expect("a segment arrives");

        let Some(TranscriptUpdate::Finalized(segment)) = step.update else {
            panic!("a segment");
        };
        assert_eq!(segment.as_str(), "hello");
        let at = 2 * CHUNK as u64;
        assert_eq!(segment.span().expect("timed"), at + 160..at + 800);
        assert_eq!(
            segment.word_spans(),
            Some(std::slice::from_ref(&(at + 160..at + 800)))
        );

        let tail = state
            .next_finalized_with(
                &mut recording,
                &mut Ordinals::default(),
                &CancelToken::never(),
                false,
            )
            .unwrap()
            .unwrap();
        let Some(TranscriptUpdate::Finalized(segment)) = tail.update else {
            panic!("the held word finishes");
        };
        assert_eq!(segment.as_str(), "world");
        assert_eq!(
            segment.word_spans(),
            Some(std::slice::from_ref(&(at + 960..at + 1440)))
        );
    }

    #[test]
    fn previews_keep_timed_sources_and_bound_untimed_sources_conservatively() {
        let at = 2 * CHUNK as u64;
        for (hypothesis, expected) in [
            (
                Hypothesis::with_words(
                    "hello",
                    vec![TimedWord {
                        start: 0.01,
                        end: 0.05,
                    }],
                ),
                at + 160..at + 800,
            ),
            (Hypothesis::new("hello"), 0..3 * CHUNK as u64),
        ] {
            let mut recording = recorded(&vec![0_i16; 4 * CHUNK]);
            let mut state = state(Scripted::timed(vec![
                Hypothesis::new(""),
                Hypothesis::new(""),
                hypothesis,
                Hypothesis::new(""),
            ]));
            for index in 0..4 {
                let step = state
                    .next_finalized_with(
                        &mut recording,
                        &mut Ordinals::default(),
                        &CancelToken::never(),
                        true,
                    )
                    .unwrap()
                    .unwrap();
                let Some(TranscriptUpdate::Provisional {
                    text,
                    source_window,
                }) = step.update
                else {
                    panic!("an unfinished word remains provisional");
                };
                if index >= 2 {
                    assert_eq!(text, "hello");
                    assert_eq!(source_window, Some(expected.clone()));
                } else {
                    assert!(text.is_empty());
                }
            }
        }
    }

    #[test]
    fn an_untimed_chunk_can_have_words_from_any_earlier_audio() {
        let mut recording = recorded(&vec![0_i16; 2 * CHUNK]);
        let (stream, _) = Scripted::new(&["", "hello world"]);
        let mut state = state(stream);

        let step = state
            .next_finalized_with(
                &mut recording,
                &mut Ordinals::default(),
                &CancelToken::never(),
                false,
            )
            .expect("the step succeeds")
            .expect("a segment arrives");

        let Some(TranscriptUpdate::Finalized(segment)) = step.update else {
            panic!("a segment");
        };
        assert_eq!(segment.span(), None);
        assert_eq!(segment.source_window(), Some(0..2 * CHUNK as u64));
    }

    #[test]
    fn joined_sentence_punctuation_keeps_the_spoken_end() {
        for (prefix, suffix, end) in [("owner", ".", 1440), ("20", "%", 2240), (".", ".", 2240)] {
            let mut state = state(Scripted::timed(vec![]));
            let first = Emitted {
                words: Hypothesis::with_words(
                    prefix,
                    vec![TimedWord {
                        start: 0.01,
                        end: 0.09,
                    }],
                ),
                joins_previous: false,
            };
            assert!(state.absorb(&first, 0, CHUNK as u64).is_empty());
            let second = Emitted {
                words: Hypothesis::with_words(
                    format!("{suffix} next"),
                    vec![
                        TimedWord {
                            start: 0.0,
                            end: 0.04,
                        },
                        TimedWord {
                            start: 0.05,
                            end: 0.09,
                        },
                    ],
                ),
                joins_previous: true,
            };
            let joined = segment(&state.absorb(&second, CHUNK as u64, CHUNK as u64), 0).unwrap();
            assert_eq!(joined.as_str(), format!("{prefix}{suffix}"));
            assert_eq!(joined.word_spans(), Some(std::slice::from_ref(&(160..end))));
        }
    }

    #[test]
    fn a_word_completed_by_the_flush_keeps_its_real_audio() {
        let mut recording = recorded(&vec![0_i16; CHUNK]);
        let mut stream = Scripted::timed(vec![
            Hypothesis::with_words(
                "some",
                vec![TimedWord {
                    start: 0.01,
                    end: 0.09,
                }],
            ),
            Hypothesis::with_words(
                "thing",
                vec![TimedWord {
                    start: 0.0,
                    end: 0.04,
                }],
            ),
        ]);
        stream.answers[1].joins_previous = true;
        let mut state = state(stream);
        let tail = state
            .next_finalized_with(
                &mut recording,
                &mut Ordinals::default(),
                &CancelToken::never(),
                false,
            )
            .unwrap()
            .unwrap();
        let Some(TranscriptUpdate::Finalized(segment)) = tail.update else {
            panic!("the joined word finishes");
        };
        assert_eq!(segment.as_str(), "something");
        assert_eq!(
            segment.word_spans(),
            Some(std::slice::from_ref(&(160..CHUNK as u64)))
        );
    }

    #[test]
    fn the_flush_segment_never_claims_audio_past_the_recording() {
        let mut recording = recorded(&vec![0_i16; 2 * CHUNK]);
        let (stream, _) = Scripted::new(&["", "", "held back"]);
        let mut state = state(stream);

        let step = state
            .next_finalized_with(
                &mut recording,
                &mut Ordinals::default(),
                &CancelToken::never(),
                false,
            )
            .expect("the step succeeds")
            .expect("the end delivers");

        let Some(TranscriptUpdate::Finalized(segment)) = step.update else {
            panic!("a segment");
        };
        assert_eq!(segment.as_str(), "held back");
        assert_eq!(segment.source_window(), Some(0..2 * CHUNK as u64));
        assert_eq!(segment.span(), None);
        assert!(step.transcript.is_some());
    }

    #[test]
    fn retained_from_keeps_the_last_chunk() {
        let mut recording = recorded(&vec![0_i16; 3 * CHUNK]);
        let (stream, _) = Scripted::new(&["one", "", "two"]);
        let mut state = state(stream);
        let cancel = CancelToken::never();

        assert_eq!(state.retained_from(), 0);
        state
            .next_finalized_with(&mut recording, &mut Ordinals::default(), &cancel, false)
            .expect("the step succeeds");
        // "one" is delivered by chunk three, which holds "two" from position
        // 2·CHUNK; the chunk before it stays as well.
        assert_eq!(state.fed, 3 * CHUNK as u64);
        assert_eq!(state.retained_from(), 2 * CHUNK as u64);
    }

    #[test]
    fn retained_from_keeps_a_held_word_older_than_the_last_chunk() {
        let mut recording = recorded(&vec![0_i16; 2 * CHUNK]);
        let (stream, _) = Scripted::new(&["one", ""]);
        let mut state = state(stream);
        let cancel = CancelToken::never();

        while state.fed < 2 * CHUNK as u64 {
            state
                .next_finalized_with(&mut recording, &mut Ordinals::default(), &cancel, true)
                .expect("the step succeeds");
        }

        assert_eq!(state.retained_from(), 0);
    }

    #[test]
    fn segments_concatenate_into_the_final_transcript() {
        let mut recording = recorded(&vec![0_i16; 2 * CHUNK]);
        let (stream, _) = Scripted::new(&["Hello there,", "friend.", "Bye."]);
        let mut state = state(stream);
        let cancel = CancelToken::never();

        let mut transcript = None;
        while let Some(step) = state
            .next_finalized_with(&mut recording, &mut Ordinals::default(), &cancel, false)
            .expect("the step succeeds")
        {
            transcript = transcript.or(step.transcript);
        }

        assert_eq!(
            transcript.expect("a transcript").as_str(),
            "Hello there, friend. Bye."
        );
    }

    #[test]
    fn a_silent_stream_finishes_without_a_transcript() {
        let mut recording = recorded(&vec![0_i16; CHUNK]);
        let (stream, _) = Scripted::new(&[]);
        let mut state = state(stream);

        let step = state
            .next_finalized_with(
                &mut recording,
                &mut Ordinals::default(),
                &CancelToken::never(),
                false,
            )
            .expect("the step succeeds")
            .expect("the end is a step");

        assert!(step.update.is_none());
        assert!(step.transcript.is_none());
        assert!(
            state
                .next_finalized_with(
                    &mut recording,
                    &mut Ordinals::default(),
                    &CancelToken::never(),
                    false
                )
                .expect("the step succeeds")
                .is_none()
        );
    }

    #[test]
    fn an_empty_recording_is_the_capture_error_and_feeds_nothing() {
        let mut recording = recorded(&[]);
        let (stream, fed) = Scripted::new(&["never"]);
        let mut state = state(stream);

        let outcome = state.next_finalized_with(
            &mut recording,
            &mut Ordinals::default(),
            &CancelToken::never(),
            false,
        );

        assert!(matches!(outcome, Err(TranscriptionError::Capture(_))));
        assert!(fed.lock().expect("no poison").is_empty());
    }

    #[test]
    fn a_cancelled_operation_stops_before_the_next_feed() {
        let mut recording = recorded(&vec![0_i16; 2 * CHUNK]);
        let (stream, fed) = Scripted::new(&["one", "two"]);
        let mut state = state(stream);
        let cancel = CancelToken::new();
        cancel.cancel();

        let outcome =
            state.next_finalized_with(&mut recording, &mut Ordinals::default(), &cancel, false);

        assert!(matches!(outcome, Err(TranscriptionError::Cancelled)));
        assert!(fed.lock().expect("no poison").is_empty());
    }
}
