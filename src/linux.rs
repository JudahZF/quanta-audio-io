use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    BufferSizeRange, Callback, Counters, DeviceId, DeviceInfo, Error, FailureReason, HostTimestamp,
    Latency, MAX_BUFFER_FRAMES, Operation, PortNames, SampleRateRange, StreamConfig, StreamInfo,
    StreamState, Workgroup, buffers::Buffers, ffi::Notifications,
};
use jack::{
    AudioIn, AudioOut, Client, ClientOptions, Control, LatencyType, Port, PortFlags, ProcessScope,
};

const STOP_TIMEOUT: Duration = Duration::from_secs(1);

fn jack_error(operation: Operation, source: jack::Error) -> Error {
    Error::Jack { operation, source }
}

/// Opens a client without starting a server. A missing server is
/// [`Error::ServerUnavailable`], so apps can tell the user how to start one.
fn open_client(name: &str, operation: Operation) -> Result<Client, Error> {
    match Client::new(name, ClientOptions::NO_START_SERVER) {
        Ok((client, _)) => Ok(client),
        Err(jack::Error::ClientError(status))
            if status.contains(jack::ClientStatus::SERVER_FAILED) =>
        {
            Err(Error::ServerUnavailable)
        }
        Err(error) => Err(jack_error(operation, error)),
    }
}

pub(crate) fn enumerate_devices() -> Result<Vec<DeviceInfo>, Error> {
    let client = open_client("quanta_audio_discovery", Operation::Enumerate)?;
    let input_channels = client
        .ports(
            None,
            Some("32 bit float mono audio"),
            PortFlags::IS_PHYSICAL | PortFlags::IS_OUTPUT,
        )
        .len();
    let output_channels = client
        .ports(
            None,
            Some("32 bit float mono audio"),
            PortFlags::IS_PHYSICAL | PortFlags::IS_INPUT,
        )
        .len();
    let rate = f64::from(client.sample_rate());
    let frames = client.buffer_size();
    Ok(vec![DeviceInfo {
        id: DeviceId::Jack,
        uid: std::env::var("JACK_DEFAULT_SERVER").unwrap_or_else(|_| "default".into()),
        name: "JACK server".into(),
        input_channels: u32::try_from(input_channels).map_err(|_| Error::UnsupportedFormat)?,
        output_channels: u32::try_from(output_channels).map_err(|_| Error::UnsupportedFormat)?,
        sample_rates: vec![SampleRateRange {
            minimum: rate,
            maximum: rate,
        }],
        buffer_sizes: Some(BufferSizeRange {
            minimum: frames,
            maximum: frames,
        }),
        is_default_input: true,
        is_default_output: true,
    }])
}

#[derive(Default)]
struct StopHandshake {
    requested: AtomicU64,
    acknowledged: AtomicU64,
}

struct Handler {
    callback: Box<dyn Callback>,
    inputs: Vec<Port<AudioIn>>,
    outputs: Vec<Port<AudioOut>>,
    buffers: Buffers,
    counters: Counters,
    stop: Arc<StopHandshake>,
    sample_time: u64,
}

impl jack::ProcessHandler for Handler {
    fn process(&mut self, client: &Client, scope: &ProcessScope) -> Control {
        // Acquire the epoch before the state. A new epoch publishes the stopped state.
        let stop_epoch = self.stop.requested.load(Ordering::Acquire);
        let frames = scope.n_frames() as usize;
        self.counters
            .0
            .frames
            .store(scope.n_frames(), Ordering::Relaxed);
        if frames == 0 || frames > MAX_BUFFER_FRAMES as usize {
            self.counters.fail(FailureReason::BufferTooLarge);
        }
        if self.counters.0.state.load(Ordering::Acquire) != 1 {
            for output in &mut self.outputs {
                output.as_mut_slice(scope).fill(0.0);
            }
            // No user callback from an earlier epoch can remain on this process thread.
            self.stop.acknowledged.store(stop_epoch, Ordering::Release);
            return Control::Continue;
        }
        for (port, buffer) in self.inputs.iter().zip(&mut self.buffers.inputs) {
            buffer[..frames].copy_from_slice(port.as_slice(scope));
        }
        let microseconds = scope
            .cycle_times()
            .map_or_else(|_| client.time(), |time| time.current_usecs);
        self.buffers.process(
            self.callback.as_mut(),
            frames,
            self.sample_time,
            HostTimestamp {
                nanoseconds: microseconds.saturating_mul(1000),
            },
        );
        for (port, buffer) in self.outputs.iter_mut().zip(&self.buffers.outputs) {
            port.as_mut_slice(scope).copy_from_slice(&buffer[..frames]);
        }
        self.sample_time = self.sample_time.wrapping_add(u64::from(scope.n_frames()));
        self.counters.0.callbacks.fetch_add(1, Ordering::Relaxed);
        Control::Continue
    }

    fn buffer_size(&mut self, _: &Client, frames: jack::Frames) -> Control {
        self.counters.0.frames.store(frames, Ordering::Relaxed);
        if frames == 0 || frames > MAX_BUFFER_FRAMES {
            self.counters.fail(FailureReason::BufferTooLarge);
        }
        Control::Continue
    }
}

/// Sole owner of a stream's activated JACK client. Stream code reaches JACK only
/// through [`ActiveClient::live`], so it cannot call a client that jack2 may have
/// freed, and nothing outside this module can call `AsyncClient::deactivate`.
mod native {
    use std::sync::atomic::Ordering;

    use jack::{AsyncClient, Client};

    use super::{Handler, jack_error};
    use crate::{Counters, Error, Operation, ffi::Notifications};

    pub(super) struct ActiveClient {
        // Never call AsyncClient::deactivate: jack 0.13.5 leaves notification
        // callbacks registered with freed handler memory. `None` only inside drop.
        active: Option<AsyncClient<Notifications, Handler>>,
        counters: Counters,
    }

    impl ActiveClient {
        /// Activates `client`. JACK runs silent adapter callbacks while the
        /// public stream is stopped.
        pub(super) fn activate(
            client: Client,
            notifications: Notifications,
            handler: Handler,
        ) -> Result<Self, Error> {
            let counters = notifications.counters.clone();
            let active = client
                .activate_async(notifications, handler)
                .map_err(|error| jack_error(Operation::Open, error))?;
            Ok(Self {
                active: Some(active),
                counters,
            })
        }

        /// The native client while its server runs. After a server shutdown, jack2
        /// closes and frees every dead client when the process opens a new client,
        /// so a dead stream must never call JACK again.
        pub(super) fn live(&self) -> Option<&Client> {
            if self.counters.0.server_shutdown.load(Ordering::SeqCst) {
                return None;
            }
            self.active.as_ref().map(AsyncClient::as_client)
        }
    }

    impl Drop for ActiveClient {
        fn drop(&mut self) {
            let Some(active) = self.active.take() else {
                return;
            };
            if self.counters.0.server_shutdown.load(Ordering::SeqCst) {
                // jack2 may already have freed this client (see `live`), and
                // AsyncClient's drop would deactivate it. Leak the client and its
                // callback context: the dead server never calls them again.
                std::mem::forget(active);
            }
            // Otherwise AsyncClient's drop deactivates and closes the client
            // before it frees the callback context.
        }
    }
}

pub(crate) struct Stream {
    client: native::ActiveClient,
    counters: Counters,
    stop: Arc<StopHandshake>,
    names: PortNames,
}

impl Stream {
    pub(crate) fn open(config: StreamConfig, callback: Box<dyn Callback>) -> Result<Self, Error> {
        if matches!(config.device, Some(DeviceId::CoreAudio(_))) {
            return Err(Error::WrongBackend);
        }
        let client = open_client("quanta_audio", Operation::Open)?;
        let sample_rate = client.sample_rate();
        if sample_rate != config.sample_rate {
            return Err(Error::SampleRateMismatch {
                requested: config.sample_rate,
                actual: sample_rate,
            });
        }
        let frames = client.buffer_size();
        if frames == 0 || frames > MAX_BUFFER_FRAMES {
            return Err(Error::UnsupportedFormat);
        }
        let mut inputs = Vec::with_capacity(usize::from(config.input_channels));
        let mut outputs = Vec::with_capacity(usize::from(config.output_channels));
        let mut names = PortNames::default();
        for channel in 0..config.input_channels {
            let port = client
                .register_port(&format!("input_{}", channel + 1), AudioIn::default())
                .map_err(|error| jack_error(Operation::Open, error))?;
            names.inputs.push(
                port.name()
                    .map_err(|error| jack_error(Operation::Open, error))?,
            );
            inputs.push(port);
        }
        for channel in 0..config.output_channels {
            let port = client
                .register_port(&format!("output_{}", channel + 1), AudioOut::default())
                .map_err(|error| jack_error(Operation::Open, error))?;
            names.outputs.push(
                port.name()
                    .map_err(|error| jack_error(Operation::Open, error))?,
            );
            outputs.push(port);
        }
        let mut connections = Vec::new();
        if config.auto_connect {
            let capture = client.ports(
                None,
                Some("32 bit float mono audio"),
                PortFlags::IS_PHYSICAL | PortFlags::IS_OUTPUT,
            );
            let playback = client.ports(
                None,
                Some("32 bit float mono audio"),
                PortFlags::IS_PHYSICAL | PortFlags::IS_INPUT,
            );
            if capture.len() < inputs.len() || playback.len() < outputs.len() {
                return Err(Error::DeviceUnavailable);
            }
            for (source, destination) in capture.into_iter().zip(&names.inputs) {
                connections.push((source, destination.clone()));
            }
            for (source, destination) in names.outputs.iter().zip(playback) {
                connections.push((source.clone(), destination));
            }
        }
        let counters = Counters::default();
        counters.0.frames.store(frames, Ordering::Relaxed);
        counters.0.sample_rate.store(sample_rate, Ordering::Relaxed);
        let stop = Arc::new(StopHandshake::default());
        let handler = Handler {
            callback,
            inputs,
            outputs,
            buffers: Buffers::new(config.input_channels, config.output_channels),
            counters: counters.clone(),
            stop: stop.clone(),
            sample_time: 0,
        };
        let notification = Notifications {
            counters: counters.clone(),
            sample_rate,
        };
        let stream = Self {
            client: native::ActiveClient::activate(client, notification, handler)?,
            counters,
            stop,
            names,
        };
        for (source, destination) in connections {
            stream.connect(&source, &destination)?;
        }
        Ok(stream)
    }

    pub(crate) fn start(&mut self) -> Result<(), Error> {
        let _ = self
            .counters
            .0
            .state
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst);
        // Check after publishing Running so a concurrent shutdown cannot be missed.
        if self.counters.0.server_shutdown.load(Ordering::SeqCst) {
            self.counters.fail(FailureReason::ServerShutdown);
        }
        match self.counters.snapshot().state {
            StreamState::Failed(reason) => Err(Error::StreamFailed(reason)),
            _ => Ok(()),
        }
    }

    pub(crate) fn stop(&mut self) -> Result<(), Error> {
        if self.counters.snapshot().state == StreamState::Stopped {
            return Ok(());
        }
        self.counters.stopped();
        let epoch = self
            .stop
            .requested
            .fetch_add(1, Ordering::Release)
            .wrapping_add(1);
        let deadline = Instant::now() + STOP_TIMEOUT;
        while self.stop.acknowledged.load(Ordering::Acquire) != epoch {
            if Instant::now() >= deadline {
                self.counters.fail(FailureReason::BackendFailure);
                return Err(Error::StreamFailed(FailureReason::BackendFailure));
            }
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    pub(crate) fn connect(&self, source: &str, destination: &str) -> Result<(), Error> {
        if source.contains('\0') || destination.contains('\0') {
            return Err(Error::DeviceUnavailable);
        }
        self.client
            .live()
            .ok_or(Error::StreamFailed(FailureReason::ServerShutdown))?
            .connect_ports_by_name(source, destination)
            .map_err(|error| jack_error(Operation::Connect, error))
    }

    pub(crate) fn info(&self) -> StreamInfo {
        let mut input_latency = Latency::default();
        let mut output_latency = Latency::default();
        // A dead server reports zero latency: its ports are gone.
        if let Some(client) = self.client.live() {
            for (names, mode, latency) in [
                (&self.names.inputs, LatencyType::Capture, &mut input_latency),
                (
                    &self.names.outputs,
                    LatencyType::Playback,
                    &mut output_latency,
                ),
            ] {
                for name in names {
                    if let Some(port) = client.port_by_name(name) {
                        let (minimum, maximum) = port.get_latency_range(mode);
                        latency.minimum_frames = latency.minimum_frames.max(minimum);
                        latency.maximum_frames = latency.maximum_frames.max(maximum);
                    }
                }
            }
        }
        StreamInfo {
            device: DeviceId::Jack,
            sample_rate: self.counters.0.sample_rate.load(Ordering::Relaxed),
            frames_per_buffer: self.counters.0.frames.load(Ordering::Relaxed),
            input_latency,
            output_latency,
        }
    }

    pub(crate) fn counters(&self) -> Counters {
        self.counters.clone()
    }
    #[allow(clippy::unused_self, clippy::unnecessary_wraps)] // Platform-neutral backend interface.
    pub(crate) fn workgroup(&self) -> Result<Option<Workgroup>, Error> {
        Ok(None)
    }
    pub(crate) fn real_time_priority(&self) -> Option<i32> {
        self.client.live().and_then(crate::ffi::real_time_priority)
    }
    pub(crate) fn port_names(&self) -> &PortNames {
        &self.names
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Field drop then retires the client; see `native::ActiveClient`.
        self.counters.stopped();
    }
}
