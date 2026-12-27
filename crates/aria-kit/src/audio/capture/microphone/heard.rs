use std::time::Duration;

use rtrb::Consumer;

use crate::audio::duration_at;

/// Samples heard without a break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeardAt {
    /// When the first was heard. On macOS this is `mach_absolute_time` in
    /// nanoseconds. Every stream shares that clock, and it stands still while
    /// the machine sleeps. On Linux each stream may count from its own start.
    pub at: Duration,
    pub samples: usize,
}

impl HeardAt {
    pub(super) fn skip(self, count: usize, rate: u32) -> Self {
        Self {
            at: self.at + duration_at(count as u64, rate),
            samples: self.samples - count,
        }
    }

    pub(super) fn samples_before(self, time: Duration, rate: u32) -> usize {
        let early = time.saturating_sub(self.at).as_nanos() * u128::from(rate);
        usize::try_from(early.div_ceil(1_000_000_000))
            .map_or(self.samples, |early| early.min(self.samples))
    }
}

pub(super) struct HeardRing {
    samples: Consumer<i16>,
    /// One per callback, queued after its samples. Samples without one yet
    /// are left in the ring.
    blocks: Consumer<HeardAt>,
    unread: Option<HeardAt>,
    rate: u32,
}

impl HeardRing {
    pub(super) fn new(samples: Consumer<i16>, blocks: Consumer<HeardAt>, rate: u32) -> Self {
        Self {
            samples,
            blocks,
            unread: None,
            rate,
        }
    }

    pub(super) fn is_abandoned(&self) -> bool {
        self.samples.is_abandoned()
    }

    /// Fills the start of `into` with samples of one callback.
    pub(super) fn pop(&mut self, into: &mut [i16]) -> Option<HeardAt> {
        let next = self.next_block()?;
        let wanted = next.samples.min(into.len());
        let samples = self.samples.pop_partial_slice(&mut into[..wanted]).0.len();
        debug_assert_eq!(samples, wanted, "a block's samples are queued before it");
        if samples < next.samples {
            self.unread = Some(next.skip(samples, self.rate));
        }
        Some(HeardAt { samples, ..next })
    }

    pub(super) fn clear(&mut self) {
        while let Some(block) = self.next_block() {
            if let Ok(samples) = self.samples.read_chunk(block.samples) {
                samples.commit_all();
            }
        }
    }

    fn next_block(&mut self) -> Option<HeardAt> {
        self.unread.take().or_else(|| self.blocks.pop().ok())
    }
}
