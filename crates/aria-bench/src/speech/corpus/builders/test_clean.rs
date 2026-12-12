//! The list interleaves speakers so short prefixes still cover different voices.

use std::path::Path;

use aria_kit::primitives::cancel::CancelToken;

use super::BuildError;
use crate::librispeech::{self, Subset};

pub(super) const LIST: &str = include_str!("../../../../corpus/librispeech-test-clean.tsv");

pub(super) fn decoder<'a>(
    speech: &'a Path,
    cancel: &'a CancelToken,
) -> impl Fn(&str, &Path) -> Result<(), BuildError> + 'a {
    move |id, wav| {
        librispeech::decode_utterance(speech, Subset::TestClean, id, wav, cancel)
            .map_err(BuildError::from)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::super::pins::parse;
    use super::*;

    #[test]
    fn the_committed_list_spans_every_speaker_within_its_first_rows() {
        let rows = parse(LIST).unwrap();
        let readers = Subset::TestClean.readers();
        let speakers: BTreeSet<_> = rows[..readers]
            .iter()
            .map(|row| row.id.split('-').next().unwrap())
            .collect();

        assert_eq!(rows.len(), 100);
        assert_eq!(speakers.len(), readers);
    }
}
