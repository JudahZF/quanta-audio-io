//! Tests against a private JACK dummy server. No test uses the user's audio server.
#![cfg(target_os = "linux")]

use quanta_audio_io::{
    AudioBlock, Callback, DeviceId, Error, FailureReason, Stream, StreamConfig, StreamState,
    enumerate_devices,
};
use std::{
    io,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[allow(unsafe_code)]
#[path = "support/ffi.rs"]
mod allocator;

#[global_allocator]
static ALLOCATOR: allocator::CountingAllocator = allocator::CountingAllocator;

struct Server(Child);

impl Server {
    fn stop(&mut self) -> io::Result<()> {
        if self.0.try_wait()?.is_some() {
            return Ok(());
        }
        // JACK2 must run its shutdown cleanup to release the server-registry slot.
        let pid = self.0.id().to_string();
        let signal = Command::new("kill").args(["-TERM", &pid]).status()?;
        if !signal.success() {
            return Err(io::Error::other(
                "could not stop the private JACK server with SIGTERM",
            ));
        }
        self.0.wait()?;
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("private JACK server cleanup failed: {error}");
        }
    }
}

#[test]
#[ignore = "requires jackd; starts a private named dummy server, never the user's server"]
fn private_jack_server() {
    if std::env::var_os("QA_JACK_CHILD").is_some() {
        client_checks();
        return;
    }
    let name = format!("qa-test-{}", std::process::id());
    let log = std::env::temp_dir().join(format!("{name}.log"));
    let log_file = std::fs::File::create(&log).unwrap();
    let mut server = Server(
        Command::new("jackd")
            .args([
                "--no-realtime",
                "-n",
                &name,
                "-d",
                "dummy",
                "-r",
                "96000",
                "-p",
                "64",
                "-w",
                "667",
            ])
            .stdout(Stdio::from(log_file.try_clone().unwrap()))
            .stderr(Stdio::from(log_file))
            .spawn()
            .expect("jackd must be in the dev shell"),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "private JACK server exited: {}",
            std::fs::read_to_string(&log).unwrap()
        );
        let text = std::fs::read_to_string(&log).unwrap();
        if text.contains("JACK server starting") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "private JACK server did not become ready: {text}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let result = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "private_jack_server",
            "--include-ignored",
            "--nocapture",
        ])
        .env("QA_JACK_CHILD", "1")
        .env("JACK_DEFAULT_SERVER", &name)
        .env("QA_JACK_SERVER_PID", server.0.id().to_string())
        .status()
        .unwrap();
    server
        .stop()
        .expect("private JACK server must exit after SIGTERM");
    assert!(
        result.success(),
        "JACK client checks failed; server log: {}",
        std::fs::read_to_string(&log).unwrap()
    );
    // Keep the log on failure. A successful test needs no persistent artifact.
    std::fs::remove_file(log).unwrap();
}

#[derive(Default)]
struct Observation {
    callbacks: AtomicU64,
    expected_frames: AtomicU32,
    invalid_frames: AtomicU64,
    discontinuities: AtomicU64,
    checked_frames: AtomicU64,
    mismatches: AtomicU64,
    check_loopback: AtomicBool,
    dropped: AtomicBool,
    dropped_on_rt_thread: AtomicBool,
}

struct Loopback {
    observation: Arc<Observation>,
    next_sample: u64,
}

fn sample(time: u64) -> f32 {
    f32::from(u16::try_from(time % 8192).unwrap()) + 1.0
}

impl Callback for Loopback {
    fn process(&mut self, mut block: AudioBlock<'_>) {
        allocator::mark_rt_thread();
        assert_no_alloc::assert_no_alloc(|| {
            let frames = block.frames();
            let time = block.sample_time();
            if u32::try_from(frames).unwrap()
                != self.observation.expected_frames.load(Ordering::Relaxed)
            {
                self.observation
                    .invalid_frames
                    .fetch_add(1, Ordering::Relaxed);
            }
            if time != self.next_sample {
                self.observation
                    .discontinuities
                    .fetch_add(1, Ordering::Relaxed);
            }
            if self.observation.check_loopback.load(Ordering::Acquire) {
                let previous_time = time.saturating_sub(u64::try_from(frames).unwrap());
                for (index, &captured) in block.input(0).unwrap().iter().enumerate() {
                    let expected = sample(previous_time + u64::try_from(index).unwrap());
                    if captured.to_bits() != expected.to_bits() {
                        self.observation.mismatches.fetch_add(1, Ordering::Relaxed);
                    }
                }
                self.observation
                    .checked_frames
                    .fetch_add(u64::try_from(frames).unwrap(), Ordering::Relaxed);
            }
            for (index, output) in block.output(0).unwrap().iter_mut().enumerate() {
                *output = sample(time + u64::try_from(index).unwrap());
            }
            self.next_sample = time + u64::try_from(frames).unwrap();
            self.observation.callbacks.fetch_add(1, Ordering::Release);
        });
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        allocator::ON_RT_THREAD.with(|on_rt| {
            self.observation
                .dropped_on_rt_thread
                .store(on_rt.get(), Ordering::Relaxed);
        });
        self.observation.dropped.store(true, Ordering::Release);
    }
}

fn wait_until(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for JACK state"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[allow(clippy::too_many_lines)] // One private server tests an ordered stream lifecycle.
fn client_checks() {
    // JACK can report readiness before the named server finishes publishing its socket.
    let deadline = Instant::now() + Duration::from_secs(5);
    let devices = loop {
        if let Ok(devices) = enumerate_devices() {
            break devices;
        }
        assert!(
            Instant::now() < deadline,
            "cannot connect to the private JACK server"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].id, DeviceId::Jack);
    assert_eq!(
        devices[0].uid,
        std::env::var("JACK_DEFAULT_SERVER").unwrap()
    );
    assert_eq!(devices[0].input_channels, 2);
    assert_eq!(devices[0].output_channels, 2);
    assert_eq!(
        devices[0].sample_rates[0].minimum.to_bits(),
        96_000.0_f64.to_bits()
    );
    assert_eq!(devices[0].buffer_sizes.unwrap().minimum, 64);
    let config = StreamConfig {
        sample_rate: 96_000,
        frames_per_buffer: 128,
        input_channels: 1,
        output_channels: 1,
        auto_connect: false,
        device: None,
    };
    let observation = Arc::new(Observation::default());
    observation.expected_frames.store(64, Ordering::Relaxed);
    let callback = || Loopback {
        observation: observation.clone(),
        next_sample: 0,
    };
    assert!(matches!(
        Stream::open(
            StreamConfig {
                sample_rate: 48_000,
                ..config
            },
            callback()
        ),
        Err(Error::SampleRateMismatch {
            requested: 48_000,
            actual: 96_000
        })
    ));
    // The callback passed to a failed open is dropped on the control thread.
    assert!(observation.dropped.load(Ordering::Acquire));
    assert!(!observation.dropped_on_rt_thread.load(Ordering::Relaxed));
    observation.dropped.store(false, Ordering::Relaxed);
    let mut stream = Stream::open(config, callback()).unwrap();
    let counters = stream.counters();
    assert_eq!(counters.snapshot().state, StreamState::Stopped);
    assert_eq!(stream.info().sample_rate, 96_000);
    assert_eq!(stream.info().frames_per_buffer, 64); // JACK ignores the 128-frame request.
    assert_eq!(stream.real_time_priority(), None); // The private server is not real time.
    assert!(stream.workgroup().unwrap().is_none());
    stream.start().unwrap();
    stream.start().unwrap(); // Start is idempotent.
    assert_eq!(counters.snapshot().state, StreamState::Running);
    let input = stream.port_names().inputs[0].clone();
    let output = stream.port_names().outputs[0].clone();
    let (control, _) =
        jack::Client::new("qa_test_control", jack::ClientOptions::NO_START_SERVER).unwrap();
    assert!(
        control
            .port_by_name(&input)
            .unwrap()
            .get_connections()
            .is_empty()
    );
    assert!(
        control
            .port_by_name(&output)
            .unwrap()
            .get_connections()
            .is_empty()
    );
    stream.connect(&output, &input).unwrap();
    wait_until(|| observation.callbacks.load(Ordering::Acquire) >= 30);
    observation.check_loopback.store(true, Ordering::Release);
    wait_until(|| observation.checked_frames.load(Ordering::Relaxed) >= 12_800);
    stream.stop().unwrap();
    stream.stop().unwrap(); // Stop is idempotent.
    assert_eq!(counters.snapshot().state, StreamState::Stopped);
    assert_eq!(observation.invalid_frames.load(Ordering::Relaxed), 0);
    assert_eq!(observation.discontinuities.load(Ordering::Relaxed), 0);
    assert_eq!(
        observation.mismatches.load(Ordering::Relaxed),
        0,
        "self-loop JACK feedback must delay exactly one 64-frame block"
    );
    assert!(!observation.dropped.load(Ordering::Acquire));
    let stopped_count = counters.snapshot().callbacks;
    thread::sleep(Duration::from_millis(20));
    assert_eq!(counters.snapshot().callbacks, stopped_count);
    assert_eq!(
        control.port_by_name(&input).unwrap().get_connections(),
        vec![output.clone()],
        "manual connections survive stop"
    );
    observation.check_loopback.store(false, Ordering::Release);
    stream.start().unwrap();
    assert_eq!(
        control.port_by_name(&input).unwrap().get_connections(),
        vec![output],
        "manual connections survive restart"
    );
    wait_until(|| counters.snapshot().callbacks > stopped_count + 10);
    drop(stream);
    assert!(observation.dropped.load(Ordering::Acquire));
    let retired_count = counters.snapshot().callbacks;
    thread::sleep(Duration::from_millis(20));
    assert_eq!(counters.snapshot().callbacks, retired_count);
    assert_eq!(counters.snapshot().state, StreamState::Stopped);

    // Default connections route physical channels in order and report their latency.
    let mut auto_stream = Stream::open(
        StreamConfig {
            auto_connect: true,
            ..config
        },
        callback(),
    )
    .unwrap();
    let auto_counters = auto_stream.counters();
    auto_stream.start().unwrap();
    // jack2 publishes connection and latency changes to other clients a cycle
    // later, so wait for them instead of reading once.
    let connections = |port: &str| control.port_by_name(port).unwrap().get_connections();
    let ports = auto_stream.port_names();
    wait_until(|| {
        connections(&ports.inputs[0]) == ["system:capture_1"]
            && connections(&ports.outputs[0]) == ["system:playback_1"]
    });
    let capture_latency = control
        .port_by_name("system:capture_1")
        .unwrap()
        .get_latency_range(jack::LatencyType::Capture)
        .1;
    let playback_latency = control
        .port_by_name("system:playback_1")
        .unwrap()
        .get_latency_range(jack::LatencyType::Playback)
        .1;
    wait_until(|| {
        let info = auto_stream.info();
        info.input_latency.maximum_frames == capture_latency
            && info.output_latency.maximum_frames == playback_latency
    });
    control.set_buffer_size(128).unwrap();
    wait_until(|| auto_stream.info().frames_per_buffer == 128);
    assert_eq!(auto_counters.snapshot().state, StreamState::Running);

    // A stopped stream keeps a live callback context until the client is closed.
    let mut stopped_stream = Stream::open(config, callback()).unwrap();
    let stopped_counters = stopped_stream.counters();
    stopped_stream.start().unwrap();
    wait_until(|| stopped_counters.snapshot().callbacks >= 10);
    stopped_stream.stop().unwrap();
    let stopped_callbacks = stopped_counters.snapshot().callbacks;
    assert_eq!(stopped_counters.snapshot().state, StreamState::Stopped);

    // Stop only this test's server by its parent's exact child PID.
    // SIGTERM exercises the same client shutdown callback as server death, while
    // letting JACK2 release its server-registry slot.
    let pid = std::env::var("QA_JACK_SERVER_PID").unwrap();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    wait_until(|| {
        auto_counters.snapshot().state == StreamState::Failed(FailureReason::ServerShutdown)
    });
    assert!(matches!(
        auto_stream.start(),
        Err(Error::StreamFailed(FailureReason::ServerShutdown))
    ));
    thread::sleep(Duration::from_millis(100));
    assert_eq!(stopped_counters.snapshot().state, StreamState::Stopped);
    assert_eq!(stopped_counters.snapshot().callbacks, stopped_callbacks);
    assert!(matches!(
        stopped_stream.start(),
        Err(Error::StreamFailed(FailureReason::ServerShutdown))
    ));
    // A new client while dead streams remain: jack2 frees the dead native clients,
    // so the streams must not call JACK again, including at drop. The test's own
    // raw client closes first; it has no such protection.
    drop(control);
    assert!(matches!(enumerate_devices(), Err(Error::ServerUnavailable)));
    assert_eq!(auto_stream.info().output_latency.maximum_frames, 0);
    assert!(auto_stream.real_time_priority().is_none());
    let ports = auto_stream.port_names().clone();
    assert!(matches!(
        auto_stream.connect(&ports.outputs[0], &ports.inputs[0]),
        Err(Error::StreamFailed(FailureReason::ServerShutdown))
    ));
    drop(stopped_stream);
    drop(auto_stream);
    assert!(!observation.dropped_on_rt_thread.load(Ordering::Relaxed));
    assert_eq!(
        allocator::counts(),
        (0, 0),
        "the JACK adapter and user callback must neither allocate nor free"
    );
}
