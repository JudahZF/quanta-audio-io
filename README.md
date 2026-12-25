# quanta-audio-io

Local audio device I/O for Quanta apps. Lambda and Superposition use it. The library is MIT OR Apache-2.0 licensed.
It does not contain a mixer, plug-in host, network transport, or async runtime.

## Backends

- **Linux:** the `jack` crate and the JACK API. Works with JACK2 and compatible
  JACK implementations such as PipeWire's JACK library. Device discovery reports
  the selected server and its physical capture/playback ports, not a hardware
  device catalogue. The library never starts a JACK server automatically.
  With no server, discovery and `Stream::open` return `Error::ServerUnavailable`.
  On a PipeWire desktop, run the app under `pw-jack` to use PipeWire's JACK library.
- **macOS:** a direct AUHAL C shim, adapted from Superposition's
  `crates/sp-audio-io-macos/src/audio_io.c`. A stream uses one device for both
  directions. To use several devices in one stream, make an `Aggregate` (see
  below). Capture uses `AudioUnitRender`. Input-only and output-only
  configurations are also supported in the code.

**macOS status:** the C shim builds and runs on an Apple Silicon Mac. The
aggregate test passed there on two virtual devices: BlackHole 64ch alone, and
BlackHole 64ch (clock, 64 in / 64 out) with OpenSoundcard GigaACE (64 in). The
second run had 128 inputs and 64 outputs, and `members()` came back in the
requested order. Both devices have 64 inputs, so channel counts cannot show the
input order in that run. A run with members of different sizes is still needed
to see the order. Hardware devices, workgroup
membership, device removal, and long-run callback retirement still need Mac
validation. The platform floor is macOS 14.4 on Apple Silicon. A Linux cross-check
skips the C shim with a build warning. It is not a cross-linked executable or proof
that the C shim works.

**Known listener-retirement risk:** the inherited property-listener callback counts
calls after entry. A call can enter before it increments the counter, so removal
plus a zero counter does not prove that the context is no longer in use. Apple's
listener-removal API does not document an in-flight drain. Mac validation must
stress device unplug followed by immediate stream drop. Before production use,
move these listeners to blocks on an owned serial dispatch queue, remove them,
and drain that queue before freeing the native/context cluster.

## API

```rust,no_run
use quanta_audio_io::{AudioBlock, Callback, Stream, StreamConfig};

struct Passthrough;
impl Callback for Passthrough {
    fn process(&mut self, mut block: AudioBlock<'_>) {
        for frame in 0..block.frames() {
            let input = block.input(0).map_or(0.0, |samples| samples[frame]);
            if let Some(output) = block.output(0) {
                output[frame] = input;
            }
        }
    }
}

fn main() -> Result<(), quanta_audio_io::Error> {
    let mut stream = Stream::open(StreamConfig {
        input_channels: 1,
        output_channels: 1,
        ..StreamConfig::default()
    }, Passthrough)?;
    let telemetry = stream.counters(); // Clone or move this handle to another thread.
    stream.start()?;
    let actual = stream.info();
    // Keep the stream alive while the application runs.
    stream.stop()?;
    drop(stream);
    let final_counts = telemetry.snapshot();
    Ok(())
}
```

The rustdoc has the API, its limits and its defaults (`cargo doc --open`).

JACK owns its rate and buffer size. Opening at a different rate returns
`Error::SampleRateMismatch`; change the server rate first. The requested buffer
size does not change the server quantum. The stream follows buffer changes within
its prepared limit. A rate change, oversized block, or server shutdown latches a
failure in `Counters::snapshot().state`; open a new stream to recover. Read the
actual format from `Stream::info()` before preparing an engine. A shutdown while
stopped preserves `Stopped`, but the next `start()` reports `ServerShutdown`.

Auto-connect pairs input ports with physical capture ports, and output ports with
physical playback ports, in server order. It fails if there are too few physical
ports. Set `auto_connect: false` for manual routing. `Stream::port_names()` returns
full JACK names; `Stream::connect()` or an external JACK client can connect them.
JACK ports become active and auto-connect at open. The adapter stays active for
the stream's life and outputs silence while stopped; user callbacks run only after
`start()`. A stop waits up to one second for the process thread to acknowledge that
no user callback remains. Both manual and automatic connections survive restart.
The library does not call `AsyncClient::deactivate()`: jack 0.13.5 leaves notification
callbacks registered with freed handler memory after that method returns. Stream
drop closes the client before its handlers are freed. A draft upstream issue and
fix are in [docs/upstream/](docs/upstream/rust-jack-deactivate-callbacks.md).

On macOS, opening can request a device's rate and buffer size and waits for
property-listener acknowledgment. This can change shared hardware settings.
Failed setup does not restore earlier shared settings. A duplex default selects
the default output device, which must also have the requested capture channels;
select an explicit duplex device when the system defaults are separate devices.
The AUHAL path requires the requested fixed geometry and silences callbacks if
that geometry changes. It latches device/format failures in telemetry.

## Aggregate devices (macOS)

`Aggregate::create(clock, others)` makes one private Core Audio device from
several devices. Open a stream on `aggregate.info().id`. Only this process sees
the device, and the OS removes it when the process ends. `enumerate_devices()`
does not list aggregates that this crate made. It still lists the user's own
aggregate devices.

- The channels are the clock's channels, then each other device's channels, in
  the order given. `members()` reports this order and each member's channel
  counts per direction. `create` reads them from the aggregate's real stream
  layout. A device that Core Audio did not take is not in `members()`.
- Core Audio builds the device asynchronously. `create` waits up to 2 s for the
  stream layout to match the members, and returns a native `Aggregate` error
  (status -70002) if it does not.
- Drop every stream on the aggregate before the aggregate. Dropping the
  aggregate asks Core Audio to remove the device; this finishes after `drop`
  returns. If a stream is still running, its callbacks stop at once, but in one
  test its state changed to `Failed(DeviceLost)` only about 0.5 s later.

## Real-time and ownership rules

- Call `open`, `start`, `stop`, discovery, connection, format/latency reads, and
  stream drop off the real-time thread.
- `Callback: Send + 'static` receives bounded planar `f32` slices. Every output
  channel starts zeroed. Unwritten samples remain silent.
- The sample-time counter starts at zero and continues across stop/start. It
  advances by the number of delivered frames.
- Do not allocate, free, lock, block, perform I/O, or panic in a callback. A panic
  at the macOS C boundary aborts; the JACK adapter stops the client on a panic.
- Callback buffers are prepared at open. Processing does not resize them.
- Counter handles use lock-free atomics. They remain readable after stream drop.
  Counter fields are independent reads, not a coherent multi-counter transaction.
- A successful stop waits for user callbacks and retains the callback for restart.
  Drop retires native callbacks before the callback object is dropped. If AUHAL
  cannot prove retirement, it intentionally leaks the native unit and all callback
  contexts together. It does not free an object that CoreAudio could still call.
- After a JACK server shutdown, a stream never calls JACK again. When the process
  opens a new client after a shutdown (discovery or `Stream::open`), jack2 closes and
  frees every dead client. So drop of such a stream leaks its JACK client wrapper and
  callback context instead of deactivating a freed client.
- Production unsafe Rust is confined to `src/ffi.rs`; the test allocator uses
  `tests/support/ffi.rs`. Each unsafe operation states its ownership or
  buffer-validity proof. The C shim remains a separate native safety
  boundary and requires Mac validation.

## Build

Run Cargo from this repository's root, inside the Nix dev shell. It provides
Rust 1.95, JACK2, `jackd`, `pkg-config`, and the macOS Rust standard library target.
On macOS, building the shim also needs Apple's SDK and `xcrun`.

```sh
nix develop -c env CARGO_TARGET_DIR=/tmp/lambda-target/quanta-audio-io cargo test
nix develop -c env CARGO_TARGET_DIR=/tmp/lambda-target/quanta-audio-io cargo clippy -p quanta-audio-io --all-targets
nix develop -c env CARGO_TARGET_DIR=/tmp/lambda-target/quanta-audio-io-mac cargo check --target aarch64-apple-darwin --all-targets
```

CI (`.github/workflows/ci.yml`) runs these checks with warnings as errors, and the
private JACK tests, on every push to `main` and every pull request. A second CI job
builds and tests on an Apple Silicon macOS runner, so the C shim compiles and links
against Apple's SDK. It does not run the ignored aggregate test, which needs named
audio devices.

## Private aggregate test (macOS)

The ignored aggregate test opens the devices that you name by UID: a clock and,
optionally, one other device. Use devices that are not default devices and that
run at the same rate. The test writes only zeros, uses the aggregate's current
buffer size, and never sets a device rate. Without `QA_AGGREGATE_CLOCK_UID` it
prints a note and passes. Without `QA_AGGREGATE_OTHER_UID` the aggregate has the
clock alone.

```sh
QA_AGGREGATE_CLOCK_UID=BlackHole64ch_UID QA_AGGREGATE_OTHER_UID=NMAudioDevice_UID \
  nix develop -c cargo test --test aggregate -- --ignored --nocapture
```

## Private JACK tests

The ignored integration test needs `jackd`. Run it explicitly inside the shell.

```sh
nix develop -c env CARGO_TARGET_DIR=/tmp/lambda-target/quanta-audio-io cargo test -- --include-ignored
```

The test starts its own private `jackd` with a dummy driver. It never touches the
user's server.

For PipeWire, the server quantum still controls callback size. Configure the
PipeWire graph's rate and quantum outside this library, then verify `Stream::info()`.
This crate does not override global PipeWire settings.
