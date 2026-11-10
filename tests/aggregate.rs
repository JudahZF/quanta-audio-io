//! A private aggregate of two devices that the caller names. Outputs carry only zeros.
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

#[test]
#[ignore = "opens the two devices named by QA_AGGREGATE_CLOCK_UID and QA_AGGREGATE_OTHER_UID"]
fn aggregate_of_two_devices() {
    let (Ok(clock_uid), Ok(other_uid)) = (std::env::var(CLOCK), std::env::var(OTHER)) else {
        eprintln!("skipped: set {CLOCK} and {OTHER} to two device UIDs to run this test");
        return;
    };
    let devices = enumerate_devices().expect("enumerate devices");
    let find = |uid: &str| {
        devices
            .iter()
            .find(|device| device.uid == uid)
            .unwrap_or_else(|| panic!("no device has UID {uid}"))
            .clone()
    };
    let (clock, other) = (find(&clock_uid), find(&other_uid));
    for device in [&clock, &other] {
        assert!(
            !device.is_default_input && !device.is_default_output,
            "{} is a default device; use devices that nothing else plays through",
            device.name
        );
    }
    let rates_before =
        [&clock, &other].map(|device| coreaudio::nominal_rate(core_audio_id(device)));
    let rate = rates_before[0].expect("clock rate");
    assert_eq!(
        rates_before[1],
        Some(rate),
        "the devices run at different rates; this test does not change them"
    );

    let started = Instant::now();
    let aggregate = Aggregate::create(clock.id, &[other.id]).expect("create the aggregate");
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
    assert_eq!(aggregate.members(), [member(&clock), member(&other)]);
    assert_eq!(
        info.input_channels,
        clock.input_channels + other.input_channels
    );
    assert_eq!(
        info.output_channels,
        clock.output_channels + other.output_channels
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

    // Use the aggregate's current buffer size, so the stream requests no change.
    let frames = coreaudio::buffer_frames(id).expect("aggregate buffer size");
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let config = StreamConfig {
        device: Some(info.id),
        sample_rate: rate as u32,
        frames_per_buffer: frames,
        input_channels: u16::try_from(info.input_channels).expect("input channels"),
        output_channels: u16::try_from(info.output_channels).expect("output channels"),
        auto_connect: false,
    };
    let mut stream = Stream::open(config, Silence).expect("open a stream on the aggregate");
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

    let rates_after = [&clock, &other].map(|device| coreaudio::nominal_rate(core_audio_id(device)));
    assert_eq!(rates_after, rates_before, "device rates changed");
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
