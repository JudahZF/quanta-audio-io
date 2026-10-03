//! All native callback and pointer operations live in this module.

#[cfg(target_os = "linux")]
pub(crate) struct Notifications {
    pub(crate) counters: crate::Counters,
    pub(crate) sample_rate: u32,
}
#[cfg(target_os = "linux")]
impl jack::NotificationHandler for Notifications {
    fn xrun(&mut self, _: &jack::Client) -> jack::Control {
        self.counters
            .0
            .xruns
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        jack::Control::Continue
    }
    fn sample_rate(&mut self, _: &jack::Client, rate: u32) -> jack::Control {
        self.counters
            .0
            .sample_rate
            .store(rate, std::sync::atomic::Ordering::Relaxed);
        if rate != self.sample_rate {
            self.counters.fail(crate::FailureReason::FormatChanged);
        }
        jack::Control::Continue
    }
    // JACK owns this notification and its atomic-only body obeys the async-safe contract.
    unsafe fn shutdown(&mut self, _: jack::ClientStatus, _: &str) {
        use std::sync::atomic::Ordering;

        self.counters
            .0
            .server_shutdown
            .store(true, Ordering::SeqCst);
        // Preserve Stopped, but keep the dead server terminal on the next start.
        let _ = self.counters.0.state.compare_exchange(
            1,
            crate::FailureReason::ServerShutdown as u32,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn real_time_priority(client: &jack::Client) -> Option<i32> {
    // SAFETY: The borrowed Client keeps its native handle live for both queries.
    let (realtime, priority) = unsafe {
        (
            jack::jack_sys::jack_is_realtime(client.raw()),
            jack::jack_sys::jack_client_real_time_priority(client.raw()),
        )
    };
    (realtime != 0 && priority > 0).then_some(priority)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::sync::atomic::Ordering;

    use super::Notifications;
    use crate::{Counters, FailureReason, StreamState};

    #[test]
    fn shutdown_preserves_stopped_but_marks_the_server_dead() {
        for running in [false, true] {
            let counters = Counters::default();
            counters
                .0
                .state
                .store(u32::from(running), Ordering::Release);
            let mut notifications = Notifications {
                counters: counters.clone(),
                sample_rate: 48_000,
            };
            // SAFETY: This unregistered handler is exclusively owned by the test.
            // The shutdown body uses only atomics and does not require a native client.
            unsafe {
                jack::NotificationHandler::shutdown(
                    &mut notifications,
                    jack::ClientStatus::SERVER_ERROR,
                    "private server stopped",
                );
            }
            assert!(counters.0.server_shutdown.load(Ordering::Acquire));
            assert_eq!(
                counters.snapshot().state,
                if running {
                    StreamState::Failed(FailureReason::ServerShutdown)
                } else {
                    StreamState::Stopped
                }
            );
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) mod macos {
    use std::{
        ffi::{CStr, c_char, c_void},
        marker::PhantomData,
        ptr::NonNull,
        rc::Rc,
        sync::atomic::Ordering,
    };

    use crate::{
        BufferSizeRange, Callback, Counters, DeviceId, DeviceInfo, Error, FailureReason,
        HostTimestamp, Latency, Operation, PortNames, SampleRateRange, StreamConfig, StreamInfo,
        buffers::Buffers,
    };

    const QA_FORMAT: i32 = -70_000;
    const QA_RESOLVE: u32 = 2;
    const QA_DEVICE: u32 = 3;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct RawResult {
        status: i32,
        operation: u32,
        retired: u32,
    }
    impl RawResult {
        fn check(self) -> Result<(), Error> {
            if self.status == 0 {
                return Ok(());
            }
            if self.operation == QA_RESOLVE {
                return Err(Error::DeviceUnavailable);
            }
            if self.status == QA_FORMAT && self.operation == QA_DEVICE {
                return Err(Error::UnsupportedFormat);
            }
            let operation = match self.operation {
                2 | 4 | 6 => Operation::Open,
                3 | 5 => Operation::Configure,
                7 => Operation::Start,
                8 => Operation::Stop,
                9 => Operation::Retire,
                10 => Operation::Workgroup,
                _ => Operation::Enumerate,
            };
            Err(Error::Native {
                operation,
                status: self.status,
            })
        }
    }
    #[cfg(test)]
    mod tests {
        use super::{QA_DEVICE, QA_FORMAT, QA_RESOLVE, RawResult};
        use crate::{Error, Operation};

        #[test]
        fn device_setup_errors_keep_their_typed_reason() {
            assert!(matches!(
                RawResult {
                    status: QA_FORMAT,
                    operation: QA_DEVICE,
                    retired: 1,
                }
                .check(),
                Err(Error::UnsupportedFormat)
            ));
            for status in [QA_FORMAT, -1] {
                assert!(matches!(
                    RawResult {
                        status,
                        operation: QA_RESOLVE,
                        retired: 1,
                    }
                    .check(),
                    Err(Error::DeviceUnavailable)
                ));
            }
            assert!(matches!(
                RawResult {
                    status: -1,
                    operation: QA_DEVICE,
                    retired: 1,
                }
                .check(),
                Err(Error::Native {
                    operation: Operation::Configure,
                    status: -1,
                })
            ));
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct RawRate {
        minimum: f64,
        maximum: f64,
    }
    #[repr(C)]
    struct RawDevice {
        device_id: u32,
        input_channels: u32,
        output_channels: u32,
        default_input: u32,
        default_output: u32,
        minimum_frames: u32,
        maximum_frames: u32,
        rate_count: u32,
        rates: [RawRate; 128],
        name: [c_char; 256],
        uid: [c_char; 256],
    }
    #[repr(C)]
    #[derive(Default)]
    struct RawInfo {
        sample_rate: f64,
        frames: u32,
        input_latency: u32,
        output_latency: u32,
        has_input_latency: u32,
        has_output_latency: u32,
        device_id: u32,
    }

    type Render = extern "C" fn(*mut c_void, *const f32, *mut f32, u32, u64, u64);
    type Overload = extern "C" fn(*mut c_void, u32);
    unsafe extern "C" {
        fn qa_audio_open(
            result: *mut *mut c_void,
            device: u32,
            sample_rate: u32,
            frames: u32,
            inputs: u32,
            outputs: u32,
            context: *mut c_void,
            render: Render,
            telemetry_context: *mut c_void,
            overload: Overload,
        ) -> RawResult;
        fn qa_audio_start(audio: *mut c_void) -> RawResult;
        fn qa_audio_stop(audio: *mut c_void) -> RawResult;
        fn qa_audio_destroy(audio: *mut c_void) -> RawResult;
        fn qa_audio_info(audio: *mut c_void, info: *mut RawInfo) -> RawResult;
        fn qa_audio_device_count(count: *mut u32) -> RawResult;
        fn qa_audio_device_at(index: u32, result: *mut RawDevice) -> RawResult;
        fn qa_audio_workgroup(audio: *mut c_void, result: *mut *mut c_void) -> RawResult;
        fn qa_workgroup_retain(group: *mut c_void);
        fn qa_workgroup_release(group: *mut c_void);
        fn qa_workgroup_join(group: *mut c_void, result: *mut *mut c_void) -> i32;
        fn qa_workgroup_leave(membership: *mut c_void);
    }

    struct CallbackState {
        callback: Box<dyn Callback>,
        buffers: Buffers,
        inputs: usize,
        outputs: usize,
        capacity: usize,
        counters: Counters,
    }

    extern "C" fn render(
        context: *mut c_void,
        input: *const f32,
        output: *mut f32,
        frames: u32,
        sample_time: u64,
        host_time: u64,
    ) {
        if context.is_null() {
            return;
        }
        // SAFETY: C retains this Box::into_raw allocation and its writer guard admits
        // one render call. Rust does not borrow or reclaim it until retirement.
        let state = unsafe { &mut *context.cast::<CallbackState>() };
        if state.counters.0.state.load(Ordering::Acquire) != 1 {
            return;
        }
        let frames = frames as usize;
        if frames == 0
            || frames > state.capacity
            || (state.inputs != 0 && input.is_null())
            || (state.outputs != 0 && output.is_null())
        {
            state.counters.0.xruns.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let input = if state.inputs == 0 {
            &[][..]
        } else {
            // SAFETY: C validates the input capture byte count. This covers exactly
            // frames * configured input channels, with no alias to the output region.
            unsafe { std::slice::from_raw_parts(input, frames * state.inputs) }
        };
        let output = if state.outputs == 0 {
            &mut [][..]
        } else {
            // SAFETY: C validates a writable output buffer with this exact sample
            // count. Only this guarded render call has access to it.
            unsafe { std::slice::from_raw_parts_mut(output, frames * state.outputs) }
        };
        for (channel, plane) in state.buffers.inputs.iter_mut().enumerate() {
            for (frame, sample) in plane[..frames].iter_mut().enumerate() {
                *sample = input[frame * state.inputs + channel];
            }
        }
        state.counters.0.callbacks.fetch_add(1, Ordering::Relaxed);
        state.buffers.process(
            state.callback.as_mut(),
            frames,
            sample_time,
            HostTimestamp {
                nanoseconds: host_time,
            },
        );
        for (channel, plane) in state.buffers.outputs.iter().enumerate() {
            for (frame, sample) in plane[..frames].iter().enumerate() {
                output[frame * state.outputs + channel] = *sample;
            }
        }
    }

    extern "C" fn overload(context: *mut c_void, reason: u32) {
        if context.is_null() {
            return;
        }
        // SAFETY: This separately boxed Counters is immutable and retained until
        // every property listener and render callback has retired. Its fields are atomic.
        let counters = unsafe { &*context.cast::<Counters>() };
        match reason {
            0 => {
                counters.0.xruns.fetch_add(1, Ordering::Relaxed);
            }
            3 => counters.fail(FailureReason::DeviceLost),
            4 => counters.fail(FailureReason::FormatChanged),
            5 => counters.fail(FailureReason::BufferTooLarge),
            _ => counters.fail(FailureReason::BackendFailure),
        }
    }

    /// Enumerates `CoreAudio` devices without opening an audio unit.
    ///
    /// # Errors
    /// Returns a native error if device or channel queries fail.
    pub(crate) fn enumerate_devices() -> Result<Vec<DeviceInfo>, Error> {
        let mut count = 0;
        // SAFETY: C writes one u32 to a live, exclusive local variable.
        unsafe { qa_audio_device_count(&raw mut count) }.check()?;
        let mut devices = Vec::with_capacity(count as usize);
        for index in 0..count {
            let mut raw = RawDevice {
                device_id: 0,
                input_channels: 0,
                output_channels: 0,
                default_input: 0,
                default_output: 0,
                minimum_frames: 0,
                maximum_frames: 0,
                rate_count: 0,
                rates: [RawRate::default(); 128],
                name: [0; 256],
                uid: [0; 256],
            };
            // SAFETY: RawDevice has the same repr(C) layout as QaDevice. C initializes
            // the complete object and terminates its fixed-size name and UID arrays.
            unsafe { qa_audio_device_at(index, &raw mut raw) }.check()?;
            // SAFETY: The fixed name array is live and C guarantees a trailing NUL.
            let name = unsafe { CStr::from_ptr(raw.name.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: The fixed UID array is live and C guarantees a trailing NUL.
            let uid = unsafe { CStr::from_ptr(raw.uid.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            let rate_count = (raw.rate_count as usize).min(raw.rates.len());
            devices.push(DeviceInfo {
                id: DeviceId::CoreAudio(raw.device_id),
                uid,
                name,
                input_channels: raw.input_channels,
                output_channels: raw.output_channels,
                sample_rates: raw.rates[..rate_count]
                    .iter()
                    .map(|range| SampleRateRange {
                        minimum: range.minimum,
                        maximum: range.maximum,
                    })
                    .collect(),
                buffer_sizes: (raw.maximum_frames != 0).then_some(BufferSizeRange {
                    minimum: raw.minimum_frames,
                    maximum: raw.maximum_frames,
                }),
                is_default_input: raw.default_input != 0,
                is_default_output: raw.default_output != 0,
            });
        }
        Ok(devices)
    }

    /// A single-device AUHAL stream. Control and drop it off the real-time thread.
    ///
    /// Successful retirement detaches the callback, drains in-flight calls, and
    /// disposes the unit before dropping user code. If retirement fails, the complete
    /// native/context cluster is leaked instead of risking use-after-free.
    pub(crate) struct Stream {
        native: Option<NonNull<c_void>>,
        context: NonNull<CallbackState>,
        telemetry: NonNull<Counters>,
        counters: Counters,
        initial_info: StreamInfo,
        names: PortNames,
    }
    // SAFETY: Moving Stream transfers its sole control-plane owner. Native callback
    // pointers refer to Box::into_raw allocations. Moving NonNull does not retag them.
    unsafe impl Send for Stream {}

    impl Stream {
        /// Opens a stopped AUHAL stream with preallocated capture and planar storage.
        ///
        /// Rate and buffer requests can change shared device settings. Failed setup
        /// does not roll them back. A duplex stream uses one physical device only.
        /// # Errors
        /// Returns a config, device, property acknowledgment, or unit setup error.
        pub(crate) fn open(
            config: StreamConfig,
            callback: Box<dyn Callback>,
        ) -> Result<Self, Error> {
            config.validate()?;
            let device = match config.device {
                None => 0,
                Some(DeviceId::CoreAudio(device)) => device,
                Some(DeviceId::Jack) => return Err(Error::WrongBackend),
            };
            let counters = Counters::default();
            let capacity = config.frames_per_buffer as usize;
            let context = Box::into_raw(Box::new(CallbackState {
                callback,
                buffers: Buffers::new(config.input_channels, config.output_channels),
                inputs: usize::from(config.input_channels),
                outputs: usize::from(config.output_channels),
                capacity,
                counters: counters.clone(),
            }));
            let telemetry = Box::into_raw(Box::new(counters.clone()));
            // SAFETY: Box::into_raw returns non-null allocation pointers.
            let (context, telemetry) = unsafe {
                (
                    NonNull::new_unchecked(context),
                    NonNull::new_unchecked(telemetry),
                )
            };
            let mut native = std::ptr::null_mut();
            // SAFETY: Both contexts are raw allocations, not live Boxes. C retains
            // them until retirement. C and Rust use matching scalar/function ABIs.
            let result = unsafe {
                qa_audio_open(
                    &raw mut native,
                    device,
                    config.sample_rate,
                    config.frames_per_buffer,
                    u32::from(config.input_channels),
                    u32::from(config.output_channels),
                    context.as_ptr().cast(),
                    render,
                    telemetry.as_ptr().cast(),
                    overload,
                )
            };
            if let Err(error) = result.check() {
                if result.retired == 1 {
                    // SAFETY: C proved no callback retains either allocation. These
                    // pointers came from Box::into_raw and are reclaimed exactly once.
                    unsafe {
                        drop(Box::from_raw(context.as_ptr()));
                        drop(Box::from_raw(telemetry.as_ptr()));
                    }
                }
                // Unproven retirement deliberately leaves both raw allocations live.
                return Err(error);
            }
            let Some(native) = NonNull::new(native) else {
                return Err(Error::StreamFailed(FailureReason::BackendFailure));
            };
            counters
                .0
                .frames
                .store(config.frames_per_buffer, Ordering::Relaxed);
            let mut stream = Self {
                native: Some(native),
                context,
                telemetry,
                counters,
                initial_info: StreamInfo {
                    device: DeviceId::CoreAudio(device),
                    sample_rate: config.sample_rate,
                    frames_per_buffer: config.frames_per_buffer,
                    input_latency: Latency::default(),
                    output_latency: Latency::default(),
                },
                names: PortNames::default(),
            };
            stream.initial_info = stream.info();
            Ok(stream)
        }

        /// Starts callbacks. Calling this on an active stream has no effect.
        ///
        /// # Errors
        /// Returns an error for a changed device format or a native start failure.
        pub(crate) fn start(&mut self) -> Result<(), Error> {
            if let crate::StreamState::Failed(reason) = self.counters.snapshot().state {
                return Err(Error::StreamFailed(reason));
            }
            let native = self
                .native
                .ok_or(Error::StreamFailed(FailureReason::BackendFailure))?;
            self.counters.0.state.store(1, Ordering::Release);
            // SAFETY: This stream exclusively owns a live native wrapper. C handles
            // start/callback synchronization and never moves the raw contexts.
            let raw = unsafe { qa_audio_start(native.as_ptr()) };
            let result = raw.check();
            if result.is_err() {
                self.counters.fail(if raw.status == QA_FORMAT {
                    FailureReason::FormatChanged
                } else {
                    FailureReason::BackendFailure
                });
                self.retire();
            }
            result
        }

        /// Stops callbacks and waits for user code to leave the real-time thread.
        ///
        /// The callback object remains available for restart after a successful stop.
        /// # Errors
        /// Returns a native stop or quiescence error. Such a stream is terminal.
        pub(crate) fn stop(&mut self) -> Result<(), Error> {
            let native = self
                .native
                .ok_or(Error::StreamFailed(FailureReason::BackendFailure))?;
            // SAFETY: The wrapper remains live throughout stop and its bounded drain.
            let result = unsafe { qa_audio_stop(native.as_ptr()) }.check();
            self.counters.stopped();
            if result.is_err() {
                self.counters.fail(FailureReason::BackendFailure);
                // Do not retry an uncertain stop from Drop.
                self.native = None;
            }
            result
        }

        fn retire(&mut self) {
            self.counters.stopped();
            let Some(native) = self.native.take() else {
                return;
            };
            // SAFETY: This is the sole retirement attempt. C returns retired=1 only
            // after listeners, callbacks, and the unit have stopped using every context.
            let result = unsafe { qa_audio_destroy(native.as_ptr()) };
            if result.retired == 1 {
                // SAFETY: C proved every callback has retired. native.take() ensures
                // this is the sole reclaim of these Box::into_raw allocations.
                unsafe {
                    drop(Box::from_raw(self.context.as_ptr()));
                    drop(Box::from_raw(self.telemetry.as_ptr()));
                }
            } else {
                self.counters.fail(FailureReason::BackendFailure);
                // The native wrapper and both raw contexts remain leaked together.
            }
        }

        /// Reads the current device format and directional hardware latency.
        ///
        /// Returns the requested format with unknown latency if the device disappears.
        /// A live format change silences callbacks; open a new stream to accept it.
        pub(crate) fn info(&self) -> StreamInfo {
            let Some(native) = self.native else {
                return self.initial_info;
            };
            let mut raw = RawInfo::default();
            // SAFETY: The wrapper stays live. C only reads device properties and writes
            // this exclusive repr(C) output object; it never borrows the Rust renderer.
            if unsafe { qa_audio_info(native.as_ptr(), &raw mut raw) }.status != 0 {
                return self.initial_info;
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let sample_rate = raw.sample_rate as u32;
            StreamInfo {
                device: DeviceId::CoreAudio(raw.device_id),
                sample_rate,
                frames_per_buffer: raw.frames,
                input_latency: if raw.has_input_latency != 0 {
                    Latency {
                        minimum_frames: raw.input_latency,
                        maximum_frames: raw.input_latency,
                    }
                } else {
                    Latency::default()
                },
                output_latency: if raw.has_output_latency != 0 {
                    Latency {
                        minimum_frames: raw.output_latency,
                        maximum_frames: raw.output_latency,
                    }
                } else {
                    Latency::default()
                },
            }
        }

        /// Returns a counter handle that can be read from any thread.
        pub(crate) fn counters(&self) -> Counters {
            self.counters.clone()
        }

        #[allow(clippy::unused_self)] // This method is part of the backend interface.
        pub(crate) fn connect(&self, _source: &str, _destination: &str) -> Result<(), Error> {
            Err(Error::WrongBackend)
        }

        /// Returns an empty JACK port list on macOS.
        pub(crate) fn port_names(&self) -> &PortNames {
            &self.names
        }

        /// Returns the device's retained I/O workgroup, when supported.
        ///
        /// # Errors
        /// Returns a native property error or a terminal stream error.
        pub(crate) fn workgroup(&self) -> Result<Option<crate::Workgroup>, Error> {
            self.try_workgroup()
                .map(|group| group.map(|inner| crate::Workgroup { inner }))
        }

        #[allow(clippy::unused_self)] // This method is part of the backend interface.
        pub(crate) fn real_time_priority(&self) -> Option<i32> {
            None
        }

        fn try_workgroup(&self) -> Result<Option<Workgroup>, Error> {
            let native = self
                .native
                .ok_or(Error::StreamFailed(FailureReason::BackendFailure))?;
            let mut group = std::ptr::null_mut();
            // SAFETY: C reads a live device and returns one owned OS workgroup reference.
            unsafe { qa_audio_workgroup(native.as_ptr(), &raw mut group) }.check()?;
            Ok(NonNull::new(group).map(Workgroup))
        }
    }
    impl Drop for Stream {
        fn drop(&mut self) {
            self.retire();
        }
    }

    /// A retained device I/O workgroup. It can be shared with worker threads.
    pub(crate) struct Workgroup(NonNull<c_void>);
    // SAFETY: OS workgroups are thread-safe reference-counted objects. This handle
    // does not contain membership; membership is created separately on each thread.
    unsafe impl Send for Workgroup {}
    // SAFETY: Shared access can only retain the object or create thread-local tokens.
    unsafe impl Sync for Workgroup {}
    impl Clone for Workgroup {
        fn clone(&self) -> Self {
            // SAFETY: self owns a live reference. Retain supplies the clone's reference.
            unsafe { qa_workgroup_retain(self.0.as_ptr()) };
            Self(self.0)
        }
    }
    impl Drop for Workgroup {
        fn drop(&mut self) {
            // SAFETY: This releases exactly this handle's owned reference.
            unsafe { qa_workgroup_release(self.0.as_ptr()) };
        }
    }
    impl Workgroup {
        /// Joins the current thread. Call this before starting real-time processing.
        ///
        /// The membership guard must be dropped on this thread. Joining allocates
        /// native token storage, so this method is not a real-time operation.
        /// # Errors
        /// Returns an OS membership or token allocation error.
        pub(crate) fn join(&self) -> Result<Membership<'_>, Error> {
            let mut membership = std::ptr::null_mut();
            // SAFETY: The workgroup is live. C creates a token for the calling thread
            // and retains the group independently for that token's lifetime.
            let status = unsafe { qa_workgroup_join(self.0.as_ptr(), &raw mut membership) };
            if status != 0 {
                return Err(Error::Native {
                    operation: Operation::Workgroup,
                    status,
                });
            }
            let native = NonNull::new(membership)
                .ok_or(Error::StreamFailed(FailureReason::BackendFailure))?;
            Ok(Membership {
                native,
                _thread_bound: PhantomData,
            })
        }
    }

    /// A membership guard that cannot be sent or shared between threads.
    pub(crate) struct Membership<'a> {
        native: NonNull<c_void>,
        _thread_bound: PhantomData<(&'a Workgroup, Rc<()>)>,
    }
    impl Drop for Membership<'_> {
        fn drop(&mut self) {
            // SAFETY: The !Send/!Sync guard remains on the thread that joined. C leaves
            // that membership and releases its token and retained group exactly once.
            unsafe { qa_workgroup_leave(self.native.as_ptr()) };
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn performance_cores() -> Option<u16> {
    use std::ffi::{c_char, c_int, c_void};
    unsafe extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            old: *mut c_void,
            len: *mut usize,
            new: *mut c_void,
            new_len: usize,
        ) -> c_int;
    }
    // Apple Silicon reports its performance cluster as perflevel0.
    // Intel Macs have no perflevel key; physicalcpu avoids SMT siblings.
    for name in [c"hw.perflevel0.physicalcpu", c"hw.physicalcpu"] {
        let mut count: c_int = 0;
        let mut length = std::mem::size_of_val(&count);
        // SAFETY: name is terminated, count and length are writable for the call.
        // Null new with zero length makes this a read-only query.
        let result = unsafe {
            sysctlbyname(
                name.as_ptr(),
                (&raw mut count).cast(),
                &raw mut length,
                std::ptr::null_mut(),
                0,
            )
        };
        if result == 0
            && length == std::mem::size_of_val(&count)
            && let Ok(count) = u16::try_from(count)
            && count > 0
        {
            return Some(count);
        }
    }
    None
}
