//! What Parakeet TDT 0.6B v3 understands, in each engine that runs it.

use aria_kit::transcription::Languages;

pub(crate) const LANGUAGES: Languages = Languages {
    codes: &[
        "bg", "cs", "da", "de", "el", "en", "es", "et", "fi", "fr", "hr", "hu", "it", "lt", "lv",
        "mt", "nl", "pl", "pt", "ro", "ru", "sk", "sl", "sv", "uk",
    ],
    detects: true,
};
