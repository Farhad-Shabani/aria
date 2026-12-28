//! Conversion from the microphone's native sample rate to canonical PCM.

use std::collections::VecDeque;
use std::time::Duration;

use crate::audio::{CANONICAL_SAMPLE_RATE, Resampler, duration_at, f32_from_pcm16, pcm16_from_f32};

use super::MicrophoneError;
use super::heard::{HeardAt, HeardRing};

const RING_READ_SAMPLES: usize = 1_024;

type Result<T> = std::result::Result<T, MicrophoneError>;

pub(super) struct SampleRateConverter(Converter);

enum Converter {
    /// Reads the ring straight into the caller's buffer. `Resampler` passes
    /// 16 kHz through too, but only after an f32 round trip and a queue copy.
    Passthrough,
    Resampling(RingResampler),
}

impl SampleRateConverter {
    pub(super) fn passthrough() -> Self {
        Self(Converter::Passthrough)
    }

    pub(super) fn to_canonical(input_sample_rate: u32) -> Result<Self> {
        if input_sample_rate == CANONICAL_SAMPLE_RATE {
            return Ok(Self::passthrough());
        }
        Ok(Self(Converter::Resampling(RingResampler::new(
            input_sample_rate,
        )?)))
    }

    pub(super) fn pop(
        &mut self,
        source: &mut HeardRing,
        destination: &mut [i16],
    ) -> Result<Option<HeardAt>> {
        match &mut self.0 {
            Converter::Passthrough => Ok(source.pop(destination)),
            Converter::Resampling(converter) => converter.pop(source, destination),
        }
    }

    pub(super) fn reset(&mut self) {
        if let Converter::Resampling(converter) = &mut self.0 {
            converter.reset();
        }
    }
}

/// Pulls native-rate samples off the ring and queues them at 16 kHz.
struct RingResampler {
    resampler: Resampler,
    read: Vec<i16>,
    floats: Vec<f32>,
    output: VecDeque<i16>,
    clock: OutputClock,
}

impl RingResampler {
    fn new(input_sample_rate: u32) -> Result<Self> {
        Ok(Self {
            resampler: Resampler::new(input_sample_rate)?,
            read: vec![0; RING_READ_SAMPLES],
            floats: Vec::with_capacity(RING_READ_SAMPLES),
            output: VecDeque::new(),
            clock: OutputClock::new(input_sample_rate),
        })
    }

    fn pop(&mut self, source: &mut HeardRing, destination: &mut [i16]) -> Result<Option<HeardAt>> {
        while self.output.is_empty() {
            let Some(heard) = source.pop(&mut self.read) else {
                return Ok(None);
            };
            self.clock.push(heard);
            self.floats.clear();
            self.floats.extend(
                self.read[..heard.samples]
                    .iter()
                    .copied()
                    .map(f32_from_pcm16),
            );
            let output = &mut self.output;
            self.resampler.push(&self.floats, |block| {
                output.extend(block.iter().copied().map(pcm16_from_f32));
            })?;
        }
        let ready = destination.len().min(self.output.len());
        let heard = self.clock.pop(ready);
        for (destination, sample) in destination
            .iter_mut()
            .zip(self.output.drain(..heard.samples))
        {
            *destination = sample;
        }
        Ok(Some(heard))
    }

    fn reset(&mut self) {
        self.resampler.reset();
        self.output.clear();
        self.clock = OutputClock::new(self.clock.rate);
    }
}

/// When each resampled sample was heard. The resampler takes its own delay
/// out, so output and input line up from their first samples on.
struct OutputClock {
    rate: u32,
    /// Where each input block starts, counted in input samples, and when it
    /// was heard. The first one holds the next output sample.
    blocks: VecDeque<(u64, Duration)>,
    pushed: u64,
    popped: u64,
}

impl OutputClock {
    fn new(rate: u32) -> Self {
        Self {
            rate,
            blocks: VecDeque::new(),
            pushed: 0,
            popped: 0,
        }
    }

    fn push(&mut self, heard: HeardAt) {
        self.blocks.push_back((self.pushed, heard.at));
        self.pushed += heard.samples as u64;
    }

    /// Takes up to `ready` output samples, all from one input block. Needs a
    /// pushed block.
    fn pop(&mut self, ready: usize) -> HeardAt {
        let mut samples = ready as u64;
        while let Some(&(next, _)) = self.blocks.get(1) {
            let left = self.first_output_from(next).saturating_sub(self.popped);
            if left > 0 {
                samples = samples.min(left);
                break;
            }
            self.blocks.pop_front();
        }
        let (start, at) = self.blocks[0];
        let into_block = duration_at(self.popped, CANONICAL_SAMPLE_RATE)
            .saturating_sub(duration_at(start, self.rate));
        self.popped += samples;
        HeardAt {
            at: at + into_block,
            samples: samples as usize,
        }
    }

    fn first_output_from(&self, input: u64) -> u64 {
        (input * u64::from(CANONICAL_SAMPLE_RATE)).div_ceil(u64::from(self.rate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_48k_ring_comes_out_at_16k_at_the_same_level() {
        let (mut producer, consumer) = rtrb::RingBuffer::new(48_000);
        for _ in 0..48_000 {
            producer.push(16_384).expect("the ring holds one second");
        }
        let (mut blocks, marks) = rtrb::RingBuffer::new(1);
        blocks
            .push(HeardAt {
                at: Duration::ZERO,
                samples: 48_000,
            })
            .expect("the ring holds one block");
        let mut ring = HeardRing::new(consumer, marks, 48_000);
        let mut converter = SampleRateConverter::to_canonical(48_000).expect("48 kHz converts");
        let mut output = Vec::new();
        let mut destination = vec![0; 32_000];

        while let Some(heard) = converter
            .pop(&mut ring, &mut destination)
            .expect("the ring resamples")
        {
            output.extend_from_slice(&destination[..heard.samples]);
        }

        // No flush: the filter's tail waits for more audio.
        assert!(
            (15_000..=16_000).contains(&output.len()),
            "got {}",
            output.len()
        );
        for (index, &sample) in output[1_000..output.len() - 1_000].iter().enumerate() {
            let drift = (i32::from(sample) - 16_384).abs();
            assert!(drift <= 33, "sample {} drifted by {drift}", index + 1_000);
        }
    }
}
