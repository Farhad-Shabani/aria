//! Long recordings exercise buffer trimming during streaming.

use std::path::Path;
use std::time::Duration;

use aria_kit::audio::{Clip, canonical_samples, read_wav, write_wav};
use aria_kit::primitives::cancel::CancelToken;

use super::pins;
use super::{BuildError, Corpus, Line, Staging, check_cancel, io_error};
use crate::librispeech::Speaker;

const RECORDINGS: usize = 12;
const SHORTEST: Duration = Duration::from_secs(90);
const LONGEST: Duration = Duration::from_secs(115);
/// A manual press must span gaps longer than the automatic stop threshold.
const LONG_GAP: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy)]
pub(super) enum Spacing {
    Normal,
    Long,
}

impl Spacing {
    fn gap(self) -> usize {
        match self {
            Self::Normal => 0,
            Self::Long => samples(LONG_GAP),
        }
    }
}

pub(super) fn build(
    list: &str,
    speakers: &[Speaker],
    spacing: Spacing,
    folder: &Path,
    mut decode: impl FnMut(&str, &Path) -> Result<(), BuildError>,
    cancel: &CancelToken,
) -> Result<Corpus, BuildError> {
    let mut pins = pins::List::parse(list)?;
    let staging = Staging::create(folder)?;
    let scratch = tempfile::tempdir_in(staging.dir.path()).map_err(io_error(staging.dir.path()))?;
    let mut read = |id: &str| -> Result<Vec<f32>, BuildError> {
        check_cancel(cancel)?;
        let wav = scratch.path().join(format!("{id}.wav"));
        decode(id, &wav)?;
        Ok(read_wav(&wav)?.into_canonical()?.into_samples())
    };
    let mut speakers: Vec<&Speaker> = speakers.iter().collect();
    speakers.sort_by_key(|speaker| speaker.id.to_string());
    let mut lines = Vec::new();
    for speaker in speakers {
        if lines.len() == RECORDINGS {
            break;
        }
        let Some(chapter) = speaker
            .chapters
            .iter()
            .min_by_key(|chapter| chapter.id.to_string())
        else {
            continue;
        };
        let Some(joined) = join(&chapter.utterances, spacing.gap(), &mut read)? else {
            continue;
        };
        let id = format!("{}-{}", speaker.id, chapter.id);
        let audio = staging.audio(&id);
        let clip = Clip::canonical(joined.samples);
        pins.ensure(&id, &joined.spoken, &audio.staged, |wav| {
            Ok(write_wav(wav, &clip)?)
        })?;
        lines.push(Line::new(audio.path, &joined.spoken));
    }
    pins.finish()?;
    drop(scratch);
    staging.finish(&lines, cancel)
}

pub(super) fn write_chapter(
    speakers: &[Speaker],
    id: &str,
    spacing: Spacing,
    wav: &Path,
    mut decode: impl FnMut(&str, &Path) -> Result<(), BuildError>,
    cancel: &CancelToken,
) -> Result<(), BuildError> {
    let parent = wav.parent().unwrap_or_else(|| Path::new("."));
    let scratch = tempfile::tempdir_in(parent).map_err(io_error(parent))?;
    let mut read = |utterance: &str| -> Result<Vec<f32>, BuildError> {
        check_cancel(cancel)?;
        let temp = scratch.path().join(format!("{utterance}.wav"));
        decode(utterance, &temp)?;
        Ok(read_wav(&temp)?.into_canonical()?.into_samples())
    };
    let chapter = speakers
        .iter()
        .flat_map(|speaker| {
            speaker
                .chapters
                .iter()
                .map(move |chapter| (format!("{}-{}", speaker.id, chapter.id), chapter))
        })
        .find(|(chapter_id, _)| chapter_id == id)
        .map(|(_, chapter)| chapter)
        .ok_or_else(|| BuildError::Unpinned { id: id.to_owned() })?;
    let joined = join(&chapter.utterances, spacing.gap(), &mut read)?
        .ok_or_else(|| BuildError::Unpinned { id: id.to_owned() })?;
    write_wav(wav, &Clip::canonical(joined.samples))?;
    Ok(())
}

struct Joined {
    samples: Vec<f32>,
    spoken: String,
}

fn join(
    utterances: &[(String, String)],
    gap: usize,
    mut read: impl FnMut(&str) -> Result<Vec<f32>, BuildError>,
) -> Result<Option<Joined>, BuildError> {
    let mut joined = Joined {
        samples: Vec::new(),
        spoken: String::new(),
    };
    for (id, spoken) in utterances {
        let speech = read(id)?;
        let gap = if joined.samples.is_empty() { 0 } else { gap };
        let length = joined.samples.len() + gap + speech.len();
        if length > samples(LONGEST) {
            return Ok(None);
        }
        joined.samples.resize(joined.samples.len() + gap, 0.0);
        joined.samples.extend(speech);
        if !joined.spoken.is_empty() {
            joined.spoken.push(' ');
        }
        joined.spoken.push_str(spoken);
        if length >= samples(SHORTEST) {
            return Ok(Some(joined));
        }
    }
    Ok(None)
}

fn samples(duration: Duration) -> usize {
    canonical_samples(duration) as usize
}
