/*
 * erl_raster.h - the C surface of the ERL Raster adaptive engine.
 *
 * This header is the whole of what a platform needs in order to call the library. Kotlin reaches it
 * through JNI, Swift through a bridging header, and the C++ of a host view can include it directly.
 * It is written by hand and kept in step with `crates/erl-raster-ffi/src/lib.rs`, which is the
 * authority: if the two ever disagree, the Rust source is right and this file is a bug.
 *
 * Four properties hold on every function below, and a caller may rely on all four.
 *
 *   No panic crosses the boundary. Every pointer is checked and every size is checked before it
 *   reaches an allocation. A failure comes back as a negative return code, never as an unwinding
 *   frame, because unwinding into Kotlin or Swift is undefined behaviour.
 *
 *   One handle, no global state. A runtime is an opaque pointer. Two screens in one process get two
 *   runtimes and neither one's decisions move the other's frames. The handle is not a lock: it is
 *   single threaded, and the caller is the one who knows which thread it drives a raster from.
 *
 *   Host-memory targets. Buffers travel as plain pointers to packed RGBA8, premultiplied, which is
 *   what an Android `Bitmap` and an iOS `CGContext` already hold. Adopting one into the core costs
 *   one copy in and one copy out; those copies are the price of a boundary a platform can cross, and
 *   they are named here rather than discovered later in a profile.
 *
 *   The profile and the thermal state are the caller's. Neither is guessed. The profile is produced
 *   on the device it describes by the benchmark binary, and the thermal state is what the platform
 *   reports at the moment of the call. A runtime asked to run in a thermal state other than the one
 *   its profile was taken in reports itself untrusted and stops moving between pipelines, which is
 *   the honest reading: its numbers describe a device that no longer exists.
 */

#ifndef ERL_RASTER_H
#define ERL_RASTER_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* The version of this ABI. Call `erl_raster_abi_version` once at start-up and compare. The handle is
 * opaque and nothing else crosses the boundary, so this number is the entire compatibility contract,
 * and it changes whenever a signature below changes. It is 2 as of the frame meter: nothing above
 * moved, but a build that answers no `erl_raster_meter_*` symbol is one a caller has to be able to
 * tell apart, and this number is how it tells. */
#define ERL_RASTER_ABI_VERSION 2u

/* The return codes. Zero is success; everything else is a failure a caller can branch on. */
#define ERL_RASTER_OK 0
/* A pointer was null, a length did not match, or a profile could not be read. */
#define ERL_RASTER_INVALID_ARGUMENT (-1)
/* The surface is larger than the core will allocate, or the allocator refused. */
#define ERL_RASTER_UNSUPPORTED_SIZE (-2)
/* No pipeline willing to serve this operation is left in the runtime. */
#define ERL_RASTER_NO_PIPELINE (-3)

/* The value `erl_raster_last_synchronised` and friends answer when the handle was null. */
#define ERL_RASTER_INVALID_HANDLE (-1)

/* Thermal codes, numbered the way Android's PowerManager reports them. 0 is the only state in which
 * an absolute measurement is permitted; anything the library does not recognise becomes "unknown",
 * and unknown is deliberately not nominal. */
#define ERL_RASTER_THERMAL_NOMINAL 0u
#define ERL_RASTER_THERMAL_FAIR 1u
#define ERL_RASTER_THERMAL_SERIOUS 2u
#define ERL_RASTER_THERMAL_CRITICAL 3u
#define ERL_RASTER_THERMAL_UNKNOWN 4u

/* Resampling filters, for `erl_raster_resample`. */
#define ERL_RASTER_FILTER_NEAREST 0u
#define ERL_RASTER_FILTER_BILINEAR 1u

/* The runtime, as an application sees it. Opaque on purpose: a caller holds a pointer and never a
 * value, and its fields are none of the caller's business. */
typedef struct ErlRasterRuntime ErlRasterRuntime;

/*
 * The version of the linked ABI.
 */
uint32_t erl_raster_abi_version(void);

/*
 * Builds a runtime. On success writes the handle to `out` and returns ERL_RASTER_OK. On failure leaves
 * `out` as null and returns a negative code.
 *
 * `device` and `platform` are the identity the profile will be keyed by. They are the authority when
 * `profile_text` is absent, and are ignored when it is present, because a profile carries the identity
 * it was measured under. `profile_text` may be null or `profile_length` zero, in which case the
 * runtime starts with no measurements and serves the CPU reference until it has evidence for anything
 * else. A profile that is present and cannot be read is refused rather than ignored: a runtime that
 * believed it held measurements it does not would take every later decision on a lie.
 *
 * `thermal` is the thermal code in effect when the profile was taken.
 */
int32_t erl_raster_open(const char *device,
                        const char *platform,
                        uint32_t thermal,
                        const char *profile_text,
                        size_t profile_length,
                        ErlRasterRuntime **out);

/*
 * Releases a runtime. Passing null is legal and does nothing. Using the handle afterwards is
 * undefined behaviour.
 */
void erl_raster_close(ErlRasterRuntime *runtime);

/*
 * Declares the start of a frame and the conditions it runs in. Call this once per frame, before the
 * operations below.
 *
 * `cold` marks work whose sources have just arrived, as opposed to work on data already in flight.
 * `critical` says that nothing may change pipeline during this frame; evidence still accumulates,
 * but no switch is acted on. Pass zero for both when neither applies.
 *
 * `thermal` is what the platform reports now, not what the profile was taken at.
 */
int32_t erl_raster_begin_frame(ErlRasterRuntime *runtime,
                               uint32_t thermal,
                               int32_t cold,
                               int32_t critical);

/*
 * Applies a separable box blur in place, over a rectangle of the caller's buffer.
 *
 * `pixels` is packed RGBA8, premultiplied, `width * height * 4` bytes. The region is given in the
 * buffer's coordinates and is clipped to it by the core. `radius` and `passes` are clamped by the
 * core to what it supports, so a caller need not pre-clamp them.
 *
 * `elapsed_ns` may be null when the caller does not want the duration. When it is not null it
 * receives the nanoseconds the operation took, measured around the whole of it.
 */
int32_t erl_raster_blur(ErlRasterRuntime *runtime,
                        uint8_t *pixels,
                        uint32_t width,
                        uint32_t height,
                        int32_t x,
                        int32_t y,
                        uint32_t region_width,
                        uint32_t region_height,
                        uint32_t radius,
                        uint32_t passes,
                        uint64_t *elapsed_ns);

/*
 * Scales `source` into the caller's buffer, compositing over what is already there.
 *
 * `source` is never written to and is used for nothing else, so a caller may pass a buffer it does not
 * own. Both buffers are packed RGBA8, premultiplied, as above. The destination rectangle is given in
 * the target's coordinates and is clipped to it, exactly as the reference clips it. `filter` is one of
 * the ERL_RASTER_FILTER_* values; anything else is refused.
 *
 * `elapsed_ns` may be null when the caller does not want the duration.
 */
int32_t erl_raster_resample(ErlRasterRuntime *runtime,
                            const uint8_t *source,
                            uint32_t source_width,
                            uint32_t source_height,
                            uint8_t *pixels,
                            uint32_t width,
                            uint32_t height,
                            int32_t destination_x,
                            int32_t destination_y,
                            uint32_t destination_width,
                            uint32_t destination_height,
                            uint32_t filter,
                            uint64_t *elapsed_ns);

/*
 * How many pipelines this handle holds. The list is stable for the life of the handle and is the order
 * `erl_raster_pipeline` indexes into.
 */
int32_t erl_raster_pipeline_count(ErlRasterRuntime *runtime);

/*
 * Writes the identifier of one pipeline into `buffer` and answers the length it needed, terminator
 * included. A return larger than `capacity` means the text was cut and the caller should retry with a
 * buffer that fits. A negative return means the arguments were unusable or `index` is out of range.
 *
 * Identifiers are the ones the library reports everywhere: "cpu-scalar", "cpu-neon", "gpu-metal",
 * "gpu-vulkan".
 */
int32_t erl_raster_pipeline(ErlRasterRuntime *runtime,
                            uint32_t index,
                            char *buffer,
                            size_t capacity);

/*
 * Writes the identifier of the pipeline that ran the most recent operation, or an empty string when
 * nothing has run yet. Answers the length it needed, as `erl_raster_pipeline` does.
 */
int32_t erl_raster_last_backend(ErlRasterRuntime *runtime, char *buffer, size_t capacity);

/*
 * The duration, in nanoseconds, of the most recent operation, or zero when it failed or nothing has
 * run yet.
 */
uint64_t erl_raster_last_elapsed_ns(ErlRasterRuntime *runtime);

/*
 * The bytes the most recent operation moved, or zero when it failed.
 *
 * This is the number that explains a small batch losing to the CPU on a GPU: a host-memory target is
 * uploaded and downloaded, and both are counted here. It is offered so a caller can see the cost
 * rather than wonder at it.
 */
uint64_t erl_raster_last_transferred_bytes(ErlRasterRuntime *runtime);

/*
 * Whether the most recent operation had to block before returning. True means the caller paid for a
 * pipeline drain on this frame, which is the cost a GPU submission carries and a CPU operation does
 * not. Answers a negative code when the handle is null.
 */
int32_t erl_raster_last_synchronised(ErlRasterRuntime *runtime);

/*
 * Whether the profile still describes the condition the device is in. False means the thermal reading
 * no longer matches the one the profile was taken at, so the arbitration has returned to the
 * reference and every number in the profile describes a device that no longer exists. A caller that
 * shows this to a person is showing them something true.
 */
int32_t erl_raster_is_trusted(ErlRasterRuntime *runtime);

/*
 * Writes the reason the most recent call failed, or an empty string when it did not. Answers the
 * length it needed, as `erl_raster_pipeline` does.
 */
int32_t erl_raster_last_error(ErlRasterRuntime *runtime, char *buffer, size_t capacity);

/*
 * The frame meter: whether a screen was smooth, and the frames that were missed getting there.
 *
 * It is a handle of its own rather than part of the runtime, and that is the point of it. A runtime is
 * driven from whichever thread does the raster work; a meter is fed from the thread the display hands
 * its vsync callbacks to, which is the main thread on both platforms. Two handles, two threads, and no
 * shared state between them.
 *
 * The clock is the host's, and the practice is: call `erl_raster_meter_record` from the platform's own
 * frame callback with the timestamp it produced - `Choreographer`'s `frameTimeNanos` on Android,
 * `CADisplayLink`'s timestamp on Apple - and nothing else. A stamp read inside the library would
 * measure the library rather than the screen, and would add the very pause it exists to detect.
 *
 * A report is a fixed sequence of `uint64_t`s whose meaning is fixed by position. The order is part of
 * the ABI: appending to it is compatible, and inserting into it is not.
 */

/* How many values a report is made of. */
#define ERL_RASTER_METER_FIELDS 13u

/* The frames report, in the order `erl_raster_meter_report` writes them.
 *
 *   0  frames           How many intervals the report covers, at most the meter's capacity.
 *   1  target_ns        The refresh period the meter was opened with. The bar a miss is counted at.
 *   2  p50_ns           The median interval.
 *   3  p95_ns           The nearest-rank interval at the ninety-fifth percentile.
 *   4  p99_ns           The nearest-rank interval at the ninety-ninth percentile.
 *   5  worst_ns         The longest interval held.
 *   6  jank             How many intervals missed at least one refresh period.
 *   7  dropped          How many refresh periods the display did not get, summed over the window.
 *   8  windows          How many critical windows have been closed since the last reset.
 *   9  window_frames    How many intervals were recorded inside a critical window, since the reset.
 *   10 window_jank      How many of those were janky, since the reset.
 *   11 window_worst_ns  The longest interval inside a critical window, since the reset.
 *   12 gaps             How many intervals were too long to be frames, since the reset.
 *
 * Fields 0 through 7 describe the last `capacity` frames the meter holds, so they move as the window
 * slides and they can be read together. Fields 8 through 12 describe what has happened since the
 * last reset, and do not slide. Every duration is in nanoseconds; every other value is a count.
 * Nothing here is a ratio or a score, because those compress and the caller can divide two of these
 * to get the one it wants.
 *
 * Field 12 is the one worth reading twice. A backgrounded application stops receiving vsync, so the
 * first stamp after a return is separated from the last by however long the person was elsewhere.
 * That is not a frame that took eight seconds, and folding it into `worst_ns` would make the report
 * describe a phone in a pocket. It is counted here instead, and kept out of fields 0 through 7.
 */

/* A frame meter, as an application sees it. Opaque on purpose, as the runtime is. */
typedef struct ErlRasterMeter ErlRasterMeter;

/*
 * Builds a frame meter that judges frames against `target_period_ns`.
 *
 * `target_period_ns` is the display's refresh period as the host measured it - a billion divided by
 * the refresh rate - and it is the bar a missed frame is counted against. A zero means the host could
 * not say, and falls back to 60 Hz rather than being divided by.
 */
int32_t erl_raster_meter_open(uint64_t target_period_ns, ErlRasterMeter **out);

/* Releases a meter. Passing null is legal and does nothing. */
void erl_raster_meter_close(ErlRasterMeter *meter);

/*
 * Tells the meter a frame was presented at `frame_time_ns`, as the platform's clock reported it.
 *
 * The first stamp only starts the clock: an interval needs two, so the call that sets the origin is
 * not counted. A stamp that is not later than the one before it is not an interval either, and is
 * ignored as a frame while still becoming the origin the next one is measured from. An interval too
 * long to be a frame — the meter was left without food, which is what a backgrounded application
 * looks like — is counted in field 12 (`gaps`) and kept out of the window, so a pause between two
 * sessions is never reported as a stutter.
 */
int32_t erl_raster_meter_record(ErlRasterMeter *meter, uint64_t frame_time_ns);

/*
 * Opens a critical window: a stretch of frames the host cares about not stuttering through - a
 * keyboard appearing, an account being switched, a violent scroll. Opening one inside an open one
 * does nothing, so a gesture may open a window without checking whether one is already open.
 */
int32_t erl_raster_meter_begin_window(ErlRasterMeter *meter);

/* Closes a critical window, counting it when one was open. */
int32_t erl_raster_meter_end_window(ErlRasterMeter *meter);

/* Forgets every sample and every count, keeping the target. An offset into a measurement session. */
int32_t erl_raster_meter_reset(ErlRasterMeter *meter);

/*
 * Writes the report into `fields` and answers how many values the report is made of.
 *
 * `fields` must point to `capacity` writable `uint64_t`s. A return larger than `capacity` means the
 * tail of the report was left out, so a caller reading it that way is reading a partial report rather
 * than an overrun, exactly as `erl_raster_pipeline` answers a text too long for its buffer. A
 * negative return means the arguments themselves were unusable.
 */
int32_t erl_raster_meter_report(ErlRasterMeter *meter, uint64_t *fields, size_t capacity);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* ERL_RASTER_H */
