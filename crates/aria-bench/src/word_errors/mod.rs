//! Speech scores allow compound matches. Round-trip scores keep words separate.

mod fingerprint;
mod normalize;
mod score;

pub(crate) use fingerprint::fingerprint;
pub(crate) use normalize::{words, words_in};
pub(crate) use score::{
    Alignment, Edit, ExactAlignment, Pairing, PathStep, align, align_compounds, cheapest_path,
    equal_pairs, exact_alignment, partitioned_errors,
};
