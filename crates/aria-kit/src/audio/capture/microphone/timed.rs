#[cfg(any(test, feature = "test-util"))]
use std::collections::VecDeque;
#[cfg(any(test, feature = "test-util"))]
use std::time::Duration;

#[cfg(any(test, feature = "test-util"))]
use crate::audio::CANONICAL_SAMPLE_RATE;
use crate::audio::{InputDeviceId, f32_from_pcm16};

use super::Result;
use super::devices::{self, Follow};
use super::heard::HeardAt;
use super::stream::{DRAIN_BUFFER_SAMPLES, LiveStream, OutputRate};

/// A running microphone for a caller that listens for hours on a thread of
/// its own. It neither shares a stream with a
/// [`Microphone`](super::Microphone) nor disturbs one on the same device.
pub struct TimedMicrophone {
    source: Source,
}

enum Source {
    Device(Box<LiveStream>),
    #[cfg(any(test, feature = "test-util"))]
    Script {
        device: InputDeviceId,
        steps: VecDeque<Result<(Duration, Vec<f32>)>>,
    },
}

impl TimedMicrophone {
    /// Listens on `input` while it's available, else the fallback, as
    /// [`Microphone::use_input`](super::Microphone::use_input) does.
    pub fn open(input: Option<&InputDeviceId>) -> Result<Self> {
        let mut live = LiveStream::open(input, OutputRate::Native)?;
        live.play()?;
        Ok(Self {
            source: Source::Device(Box::new(live)),
        })
    }

    /// Hears `steps` in order at 16 kHz, then nothing. `device` is both its
    /// device and the fallback. A step longer than the caller's buffer panics.
    #[cfg(any(test, feature = "test-util"))]
    pub fn scripted(
        device: InputDeviceId,
        steps: impl IntoIterator<Item = Result<(Duration, Vec<f32>)>>,
    ) -> Self {
        Self {
            source: Source::Script {
                device,
                steps: steps.into_iter().collect(),
            },
        }
    }

    /// The device's own rate.
    pub fn sample_rate(&self) -> u32 {
        match &self.source {
            Source::Device(live) => live.input.rate(),
            #[cfg(any(test, feature = "test-util"))]
            Source::Script { .. } => CANONICAL_SAMPLE_RATE,
        }
    }

    /// Whether [`open`](Self::open) with `input` would pick this device now.
    /// It lists every device while `input` is missing, so ask about once a
    /// second.
    pub fn follows(&self, input: Option<&InputDeviceId>) -> bool {
        match &self.source {
            Source::Device(live) => {
                match devices::follow(input, live.device(), devices::fallback().as_ref()) {
                    Follow::Stay => true,
                    Follow::Reopen => false,
                    Follow::CheckChosen => !input.is_some_and(devices::is_available),
                }
            }
            #[cfg(any(test, feature = "test-util"))]
            Source::Script { device, .. } => input.is_none_or(|input| input == device),
        }
    }

    /// Fills the start of `into` with the next samples, without waiting.
    /// `None` when none wait. A new block starts after lost audio, so a block
    /// never spans a jump in time. An error ends this stream, but what was
    /// heard before it is read first. A new stream can work, as after a device
    /// change.
    pub fn read(&mut self, into: &mut [f32]) -> Result<Option<HeardAt>> {
        match &mut self.source {
            Source::Device(live) => {
                let mut scratch = [0_i16; DRAIN_BUFFER_SAMPLES];
                let wanted = into.len().min(scratch.len());
                let Some(heard) = live.input.pop(&mut scratch[..wanted])? else {
                    live.input.check_state()?;
                    return Ok(None);
                };
                for (into, &sample) in into.iter_mut().zip(&scratch[..heard.samples]) {
                    *into = f32_from_pcm16(sample);
                }
                Ok(Some(heard))
            }
            #[cfg(any(test, feature = "test-util"))]
            Source::Script { steps, .. } => {
                let Some((at, samples)) = steps.pop_front().transpose()? else {
                    return Ok(None);
                };
                into[..samples.len()].copy_from_slice(&samples);
                Ok(Some(HeardAt {
                    at,
                    samples: samples.len(),
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Instant;

    use super::*;
    use crate::audio::testing::Loudness;
    use crate::audio::{IdleStream, Microphone, RecordingMode, canonical_duration};

    #[derive(Default)]
    struct Tally {
        heard: Duration,
        first: Option<Duration>,
        end: Duration,
        jump: Duration,
        soonest: Option<Duration>,
        blocks: usize,
    }

    impl Tally {
        fn listen(&mut self, timed: &mut TimedMicrophone, until: Instant) {
            let mut buffer = [0.0; 1_024];
            while Instant::now() < until {
                while let Some(heard) = timed.read(&mut buffer).unwrap() {
                    let Source::Device(live) = &timed.source else {
                        panic!("a live test needs a device");
                    };
                    let now = live.heard_time(Instant::now());
                    let length =
                        crate::audio::duration_at(heard.samples as u64, timed.sample_rate());
                    if self.first.is_none() {
                        self.first = Some(heard.at);
                    } else {
                        self.jump = self.jump.max(heard.at.abs_diff(self.end));
                    }
                    let age = now
                        .checked_sub(heard.at + length)
                        .expect("audio is heard before it is read");
                    self.soonest = Some(self.soonest.map_or(age, |soonest| soonest.min(age)));
                    self.end = heard.at + length;
                    self.heard += length;
                    self.blocks += 1;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn assert_unbroken(&self, name: &str, listened: Duration) {
            let span = self.end - self.first.expect("audio arrived");
            println!(
                "{name}: listened {listened:?}, heard {:?} in {} blocks over {span:?}, \
                 largest jump {:?}, soonest read {:?}",
                self.heard, self.blocks, self.jump, self.soonest
            );
            assert!(self.heard.abs_diff(listened) < Duration::from_millis(500));
            assert!(self.heard.abs_diff(span) < Duration::from_millis(5));
            assert!(self.jump < Duration::from_millis(1));
            assert!(
                self.soonest
                    .is_some_and(|age| age < Duration::from_millis(100))
            );
        }
    }

    fn microphone(idle: IdleStream) -> Microphone {
        Microphone::builder()
            .idle(idle)
            .load_with(Loudness)
            .unwrap()
            .open()
            .unwrap()
    }

    #[test]
    #[ignore = "opens the default microphone for about 8 s"]
    fn two_streams_on_one_microphone_leave_each_other_whole() {
        let mut timed = TimedMicrophone::open(None).unwrap();
        assert!(timed.follows(None));

        #[cfg(target_os = "macos")]
        {
            use cidre::core_audio as ca;
            let Source::Device(live) = &timed.source else {
                panic!("a live test needs a device");
            };
            let host_now = || Duration::from_nanos(ca::host_time_to_nanos(ca::current_host_time()));
            let before = host_now();
            let now = live.heard_time(Instant::now());
            let after = host_now();
            // `heard_time` takes the nanoseconds since its argument back off.
            let slack = Duration::from_micros(10);
            assert!(before.saturating_sub(slack) <= now && now <= after);
        }

        let started = Instant::now();
        let mut tally = Tally::default();
        thread::scope(|scope| {
            // Released, so each recording starts and stops the device's other
            // stream.
            let recordings = scope.spawn(|| {
                let mut microphone = microphone(IdleStream::Released);
                for _ in 0..2 {
                    let (mut recording, stopper) =
                        microphone.record(RecordingMode::UntilStopped).unwrap();
                    thread::sleep(Duration::from_millis(700));
                    stopper.stop();
                    recording.fill().unwrap();
                    assert_eq!(recording.issue(), None);
                    thread::sleep(Duration::from_millis(300));
                }
            });
            tally.listen(&mut timed, started + Duration::from_secs(3));
            recordings.join().unwrap();
        });
        tally.assert_unbroken("timed", started.elapsed());
        drop(timed);

        let mut microphone = microphone(IdleStream::Held);
        thread::sleep(Duration::from_millis(1_500));
        let called = Instant::now();
        let (mut recording, stopper) = microphone.record(RecordingMode::UntilStopped).unwrap();
        thread::sleep(Duration::from_millis(500));
        let mut timed = TimedMicrophone::open(None).unwrap();
        let opened = Instant::now();
        let mut tally = Tally::default();
        tally.listen(&mut timed, opened + Duration::from_millis(1_500));
        tally.assert_unbroken("timed, opened during a recording", opened.elapsed());
        drop(timed);
        thread::sleep((called + Duration::from_secs(3)).saturating_duration_since(Instant::now()));
        stopper.stop();
        let spoken = called.elapsed();
        recording.fill().unwrap();
        let heard = canonical_duration(recording.samples().len() as u64);
        println!("microphone: pressed for {spoken:?}, recorded {heard:?}");
        assert_eq!(recording.issue(), None);
        assert!(heard <= spoken + Microphone::REACH);
        assert!(heard + Duration::from_millis(150) > spoken + Microphone::REACH);
    }
}
