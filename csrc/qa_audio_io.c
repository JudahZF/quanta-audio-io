/*
 * Adapted from Superposition crates/sp-audio-io-macos/src/audio_io.c.
 * Origin: Judah Fuller / Superposition, MIT OR Apache-2.0.
 * This extraction keeps single-device AUHAL, property acknowledgment, capture,
 * the non-waiting writer guard, telemetry, and explicit callback retirement.
 * It adds private aggregate devices of any number of devices.
 * It has no product renderer, rack dispatcher, or test fake.
 */
#include <AudioToolbox/AudioToolbox.h>
#include <CoreAudio/CoreAudio.h>
#include <CoreFoundation/CoreFoundation.h>
#include <mach/mach_time.h>
#include <os/workgroup.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define QA_FORMAT ((int32_t)-70000)
#define QA_COMPONENT ((int32_t)-70001)
#define QA_TIMEOUT ((int32_t)-70002)
#define QA_MEMORY ((int32_t)-70003)
#define QA_MAX_CHANNELS 128u
#define QA_MAX_FRAMES 8192u
#define QA_RATE_RANGES 128u
#define QA_POLL_LIMIT 1000u

_Static_assert(ATOMIC_INT_LOCK_FREE == 2, "callback guards must be lock-free");

enum QaOperation {
    QA_DISCOVER = 1, QA_RESOLVE = 2, QA_DEVICE = 3, QA_CREATE = 4,
    QA_UNIT = 5, QA_INITIALIZE = 6, QA_START = 7, QA_STOP = 8,
    QA_RETIRE = 9, QA_WORKGROUP = 10, QA_AGGREGATE = 11
};

typedef struct { int32_t status; uint32_t operation; uint32_t retired; } QaResult;
typedef struct { double minimum, maximum; } QaRateRange;
typedef struct {
    uint32_t device_id, input_channels, output_channels;
    uint32_t default_input, default_output, minimum_frames, maximum_frames;
    uint32_t rate_count;
    QaRateRange rates[QA_RATE_RANGES];
    char name[256];
    char uid[256];
} QaDevice;
typedef struct {
    double sample_rate;
    uint32_t frames, input_latency, output_latency;
    uint32_t has_input_latency, has_output_latency, device_id;
} QaInfo;

typedef void (*QaRender)(void *, const float *, float *, uint32_t, uint64_t, uint64_t);
typedef void (*QaOverload)(void *, uint32_t);

typedef struct QaAudio {
    AudioUnit unit;
    AudioDeviceID device;
    uint32_t inputs, outputs, frames;
    double sample_rate;
    float *input_scratch;
    void *context, *telemetry_context;
    QaRender render;
    QaOverload overload;
    uint64_t sample_time;
    mach_timebase_info_data_t timebase;
    uint8_t created, initialized, attached, started;
    uint8_t rate_listener, frame_listener, overload_listener, alive_listener;
    _Atomic uint32_t active_callbacks, writer_active, enabled, invalidated;
    _Atomic uint32_t rate_generation, frame_generation;
} QaAudio;

static QaResult qa_result(OSStatus status, uint32_t operation) {
    return (QaResult){ .status = status, .operation = operation, .retired = 0 };
}
static void qa_poll_delay(void) {
    const struct timespec delay = {.tv_sec = 0, .tv_nsec = 1000000};
    (void)nanosleep(&delay, NULL);
}
static void qa_zero_buffers(AudioBufferList *buffers) {
    if (buffers == NULL) return;
    for (uint32_t i = 0; i < buffers->mNumberBuffers; ++i) {
        AudioBuffer *buffer = &buffers->mBuffers[i];
        if (buffer->mData != NULL && buffer->mDataByteSize != 0)
            memset(buffer->mData, 0, buffer->mDataByteSize);
    }
}
static AudioObjectPropertyAddress qa_address(AudioObjectPropertySelector selector,
                                             AudioObjectPropertyScope scope) {
    return (AudioObjectPropertyAddress){selector, scope, kAudioObjectPropertyElementMain};
}
static OSStatus qa_read(AudioDeviceID device, AudioObjectPropertySelector selector,
                         AudioObjectPropertyScope scope, void *value, UInt32 size) {
    AudioObjectPropertyAddress address = qa_address(selector, scope);
    return AudioObjectGetPropertyData(device, &address, 0, NULL, &size, value);
}
/* Reads the channel count of each stream in one direction, in channel order.
 * count is the full stream count; at most capacity counts are written. A null
 * per_stream array only sums the channels into total. */
static OSStatus qa_stream_channels(AudioDeviceID device, AudioObjectPropertyScope scope,
                                   uint32_t *per_stream, uint32_t capacity,
                                   uint32_t *count, uint32_t *total) {
    *count = 0;
    *total = 0;
    AudioObjectPropertyAddress address = qa_address(kAudioDevicePropertyStreamConfiguration, scope);
    UInt32 size = 0;
    OSStatus status = AudioObjectGetPropertyDataSize(device, &address, 0, NULL, &size);
    if (status != noErr) return status;
    if (size < offsetof(AudioBufferList, mBuffers)) return QA_FORMAT;
    AudioBufferList *list = malloc(size);
    if (list == NULL) return QA_MEMORY;
    status = AudioObjectGetPropertyData(device, &address, 0, NULL, &size, list);
    if (status == noErr &&
        list->mNumberBuffers > (size - offsetof(AudioBufferList, mBuffers)) / sizeof(AudioBuffer))
        status = QA_FORMAT;
    if (status == noErr) {
        *count = list->mNumberBuffers;
        for (uint32_t i = 0; i < list->mNumberBuffers; ++i) {
            *total += list->mBuffers[i].mNumberChannels;
            if (per_stream != NULL && i < capacity) per_stream[i] = list->mBuffers[i].mNumberChannels;
        }
    }
    free(list);
    return status;
}
static OSStatus qa_channels(AudioDeviceID device, AudioObjectPropertyScope scope,
                             uint32_t *channels) {
    uint32_t streams = 0;
    return qa_stream_channels(device, scope, NULL, 0, &streams, channels);
}
QaResult qa_device_streams(uint32_t device, uint32_t input, uint32_t *channels,
                           uint32_t capacity, uint32_t *count) {
    uint32_t total = 0;
    return qa_result(qa_stream_channels(device,
        input ? kAudioObjectPropertyScopeInput : kAudioObjectPropertyScopeOutput,
        channels, capacity, count, &total), QA_DISCOVER);
}
static OSStatus qa_format(AudioDeviceID device, double *rate, uint32_t *frames) {
    OSStatus status = qa_read(device, kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyScopeGlobal, rate, sizeof(*rate));
    if (status != noErr) return status;
    return qa_read(device, kAudioDevicePropertyBufferFrameSize,
        kAudioObjectPropertyScopeGlobal, frames, sizeof(*frames));
}

/* Known validation risk: removal does not document an in-flight listener drain.
 * A call before its counter increment can race retirement. See README.md. */
static OSStatus qa_property_listener(AudioObjectID object, UInt32 count,
                                     const AudioObjectPropertyAddress addresses[], void *context) {
    (void)object;
    QaAudio *audio = context;
    atomic_fetch_add_explicit(&audio->active_callbacks, 1, memory_order_seq_cst);
    for (UInt32 i = 0; i < count; ++i) {
        if (addresses[i].mSelector == kAudioDevicePropertyNominalSampleRate)
            atomic_fetch_add_explicit(&audio->rate_generation, 1, memory_order_release);
        if (addresses[i].mSelector == kAudioDevicePropertyBufferFrameSize)
            atomic_fetch_add_explicit(&audio->frame_generation, 1, memory_order_release);
    }
    if (atomic_load_explicit(&audio->enabled, memory_order_acquire)) {
        for (UInt32 i = 0; i < count; ++i) {
            if (addresses[i].mSelector == kAudioDeviceProcessorOverload) {
                audio->overload(audio->telemetry_context, 0);
            } else {
                /* A live format/device change requires a new stream. Never reallocate here. */
                uint32_t reason = addresses[i].mSelector == kAudioDevicePropertyDeviceIsAlive ? 3 : 4;
                atomic_store_explicit(&audio->invalidated, reason, memory_order_release);
                audio->overload(audio->telemetry_context, reason);
            }
        }
    }
    atomic_fetch_sub_explicit(&audio->active_callbacks, 1, memory_order_seq_cst);
    return noErr;
}
static OSStatus qa_listener(QaAudio *audio, AudioObjectPropertySelector selector,
                            uint8_t *attached, int add) {
    if (!add && !*attached) return noErr;
    AudioObjectPropertyAddress address = qa_address(selector, kAudioObjectPropertyScopeGlobal);
    OSStatus status = add
        ? AudioObjectAddPropertyListener(audio->device, &address, qa_property_listener, audio)
        : AudioObjectRemovePropertyListener(audio->device, &address, qa_property_listener, audio);
    if (status == noErr) *attached = add ? 1 : 0;
    return status;
}
static OSStatus qa_request(QaAudio *audio, AudioObjectPropertySelector selector,
                           const void *value, UInt32 size) {
    AudioObjectPropertyAddress address = qa_address(selector, kAudioObjectPropertyScopeGlobal);
    _Atomic uint32_t *listener_generation = selector == kAudioDevicePropertyNominalSampleRate
        ? &audio->rate_generation : &audio->frame_generation;
    const uint32_t generation = atomic_load_explicit(listener_generation, memory_order_acquire);
    OSStatus status = AudioObjectSetPropertyData(audio->device, &address, 0, NULL, size, value);
    if (status != noErr) return status;
    for (uint32_t poll = 0; poll < QA_POLL_LIMIT; ++poll) {
        if (atomic_load_explicit(listener_generation, memory_order_acquire) != generation)
            return noErr;
        qa_poll_delay();
    }
    return QA_TIMEOUT;
}
static OSStatus qa_quiesce(QaAudio *audio) {
    for (uint32_t poll = 0; poll < QA_POLL_LIMIT; ++poll) {
        if (atomic_load_explicit(&audio->active_callbacks, memory_order_seq_cst) == 0) return noErr;
        qa_poll_delay();
    }
    return QA_TIMEOUT;
}

static OSStatus qa_render_callback(void *reference, AudioUnitRenderActionFlags *flags,
                                   const AudioTimeStamp *timestamp, UInt32 bus,
                                   UInt32 frames, AudioBufferList *buffers) {
    (void)bus;
    QaAudio *audio = reference;
    atomic_fetch_add_explicit(&audio->active_callbacks, 1, memory_order_seq_cst);
    qa_zero_buffers(buffers);
    uint32_t expected = 0;
    if (!atomic_compare_exchange_strong_explicit(&audio->writer_active, &expected, 1,
                                                 memory_order_seq_cst, memory_order_seq_cst)) {
        audio->overload(audio->telemetry_context, 0);
        atomic_fetch_sub_explicit(&audio->active_callbacks, 1, memory_order_seq_cst);
        return noErr;
    }
    const uint64_t sample_time = audio->sample_time;
    if (!atomic_load_explicit(&audio->enabled, memory_order_acquire)) goto finish;
    uint32_t reason = atomic_load_explicit(&audio->invalidated, memory_order_acquire);
    if (reason != 0) goto finish;
    if (frames == 0 || frames > QA_MAX_FRAMES) {
        atomic_store_explicit(&audio->invalidated, 5, memory_order_release);
        audio->overload(audio->telemetry_context, 5);
        goto finish;
    }
    if (frames != audio->frames) {
        atomic_store_explicit(&audio->invalidated, 4, memory_order_release);
        audio->overload(audio->telemetry_context, 4);
        goto finish;
    }
    float *output = NULL;
    if (audio->outputs != 0) {
        if (buffers == NULL || buffers->mNumberBuffers != 1) goto overload;
        AudioBuffer *buffer = &buffers->mBuffers[0];
        if (buffer->mData == NULL || buffer->mNumberChannels != audio->outputs ||
            buffer->mDataByteSize != frames * audio->outputs * (uint32_t)sizeof(float)) goto overload;
        output = buffer->mData;
    }
    if (audio->inputs != 0) {
        AudioBufferList captured = {
            .mNumberBuffers = 1,
            .mBuffers = {{ .mNumberChannels = audio->inputs,
                          .mDataByteSize = frames * audio->inputs * (uint32_t)sizeof(float),
                          .mData = audio->input_scratch }}
        };
        if (AudioUnitRender(audio->unit, flags, timestamp, 1, frames, &captured) != noErr ||
            captured.mNumberBuffers != 1 || captured.mBuffers[0].mNumberChannels != audio->inputs ||
            captured.mBuffers[0].mData != audio->input_scratch ||
            captured.mBuffers[0].mDataByteSize != frames * audio->inputs * (uint32_t)sizeof(float))
            goto overload;
    }
    uint64_t ticks = timestamp != NULL && (timestamp->mFlags & kAudioTimeStampHostTimeValid)
        ? timestamp->mHostTime : mach_absolute_time();
    /* Quotient/remainder conversion avoids overflowing after a long host uptime. */
    uint64_t nanos = (ticks / audio->timebase.denom) * audio->timebase.numer +
        (ticks % audio->timebase.denom) * audio->timebase.numer / audio->timebase.denom;
    audio->render(audio->context, audio->input_scratch, output, frames, sample_time, nanos);
    audio->sample_time += frames;
    goto finish;
overload:
    audio->overload(audio->telemetry_context, 0);
finish:
    atomic_store_explicit(&audio->writer_active, 0, memory_order_seq_cst);
    atomic_fetch_sub_explicit(&audio->active_callbacks, 1, memory_order_seq_cst);
    return noErr;
}

static OSStatus qa_latency(AudioDeviceID device, AudioObjectPropertyScope scope, uint32_t *latency) {
    uint32_t device_latency = 0, safety = 0;
    OSStatus status = qa_read(device, kAudioDevicePropertyLatency, scope, &device_latency, sizeof(device_latency));
    if (status != noErr) return status;
    status = qa_read(device, kAudioDevicePropertySafetyOffset, scope, &safety, sizeof(safety));
    if (status != noErr) return status;
    /* Directional device latency excludes per-stream converter latency. Use the largest stream. */
    AudioObjectPropertyAddress address = qa_address(kAudioDevicePropertyStreams, scope);
    UInt32 size = 0;
    status = AudioObjectGetPropertyDataSize(device, &address, 0, NULL, &size);
    if (status != noErr) return status;
    AudioStreamID *streams = size == 0 ? NULL : malloc(size);
    if (size != 0 && streams == NULL) return QA_MEMORY;
    uint32_t stream_latency = 0;
    if (size != 0) {
        status = AudioObjectGetPropertyData(device, &address, 0, NULL, &size, streams);
        if (status == noErr) {
            for (UInt32 i = 0; i < size / sizeof(AudioStreamID); ++i) {
                uint32_t value = 0;
                status = qa_read(streams[i], kAudioStreamPropertyLatency,
                    kAudioObjectPropertyScopeGlobal, &value, sizeof(value));
                if (status != noErr) break;
                if (value > stream_latency) stream_latency = value;
            }
        }
    }
    free(streams);
    if (status != noErr) return status;
    uint64_t sum = (uint64_t)device_latency + safety + stream_latency;
    *latency = sum > UINT32_MAX ? UINT32_MAX : (uint32_t)sum;
    return noErr;
}

QaResult qa_audio_info(QaAudio *audio, QaInfo *info) {
    memset(info, 0, sizeof(*info));
    info->device_id = audio->device;
    OSStatus status = qa_format(audio->device, &info->sample_rate, &info->frames);
    if (status != noErr) return qa_result(status, QA_DISCOVER);
    if (audio->inputs != 0) info->has_input_latency = qa_latency(audio->device, kAudioObjectPropertyScopeInput, &info->input_latency) == noErr;
    if (audio->outputs != 0) info->has_output_latency = qa_latency(audio->device, kAudioObjectPropertyScopeOutput, &info->output_latency) == noErr;
    return qa_result(noErr, 0);
}

QaResult qa_audio_stop(QaAudio *audio) {
    atomic_store_explicit(&audio->enabled, 0, memory_order_release);
    if (audio->started) {
        OSStatus status = AudioOutputUnitStop(audio->unit);
        if (status != noErr) return qa_result(status, QA_STOP);
        audio->started = 0;
    }
    return qa_result(qa_quiesce(audio), QA_STOP);
}
QaResult qa_audio_start(QaAudio *audio) {
    if (audio->started) return qa_result(noErr, 0);
    double rate = 0;
    uint32_t frames = 0;
    OSStatus status = qa_format(audio->device, &rate, &frames);
    if (status != noErr) return qa_result(status, QA_START);
    if (rate != audio->sample_rate || frames != audio->frames ||
        atomic_load_explicit(&audio->invalidated, memory_order_acquire)) return qa_result(QA_FORMAT, QA_START);
    atomic_store_explicit(&audio->enabled, 1, memory_order_release);
    /* Even a failed start is treated as possibly running until retirement proves otherwise. */
    audio->started = 1;
    status = AudioOutputUnitStart(audio->unit);
    if (status != noErr) atomic_store_explicit(&audio->enabled, 0, memory_order_release);
    return qa_result(status, QA_START);
}

QaResult qa_audio_destroy(QaAudio *audio) {
    atomic_store_explicit(&audio->enabled, 0, memory_order_release);
    OSStatus status = qa_listener(audio, kAudioDevicePropertyNominalSampleRate, &audio->rate_listener, 0);
    if (status == noErr) status = qa_listener(audio, kAudioDevicePropertyBufferFrameSize, &audio->frame_listener, 0);
    if (status == noErr) status = qa_listener(audio, kAudioDeviceProcessorOverload, &audio->overload_listener, 0);
    if (status == noErr) status = qa_listener(audio, kAudioDevicePropertyDeviceIsAlive, &audio->alive_listener, 0);
    if (status != noErr) return qa_result(status, QA_RETIRE);
    QaResult stopped = qa_audio_stop(audio);
    if (stopped.status != noErr) return stopped;
    if (audio->attached) {
        AURenderCallbackStruct callback = {0};
        status = AudioUnitSetProperty(audio->unit,
            audio->outputs ? kAudioUnitProperty_SetRenderCallback : kAudioOutputUnitProperty_SetInputCallback,
            audio->outputs ? kAudioUnitScope_Input : kAudioUnitScope_Global, 0, &callback, sizeof(callback));
        if (status != noErr) return qa_result(status, QA_RETIRE);
        audio->attached = 0;
    }
    status = qa_quiesce(audio);
    if (status != noErr) return qa_result(status, QA_RETIRE);
    if (audio->initialized) {
        status = AudioUnitUninitialize(audio->unit);
        if (status != noErr) return qa_result(status, QA_RETIRE);
        audio->initialized = 0;
    }
    if (audio->created) {
        status = AudioComponentInstanceDispose(audio->unit);
        if (status != noErr) return qa_result(status, QA_RETIRE);
        audio->created = 0;
        audio->unit = NULL;
    }
    /* Only this result returns callback ownership to Rust. No native pointer remains. */
    audio->render = NULL;
    audio->overload = NULL;
    audio->context = NULL;
    audio->telemetry_context = NULL;
    free(audio->input_scratch);
    free(audio);
    return (QaResult){ .status = 0, .operation = 0, .retired = 1 };
}

static QaResult qa_failed_open(QaAudio *audio, OSStatus status, uint32_t operation) {
    QaResult cleanup = qa_audio_destroy(audio);
    return (QaResult){ .status = status, .operation = operation, .retired = cleanup.retired };
}

QaResult qa_audio_open(QaAudio **result, uint32_t device, uint32_t sample_rate,
                       uint32_t frames, uint32_t inputs, uint32_t outputs,
                       void *context, QaRender render, void *telemetry_context, QaOverload overload) {
    *result = NULL;
    if (sample_rate == 0 || frames == 0 || frames > QA_MAX_FRAMES ||
        inputs > QA_MAX_CHANNELS || outputs > QA_MAX_CHANNELS || inputs + outputs == 0)
        return (QaResult){ .status = QA_FORMAT, .operation = QA_DEVICE, .retired = 1 };
    QaAudio *audio = calloc(1, sizeof(*audio));
    if (audio == NULL) return (QaResult){ .status = QA_MEMORY, .operation = QA_CREATE, .retired = 1 };
    *result = audio;
    atomic_init(&audio->active_callbacks, 0);
    atomic_init(&audio->writer_active, 0);
    atomic_init(&audio->enabled, 0);
    atomic_init(&audio->invalidated, 0);
    atomic_init(&audio->rate_generation, 0);
    atomic_init(&audio->frame_generation, 0);
    audio->device = device;
    audio->inputs = inputs;
    audio->outputs = outputs;
    audio->frames = frames;
    audio->sample_rate = sample_rate;
    audio->context = context;
    audio->telemetry_context = telemetry_context;
    audio->render = render;
    audio->overload = overload;
    if (mach_timebase_info(&audio->timebase) != KERN_SUCCESS || audio->timebase.denom == 0)
        return qa_failed_open(audio, QA_FORMAT, QA_CREATE);
    if (device == kAudioObjectUnknown) {
        OSStatus status = qa_read(kAudioObjectSystemObject,
            outputs ? kAudioHardwarePropertyDefaultOutputDevice : kAudioHardwarePropertyDefaultInputDevice,
            kAudioObjectPropertyScopeGlobal, &audio->device, sizeof(audio->device));
        if (status != noErr || audio->device == kAudioObjectUnknown)
            return qa_failed_open(audio, status != noErr ? status : QA_FORMAT, QA_RESOLVE);
    }
    uint32_t physical_inputs = 0, physical_outputs = 0;
    OSStatus status = qa_channels(audio->device, kAudioObjectPropertyScopeInput, &physical_inputs);
    if (status == noErr) status = qa_channels(audio->device, kAudioObjectPropertyScopeOutput, &physical_outputs);
    if (status != noErr) return qa_failed_open(audio, status, QA_DISCOVER);
    if (physical_inputs < inputs || physical_outputs < outputs)
        return qa_failed_open(audio, QA_FORMAT, QA_DEVICE);
    AudioValueRange frame_range = {0};
    status = qa_read(audio->device, kAudioDevicePropertyBufferFrameSizeRange,
        kAudioObjectPropertyScopeGlobal, &frame_range, sizeof(frame_range));
    if (status != noErr) return qa_failed_open(audio, status, QA_DISCOVER);
    if (frames < frame_range.mMinimum || frames > frame_range.mMaximum)
        return qa_failed_open(audio, QA_FORMAT, QA_DEVICE);
    double current_rate = 0;
    uint32_t current_frames = 0;
    status = qa_format(audio->device, &current_rate, &current_frames);
    if (status != noErr) return qa_failed_open(audio, status, QA_DISCOVER);
    status = qa_listener(audio, kAudioDevicePropertyNominalSampleRate, &audio->rate_listener, 1);
    if (status == noErr) status = qa_listener(audio, kAudioDevicePropertyBufferFrameSize, &audio->frame_listener, 1);
    if (status != noErr) return qa_failed_open(audio, status, QA_DEVICE);
    if (current_rate != audio->sample_rate) {
        status = qa_request(audio, kAudioDevicePropertyNominalSampleRate, &audio->sample_rate, sizeof(audio->sample_rate));
        if (status != noErr) return qa_failed_open(audio, status, QA_DEVICE);
        status = qa_format(audio->device, &current_rate, &current_frames);
        if (status != noErr) return qa_failed_open(audio, status, QA_DISCOVER);
    }
    if (current_frames != frames) {
        status = qa_request(audio, kAudioDevicePropertyBufferFrameSize, &frames, sizeof(frames));
        if (status != noErr) return qa_failed_open(audio, status, QA_DEVICE);
    }
    status = qa_format(audio->device, &current_rate, &current_frames);
    if (status != noErr || current_rate != audio->sample_rate || current_frames != frames)
        return qa_failed_open(audio, status != noErr ? status : QA_FORMAT, QA_DEVICE);
    /* Retire request listeners before attaching live change listeners. Queued
       setup notifications must not be mistaken for a later format change. */
    status = qa_listener(audio, kAudioDevicePropertyNominalSampleRate, &audio->rate_listener, 0);
    if (status == noErr) status = qa_listener(audio, kAudioDevicePropertyBufferFrameSize, &audio->frame_listener, 0);
    if (status == noErr) status = qa_quiesce(audio);
    if (status != noErr) return qa_failed_open(audio, status, QA_DEVICE);
    AudioComponentDescription description = {
        .componentType = kAudioUnitType_Output,
        .componentSubType = kAudioUnitSubType_HALOutput,
        .componentManufacturer = kAudioUnitManufacturer_Apple
    };
    AudioComponent component = AudioComponentFindNext(NULL, &description);
    if (component == NULL) return qa_failed_open(audio, QA_COMPONENT, QA_CREATE);
    status = AudioComponentInstanceNew(component, &audio->unit);
    if (status != noErr) return qa_failed_open(audio, status, QA_CREATE);
    audio->created = 1;
    UInt32 input_enabled = inputs != 0, output_enabled = outputs != 0;
    status = AudioUnitSetProperty(audio->unit, kAudioOutputUnitProperty_EnableIO,
        kAudioUnitScope_Input, 1, &input_enabled, sizeof(input_enabled));
    if (status == noErr) status = AudioUnitSetProperty(audio->unit, kAudioOutputUnitProperty_EnableIO,
        kAudioUnitScope_Output, 0, &output_enabled, sizeof(output_enabled));
    if (status == noErr) status = AudioUnitSetProperty(audio->unit, kAudioOutputUnitProperty_CurrentDevice,
        kAudioUnitScope_Global, 0, &audio->device, sizeof(audio->device));
    if (status != noErr) return qa_failed_open(audio, status, QA_UNIT);
    AudioStreamBasicDescription format = {
        .mSampleRate = audio->sample_rate, .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        .mFramesPerPacket = 1, .mBitsPerChannel = 8 * sizeof(float)
    };
    if (outputs != 0) {
        format.mBytesPerPacket = format.mBytesPerFrame = outputs * sizeof(float);
        format.mChannelsPerFrame = outputs;
        status = AudioUnitSetProperty(audio->unit, kAudioUnitProperty_StreamFormat,
            kAudioUnitScope_Input, 0, &format, sizeof(format));
        if (status != noErr) return qa_failed_open(audio, status, QA_UNIT);
        SInt32 *map = malloc(physical_outputs * sizeof(SInt32));
        if (map == NULL) return qa_failed_open(audio, QA_MEMORY, QA_UNIT);
        for (uint32_t i = 0; i < physical_outputs; ++i) map[i] = i < outputs ? (SInt32)i : -1;
        status = AudioUnitSetProperty(audio->unit, kAudioOutputUnitProperty_ChannelMap,
            kAudioUnitScope_Input, 0, map, physical_outputs * sizeof(SInt32));
        free(map);
        if (status != noErr) return qa_failed_open(audio, status, QA_UNIT);
    }
    if (inputs != 0) {
        format.mBytesPerPacket = format.mBytesPerFrame = inputs * sizeof(float);
        format.mChannelsPerFrame = inputs;
        status = AudioUnitSetProperty(audio->unit, kAudioUnitProperty_StreamFormat,
            kAudioUnitScope_Output, 1, &format, sizeof(format));
        if (status != noErr) return qa_failed_open(audio, status, QA_UNIT);
        SInt32 map[QA_MAX_CHANNELS];
        for (uint32_t i = 0; i < inputs; ++i) map[i] = (SInt32)i;
        status = AudioUnitSetProperty(audio->unit, kAudioOutputUnitProperty_ChannelMap,
            kAudioUnitScope_Output, 1, map, inputs * sizeof(SInt32));
        if (status != noErr) return qa_failed_open(audio, status, QA_UNIT);
        audio->input_scratch = calloc((size_t)frames * inputs, sizeof(float));
        if (audio->input_scratch == NULL) return qa_failed_open(audio, QA_MEMORY, QA_UNIT);
        UInt32 should_allocate = 0;
        status = AudioUnitSetProperty(audio->unit, kAudioUnitProperty_ShouldAllocateBuffer,
            kAudioUnitScope_Output, 1, &should_allocate, sizeof(should_allocate));
        if (status != noErr) return qa_failed_open(audio, status, QA_UNIT);
    }
    UInt32 maximum_frames = frames;
    status = AudioUnitSetProperty(audio->unit, kAudioUnitProperty_MaximumFramesPerSlice,
        kAudioUnitScope_Global, 0, &maximum_frames, sizeof(maximum_frames));
    UInt32 size = sizeof(maximum_frames);
    if (status == noErr) status = AudioUnitGetProperty(audio->unit, kAudioUnitProperty_MaximumFramesPerSlice,
        kAudioUnitScope_Global, 0, &maximum_frames, &size);
    if (status != noErr || maximum_frames < frames)
        return qa_failed_open(audio, status != noErr ? status : QA_FORMAT, QA_UNIT);
    AURenderCallbackStruct callback = { .inputProc = qa_render_callback, .inputProcRefCon = audio };
    status = AudioUnitSetProperty(audio->unit,
        outputs ? kAudioUnitProperty_SetRenderCallback : kAudioOutputUnitProperty_SetInputCallback,
        outputs ? kAudioUnitScope_Input : kAudioUnitScope_Global, 0, &callback, sizeof(callback));
    if (status != noErr) return qa_failed_open(audio, status, QA_UNIT);
    audio->attached = 1;
    status = AudioUnitInitialize(audio->unit);
    if (status != noErr) return qa_failed_open(audio, status, QA_INITIALIZE);
    audio->initialized = 1;
    status = qa_listener(audio, kAudioDevicePropertyNominalSampleRate, &audio->rate_listener, 1);
    if (status == noErr) status = qa_listener(audio, kAudioDevicePropertyBufferFrameSize, &audio->frame_listener, 1);
    if (status != noErr) return qa_failed_open(audio, status, QA_DEVICE);
    if (AudioObjectHasProperty(audio->device, &(AudioObjectPropertyAddress){kAudioDeviceProcessorOverload, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain})) {
        status = qa_listener(audio, kAudioDeviceProcessorOverload, &audio->overload_listener, 1);
        if (status != noErr) return qa_failed_open(audio, status, QA_DEVICE);
    }
    status = qa_listener(audio, kAudioDevicePropertyDeviceIsAlive, &audio->alive_listener, 1);
    if (status != noErr) return qa_failed_open(audio, status, QA_DEVICE);
    return qa_result(noErr, 0);
}

/* Copies an AudioObjectID array property. count is the full length; at most
 * capacity IDs are written, so the caller can retry with a larger buffer. */
static QaResult qa_object_list(AudioObjectID object, AudioObjectPropertySelector selector,
                               uint32_t *ids, uint32_t capacity, uint32_t *count, uint32_t operation) {
    *count = 0;
    AudioObjectPropertyAddress address = qa_address(selector, kAudioObjectPropertyScopeGlobal);
    UInt32 size = 0;
    OSStatus status = AudioObjectGetPropertyDataSize(object, &address, 0, NULL, &size);
    if (status != noErr) return qa_result(status, operation);
    if (size == 0) return qa_result(noErr, 0);
    AudioObjectID *list = malloc(size);
    if (list == NULL) return qa_result(QA_MEMORY, operation);
    status = AudioObjectGetPropertyData(object, &address, 0, NULL, &size, list);
    if (status == noErr) {
        *count = size / (uint32_t)sizeof(AudioObjectID);
        for (uint32_t i = 0; i < *count && i < capacity; ++i) ids[i] = list[i];
    }
    free(list);
    return qa_result(status, operation);
}
QaResult qa_audio_devices(uint32_t *ids, uint32_t capacity, uint32_t *count) {
    return qa_object_list(kAudioObjectSystemObject, kAudioHardwarePropertyDevices, ids, capacity, count, QA_DISCOVER);
}
QaResult qa_audio_device_info(uint32_t device, QaDevice *result) {
    memset(result, 0, sizeof(*result));
    result->device_id = device;
    OSStatus status = qa_channels(device, kAudioObjectPropertyScopeInput, &result->input_channels);
    if (status == noErr) status = qa_channels(device, kAudioObjectPropertyScopeOutput, &result->output_channels);
    if (status != noErr) return qa_result(status, QA_DISCOVER);
    AudioValueRange range = {0};
    if (qa_read(device, kAudioDevicePropertyBufferFrameSizeRange, kAudioObjectPropertyScopeGlobal, &range, sizeof(range)) == noErr) {
        result->minimum_frames = (uint32_t)range.mMinimum;
        result->maximum_frames = (uint32_t)range.mMaximum;
    }
    AudioObjectPropertyAddress address = qa_address(kAudioDevicePropertyAvailableNominalSampleRates, kAudioObjectPropertyScopeGlobal);
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(device, &address, 0, NULL, &size) == noErr && size != 0) {
        AudioValueRange *rates = malloc(size);
        if (rates == NULL) return qa_result(QA_MEMORY, QA_DISCOVER);
        if (AudioObjectGetPropertyData(device, &address, 0, NULL, &size, rates) == noErr) {
            result->rate_count = size / (uint32_t)sizeof(AudioValueRange);
            if (result->rate_count > QA_RATE_RANGES) result->rate_count = QA_RATE_RANGES;
            for (uint32_t i = 0; i < result->rate_count; ++i) {
                result->rates[i].minimum = rates[i].mMinimum;
                result->rates[i].maximum = rates[i].mMaximum;
            }
        }
        free(rates);
    }
    CFStringRef name = NULL;
    if (qa_read(device, kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal, &name, sizeof(name)) == noErr && name != NULL) {
        (void)CFStringGetCString(name, result->name, sizeof(result->name), kCFStringEncodingUTF8);
        CFRelease(name);
    }
    result->name[sizeof(result->name) - 1] = 0;
    CFStringRef uid = NULL;
    status = qa_read(device, kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal,
        &uid, sizeof(uid));
    if (status != noErr) return qa_result(status, QA_DISCOVER);
    if (uid == NULL) return qa_result(QA_FORMAT, QA_DISCOVER);
    Boolean copied = CFStringGetCString(uid, result->uid, sizeof(result->uid), kCFStringEncodingUTF8);
    CFRelease(uid);
    /* Do not return a truncated UID: a persisted choice must remain unique. */
    if (!copied || result->uid[0] == 0) return qa_result(QA_FORMAT, QA_DISCOVER);
    result->uid[sizeof(result->uid) - 1] = 0;
    AudioDeviceID default_input = 0, default_output = 0;
    (void)qa_read(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal, &default_input, sizeof(default_input));
    (void)qa_read(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyScopeGlobal, &default_output, sizeof(default_output));
    result->default_input = device == default_input;
    result->default_output = device == default_output;
    return qa_result(noErr, 0);
}

/* CoreAudio returns a retained workgroup. This handle can outlive the stream. */
QaResult qa_audio_workgroup(QaAudio *audio, void **result) {
    *result = NULL;
    AudioObjectPropertyAddress address = qa_address(kAudioDevicePropertyIOThreadOSWorkgroup, kAudioObjectPropertyScopeGlobal);
    if (!AudioObjectHasProperty(audio->device, &address)) return qa_result(noErr, 0);
    UInt32 size = sizeof(os_workgroup_t);
    OSStatus status = AudioObjectGetPropertyData(audio->device, &address, 0, NULL, &size, result);
    return qa_result(status, QA_WORKGROUP);
}
void qa_workgroup_retain(void *group) { os_retain((os_workgroup_t)group); }
void qa_workgroup_release(void *group) { os_release((os_workgroup_t)group); }
typedef struct { os_workgroup_t group; os_workgroup_join_token_s token; } QaMembership;
int32_t qa_workgroup_join(void *group, void **result) {
    *result = NULL;
    QaMembership *membership = calloc(1, sizeof(*membership));
    if (membership == NULL) return QA_MEMORY;
    membership->group = group;
    int status = os_workgroup_join(membership->group, &membership->token);
    if (status != 0) { free(membership); return status; }
    os_retain(membership->group);
    *result = membership;
    return 0;
}
void qa_workgroup_leave(void *pointer) {
    QaMembership *membership = pointer;
    os_workgroup_leave(membership->group, &membership->token);
    os_release(membership->group);
    free(membership);
}

/* A private aggregate: only this process sees it, and it ends with the process.
 * devices[0] is the main sub-device and the clock. Every other sub-device uses
 * drift compensation. Core Audio builds the device asynchronously: the caller
 * waits until its streams appear. */
QaResult qa_aggregate_create(const char *uid, const uint32_t *devices, uint32_t count,
                             uint32_t *result) {
    *result = kAudioObjectUnknown;
    if (count == 0) return qa_result(kAudio_ParamError, QA_AGGREGATE);
    CFMutableArrayRef subdevices = CFArrayCreateMutable(kCFAllocatorDefault, count, &kCFTypeArrayCallBacks);
    CFMutableDictionaryRef description = CFDictionaryCreateMutable(kCFAllocatorDefault, 0,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    CFStringRef aggregate_uid = CFStringCreateWithCString(kCFAllocatorDefault, uid, kCFStringEncodingUTF8);
    CFStringRef main_uid = NULL;
    QaResult outcome = qa_result(noErr, 0);
    if (subdevices == NULL || description == NULL || aggregate_uid == NULL) {
        outcome = qa_result(QA_MEMORY, QA_AGGREGATE);
        goto cleanup;
    }
    for (uint32_t i = 0; i < count; ++i) {
        CFStringRef device_uid = NULL;
        OSStatus status = qa_read(devices[i], kAudioDevicePropertyDeviceUID,
            kAudioObjectPropertyScopeGlobal, &device_uid, sizeof(device_uid));
        if (status != noErr || device_uid == NULL) {
            if (device_uid != NULL) CFRelease(device_uid);
            outcome = qa_result(status != noErr ? status : QA_FORMAT, QA_RESOLVE);
            goto cleanup;
        }
        CFMutableDictionaryRef entry = CFDictionaryCreateMutable(kCFAllocatorDefault, 0,
            &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
        if (entry == NULL) {
            CFRelease(device_uid);
            outcome = qa_result(QA_MEMORY, QA_AGGREGATE);
            goto cleanup;
        }
        CFDictionarySetValue(entry, CFSTR(kAudioSubDeviceUIDKey), device_uid);
        CFDictionarySetValue(entry, CFSTR(kAudioSubDeviceDriftCompensationKey),
            i == 0 ? kCFBooleanFalse : kCFBooleanTrue);
        CFArrayAppendValue(subdevices, entry);
        CFRelease(entry);
        if (i == 0) main_uid = device_uid;
        else CFRelease(device_uid);
    }
    CFDictionarySetValue(description, CFSTR(kAudioAggregateDeviceUIDKey), aggregate_uid);
    CFDictionarySetValue(description, CFSTR(kAudioAggregateDeviceNameKey), CFSTR("Quanta aggregate"));
    CFDictionarySetValue(description, CFSTR(kAudioAggregateDeviceSubDeviceListKey), subdevices);
    CFDictionarySetValue(description, CFSTR(kAudioAggregateDeviceMainSubDeviceKey), main_uid);
    CFDictionarySetValue(description, CFSTR(kAudioAggregateDeviceIsPrivateKey), kCFBooleanTrue);
    CFDictionarySetValue(description, CFSTR(kAudioAggregateDeviceIsStackedKey), kCFBooleanFalse);
    AudioObjectID aggregate = kAudioObjectUnknown;
    OSStatus status = AudioHardwareCreateAggregateDevice(description, &aggregate);
    if (status == noErr && aggregate == kAudioObjectUnknown) status = QA_FORMAT;
    if (status == noErr) *result = aggregate;
    outcome = qa_result(status, QA_AGGREGATE);
cleanup:
    if (main_uid != NULL) CFRelease(main_uid);
    if (aggregate_uid != NULL) CFRelease(aggregate_uid);
    if (description != NULL) CFRelease(description);
    if (subdevices != NULL) CFRelease(subdevices);
    return outcome;
}
/* The active sub-devices, in the order of the aggregate's streams. */
QaResult qa_aggregate_members(uint32_t aggregate, uint32_t *ids, uint32_t capacity, uint32_t *count) {
    return qa_object_list(aggregate, kAudioAggregateDevicePropertyActiveSubDeviceList,
        ids, capacity, count, QA_AGGREGATE);
}
/* Core Audio removes the device asynchronously, after this call returns. */
QaResult qa_aggregate_destroy(uint32_t aggregate) {
    return qa_result(AudioHardwareDestroyAggregateDevice(aggregate), QA_AGGREGATE);
}
