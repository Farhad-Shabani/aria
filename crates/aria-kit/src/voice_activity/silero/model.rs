//! The Silero model's ONNX contract: the tensors it takes and gives back, what
//! carries from one frame to the next, and what makes its answer usable. Only
//! this file names `ort`.

use ort::session::builder::GraphOptimizationLevel;
use ort::session::{Session, SessionOutputs};
use ort::value::TensorRef;

use crate::backend::onnx::session_builder;
use crate::voice_activity::VoiceActivityError;

pub(super) const FRAME_SAMPLES: usize = 512;
/// The last samples of the previous frame, which the model reads before each
/// frame. Without them the model still answers, but wrongly.
const CONTEXT_SAMPLES: usize = 64;
const INPUT_SAMPLES: usize = CONTEXT_SAMPLES + FRAME_SAMPLES;
/// The model's recurrent state: two layers of 128.
const STATE_SHAPE: [usize; 3] = [2, 1, 128];
const STATE_VALUES: usize = STATE_SHAPE[0] * STATE_SHAPE[1] * STATE_SHAPE[2];

/// Upstream's `src/silero_vad/data/silero_vad.onnx`, from the release
/// `THIRD-PARTY-NOTICES.md` names.
const BUNDLED: &[u8] = include_bytes!("silero_vad.onnx");

const INPUT: &str = "input";
const STATE: &str = "state";
const SAMPLE_RATE: &str = "sr";
const PROBABILITY: &str = "output";
const NEXT_STATE: &str = "stateN";

const SCALAR: [usize; 0] = [];
const SAMPLE_RATE_HZ: [i64; 1] = [16_000];

pub(super) struct Model {
    session: Session,
}

impl Model {
    pub(super) fn load() -> Result<Self, VoiceActivityError> {
        // The golden scores in `tests/fixtures` were recorded at Level3, which
        // isn't ORT's default.
        let session = session_builder()
            .and_then(|builder| {
                builder
                    .with_optimization_level(GraphOptimizationLevel::Level3)
                    .map_err(ort::Error::from)
            })
            .and_then(|mut builder| builder.commit_from_memory(BUNDLED))
            .map_err(|source| VoiceActivityError::LoadModel(source.into()))?;
        Ok(Self { session })
    }

    /// Scores the frame in `carry` without changing it. Only an [`Output`]
    /// moves the carry on, through [`Carry::advance`].
    pub(super) fn run(&mut self, carry: &Carry) -> Result<Output, VoiceActivityError> {
        let mut outputs = self
            .session
            .run(ort::inputs![
                INPUT => TensorRef::from_array_view(([1, INPUT_SAMPLES], &carry.input[..])).map_err(inference)?,
                STATE => TensorRef::from_array_view((STATE_SHAPE, &carry.state[..])).map_err(inference)?,
                SAMPLE_RATE => TensorRef::from_array_view((SCALAR, &SAMPLE_RATE_HZ[..])).map_err(inference)?,
            ])
            .map_err(inference)?;
        let [probability] = tensor(&mut outputs, PROBABILITY, &[1, 1])?;
        let state = tensor(&mut outputs, NEXT_STATE, &STATE_SHAPE.map(|dim| dim as i64))?;
        Output::new(probability, state)
    }
}

/// What the model keeps between frames: the end of the last frame, and its
/// recurrent state.
pub(super) struct Carry {
    /// The model's `input` tensor: the context, then the frame.
    input: [f32; INPUT_SAMPLES],
    state: [f32; STATE_VALUES],
}

impl Carry {
    pub(super) fn new() -> Self {
        Self {
            input: [0.0; INPUT_SAMPLES],
            state: [0.0; STATE_VALUES],
        }
    }

    pub(super) fn frame_mut(&mut self) -> &mut [f32] {
        &mut self.input[CONTEXT_SAMPLES..]
    }

    /// The last samples of the frame just scored become the next frame's
    /// context.
    pub(super) fn advance(&mut self, output: &Output) {
        self.state = output.state;
        self.input.copy_within(FRAME_SAMPLES.., 0);
    }

    pub(super) fn reset(&mut self) {
        *self = Self::new();
    }
}

/// One frame's checked answer. Only [`Output::new`] makes one, so the carry
/// never advances on an answer that failed a check.
pub(super) struct Output {
    probability: f32,
    state: [f32; STATE_VALUES],
}

impl Output {
    fn new(probability: f32, state: [f32; STATE_VALUES]) -> Result<Self, VoiceActivityError> {
        if !(0.0..=1.0).contains(&probability) {
            return Err(VoiceActivityError::InvalidProbability(probability));
        }
        Ok(Self { probability, state })
    }

    pub(super) fn probability(&self) -> f32 {
        self.probability
    }
}

fn tensor<const N: usize>(
    outputs: &mut SessionOutputs<'_>,
    name: &str,
    shape: &[i64],
) -> Result<[f32; N], VoiceActivityError> {
    let value = outputs
        .remove(name)
        .ok_or_else(|| unusable(format!("the model returned no {name} output")))?;
    let (actual, values) = value.try_extract_tensor::<f32>().map_err(inference)?;
    match <[f32; N]>::try_from(values) {
        Ok(values) if actual[..] == *shape => Ok(values),
        _ => Err(unusable(format!(
            "the model returned {name} shaped {actual}, expected {shape:?}"
        ))),
    }
}

fn inference(error: ort::Error) -> VoiceActivityError {
    VoiceActivityError::Inference(error.into())
}

fn unusable(detail: String) -> VoiceActivityError {
    VoiceActivityError::Inference(detail.into())
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::audio::f32_from_pcm16;

    const SPEECH_WAV: &[u8] = include_bytes!("../../../tests/fixtures/speech.wav");

    fn speech() -> Vec<f32> {
        hound::WavReader::new(SPEECH_WAV)
            .expect("the fixture is a WAV")
            .into_samples::<i16>()
            .map(|sample| f32_from_pcm16(sample.expect("the fixture is 16-bit PCM")))
            .collect()
    }

    /// Scores the speech fixture frame by frame, letting `forget` clear part
    /// of the carry before each frame. These tests compare such runs with
    /// each other, not with the golden files, so they hold on any target.
    fn score_forgetting(forget: impl Fn(&mut Carry)) -> Vec<f32> {
        let mut model = Model::load().expect("the bundled model loads");
        let mut carry = Carry::new();
        speech()
            .chunks(FRAME_SAMPLES)
            .map(|samples| {
                forget(&mut carry);
                let frame = carry.frame_mut();
                frame[..samples.len()].copy_from_slice(samples);
                frame[samples.len()..].fill(0.0);
                let output = model.run(&carry).expect("the frame scores");
                carry.advance(&output);
                output.probability()
            })
            .collect()
    }

    #[test]
    fn an_output_takes_a_probability_from_zero_to_one() {
        for probability in [0.0, 0.5, 1.0] {
            assert!(Output::new(probability, [0.0; STATE_VALUES]).is_ok());
        }
    }

    #[test]
    fn an_output_rejects_a_probability_outside_zero_to_one() {
        for probability in [f32::NAN, f32::INFINITY, -0.01, 1.01] {
            assert!(matches!(
                Output::new(probability, [0.0; STATE_VALUES]),
                Err(VoiceActivityError::InvalidProbability(_))
            ));
        }
    }

    #[test]
    fn the_bundled_model_is_silero_v6_2() {
        assert_eq!(
            Sha256::digest(BUNDLED)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            "1a153a22f4509e292a94e67d6f9b85e8deb25b4988682b7e174c65279d8788e3"
        );
    }

    #[test]
    fn advancing_takes_the_output_state_and_the_frame_end_as_context() {
        let mut carry = Carry::new();
        for (index, sample) in carry.frame_mut().iter_mut().enumerate() {
            *sample = index as f32;
        }
        let output = Output::new(0.5, [0.25; STATE_VALUES]).expect("0.5 is a probability");
        carry.advance(&output);
        assert_eq!(carry.state, [0.25; STATE_VALUES]);
        let expected: Vec<f32> = (448..512).map(|index| index as f32).collect();
        assert_eq!(carry.input[..CONTEXT_SAMPLES], expected[..]);
    }

    #[test]
    fn scores_depend_on_the_context_carried_from_the_last_frame() {
        let forgotten = score_forgetting(|carry| carry.input[..CONTEXT_SAMPLES].fill(0.0));
        assert_ne!(forgotten, score_forgetting(|_| {}));
    }

    #[test]
    fn scores_depend_on_the_state_carried_from_the_last_frame() {
        let forgotten = score_forgetting(|carry| carry.state.fill(0.0));
        assert_ne!(forgotten, score_forgetting(|_| {}));
    }
}
