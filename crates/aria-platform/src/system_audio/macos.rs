use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use aria_primitives::error_chain;
use cidre::{cat, cf, core_audio as ca, ns, os};
use rtrb::{Consumer, Producer, RingBuffer};

mod process;
mod reader;

use super::{Error, Heard};
use crate::app_audio;
pub(crate) use process::OwnPids;
pub use process::Process;
use process::own_processes;
pub use reader::TapReader;

const RUNNING: u8 = 0;
const INVALID_BUFFER: u8 = 1;
const QUEUE_FULL: u8 = 2;
const CLOSED: u8 = 3;
/// Core Audio hands over a block every few milliseconds, so this many hold
/// far more than the [`QUEUED_SECONDS`] of samples.
const QUEUED_BLOCKS: usize = 8_192;
/// Opening a second tap keeps the thread that reads this one busy for a few
/// hundred milliseconds.
const QUEUED_SECONDS: usize = 2;
const CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Counts changes to the processes Core Audio knows. A static, because Core
/// Audio may still be in the listener while the tap that added it goes away.
static PROCESS_CHANGES: AtomicU32 = AtomicU32::new(0);

pub(super) struct Tap {
    registration: Option<Registration>,
    samples: Consumer<f32>,
    blocks: Consumer<Block>,
    unread: Option<Heard>,
    state: Arc<AtomicU8>,
    format: cat::AudioStreamBasicDesc,
    checked: Instant,
    scope: Scope,
    processes: Vec<u32>,
    changes_seen: u32,
    is_stale: bool,
    _listener: ProcessListener,
}

enum Scope {
    /// Every process but Aria's own, which the tap names to leave them out.
    Mac,
    /// One app's processes, by its [`app_audio::App::id`]. The tap names them
    /// to hear nothing else.
    App(String),
}

impl Scope {
    fn processes(&self, named: &[u32]) -> Result<Vec<u32>, Error> {
        match self {
            Self::Mac => own_processes(),
            Self::App(app) => app_audio::processes_of(app, named),
        }
    }

    /// A named process can quit before the tap exists, and Core Audio then
    /// refuses the tap. A fresh list leaves it out.
    fn tap(&self) -> Result<(ca::TapGuard, Vec<u32>), Error> {
        let mut processes = self.processes(&[])?;
        let mut tap = self.describe(&processes).create_process_tap();
        if matches!(&tap, Err(error) if *error == ca::hardware_err::BAD_OBJ) {
            processes = self.processes(&[])?;
            tap = self.describe(&processes).create_process_tap();
        }
        let tap = tap.map_err(|error| native_error("create tap", error))?;
        Ok((tap, processes))
    }

    fn describe(&self, processes: &[u32]) -> cidre::arc::R<ca::TapDesc> {
        let processes = numbers(processes);
        let mut description = match self {
            Self::Mac => ca::TapDesc::with_mono_global_tap_excluding_processes(&processes),
            Self::App(_) => ca::TapDesc::with_mono_mixdown_of_processes(&processes),
        };
        description.set_private(true);
        description.set_mute_behavior(ca::TapMuteBehavior::Unmuted);
        description
    }

    fn stale_warning(&self) -> &'static str {
        match self {
            Self::Mac => "Aria's own sounds may be in the transcript",
            Self::App(_) => "some of the followed app's sound may be missing from the transcript",
        }
    }
}

struct Block {
    host_time: u64,
    samples: usize,
}

struct Callback {
    samples: Producer<f32>,
    blocks: Producer<Block>,
    state: Arc<AtomicU8>,
    format: SampleFormat,
}

/// A callback that Core Audio has. The context is a raw pointer, because it is
/// Core Audio's to use from registration on, wherever this moves.
struct Registration {
    reader: ManuallyDrop<TapReader>,
    context: *mut Callback,
    callback: Option<ca::DeviceIoProcId>,
    state: Arc<AtomicU8>,
}

// SAFETY: Only the drop below uses the pointer, once the callback is gone.
// `Callback` itself can go to any thread.
#[allow(unsafe_code, reason = "a raw pointer is tied to its thread by default")]
unsafe impl Send for Registration {}

impl Registration {
    #[allow(unsafe_code, reason = "lends the callback its context")]
    fn start(
        reader: TapReader,
        context: Box<Callback>,
        should_stop: impl Fn() -> bool,
    ) -> Result<Option<Self>, Error> {
        let mut registration = Self {
            state: Arc::clone(&context.state),
            reader: ManuallyDrop::new(reader),
            context: Box::into_raw(context),
            callback: None,
        };
        // SAFETY: It comes from the box above. Nothing else uses it until the
        // callback is unregistered.
        let context = unsafe { &mut *registration.context };
        let callback = registration
            .reader
            .device
            .create_io_proc_id(receive, Some(context))
            .map_err(|error| native_error("install audio callback", error))?;
        registration.callback = Some(callback);
        if should_stop() {
            return Ok(None);
        }
        registration
            .reader
            .start(Some(callback))
            .map_err(|error| native_error("start capture", error))?;
        Ok(Some(registration))
    }

    fn stop(&mut self) -> Result<(), Error> {
        self.reader
            .stop()
            .map_err(|error| native_error("stop capture", error))?;
        self.unregister()
    }

    #[allow(
        unsafe_code,
        reason = "cidre lacks the call that unregisters a callback"
    )]
    fn unregister(&mut self) -> Result<(), Error> {
        let _ = self
            .state
            .compare_exchange(RUNNING, CLOSED, Ordering::AcqRel, Ordering::Acquire);
        if let Some(callback) = self.callback {
            // SAFETY: Both IDs come from this owned device's registration.
            unsafe { AudioDeviceDestroyIOProcID(self.reader.device.0.0, callback) }
                .result()
                .map_err(|error| native_error("unregister audio callback", error))?;
            self.callback = None;
        }
        Ok(())
    }
}

impl Drop for Registration {
    #[allow(unsafe_code, reason = "drops the parts in the order Core Audio needs")]
    fn drop(&mut self) {
        if let Err(error) = self.reader.stop() {
            tracing::warn!(%error, "could not stop a capture device");
        }
        if let Err(error) = self.unregister() {
            // Native code may still reference the context. Retaining its memory
            // is safer than freeing it after an unsuccessful unregistration.
            tracing::error!(error = %error_chain(&error), "retaining native capture resources after callback teardown failure");
            return;
        }
        // SAFETY: Unregistration prevents further callbacks. Each part is let
        // go of exactly once, and the context came from a box.
        unsafe {
            ManuallyDrop::drop(&mut self.reader);
            drop(Box::from_raw(self.context));
        }
    }
}

#[allow(unsafe_code, reason = "declares Core Audio functions")]
unsafe extern "C" {
    fn AudioDeviceDestroyIOProcID(device: u32, callback: ca::DeviceIoProcId) -> os::Status;
    fn AudioConvertHostTimeToNanos(host_time: u64) -> u64;
}

#[derive(Clone, Copy)]
enum SampleFormat {
    Float32,
    Float64,
    Int16,
    Int32,
}

impl SampleFormat {
    fn from_description(format: &cat::AudioStreamBasicDesc) -> Result<Self, Error> {
        if format.channels_per_frame != 1
            || !format.is_native_endian()
            || format.frames_per_packet != 1
            || format.bytes_per_packet != format.bytes_per_frame
            || !format
                .format_flags
                .contains(cat::AudioFormatFlags::IS_PACKED)
        {
            return Err(failure("unsupported system-audio format"));
        }
        let float = format
            .format_flags
            .contains(cat::AudioFormatFlags::IS_FLOAT);
        let signed = format
            .format_flags
            .contains(cat::AudioFormatFlags::IS_SIGNED_INTEGER);
        match (
            float,
            signed,
            format.bits_per_channel,
            format.bytes_per_frame,
        ) {
            (true, false, 32, 4) => Ok(Self::Float32),
            (true, false, 64, 8) => Ok(Self::Float64),
            (false, true, 16, 2) => Ok(Self::Int16),
            (false, true, 32, 4) => Ok(Self::Int32),
            _ => Err(failure("unsupported system-audio sample representation")),
        }
    }

    fn width(self) -> usize {
        match self {
            Self::Int16 => 2,
            Self::Float32 | Self::Int32 => 4,
            Self::Float64 => 8,
        }
    }

    fn sample(self, bytes: &[u8]) -> f32 {
        match self {
            Self::Float32 => f32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            Self::Float64 => f64::from_ne_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]) as f32,
            Self::Int16 => {
                aria_kit::audio::f32_from_pcm16(i16::from_ne_bytes([bytes[0], bytes[1]]))
            }
            Self::Int32 => {
                i32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32
                    / 2_147_483_648.0
            }
        }
    }
}

#[allow(unsafe_code, reason = "reads the buffer Core Audio lends the callback")]
extern "C" fn receive(
    _: ca::Device,
    _: &cat::AudioTimeStamp,
    input: &cat::AudioBufList<1>,
    input_time: &cat::AudioTimeStamp,
    _: &mut cat::AudioBufList<0>,
    _: &cat::AudioTimeStamp,
    context: Option<&mut Callback>,
) -> os::Status {
    if let Some(context) = context {
        // SAFETY: Core Audio supplies valid buffers for this callback only.
        unsafe { receive_buffer(input, input_time, context) };
    }
    os::Status::NO_ERR
}

// The caller must keep every non-null buffer readable for its declared byte
// length until this function returns.
#[allow(unsafe_code, reason = "reads the buffer Core Audio lends the callback")]
unsafe fn receive_buffer(
    input: &cat::AudioBufList<1>,
    input_time: &cat::AudioTimeStamp,
    context: &mut Callback,
) {
    if context.state.load(Ordering::Relaxed) != RUNNING {
        return;
    }
    if input.number_buffers != 1 {
        context.state.store(INVALID_BUFFER, Ordering::Release);
        return;
    }
    let buffer = &input.buffers[0];
    let bytes = buffer.data_bytes_size as usize;
    if bytes == 0 {
        return;
    }
    if buffer.number_channels != 1
        || buffer.data.is_null()
        || !bytes.is_multiple_of(context.format.width())
        || input_time.flags.0 & cat::AudioTimeStampFlags::HOST_TIME_VALID.0 == 0
    {
        context.state.store(INVALID_BUFFER, Ordering::Release);
        return;
    }
    // SAFETY: The caller keeps this byte range readable until this function
    // returns. Reading bytes avoids alignment assumptions. No reference
    // escapes this callback.
    let data = unsafe { std::slice::from_raw_parts(buffer.data, bytes) };
    for bytes in data.chunks_exact(context.format.width()) {
        let sample = context.format.sample(bytes);
        if !sample.is_finite() {
            context.state.store(INVALID_BUFFER, Ordering::Release);
            return;
        }
        if context.samples.push(sample).is_err() {
            context.state.store(QUEUE_FULL, Ordering::Release);
            return;
        }
    }
    // Queued after its samples, so a reader that sees a block has them all.
    let block = Block {
        host_time: input_time.host_time,
        samples: bytes / context.format.width(),
    };
    if context.blocks.push(block).is_err() {
        context.state.store(QUEUE_FULL, Ordering::Release);
    }
}

fn failure(operation: &'static str) -> Error {
    Error::Failed {
        operation,
        source: None,
    }
}

pub(crate) fn native_error(operation: &'static str, error: os::Error) -> Error {
    if error == ca::hardware_err::PERMISSIONS {
        Error::PermissionDenied
    } else {
        Error::Failed {
            operation,
            source: Some(Box::new(error)),
        }
    }
}

/// Keeps [`PROCESS_CHANGES`] counting while it lives. Core Audio refuses a
/// second listener with the same function and client data, so each has a number
/// of its own in place of a pointer.
struct ProcessListener(usize);

impl ProcessListener {
    fn start() -> Result<Self, Error> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let listener = NEXT.fetch_add(1, Ordering::Relaxed);
        ca::System::OBJ
            .add_prop_listener(
                &ca::PropSelector::HW_PROCESS_OBJ_LIST.global_addr(),
                count_process_change,
                std::ptr::without_provenance_mut::<c_void>(listener),
            )
            .map_err(|error| native_error("watch for new processes", error))?;
        Ok(Self(listener))
    }
}

impl Drop for ProcessListener {
    fn drop(&mut self) {
        if let Err(error) = ca::System::OBJ.remove_prop_listener(
            &ca::PropSelector::HW_PROCESS_OBJ_LIST.global_addr(),
            count_process_change,
            std::ptr::without_provenance_mut::<c_void>(self.0),
        ) {
            tracing::warn!(%error, "could not stop watching for new processes");
        }
    }
}

extern "C-unwind" fn count_process_change(
    _: ca::Obj,
    _: u32,
    _: *const ca::PropAddr,
    _: *mut c_void,
) -> os::Status {
    PROCESS_CHANGES.fetch_add(1, Ordering::Release);
    os::Status::NO_ERR
}

fn numbers(processes: &[u32]) -> cidre::arc::R<ns::Array<ns::Number>> {
    let numbers: Vec<_> = processes
        .iter()
        .map(|&process| ns::Number::with_u32(process))
        .collect();
    let numbers: Vec<_> = numbers.iter().map(AsRef::as_ref).collect();
    ns::Array::from_slice(&numbers)
}

impl Tap {
    pub(super) fn open(should_stop: impl Fn() -> bool) -> Result<Option<Self>, Error> {
        Self::open_scope(Scope::Mac, should_stop)
    }

    pub(super) fn open_app(
        app: &str,
        should_stop: impl Fn() -> bool,
    ) -> Result<Option<Self>, Error> {
        Self::open_scope(Scope::App(app.to_owned()), should_stop)
    }

    fn open_scope(scope: Scope, should_stop: impl Fn() -> bool) -> Result<Option<Self>, Error> {
        if should_stop() {
            return Ok(None);
        }
        let version = ns::ProcessInfo::current().os_version();
        if (version.major, version.minor) < (14, 2) {
            return Err(Error::UnsupportedOs);
        }
        let listener = ProcessListener::start()?;
        let changes_seen = PROCESS_CHANGES.load(Ordering::Acquire);
        let (tap, processes) = scope.tap()?;
        if should_stop() {
            return Ok(None);
        }
        let format = tap
            .asbd()
            .map_err(|error| native_error("read tap format", error))?;
        if !(8_000.0..=192_000.0).contains(&format.sample_rate) || format.sample_rate.fract() != 0.0
        {
            return Err(failure("unsupported system-audio sample rate"));
        }
        let sample_format = SampleFormat::from_description(&format)?;
        let (producer, samples) = RingBuffer::new(format.sample_rate as usize * QUEUED_SECONDS);
        let (block_producer, blocks) = RingBuffer::new(QUEUED_BLOCKS);
        let state = Arc::new(AtomicU8::new(RUNNING));
        let context = Box::new(Callback {
            samples: producer,
            blocks: block_producer,
            state: Arc::clone(&state),
            format: sample_format,
        });
        let reader = TapReader::new(aggregate(&tap)?, tap);
        let Some(registration) = Registration::start(reader, context, should_stop)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            registration: Some(registration),
            samples,
            blocks,
            unread: None,
            state,
            format,
            checked: Instant::now(),
            scope,
            processes,
            changes_seen,
            is_stale: false,
            _listener: listener,
        }))
    }

    pub(super) fn sample_rate(&self) -> u32 {
        self.format.sample_rate as u32
    }

    pub(super) fn read(&mut self, into: &mut [f32]) -> Result<Option<Heard>, Error> {
        // Checked before the queue, so what came before a failure is read
        // before the failure is reported.
        let state = check_callback(&self.state);
        let next = self.unread.take().or_else(|| {
            self.blocks.pop().ok().map(|block| Heard {
                at: host_duration(block.host_time),
                samples: block.samples,
            })
        });
        let Some(next) = next else {
            state?;
            self.look_after()?;
            return Ok(None);
        };
        let wanted = next.samples.min(into.len());
        let samples = self.samples.pop_partial_slice(&mut into[..wanted]).0.len();
        debug_assert_eq!(samples, wanted, "a block's samples are queued before it");
        if samples < next.samples {
            self.unread = Some(Heard {
                at: next.at + Duration::from_secs_f64(samples as f64 / self.format.sample_rate),
                samples: next.samples - samples,
            });
        }
        Ok(Some(Heard { samples, ..next }))
    }

    fn look_after(&mut self) -> Result<(), Error> {
        let changes = PROCESS_CHANGES.load(Ordering::Acquire);
        if changes != self.changes_seen {
            self.changes_seen = changes;
            self.renew_processes();
        }
        if self.checked.elapsed() >= CHECK_INTERVAL {
            self.check_device()?;
            if self.is_stale {
                self.renew_processes();
            }
            self.checked = Instant::now();
        }
        Ok(())
    }

    /// A voice program opens audio at least 100 ms before its first sound, so
    /// a caller that reads more often than that names it in time. A tap with
    /// an old list is better than none, so a renewal that fails is tried again
    /// soon.
    fn renew_processes(&mut self) {
        let renewed = self.name_processes();
        if let Err(error) = &renewed
            && !self.is_stale
        {
            tracing::warn!(error = %error_chain(error), "{}", self.scope.stale_warning());
        }
        self.is_stale = renewed.is_err();
    }

    fn name_processes(&mut self) -> Result<(), Error> {
        let Some(Registration { reader, .. }) = &mut self.registration else {
            return Ok(());
        };
        let processes = self.scope.processes(&self.processes)?;
        if processes == self.processes {
            return Ok(());
        }
        let mut description = reader
            .description()
            .map_err(|error| native_error("read the tap's processes", error))?;
        description.set_processes(&numbers(&processes));
        reader
            .describe(&description)
            .map_err(|error| native_error("change the tap's processes", error))?;
        self.processes = processes;
        Ok(())
    }

    pub(super) fn stop(&mut self) -> Result<(), Error> {
        match self.registration.take() {
            Some(mut registration) => registration.stop(),
            None => Ok(()),
        }
    }

    /// A tap follows most device changes by itself. These are the ways it
    /// doesn't.
    fn check_device(&self) -> Result<(), Error> {
        let Some(Registration { reader, .. }) = &self.registration else {
            return Ok(());
        };
        if reader
            .format()
            .map_err(|error| native_error("check tap format", error))?
            != self.format
        {
            return Err(failure("the format changed"));
        }
        if !reader
            .device
            .is_alive()
            .map_err(|error| native_error("check capture device", error))?
        {
            return Err(failure("the device disconnected"));
        }
        if !reader
            .device
            .is_running()
            .map_err(|error| native_error("check capture state", error))?
        {
            return Err(failure("the device stopped unexpectedly"));
        }
        Ok(())
    }
}

fn aggregate(tap: &ca::TapGuard) -> Result<ca::AggregateDevice, Error> {
    use ca::aggregate_device_keys as keys;
    let tap_uid = tap
        .uid()
        .map_err(|error| native_error("read tap identity", error))?;
    let sub_tap =
        cf::DictionaryOf::with_keys_values(&[ca::sub_device_keys::uid()], &[tap_uid.as_type_ref()]);
    let properties = cf::DictionaryOf::with_keys_values(
        &[
            keys::is_private(),
            keys::tap_auto_start(),
            keys::name(),
            keys::uid(),
            keys::tap_list(),
        ],
        &[
            cf::Boolean::value_true().as_type_ref(),
            cf::Boolean::value_false(),
            cf::str!(c"Aria system audio"),
            &cf::Uuid::new().to_cf_string(),
            &cf::ArrayOf::from_slice(&[sub_tap.as_ref()]),
        ],
    );
    ca::AggregateDevice::with_desc(&properties)
        .map_err(|error| native_error("create aggregate device", error))
}

#[allow(unsafe_code, reason = "calls a Core Audio function")]
fn host_duration(host_time: u64) -> Duration {
    // SAFETY: A pure conversion that takes any value.
    Duration::from_nanos(unsafe { AudioConvertHostTimeToNanos(host_time) })
}

fn check_callback(state: &AtomicU8) -> Result<(), Error> {
    match state.load(Ordering::Acquire) {
        RUNNING | CLOSED => Ok(()),
        QUEUE_FULL => Err(failure("the queue overflowed")),
        _ => Err(failure("invalid audio callback buffer")),
    }
}

#[cfg(test)]
#[allow(unsafe_code, reason = "hands made-up buffers to the callback")]
mod tests {
    use std::process::Command;

    use aria_primitives::process::{ChildProcess, WaitOutcome};

    use super::*;

    /// Plays from a program that isn't Aria's child. The shell exits first,
    /// and `set -m` gives the player a group of its own, which outlives the
    /// shell's. Returns the loudest sample each tap hears meanwhile.
    fn loudest_during<const TAPS: usize>(play: &str, taps: [&mut Tap; TAPS]) -> [f32; TAPS] {
        let mut taps = taps;
        let mut samples = [0.0; 1_024];
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut have_started = [false; TAPS];
        while have_started != [true; TAPS] {
            assert!(Instant::now() < deadline, "capture did not produce samples");
            for (tap, has_started) in taps.iter_mut().zip(&mut have_started) {
                while tap.read(&mut samples).unwrap().is_some() {
                    *has_started = true;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &format!("set -m; {play} >/dev/null 2>&1 &")]);
        let mut shell = ChildProcess::spawn(&mut command).unwrap();
        assert!(matches!(
            shell.wait_until(Instant::now() + Duration::from_secs(10), || false),
            Ok(WaitOutcome::Exited(status)) if status.success()
        ));
        let mut loudest = [0.0_f32; TAPS];
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            for (tap, loudest) in taps.iter_mut().zip(&mut loudest) {
                while let Some(heard) = tap.read(&mut samples).unwrap() {
                    *loudest = samples[..heard.samples]
                        .iter()
                        .fold(*loudest, |loudest, sample| sample.abs().max(loudest));
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        loudest
    }

    const PLAYER: &str = "/usr/bin/afplay -v 0.05 /System/Library/Sounds/Glass.aiff";
    const VOICE: &str = "/usr/bin/say '[[volm 0.15]] hello there'";

    #[test]
    #[ignore = "captures system audio and plays quiet test sounds"]
    fn a_one_app_tap_hears_its_app_and_no_other() {
        let [on_mac] = loudest_during(VOICE, [&mut Tap::open(|| false).unwrap().unwrap()]);
        let mut app = Tap::open_app("afplay", || false).unwrap().unwrap();
        let [before] = loudest_during(VOICE, [&mut app]);
        let [during] = loudest_during(PLAYER, [&mut app]);
        let [after] = loudest_during(VOICE, [&mut app]);

        assert!(on_mac > 0.001, "the other program made no sound");
        assert!(during > 0.001, "the app was not heard");
        assert_eq!((before, after), (0.0, 0.0), "another program was heard");
    }

    #[test]
    #[ignore = "captures system audio and plays quiet test sounds"]
    fn two_taps_hear_side_by_side_and_end_on_their_own() {
        let mut mac = Tap::open(|| false).unwrap().unwrap();
        let mut player = Tap::open_app("afplay", || false).unwrap().unwrap();
        let [on_mac, on_player] = loudest_during(PLAYER, [&mut mac, &mut player]);
        assert!(on_mac > 0.001 && on_player > 0.001, "a tap heard nothing");

        drop(mac);
        let [alone] = loudest_during(PLAYER, [&mut player]);
        assert!(alone > 0.001, "the last tap stopped following processes");
    }

    #[test]
    fn listeners_run_side_by_side_and_end_on_their_own() {
        let first = ProcessListener::start().unwrap();
        let second = ProcessListener::start().unwrap();
        drop(first);
        let third = ProcessListener::start().unwrap();

        assert_ne!(second.0, third.0);
    }

    #[test]
    fn a_one_app_tap_with_no_process_left_does_not_turn_into_the_whole_mac() {
        let app = Scope::App("com.brave.Browser".to_owned()).describe(&[]);
        assert!(!app.is_exclusive(), "an empty list would leave nothing out");

        assert!(Scope::Mac.describe(&[]).is_exclusive());
    }

    fn callback(capacity: usize) -> (Callback, Consumer<f32>, Consumer<Block>) {
        let (samples, heard) = RingBuffer::new(capacity);
        let (blocks, queued) = RingBuffer::new(2);
        (
            Callback {
                samples,
                blocks,
                state: Arc::new(AtomicU8::new(RUNNING)),
                format: SampleFormat::Float32,
            },
            heard,
            queued,
        )
    }

    fn hand_over(samples: &[f32], host_time: u64, context: &mut Callback) {
        let input = cat::AudioBufList {
            number_buffers: 1,
            buffers: [cat::AudioBuf {
                number_channels: 1,
                data_bytes_size: size_of_val(samples) as u32,
                data: samples.as_ptr().cast_mut().cast(),
            }],
        };
        let time = cat::AudioTimeStamp::with_host_time(host_time);
        // SAFETY: The buffer points to the live samples, which are only read.
        unsafe { receive_buffer(&input, &time, context) };
    }

    #[test]
    fn a_block_keeps_its_samples_and_the_time_they_were_heard() {
        let (mut context, mut heard, mut blocks) = callback(4);

        hand_over(&[0.25, -0.5], 42, &mut context);

        let block = blocks.pop().unwrap();
        assert_eq!((block.host_time, block.samples), (42, 2));
        assert_eq!((heard.pop(), heard.pop()), (Ok(0.25), Ok(-0.5)));
    }

    #[test]
    fn an_overflow_is_reported_without_losing_order() {
        let (mut context, mut heard, mut blocks) = callback(2);

        hand_over(&[0.25, -0.5, 0.75], 1, &mut context);

        assert_eq!((heard.pop(), heard.pop()), (Ok(0.25), Ok(-0.5)));
        assert!(blocks.pop().is_err(), "a partial block is never announced");
        assert!(check_callback(&context.state).is_err());
    }

    #[test]
    fn what_was_queued_before_an_overflow_is_read_first() {
        let (mut context, samples, blocks) = callback(2);
        let mut tap = Tap {
            registration: None,
            samples,
            blocks,
            unread: None,
            state: Arc::clone(&context.state),
            format: cat::AudioStreamBasicDesc::common_f32(48_000.0, 1, true),
            checked: Instant::now(),
            scope: Scope::App("test.app".to_owned()),
            processes: Vec::new(),
            changes_seen: PROCESS_CHANGES.load(Ordering::Acquire),
            is_stale: false,
            _listener: ProcessListener::start().unwrap(),
        };
        hand_over(&[0.25, -0.5], 1, &mut context);
        hand_over(&[0.75], 2, &mut context);

        let mut heard = [0.0; 4];
        assert_eq!(tap.read(&mut heard).unwrap().unwrap().samples, 2);
        assert_eq!(heard[..2], [0.25, -0.5]);
        assert!(tap.read(&mut heard).is_err());
    }

    #[test]
    fn a_context_is_freed_only_once_core_audio_let_go_of_it() {
        extern "C" fn silent(
            _: ca::Device,
            _: &cat::AudioTimeStamp,
            _: &cat::AudioBufList<1>,
            _: &cat::AudioTimeStamp,
            _: &mut cat::AudioBufList<1>,
            _: &cat::AudioTimeStamp,
            _: Option<&mut c_void>,
        ) -> os::Status {
            os::Status::NO_ERR
        }
        let uses_after = |registered: Option<ca::DeviceIoProcId>| {
            let (context, _heard, _queued) = callback(2);
            let state = Arc::clone(&context.state);
            drop(Registration {
                reader: ManuallyDrop::new(TapReader::of_a_gone_device()),
                state: Arc::clone(&state),
                context: Box::into_raw(Box::new(context)),
                callback: registered,
            });
            Arc::strong_count(&state) - 1
        };

        assert_eq!(uses_after(None), 0);
        assert_eq!(uses_after(Some(silent)), 1, "it may still be called");
    }

    #[test]
    fn a_closed_callback_takes_no_samples() {
        let (mut context, mut heard, _blocks) = callback(2);
        context.state.store(CLOSED, Ordering::Release);

        hand_over(&[0.25], 1, &mut context);

        assert!(heard.pop().is_err());
        assert!(check_callback(&context.state).is_ok());
    }

    #[test]
    fn invalid_buffers_samples_and_times_are_rejected() {
        let mut sample = f32::NAN;
        let valid = cat::AudioBuf {
            number_channels: 1,
            data_bytes_size: 4,
            data: std::ptr::from_mut(&mut sample).cast(),
        };
        let timed = cat::AudioTimeStamp::with_host_time(1);
        let untimed = cat::AudioTimeStamp::with_sample_time(1.0);
        let mut quiet = 0.0_f32;
        for (buffer, time) in [
            (
                cat::AudioBuf {
                    data: std::ptr::null_mut(),
                    ..valid
                },
                &timed,
            ),
            (
                cat::AudioBuf {
                    data_bytes_size: 3,
                    ..valid
                },
                &timed,
            ),
            (
                cat::AudioBuf {
                    number_channels: 2,
                    ..valid
                },
                &timed,
            ),
            (valid, &timed),
            (
                cat::AudioBuf {
                    data: std::ptr::from_mut(&mut quiet).cast(),
                    ..valid
                },
                &untimed,
            ),
        ] {
            let (mut context, _heard, _blocks) = callback(4);
            let input = cat::AudioBufList {
                number_buffers: 1,
                buffers: [buffer],
            };
            // SAFETY: Non-null buffers reference live samples. Malformed sizes are
            // rejected before dereferencing and never exceed the allocation.
            unsafe { receive_buffer(&input, time, &mut context) };
            assert_eq!(context.state.load(Ordering::Acquire), INVALID_BUFFER);
        }
    }

    #[test]
    fn format_validation_rejects_stereo_and_non_pcm() {
        let mut format = cat::AudioStreamBasicDesc::common_f32(48_000.0, 1, true);
        assert!(SampleFormat::from_description(&format).is_ok());
        format.channels_per_frame = 2;
        assert!(SampleFormat::from_description(&format).is_err());
        format.channels_per_frame = 1;
        format.bytes_per_frame = 0;
        assert!(SampleFormat::from_description(&format).is_err());
        format = cat::AudioStreamBasicDesc::common_f32(48_000.0, 1, true);
        format.format = cat::AudioFormat::default();
        assert!(SampleFormat::from_description(&format).is_err());
    }

    #[test]
    fn native_samples_convert_without_alignment_assumptions() {
        assert_eq!(SampleFormat::Float32.sample(&0.25_f32.to_ne_bytes()), 0.25);
        assert_eq!(
            SampleFormat::Float64.sample(&(-0.5_f64).to_ne_bytes()),
            -0.5
        );
        assert_eq!(SampleFormat::Int16.sample(&i16::MIN.to_ne_bytes()), -1.0);
        assert_eq!(SampleFormat::Int32.sample(&i32::MIN.to_ne_bytes()), -1.0);
    }
}
