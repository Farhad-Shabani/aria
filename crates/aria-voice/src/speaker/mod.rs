//! Who is speaking, wired to the shipped engines: the diarizer dictation and
//! system transcription share, and the voice track that system transcription runs beside its recognizer. The
//! policy itself lives in `aria_kit::speaker`.

#[cfg(test)]
pub(crate) mod testing;

use std::time::Instant;

use aria_kit::segmentation::Engine as SegmentationEngine;
use aria_kit::speaker::{Engine as SpeakerEngine, SpeakerError};
use aria_kit::voice_activity::SileroVad;
use aria_segmentation::pyannote::{self, Pyannote};

use aria_speaker::wespeaker::{self, WeSpeaker};

use crate::config::SpeakerConfig;
use aria_primitives::error_chain;

pub use aria_kit::speaker::{
    Attribution, Chunk, Diarizer, Enrolled, Enrollment, EnrollmentError, Grouping, Label, Merged,
    Profile, ProfileError, ProfileStore, PyannoteVoices, Replace, Revision, Role, SpeakerName,
    SpeakerNameError, Standing, StoredProfiles, Voiceprint, VoiceprintTracker, Voices,
    attribute_spans, normalized, settle,
};

/// The voice track that system transcription runs: the shipped segmentation net over the shipped
/// embedder.
pub type VoiceTrack = PyannoteVoices<Pyannote, WeSpeaker>;

/// The speaker model. `None` when it is not installed, which is ordinary —
/// it ships with nothing.
pub(crate) fn embedder(config: &SpeakerConfig) -> Option<WeSpeaker> {
    if let Err(error) = check_model(config) {
        tracing::info!(%error, "no speaker model; the transcript stays unlabeled");
        return None;
    }
    let started = Instant::now();
    match WeSpeaker::load_from(model_config(config)) {
        Ok(embedder) => {
            tracing::info!(
                engine = wespeaker::NAME,
                load_ms = started.elapsed().as_millis(),
                "speaker model loaded"
            );
            Some(embedder)
        }
        Err(error) => {
            tracing::warn!(
                error = %error_chain(&error),
                "speaker model unusable; the transcript stays unlabeled"
            );
            None
        }
    }
}

pub(crate) fn check_model(config: &SpeakerConfig) -> Result<(), SpeakerError> {
    WeSpeaker::check_from(&model_config(config)).map(drop)
}

fn model_config(config: &SpeakerConfig) -> wespeaker::Config {
    wespeaker::Config {
        model: config.model.clone(),
    }
}

/// The bundled speech gate, or none when the model will not load: audio then
/// passes ungated rather than the session failing.
pub fn speech_gate() -> Option<SileroVad> {
    SileroVad::load()
        .inspect_err(|error| {
            tracing::warn!(
                error = %error_chain(error),
                "no voice-activity model; audio is not speech-gated"
            );
        })
        .ok()
}

/// The models dictation tracks voices with: the diarizer, then the
/// segmenter. A segmenter only serves a diarizer, so it loads only beside
/// one.
pub fn tracking_models(config: &SpeakerConfig) -> (Option<Diarizer<WeSpeaker>>, Option<Pyannote>) {
    let Some(diarizer) = tracking_diarizer(config) else {
        return (None, None);
    };
    (Some(diarizer), tracking_segmenter(config))
}

pub fn tracking_diarizer(config: &SpeakerConfig) -> Option<Diarizer<WeSpeaker>> {
    embedder(config).map(|embedder| Diarizer::new(embedder, enrolled(config)))
}

pub fn tracking_segmenter(config: &SpeakerConfig) -> Option<Pyannote> {
    segmenter(&config.segmentation_model)
}

/// The profiles the shipped embedder can compare against. One enrollment
/// serves every feature that recognizes a speaker.
pub fn enrolled(config: &SpeakerConfig) -> Vec<Profile> {
    usable_profiles(read_enrolled(&config.profiles_dir))
}

const AT_MICROPHONE: &str = " (Your Microphone)";

/// The enrolled profiles, with the owner named `You`. Everyone else's name says
/// where they were heard, since the same voice can come from the Mac too, and a
/// transcript that was cut short has only its names to tell the two apart.
pub fn enrolled_at_microphone(config: &SpeakerConfig) -> Vec<Profile> {
    let you = SpeakerName::new("You").expect("a usable name");
    enrolled(config)
        .into_iter()
        .filter_map(|profile| {
            let name = match profile.role {
                Role::Owner => you.clone(),
                _ => at_microphone(&profile.name)?,
            };
            Some(Profile { name, ..profile })
        })
        .collect()
}

/// `None` when there is no room for it. The voice then gets a number.
pub(crate) fn at_microphone(name: &SpeakerName) -> Option<SpeakerName> {
    SpeakerName::new(format!("{name}{AT_MICROPHONE}")).ok()
}

pub(crate) fn is_at_microphone(name: &str) -> bool {
    name.ends_with(AT_MICROPHONE)
}

/// Check `unreadable` even on success. Only compatible profiles participate in
/// speaker matching.
pub fn read_enrolled(profiles_dir: &std::path::Path) -> Result<StoredProfiles, ProfileError> {
    ProfileStore::open(profiles_dir).read_for(wespeaker::NAME, wespeaker::EMBEDDING_DIM)
}

/// The profiles that loaded. A failed read is logged and left out, so one
/// broken file does not cost a session every other enrolled voice.
pub fn usable_profiles(stored: Result<StoredProfiles, ProfileError>) -> Vec<Profile> {
    let stored = match stored {
        Ok(stored) => stored,
        Err(error) => {
            tracing::warn!(
                error = %error_chain(&error),
                "the speakers directory is unreadable; nobody is recognized"
            );
            return Vec::new();
        }
    };
    for error in &stored.unreadable {
        tracing::warn!(
            error = %error_chain(error),
            "skipping an unreadable speaker profile"
        );
    }
    stored.profiles
}

/// The voice track that system transcription runs beside its recognizer. `None` when no
/// segmentation model is installed: live labels then stand until the
/// session relabels them at its end.
pub fn voice_track(
    model: &std::path::Path,
    embedder: WeSpeaker,
    enrolled: Vec<Profile>,
    grouping: Grouping,
) -> Option<VoiceTrack> {
    Some(PyannoteVoices::new(
        segmenter(model)?,
        embedder,
        enrolled,
        grouping,
    ))
}

fn segmenter(model: &std::path::Path) -> Option<Pyannote> {
    let settings = pyannote::Config {
        model: model.to_path_buf(),
    };
    if let Err(error) = Pyannote::check_from(&settings) {
        tracing::info!(%error, "segmentation model is unavailable");
        return None;
    }
    let started = Instant::now();
    match Pyannote::load_from(settings) {
        Ok(segmenter) => {
            tracing::info!(
                engine = pyannote::NAME,
                load_ms = started.elapsed().as_millis(),
                "segmentation model loaded"
            );
            Some(segmenter)
        }
        Err(error) => {
            tracing::warn!(
                error = %error_chain(&error),
                "segmentation model is unusable"
            );
            None
        }
    }
}
