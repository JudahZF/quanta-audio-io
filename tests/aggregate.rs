//! A private aggregate of one or two devices that the caller names. Outputs carry only zeros.
#![cfg(target_os = "macos")]

use quanta_audio_io::{
    Aggregate, AggregateMember, AudioBlock, Callback, DeviceInfo, Stream, StreamConfig,
    StreamState, enumerate_devices,
};
use std::{
    thread,
    time::{Duration, Instant},
};

#[allow(unsafe_code)]
#[path = "support/coreaudio.rs"]
mod coreaudio;

const CLOCK: &str = "QA_AGGREGATE_CLOCK_UID";
const OTHER: &str = "QA_AGGREGATE_OTHER_UID";
const RUN: Duration = Duration::from_secs(2);

struct Silence;
impl Callback for Silence {
    fn process(&mut self, mut block: AudioBlock<'_>) {
        for channel in 0..block.output_channels() {
            if let Some(output) = block.output(channel) {
                output.fill(0.0);
            }
        }
    }
}

fn core_audio_id(device: &DeviceInfo) -> u32 {
    let quanta_audio_io::DeviceId::CoreAudio(id) = device.id else {
        panic!("{} is not a Core Audio device", device.uid);
    };
    id
}

/// Opens all channels of `device` at its current buffer size, runs for `RUN`
/// writing zeros, and checks the callback count and state.
fn run_silent_stream(device: &DeviceInfo, rate: f64) {
    // The current buffer size means the stream requests no change.
    let frames = coreaudio::buffer_frames(core_audio_id(device)).expect("buffer size");
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let config = StreamConfig {
        device: Some(device.id),
        sample_rate: rate as u32,
        frames_per_buffer: frames,
        input_channels: u16::try_from(device.input_channels).expect("input channels"),
        output_channels: u16::try_from(device.output_channels).expect("output channels"),
        auto_connect: false,
    };
    let mut stream = Stream::open(config, Silence).expect("open a stream");
    let counters = stream.counters();
    eprintln!("stream {:?}", stream.info());
    stream.start().expect("start");
    thread::sleep(RUN);
    let running = counters.snapshot();
    stream.stop().expect("stop");
    drop(stream);
    eprintln!("after {RUN:?}: {running:?}, frames {frames}");
    assert_eq!(running.state, StreamState::Running);
    let expected = RUN.as_secs_f64() * rate / f64::from(frames);
    #[allow(clippy::cast_precision_loss)]
    let callbacks = running.callbacks as f64;
    assert!(
        callbacks > expected * 0.75 && callbacks < expected * 1.25,
        "{callbacks} callbacks, expected about {expected}"
    );
}

#[test]
#[ignore = "opens the devices named by QA_AGGREGATE_CLOCK_UID and QA_AGGREGATE_OTHER_UID"]
fn aggregate_of_named_devices() {
    let Ok(clock_uid) = std::env::var(CLOCK) else {
        eprintln!("skipped: set {CLOCK} (and optionally {OTHER}) to device UIDs to run this test");
        return;
    };
    // Without a second UID, the aggregate has the clock alone.
    let other_uid = std::env::var(OTHER).ok();
    let devices = enumerate_devices().expect("enumerate devices");
    let find = |uid: &str| {
        devices
            .iter()
            .find(|device| device.uid == uid)
            .unwrap_or_else(|| panic!("no device has UID {uid}"))
            .clone()
    };
    let clock = find(&clock_uid);
    let others: Vec<DeviceInfo> = other_uid.iter().map(|uid| find(uid)).collect();
    let members: Vec<&DeviceInfo> = std::iter::once(&clock).chain(&others).collect();
    for device in &members {
        assert!(
            !device.is_default_input && !device.is_default_output,
            "{} is a default device; use devices that nothing else plays through",
            device.name
        );
    }
    let read_rates = || {
        members
            .iter()
            .map(|device| coreaudio::nominal_rate(core_audio_id(device)))
            .collect::<Vec<_>>()
    };
    let rates_before = read_rates();
    let rate = rates_before[0].expect("clock rate");
    assert!(
        rates_before.iter().all(|&other| other == Some(rate)),
        "the devices run at different rates ({rates_before:?}); this test does not change them"
    );

    let other_ids: Vec<_> = others.iter().map(|device| device.id).collect();
    let started = Instant::now();
    let aggregate = Aggregate::create(clock.id, &other_ids).expect("create the aggregate");
    eprintln!("Aggregate::create took {:?}", started.elapsed());
    let info = aggregate.info().clone();
    let id = core_audio_id(&info);
    eprintln!("aggregate {info:?}");
    eprintln!("members {:?}", aggregate.members());

    let member = |device: &DeviceInfo| AggregateMember {
        uid: device.uid.clone(),
        input_channels: device.input_channels,
        output_channels: device.output_channels,
    };
    let expected: Vec<_> = members.iter().map(|device| member(device)).collect();
    assert_eq!(aggregate.members(), expected);
    assert_eq!(
        info.input_channels,
        members
            .iter()
            .map(|device| device.input_channels)
            .sum::<u32>()
    );
    assert_eq!(
        info.output_channels,
        members
            .iter()
            .map(|device| device.output_channels)
            .sum::<u32>()
    );
    assert!(
        coreaudio::device_ids().contains(&id),
        "the aggregate exists"
    );
    assert!(
        !enumerate_devices()
            .expect("enumerate devices")
            .iter()
            .any(|device| device.id == info.id || device.uid == info.uid),
        "enumerate_devices hides the aggregate"
    );
    assert_eq!(coreaudio::nominal_rate(id), Some(rate));

    run_silent_stream(&info, rate);

    drop(aggregate);
    // Core Audio removes the device after AudioHardwareDestroyAggregateDevice returns.
    let removed = Instant::now();
    while coreaudio::device_ids().contains(&id) {
        assert!(
            removed.elapsed() < Duration::from_secs(2),
            "the aggregate still exists"
        );
        thread::sleep(Duration::from_millis(10));
    }
    eprintln!("aggregate gone after {:?}", removed.elapsed());

    assert_eq!(read_rates(), rates_before, "device rates changed");
}

#[test]
fn unknown_devices_are_rejected() {
    use quanta_audio_io::{DeviceId, Error};
    // No object has this ID, so Core Audio is never asked to build anything.
    assert!(matches!(
        Aggregate::create(DeviceId::CoreAudio(u32::MAX - 1), &[]),
        Err(Error::DeviceUnavailable)
    ));
    assert!(matches!(
        Aggregate::create(DeviceId::Jack, &[]),
        Err(Error::WrongBackend)
    ));
}
