use aria_testkit::artifact::{ArtifactError, fingerprint_value};

pub(crate) fn fingerprint() -> Result<String, ArtifactError> {
    fingerprint_value(&[
        include_str!(concat!(env!("OUT_DIR"), "/scorer-dependencies.txt")),
        include_str!(concat!(env!("OUT_DIR"), "/word-exports.tokens")),
        include_str!(concat!(env!("OUT_DIR"), "/word-score.tokens")),
        include_str!(concat!(env!("OUT_DIR"), "/normalize.tokens")),
        include_str!(concat!(env!("OUT_DIR"), "/lexicon.tokens")),
        include_str!(concat!(env!("OUT_DIR"), "/numbers.tokens")),
        include_str!(concat!(env!("OUT_DIR"), "/persian.tokens")),
        include_str!(concat!(env!("OUT_DIR"), "/spelling.tokens")),
        include_str!(concat!(env!("OUT_DIR"), "/symbols.tokens")),
        include_str!("normalize/british-american-spelling.json"),
    ])
}
