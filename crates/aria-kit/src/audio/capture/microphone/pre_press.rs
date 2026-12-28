use std::collections::VecDeque;
use std::time::Duration;

use crate::audio::{CANONICAL_SAMPLE_RATE, canonical_samples};

use super::Microphone;
use super::heard::HeardAt;
use super::stream::DRAIN_BUFFER_SAMPLES;

const CAPACITY: usize = canonical_samples(Microphone::REACH) as usize;

/// The newest canonical samples from before a press, at most
/// [`Microphone::REACH`] of them.
pub(super) struct PrePress {
    samples: VecDeque<i16>,
    blocks: VecDeque<HeardAt>,
}

impl PrePress {
    pub(super) fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(CAPACITY + DRAIN_BUFFER_SAMPLES),
            blocks: VecDeque::new(),
        }
    }

    pub(super) fn push(&mut self, at: Duration, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        self.samples.extend(samples);
        self.blocks.push_back(HeardAt {
            at,
            samples: samples.len(),
        });
        self.drop_oldest(self.samples.len().saturating_sub(CAPACITY));
    }

    pub(super) fn drop_before(&mut self, earliest: Duration) {
        while let Some(oldest) = self.blocks.front() {
            let early = oldest.samples_before(earliest, CANONICAL_SAMPLE_RATE);
            if early == 0 {
                return;
            }
            self.drop_oldest(early);
        }
    }

    fn drop_oldest(&mut self, mut count: usize) {
        self.samples.drain(..count);
        while count > 0
            && let Some(oldest) = self.blocks.front_mut()
        {
            if oldest.samples > count {
                *oldest = oldest.skip(count, CANONICAL_SAMPLE_RATE);
                return;
            }
            count -= oldest.samples;
            self.blocks.pop_front();
        }
    }

    pub(super) fn samples(&mut self) -> &[i16] {
        self.samples.make_contiguous()
    }

    pub(super) fn clear(&mut self) {
        self.samples.clear();
        self.blocks.clear();
    }
}
