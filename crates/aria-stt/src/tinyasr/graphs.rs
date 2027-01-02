//! The three ONNX graphs behind a transducer transcript.
//!
//! The encoder reads a window of features once. For each frame it returns, the
//! joiner combines that frame with the decoder's reading of the last tokens
//! written. It scores every token that could come next, blank meaning none, and
//! how many frames to move on. [`Beam`] keeps the likeliest texts.

use std::collections::HashMap;
use std::error::Error;
use std::path::{Path, PathBuf};

use ort::session::{Session, SessionOutputs};
use ort::value::{DynValue, Outlet, TensorElementType, TensorRef, ValueType};

use aria_kit::backend::onnx::session_builder;
use aria_kit::backend::{BackendError, ModelError};
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{TranscriptionError, check_cancelled};

use super::BACKEND;
use super::beam::{Beam, Written};
use super::fbank::{MEL_BINS, fbank};

pub(super) const ENCODER_FILE: &str = "encoder.onnx";
pub(super) const DECODER_FILE: &str = "decoder.onnx";
pub(super) const JOINER_FILE: &str = "joiner.onnx";

const FEATURES: &str = "features";
const TOKENS: &str = "tokens";
const ENCODER_OUT: &str = "encoder_out";
const DECODER_OUT: &str = "decoder_out";
const LOGITS: &str = "logits";
const DURATIONS: &str = "durations";

pub(super) const BLANK: i64 = 0;
/// Fills the decoder's context ahead of the blank that opens every window.
pub(super) const NO_TOKEN: i64 = -1;
/// A token can last zero frames, so without a bound a frame might never end.
const TOKENS_PER_FRAME: usize = 5;
/// Measured on an M4 Max: more threads decode a full buffer no faster.
const THREADS: usize = 2;
/// A window under 100 ms holds no word.
const MIN_SAMPLES: usize = 1_600;

pub(super) struct Graphs {
    encoder: Session,
    decoder: Session,
    joiner: Session,
    /// Tokens the decoder reads back at each step.
    context: usize,
}

impl Graphs {
    pub(super) fn load(directory: &Path, cancel: &CancelToken) -> Result<Self, TranscriptionError> {
        check_cancelled(cancel)?;
        let encoder = open(directory, ENCODER_FILE, &[FEATURES], &[ENCODER_OUT])?;
        check_cancelled(cancel)?;
        let decoder = open(directory, DECODER_FILE, &[TOKENS], &[DECODER_OUT])?;
        check_cancelled(cancel)?;
        let joiner = open(
            directory,
            JOINER_FILE,
            &[ENCODER_OUT, DECODER_OUT],
            &[LOGITS, DURATIONS],
        )?;
        check_cancelled(cancel)?;
        let context = width(decoder.inputs(), TOKENS)
            .filter(|context| *context > 0)
            .ok_or_else(|| {
                malformed(
                    directory.join(DECODER_FILE),
                    "the graph does not fix how many tokens it reads",
                )
            })?;
        let mut widths = [
            width(encoder.outputs(), ENCODER_OUT),
            width(decoder.outputs(), DECODER_OUT),
            width(joiner.inputs(), ENCODER_OUT),
            width(joiner.inputs(), DECODER_OUT),
        ]
        .into_iter()
        .flatten();
        let first = widths.next();
        if widths.any(|width| Some(width) != first) {
            return Err(malformed(
                directory.join(JOINER_FILE),
                "the encoder, decoder and joiner differ in width",
            ));
        }
        Ok(Self {
            encoder,
            decoder,
            joiner,
            context,
        })
    }

    /// How many tokens the joiner scores, where the export fixes it.
    pub(super) fn outputs(&self) -> Option<usize> {
        width(self.joiner.outputs(), LOGITS)
    }

    /// Beam search over one window. `ids` maps a joiner output to the token the
    /// decoder reads. An output that maps to blank writes nothing.
    pub(super) fn recognize(
        &mut self,
        samples: &[f32],
        ids: &[i64],
        cancel: &CancelToken,
    ) -> Result<Vec<Written>, TranscriptionError> {
        if samples.len() < MIN_SAMPLES {
            return Ok(Vec::new());
        }
        let features = fbank(samples);
        check_cancelled(cancel)?;
        let shape = [1, features.len() / MEL_BINS, MEL_BINS];
        let encoded = run(
            &mut self.encoder,
            ort::inputs![FEATURES => view(shape, &features)?],
            ENCODER_OUT,
        )?;
        let (shape, frames) = encoded.try_extract_tensor::<f32>().map_err(inference)?;
        let width = shape
            .last()
            .and_then(|width| usize::try_from(*width).ok())
            .filter(|width| *width > 0)
            .ok_or_else(|| unusable("the encoder returned frames without a width"))?;

        let mut beam = Beam::new(self.context);
        let mut states: HashMap<Box<[i64]>, DynValue> = HashMap::new();
        let (mut frame_rows, mut state_rows) = (Vec::new(), Vec::new());
        for frame in frames.chunks_exact(width) {
            check_cancelled(cancel)?;
            for _ in 0..TOKENS_PER_FRAME {
                frame_rows.clear();
                state_rows.clear();
                for context in beam.contexts() {
                    if !states.contains_key(context) {
                        states.insert(context.into(), self.read_back(context)?);
                    }
                    let (_, state) = states[context]
                        .try_extract_tensor::<f32>()
                        .map_err(inference)?;
                    state_rows.extend_from_slice(state);
                    frame_rows.extend_from_slice(frame);
                }
                let paths = frame_rows.len() / width;
                if paths == 0 {
                    break;
                }
                if state_rows.len() != frame_rows.len() {
                    return Err(unusable("the encoder and decoder differ in width"));
                }
                let mut joined = self
                    .joiner
                    .run(ort::inputs![
                        ENCODER_OUT => view([paths, width], &frame_rows)?,
                        DECODER_OUT => view([paths, width], &state_rows)?,
                    ])
                    .map_err(inference)?;
                let logits = take(&mut joined, LOGITS)?;
                let scores = rows(&logits, paths)?
                    .filter(|scores| scores.len() == paths * ids.len())
                    .ok_or_else(|| unusable("the joiner and tokens.txt list different tokens"))?;
                let durations = take(&mut joined, DURATIONS)?;
                let durations = rows(&durations, paths)?
                    .filter(|durations| durations.len() >= 2 * paths)
                    .ok_or_else(|| unusable("the joiner returned durations of the wrong shape"))?;
                beam.advance(scores, durations, ids)
                    .map_err(|_| unusable("the joiner returned scores that are not numbers"))?;
            }
            beam.next_frame();
        }
        Ok(beam.best())
    }

    fn read_back(&mut self, context: &[i64]) -> Result<DynValue, TranscriptionError> {
        let tokens = view([1, context.len()], context)?;
        run(
            &mut self.decoder,
            ort::inputs![TOKENS => tokens],
            DECODER_OUT,
        )
    }
}

fn open(
    directory: &Path,
    file: &'static str,
    inputs: &[&'static str],
    outputs: &[&'static str],
) -> Result<Session, TranscriptionError> {
    let path = directory.join(file);
    let session = session_builder()
        .and_then(|builder| {
            builder
                .with_intra_threads(THREADS)
                .map_err(ort::Error::from)
        })
        .and_then(|mut builder| builder.commit_from_file(&path))
        .map_err(|source| TranscriptionError::Load {
            backend: BACKEND,
            model: path.display().to_string(),
            source: BackendError::engine(source),
        })?;
    match mismatch((session.inputs(), inputs), (session.outputs(), outputs)) {
        None => Ok(session),
        Some(reason) => Err(malformed(path, reason)),
    }
}

/// Why a graph can't be driven, from what it declares against what it is given
/// and asked for.
fn mismatch(
    (declared, given): (&[Outlet], &[&str]),
    (returned, wanted): (&[Outlet], &[&str]),
) -> Option<String> {
    let missing = |outlets: &[Outlet], names: &[&str]| {
        let mut names = names.iter();
        let name = names.find(|name| !outlets.iter().any(|it| it.name() == **name))?;
        Some(format!("the graph has no {name}"))
    };
    let unfed = || {
        let extra = declared.iter().find(|it| !given.contains(&it.name()))?;
        Some(format!("the graph also needs {}", extra.name()))
    };
    let unreadable = || {
        let other = returned.iter().find(|it| {
            let is_float = matches!(
                it.dtype(),
                ValueType::Tensor {
                    ty: TensorElementType::Float32,
                    ..
                }
            );
            wanted.contains(&it.name()) && !is_float
        })?;
        Some(format!("{} doesn't hold 32-bit floats", other.name()))
    };
    missing(declared, given)
        .or_else(|| missing(returned, wanted))
        .or_else(unfed)
        .or_else(unreadable)
}

/// The scores of a tensor holding `count` rows, or `None` for another shape.
fn rows(value: &DynValue, count: usize) -> Result<Option<&[f32]>, TranscriptionError> {
    let (shape, scores) = value.try_extract_tensor::<f32>().map_err(inference)?;
    let is_table = matches!(**shape, [first, _] if usize::try_from(first) == Ok(count));
    Ok(is_table.then_some(scores))
}

/// The size of a tensor's last axis, where the export fixes it.
fn width(outlets: &[Outlet], name: &str) -> Option<usize> {
    let outlet = outlets.iter().find(|it| it.name() == name)?;
    let ValueType::Tensor { shape, .. } = outlet.dtype() else {
        return None;
    };
    usize::try_from(*shape.last()?).ok()
}

pub(super) fn malformed(
    path: PathBuf,
    reason: impl Into<Box<dyn Error + Send + Sync>>,
) -> TranscriptionError {
    TranscriptionError::Model {
        backend: BACKEND,
        source: ModelError::Malformed {
            path,
            source: reason.into(),
        },
    }
}

fn run<'i, 'v: 'i, const N: usize>(
    session: &mut Session,
    inputs: impl Into<ort::session::SessionInputs<'i, 'v, N>>,
    output: &str,
) -> Result<DynValue, TranscriptionError> {
    take(&mut session.run(inputs).map_err(inference)?, output)
}

fn take(outputs: &mut SessionOutputs<'_>, name: &str) -> Result<DynValue, TranscriptionError> {
    outputs
        .remove(name)
        .ok_or_else(|| unusable("a graph returned no output"))
}

fn view<const N: usize, T>(
    shape: [usize; N],
    values: &[T],
) -> Result<TensorRef<'_, T>, TranscriptionError>
where
    T: ort::value::PrimitiveTensorElementType + std::fmt::Debug + Clone + 'static,
{
    TensorRef::from_array_view((shape, values)).map_err(inference)
}

fn inference(source: ort::Error) -> TranscriptionError {
    TranscriptionError::Inference {
        backend: BACKEND,
        source: BackendError::engine(source),
    }
}

fn unusable(reason: &str) -> TranscriptionError {
    TranscriptionError::Inference {
        backend: BACKEND,
        source: BackendError::Unusable(reason.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use ort::value::{SymbolicDimensions, Tensor};

    use super::*;

    fn outlet(name: &str, ty: TensorElementType) -> Outlet {
        let dtype = ValueType::Tensor {
            ty,
            shape: [1_i64].into(),
            dimension_symbols: SymbolicDimensions::new([String::new()]),
        };
        Outlet::new(name, dtype)
    }

    #[test]
    fn scores_for_each_text_are_not_read_from_a_transposed_table() {
        let scored = |shape: [usize; 2]| {
            let scores = Tensor::from_array((shape, vec![0.0_f32; 6])).unwrap();
            rows(&scores.into_dyn(), 2).unwrap().is_some()
        };

        assert!(scored([2, 3]));
        assert!(!scored([3, 2]));
    }

    #[test]
    fn a_graph_that_would_fail_every_decode_is_refused_at_load() {
        let float = |name: &str| outlet(name, TensorElementType::Float32);
        let checked = |inputs: &[Outlet], outputs: &[Outlet]| {
            mismatch((inputs, &[FEATURES]), (outputs, &[ENCODER_OUT]))
        };

        assert_eq!(checked(&[float(FEATURES)], &[float(ENCODER_OUT)]), None);
        for (inputs, outputs) in [
            (vec![], vec![float(ENCODER_OUT)]),
            (vec![float(FEATURES)], vec![float("other")]),
            (
                vec![float(FEATURES), float("lengths")],
                vec![float(ENCODER_OUT)],
            ),
            (
                vec![float(FEATURES)],
                vec![outlet(ENCODER_OUT, TensorElementType::Float16)],
            ),
        ] {
            assert!(checked(&inputs, &outputs).is_some());
        }
    }
}
