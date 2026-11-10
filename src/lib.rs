//! Local audio device I/O with JACK on Linux and AUHAL on macOS.
//!
//! Open and control streams off the real-time thread. A callback must not allocate,
//! free, lock, perform I/O, block, or panic. Dropping a stream retires its callback.
//! If native teardown cannot prove retirement, the macOS backend leaks the complete
//! ownership cluster rather than freeing memory that the device can still use.

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
};

#[allow(unsafe_code)]
mod ffi;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
use ffi::macos as backend;
#[cfg(target_os = "linux")]
use linux as backend;
mod buffers;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("quanta-audio-io supports Linux and macOS only");

/// The largest number of channels in each direction.
pub const MAX_CHANNELS: u16 = 128;
/// The largest callback size supported without buffer allocation.
pub const MAX_BUFFER_FRAMES: u32 = 8192;

/// A backend device identifier. `CoreAudio` identifiers last for the device object's life.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceId {
    /// The current JACK server, selected by `JACK_DEFAULT_SERVER`.
    Jack,
    /// A `CoreAudio` device object.
    CoreAudio(u32),
}

/// A known range of sample rates, in hertz.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SampleRateRange {
    /// The lowest supported rate.
    pub minimum: f64,
    /// The highest supported rate.
    pub maximum: f64,
}

/// A known range of buffer sizes, in frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BufferSizeRange {
    /// The smallest supported buffer.
    pub minimum: u32,
    /// The largest supported buffer.
    pub maximum: u32,
}

/// Device metadata. JACK exposes its server and physical ports, not hardware devices.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    /// The identifier used in a stream configuration.
    pub id: DeviceId,
    /// The stable device UID, or JACK server name. Persist this instead of `id`.
    pub uid: String,
    /// The device's display name.
    pub name: String,
    /// The available capture channels.
    pub input_channels: u32,
    /// The available playback channels.
    pub output_channels: u32,
    /// Known supported rates. An empty vector means unknown.
    pub sample_rates: Vec<SampleRateRange>,
    /// Known supported buffer sizes. `None` means unknown.
    pub buffer_sizes: Option<BufferSizeRange>,
    /// Whether this is the default capture device.
    pub is_default_input: bool,
    /// Whether this is the default playback device.
    pub is_default_output: bool,
}

/// Requested stream settings. JACK fixes the rate and buffer size at the server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamConfig {
    /// A device identifier, or the backend's default device.
    pub device: Option<DeviceId>,
    /// The required sample rate, in hertz.
    pub sample_rate: u32,
    /// A buffer-size request, in frames. Read the actual size from `Stream::info`.
    pub frames_per_buffer: u32,
    /// The number of capture channels.
    pub input_channels: u16,
    /// The number of playback channels.
    pub output_channels: u16,
    /// Connect JACK ports to physical ports in order. Ignored on macOS.
    pub auto_connect: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            device: None,
            sample_rate: 48_000,
            frames_per_buffer: 128,
            input_channels: 0,
            output_channels: 2,
            auto_connect: true,
        }
    }
}

impl StreamConfig {
    /// Checks settings without opening a device.
    ///
    /// # Errors
    /// Returns `InvalidConfig` for a zero rate, invalid buffer size, or invalid channel count.
    pub fn validate(&self) -> Result<(), Error> {
        if self.sample_rate == 0 {
            return Err(Error::InvalidConfig(ConfigError::ZeroSampleRate));
        }
        if self.frames_per_buffer == 0 || self.frames_per_buffer > MAX_BUFFER_FRAMES {
            return Err(Error::InvalidConfig(ConfigError::BufferSize));
        }
        if self.input_channels == 0 && self.output_channels == 0 {
            return Err(Error::InvalidConfig(ConfigError::NoChannels));
        }
        if self.input_channels > MAX_CHANNELS || self.output_channels > MAX_CHANNELS {
            return Err(Error::InvalidConfig(ConfigError::ChannelCount));
        }
        Ok(())
    }
}

/// A configuration validation failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigError {
    /// A sample rate must be positive.
    ZeroSampleRate,
    /// A buffer size must be in `1..=MAX_BUFFER_FRAMES`.
    BufferSize,
    /// At least one direction needs a channel.
    NoChannels,
    /// A direction exceeds `MAX_CHANNELS`.
    ChannelCount,
}

/// A stream operation that can fail.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    /// Read device metadata.
    Enumerate,
    /// Read or request a device format.
    Configure,
    /// Open the native stream.
    Open,
    /// Start the stream.
    Start,
    /// Stop the stream.
    Stop,
    /// Retire callbacks and release native resources.
    Retire,
    /// Connect JACK ports.
    Connect,
    /// Obtain or join an audio workgroup.
    Workgroup,
    /// Create or remove an aggregate device.
    Aggregate,
}

/// A typed device or stream failure.
#[derive(Debug)]
pub enum Error {
    /// Settings are invalid before a device is opened.
    InvalidConfig(ConfigError),
    /// A device belongs to another backend.
    WrongBackend,
    /// The JACK server's rate differs from the required rate.
    SampleRateMismatch {
        /// The required rate, in hertz.
        requested: u32,
        /// The server's actual rate, in hertz.
        actual: u32,
    },
    /// The backend cannot use the requested channel or buffer geometry.
    UnsupportedFormat,
    /// A selected device or physical port is unavailable.
    DeviceUnavailable,
    /// No JACK server is running. The library never starts one.
    ServerUnavailable,
    /// A failed stream cannot restart. Open a new stream instead.
    StreamFailed(FailureReason),
    /// A JACK library operation failed.
    #[cfg(target_os = "linux")]
    Jack {
        /// The operation that failed.
        operation: Operation,
        /// The JACK error.
        source: jack::Error,
    },
    /// A `CoreAudio` or audio-workgroup operation failed.
    Native {
        /// The operation that failed.
        operation: Operation,
        /// The native status code.
        status: i32,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(reason) => write!(f, "invalid audio configuration: {reason:?}"),
            Self::WrongBackend => f.write_str("device belongs to another audio backend"),
            Self::SampleRateMismatch { requested, actual } => write!(
                f,
                "requested {requested} Hz, but the JACK server runs at {actual} Hz"
            ),
            Self::UnsupportedFormat => f.write_str("unsupported channel count or buffer geometry"),
            Self::DeviceUnavailable => f.write_str("audio device or physical port is unavailable"),
            Self::ServerUnavailable => f.write_str("no JACK server is running"),
            Self::StreamFailed(reason) => {
                write!(f, "audio stream failed: {reason:?}; open a new stream")
            }
            #[cfg(target_os = "linux")]
            Self::Jack { operation, source } => write!(f, "JACK {operation:?}: {source}"),
            Self::Native { operation, status } => {
                write!(f, "CoreAudio {operation:?}: status {status}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Jack { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// A timestamp at the start of an audio block, in backend monotonic nanoseconds.
/// JACK and `CoreAudio` have separate clock epochs. This is not wall-clock time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostTimestamp {
    /// Nanoseconds from the backend's monotonic clock epoch.
    pub nanoseconds: u64,
}

/// A borrowed planar audio block. Playback samples start at zero.
/// All channel slices have exactly `frames()` samples and cannot outlive the callback.
pub struct AudioBlock<'a> {
    inputs: &'a [Vec<f32>],
    outputs: &'a mut [Vec<f32>],
    frames: usize,
    sample_time: u64,
    host_timestamp: HostTimestamp,
}

impl AudioBlock<'_> {
    /// Returns the number of frames in each channel.
    pub const fn frames(&self) -> usize {
        self.frames
    }
    /// Returns the capture channel count.
    pub fn input_channels(&self) -> usize {
        self.inputs.len()
    }
    /// Returns the playback channel count.
    pub fn output_channels(&self) -> usize {
        self.outputs.len()
    }
    /// Returns one capture channel, or `None` for an invalid channel index.
    pub fn input(&self, channel: usize) -> Option<&[f32]> {
        self.inputs
            .get(channel)
            .map(|samples| &samples[..self.frames])
    }
    /// Returns one playback channel, or `None` for an invalid channel index.
    pub fn output(&mut self, channel: usize) -> Option<&mut [f32]> {
        self.outputs
            .get_mut(channel)
            .map(|samples| &mut samples[..self.frames])
    }
    /// Returns a stream-local sample counter for the first frame of this block.
    /// It continues across stop/start and advances by the number of delivered frames.
    pub const fn sample_time(&self) -> u64 {
        self.sample_time
    }
    /// Returns the host timestamp for the first frame of this block.
    pub const fn host_timestamp(&self) -> HostTimestamp {
        self.host_timestamp
    }
}

/// Processes blocks on the backend's real-time thread.
/// Do not allocate, free, lock, block, perform I/O, or panic in `process`.
/// A panic on macOS aborts; JACK's callback adapter stops the client on a panic.
pub trait Callback: Send + 'static {
    /// Processes one block. Unwritten playback samples remain silent.
    fn process(&mut self, block: AudioBlock<'_>);
}

/// A failure reported from the real-time side without locks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum FailureReason {
    /// The JACK server stopped or disconnected the client.
    ServerShutdown = 2,
    /// The selected device was removed.
    DeviceLost = 3,
    /// The device or server changed sample rate or buffer geometry.
    FormatChanged = 4,
    /// The server requested more than `MAX_BUFFER_FRAMES` frames.
    BufferTooLarge = 5,
    /// A native operation failed or the callback geometry was invalid.
    BackendFailure = 6,
}

/// The state published by an audio stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamState {
    /// Open, but not running user callbacks. JACK's adapter still outputs silence.
    Stopped,
    /// Processing audio blocks.
    Running,
    /// Failed. The host must open a new stream to recover.
    Failed(FailureReason),
}

#[derive(Default)]
struct AtomicCounters {
    callbacks: AtomicU64,
    xruns: AtomicU64,
    state: AtomicU32,
    frames: AtomicU32,
    #[cfg(target_os = "linux")]
    sample_rate: AtomicU32,
    #[cfg(target_os = "linux")]
    server_shutdown: std::sync::atomic::AtomicBool,
}

/// A cloneable, lock-free telemetry handle. Its counters remain valid after stream drop.
#[derive(Clone, Default)]
pub struct Counters(Arc<AtomicCounters>);

/// A telemetry snapshot. Fields are atomic reads, not a coherent multi-field transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CounterSnapshot {
    /// The number of delivered audio blocks.
    pub callbacks: u64,
    /// The number of JACK xruns or `CoreAudio` overloads.
    pub xruns: u64,
    /// The current stream state, including a latched failure reason.
    pub state: StreamState,
}

impl Counters {
    /// Reads telemetry without locks or allocation.
    pub fn snapshot(&self) -> CounterSnapshot {
        let state = match self.0.state.load(Ordering::Acquire) {
            0 => StreamState::Stopped,
            1 => StreamState::Running,
            2 => StreamState::Failed(FailureReason::ServerShutdown),
            3 => StreamState::Failed(FailureReason::DeviceLost),
            4 => StreamState::Failed(FailureReason::FormatChanged),
            5 => StreamState::Failed(FailureReason::BufferTooLarge),
            _ => StreamState::Failed(FailureReason::BackendFailure),
        };
        CounterSnapshot {
            callbacks: self.0.callbacks.load(Ordering::Relaxed),
            xruns: self.0.xruns.load(Ordering::Relaxed),
            state,
        }
    }

    fn fail(&self, reason: FailureReason) {
        // Keep the first failure, even if teardown later reports another error.
        let _ = self
            .0
            .state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state < 2).then_some(reason as u32)
            });
    }

    fn stopped(&self) {
        let _ = self
            .0
            .state
            .compare_exchange(1, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// A latency range reported by the backend, in sample frames.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Latency {
    /// The shortest reported latency.
    pub minimum_frames: u32,
    /// The longest reported latency.
    pub maximum_frames: u32,
}

/// Actual stream settings and reported directional latency.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamInfo {
    /// The selected backend device.
    pub device: DeviceId,
    /// The actual rate, in hertz.
    pub sample_rate: u32,
    /// The current buffer size, in frames. JACK can change this while running.
    pub frames_per_buffer: u32,
    /// Capture latency reported by the backend. This excludes app DSP latency.
    pub input_latency: Latency,
    /// Playback latency reported by the backend. This excludes app DSP latency.
    pub output_latency: Latency,
}

/// An opened stream. Control it and drop it off the real-time thread.
pub struct Stream {
    inner: backend::Stream,
}

impl Stream {
    /// Opens a stopped stream and prepares all callback storage.
    ///
    /// # Errors
    /// Returns a configuration, device, rate, or native setup error.
    pub fn open(config: StreamConfig, callback: impl Callback) -> Result<Self, Error> {
        config.validate()?;
        backend::Stream::open(config, Box::new(callback)).map(|inner| Self { inner })
    }
    /// Starts callbacks. Starting a running stream has no effect.
    ///
    /// # Errors
    /// Returns a native start error or the stream's latched failure.
    pub fn start(&mut self) -> Result<(), Error> {
        self.inner.start()
    }
    /// Stops user callbacks and waits for them to return. Their storage stays owned.
    /// Stopping a stopped stream has no effect. A failed stream keeps its failure state.
    /// JACK keeps its ports connected and runs a silent adapter until stream drop.
    ///
    /// # Errors
    /// Returns a native stop error or a bounded callback-quiescence timeout.
    pub fn stop(&mut self) -> Result<(), Error> {
        self.inner.stop()
    }
    /// Reads actual settings and latency. This is a control-thread operation.
    /// After a JACK server shutdown, latency reads as zero.
    pub fn info(&self) -> StreamInfo {
        self.inner.info()
    }
    /// Returns a lock-free telemetry handle that can move to another thread.
    pub fn counters(&self) -> Counters {
        self.inner.counters()
    }
    /// Obtains the device's I/O workgroup. Linux returns `Ok(None)`.
    /// This is a control-thread operation.
    ///
    /// # Errors
    /// Returns a native query error or a terminal stream error.
    pub fn workgroup(&self) -> Result<Option<Workgroup>, Error> {
        self.inner.workgroup()
    }
    /// Returns JACK's I/O real-time priority, or `None` without real-time scheduling.
    /// macOS returns `None`; use the device's workgroup instead.
    pub fn real_time_priority(&self) -> Option<i32> {
        self.inner.real_time_priority()
    }
    /// Returns this stream's registered JACK port names. macOS returns empty lists.
    pub fn port_names(&self) -> &PortNames {
        self.inner.port_names()
    }
    /// Connects two JACK ports by full name. This is a control-thread operation.
    ///
    /// # Errors
    /// Returns `WrongBackend` on macOS, or a JACK connection error on Linux.
    /// After a JACK server shutdown, returns `StreamFailed(ServerShutdown)`.
    pub fn connect(&self, source: &str, destination: &str) -> Result<(), Error> {
        self.inner.connect(source, destination)
    }
}

/// Names of the registered JACK audio ports, in channel order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PortNames {
    /// Capture destinations owned by the stream.
    pub inputs: Vec<String>,
    /// Playback sources owned by the stream.
    pub outputs: Vec<String>,
}

/// An owned reference to a device's IO-thread workgroup.
/// Obtain it off the real-time thread. On Linux it is a no-op handle.
pub struct Workgroup {
    #[cfg(target_os = "macos")]
    inner: ffi::macos::Workgroup,
}

impl Workgroup {
    /// Joins the calling thread. Dropping the guard leaves on that same thread.
    /// Call this before starting the thread's real-time processing loop.
    ///
    /// # Errors
    /// Returns a native workgroup error if the thread cannot join.
    pub fn join_current_thread(&self) -> Result<WorkgroupMembership<'_>, Error> {
        #[cfg(target_os = "macos")]
        {
            self.inner
                .join()
                .map(|inner| WorkgroupMembership { _inner: inner })
        }
        #[cfg(target_os = "linux")]
        {
            Ok(WorkgroupMembership {
                thread_bound: std::marker::PhantomData,
            })
        }
    }
}

/// Thread-bound workgroup membership. It must be dropped on the joining thread.
pub struct WorkgroupMembership<'a> {
    #[cfg(target_os = "macos")]
    _inner: ffi::macos::Membership<'a>,
    #[cfg(target_os = "linux")]
    thread_bound: std::marker::PhantomData<(&'a Workgroup, std::rc::Rc<()>)>,
}

/// One member device of an [`Aggregate`]. Members are in channel order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AggregateMember {
    /// The member's stable device UID.
    pub uid: String,
    /// The capture channels that the member adds to the aggregate.
    pub input_channels: u32,
    /// The playback channels that the member adds to the aggregate.
    pub output_channels: u32,
}

/// A private aggregate device: several devices that a stream opens as one (macOS only).
///
/// The first device is the clock. `CoreAudio` corrects the drift of the other devices
/// against it. The channels of the aggregate are the channels of each member in turn.
/// Only this process sees the device, and `enumerate_devices` does not list it.
/// Dropping the value removes the device: drop every stream on it first.
pub struct Aggregate {
    #[cfg(target_os = "macos")]
    inner: ffi::macos::Aggregate,
    #[cfg(target_os = "linux")]
    never: std::convert::Infallible,
}

impl Aggregate {
    /// Makes one device from `clock` and `others`, in that channel order.
    /// This is a control-thread operation: it waits up to 2 s until the device is ready.
    /// The devices should run at one nominal rate already: a stream that requests
    /// another rate on the aggregate changes the rate of every member.
    ///
    /// # Errors
    /// Returns `WrongBackend` on Linux or for a JACK identifier, `DeviceUnavailable` for a
    /// device that is gone, or a native `Aggregate` error, also when the device is not
    /// ready in time.
    pub fn create(clock: DeviceId, others: &[DeviceId]) -> Result<Self, Error> {
        #[cfg(target_os = "macos")]
        {
            ffi::macos::Aggregate::create(clock, others).map(|inner| Self { inner })
        }
        #[cfg(target_os = "linux")]
        {
            let _ = (clock, others);
            Err(Error::WrongBackend)
        }
    }

    /// The aggregate as a device: pass `info().id` in a `StreamConfig`.
    pub fn info(&self) -> &DeviceInfo {
        #[cfg(target_os = "macos")]
        {
            self.inner.info()
        }
        #[cfg(target_os = "linux")]
        match self.never {}
    }

    /// The members that the aggregate has, in channel order, with the channels that each
    /// one adds. A member that `CoreAudio` did not take is not in the list.
    pub fn members(&self) -> &[AggregateMember] {
        #[cfg(target_os = "macos")]
        {
            self.inner.members()
        }
        #[cfg(target_os = "linux")]
        match self.never {}
    }
}

/// Lists devices without starting callbacks. This is a control-thread operation.
/// On macOS, aggregates made by [`Aggregate::create`] are not listed.
///
/// # Errors
/// Returns a backend discovery error. JACK never starts a server automatically.
pub fn enumerate_devices() -> Result<Vec<DeviceInfo>, Error> {
    backend::enumerate_devices()
}

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

/// Performance-core count on macOS, or None when the OS does not report it.
/// Call this off the audio thread.
pub fn performance_cores() -> Option<u16> {
    #[cfg(target_os = "macos")]
    {
        ffi::performance_cores()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_rejects_invalid_geometry() {
        let base = StreamConfig::default();
        assert!(base.validate().is_ok());
        for (config, reason) in [
            (
                StreamConfig {
                    sample_rate: 0,
                    ..base
                },
                ConfigError::ZeroSampleRate,
            ),
            (
                StreamConfig {
                    frames_per_buffer: 0,
                    ..base
                },
                ConfigError::BufferSize,
            ),
            (
                StreamConfig {
                    frames_per_buffer: MAX_BUFFER_FRAMES + 1,
                    ..base
                },
                ConfigError::BufferSize,
            ),
            (
                StreamConfig {
                    input_channels: 0,
                    output_channels: 0,
                    ..base
                },
                ConfigError::NoChannels,
            ),
            (
                StreamConfig {
                    input_channels: MAX_CHANNELS + 1,
                    ..base
                },
                ConfigError::ChannelCount,
            ),
            (
                StreamConfig {
                    output_channels: MAX_CHANNELS + 1,
                    ..base
                },
                ConfigError::ChannelCount,
            ),
        ] {
            assert!(
                matches!(config.validate(), Err(Error::InvalidConfig(found)) if found == reason)
            );
        }
        assert!(
            StreamConfig {
                input_channels: MAX_CHANNELS,
                output_channels: 0,
                frames_per_buffer: MAX_BUFFER_FRAMES,
                ..base
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn failures_are_latched_across_stop() {
        let counters = Counters::default();
        counters.0.state.store(1, Ordering::Release);
        counters.fail(FailureReason::DeviceLost);
        counters.fail(FailureReason::BackendFailure);
        counters.stopped();
        assert_eq!(
            counters.snapshot().state,
            StreamState::Failed(FailureReason::DeviceLost)
        );
    }
}
