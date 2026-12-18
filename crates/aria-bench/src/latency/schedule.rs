//! The order two builds run their trials in, fixed before either runs.
//!
//! Blocks alternate A, B, B, A, so drift on the machine, such as heat or a
//! background job starting, lands on both builds alike. Each block is one
//! driver process that runs a fixed warm-up press, then every entry once.
//! Both builds replay an entry's repeat with the same leading silence, so a
//! pair differs only in the build.

use rand_chacha::ChaCha8Rng;
use rand_chacha::rand_core::{RngCore, SeedableRng};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Baseline,
    Candidate,
}

impl Side {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Candidate => "candidate",
        }
    }
}

/// One entry's repeat in a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trial {
    pub entry: usize,
    pub repeat: u32,
    /// Samples of silence before the entry, which move where the decoder's
    /// windows fall relative to its words.
    pub padding: u64,
}

/// One driver process: a warm-up press, then its trials in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub side: Side,
    pub trials: Vec<Trial>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ScheduleError {
    #[error("a schedule needs at least one entry")]
    NoEntries,
    #[error(
        "{0} repeats can't split evenly across A, B, B, A blocks; use an even count of 2 or more"
    )]
    Repeats(u32),
    #[error("leading silence needs a stride of at least one sample")]
    Stride,
}

/// The blocks for `entries` entries, each run `repeats` times per build. A
/// repeat's leading silence is drawn below `stride` samples from `seed`.
pub fn schedule(
    entries: usize,
    repeats: u32,
    stride: u64,
    seed: u64,
) -> Result<Vec<Block>, ScheduleError> {
    if entries == 0 {
        return Err(ScheduleError::NoEntries);
    }
    if repeats < 2 || !repeats.is_multiple_of(2) {
        return Err(ScheduleError::Repeats(repeats));
    }
    if stride == 0 {
        return Err(ScheduleError::Stride);
    }
    let mut random = ChaCha8Rng::seed_from_u64(seed);
    let paddings: Vec<Vec<u64>> = (0..repeats)
        .map(|_| (0..entries).map(|_| random.next_u64() % stride).collect())
        .collect();
    let block = |side, repeat: u32| Block {
        side,
        trials: (0..entries)
            .map(|entry| Trial {
                entry,
                repeat,
                padding: paddings[repeat as usize][entry],
            })
            .collect(),
    };
    Ok((0..repeats / 2)
        .flat_map(|pair| {
            let (first, second) = (2 * pair, 2 * pair + 1);
            [
                block(Side::Baseline, first),
                block(Side::Candidate, first),
                block(Side::Candidate, second),
                block(Side::Baseline, second),
            ]
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_alternate_and_pair_every_repeat_with_the_same_silence() {
        let blocks = schedule(3, 4, 1_280, 7).unwrap();
        let sides: Vec<Side> = blocks.iter().map(|block| block.side).collect();
        use Side::{Baseline as A, Candidate as B};
        assert_eq!(sides, [A, B, B, A, A, B, B, A]);

        for repeat in 0..4 {
            let runs: Vec<&Block> = blocks
                .iter()
                .filter(|block| block.trials[0].repeat == repeat)
                .collect();
            assert_eq!(runs.len(), 2);
            assert_ne!(runs[0].side, runs[1].side);
            assert_eq!(runs[0].trials, runs[1].trials);
        }
        assert!(
            blocks
                .iter()
                .flat_map(|block| &block.trials)
                .all(|trial| trial.padding < 1_280)
        );
        assert_eq!(schedule(3, 4, 1_280, 7), Ok(blocks));
    }

    #[test]
    fn an_odd_or_empty_schedule_is_refused() {
        assert_eq!(schedule(0, 2, 1, 0), Err(ScheduleError::NoEntries));
        assert_eq!(schedule(1, 3, 1, 0), Err(ScheduleError::Repeats(3)));
        assert_eq!(schedule(1, 0, 1, 0), Err(ScheduleError::Repeats(0)));
        assert_eq!(schedule(1, 2, 0, 0), Err(ScheduleError::Stride));
    }
}
