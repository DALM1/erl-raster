#import <Foundation/Foundation.h>

NS_ASSUME_NONNULL_BEGIN

@class CAMetalLayer;

/**
 * The ERL Raster library, as Objective-C++ sees it.
 *
 * This is the Apple counterpart of the Android `ErlRasterNative` object, and it exists for the same
 * reason: everything that crosses into Rust does so here and nowhere else. The Android side reaches
 * the engine through JNI entry points whose names are derived from Kotlin method names; this side
 * reaches the same C library directly through `erl_raster.h` and `erl_raster_view.h`, because a
 * static library needs no name-mangling layer between it and its caller.
 *
 * The wrapper is deliberately thin. It does not translate errors, it does not build lists, and it
 * holds no state: it renames `erl_raster_*` into something an Objective-C caller can write and
 * converts the two functions that report a duration by an out-parameter into ones that answer it.
 * What the ABI documents about handles, lifetimes and ordering applies here unchanged.
 */
@interface ErlRasterNative : NSObject

/** Whether the linked library implements the ABI this package was written against. */
+ (BOOL)available;

/** The version of the ABI the linked library implements. */
+ (uint32_t)abiVersion;

#pragma mark - The measured path

/**
 * Builds a runtime and answers its handle, or zero when it could not be built.
 *
 * `profile` may be nil, in which case the runtime starts with no measurements. A profile that is
 * present and cannot be read is refused rather than ignored: a runtime that believed it held
 * measurements it does not would take every later decision on a lie.
 */
+ (uint64_t)openDevice:(NSString *)device
              platform:(NSString *)platform
               thermal:(uint32_t)thermal
               profile:(nullable NSString *)profile;

/** Releases a runtime. Zero is accepted and does nothing. */
+ (void)close:(uint64_t)handle;

/** Declares the start of a frame. Call it once per operation, with the current thermal reading. */
+ (int32_t)beginFrame:(uint64_t)handle
              thermal:(uint32_t)thermal
                 cold:(BOOL)cold
             critical:(BOOL)critical;

/**
 * Blurs a rectangle of `pixels` in place and answers the nanoseconds it took, or a negative code.
 *
 * `pixels` is packed RGBA8, `width * height * 4` writable bytes. The region is given in the buffer's
 * coordinates and is clipped to it by the core.
 */
+ (int64_t)blur:(uint64_t)handle
         pixels:(uint8_t *)pixels
          width:(uint32_t)width
         height:(uint32_t)height
              x:(int32_t)x
              y:(int32_t)y
    regionWidth:(uint32_t)regionWidth
   regionHeight:(uint32_t)regionHeight
         radius:(uint32_t)radius
         passes:(uint32_t)passes;

/**
 * Scales `source` into `pixels`, both packed RGBA8, and answers the nanoseconds it took or a negative
 * code. `source` is never written to. The destination rectangle is clipped to the target by the core,
 * exactly as the reference clips it.
 */
+ (int64_t)resample:(uint64_t)handle
             source:(const uint8_t *)source
        sourceWidth:(uint32_t)sourceWidth
       sourceHeight:(uint32_t)sourceHeight
             pixels:(uint8_t *)pixels
              width:(uint32_t)width
             height:(uint32_t)height
       destinationX:(int32_t)destinationX
       destinationY:(int32_t)destinationY
   destinationWidth:(uint32_t)destinationWidth
  destinationHeight:(uint32_t)destinationHeight
             filter:(uint32_t)filter;

/** How many pipelines the runtime holds. */
+ (int32_t)pipelineCount:(uint64_t)handle;

/** The identifier of one pipeline, or nil when the index is out of range. */
+ (nullable NSString *)pipeline:(uint64_t)handle index:(uint32_t)index;

/** The pipeline that ran the most recent operation, or nil when nothing has run yet. */
+ (nullable NSString *)lastBackend:(uint64_t)handle;

/** The nanoseconds the most recent operation took. */
+ (uint64_t)lastElapsedNs:(uint64_t)handle;

/** The bytes the most recent operation moved. */
+ (uint64_t)lastTransferredBytes:(uint64_t)handle;

/** Whether the most recent operation had to block before returning. */
+ (BOOL)lastSynchronised:(uint64_t)handle;

/** Whether the profile still describes the condition the device is in. */
+ (BOOL)isTrusted:(uint64_t)handle;

/** The reason the most recent call failed, or nil when it did not. */
+ (nullable NSString *)lastError:(uint64_t)handle;

#pragma mark - The display path

/**
 * Builds a view over a layer and answers the ABI's code, writing the handle to `handle` on success.
 *
 * `layer` must stay valid until `viewDestroy:` is called on the handle returned here, which the view
 * that owns the layer keeps true by destroying the native view before it lets the layer go. `width`
 * and `height` are the layer's `drawableSize`, in physical pixels, and must not be zero: this is why
 * a view builds itself from a laid-out size rather than from its initialiser.
 *
 * The layer's `drawableSize` must already be the size passed here. The two are the same number and
 * the layer is what the driver reads to size a swapchain image, so a caller that changed one without
 * the other would draw into an image of the wrong extent.
 */
+ (int32_t)viewCreate:(CAMetalLayer *)layer
                width:(uint32_t)width
               height:(uint32_t)height
               handle:(void *_Nullable *_Nonnull)handle;

/** Releases a view. The layer is the caller's, and is not released here. */
+ (void)viewDestroy:(void *)view;

/** Resizes the view. A no-op when the size has not changed. */
+ (int32_t)viewResize:(void *)view width:(uint32_t)width height:(uint32_t)height;

/**
 * Shows a picture in the view, uploading it only if the device does not already hold it, and answers
 * the bytes this call moved or a negative code.
 *
 * `pixels` is packed RGBA8, `width * height * 4` readable bytes. `identifier` names the picture, and
 * it is what lets two views of one picture share a single upload: the first to ask for it moves the
 * bytes, every other one borrows that texture and is answered zero.
 */
+ (int64_t)viewSetSource:(void *)view
              identifier:(uint64_t)identifier
                  pixels:(const uint8_t *)pixels
                   width:(uint32_t)width
                  height:(uint32_t)height;

/** Forgets the uploaded picture, so the view draws its background alone. */
+ (int32_t)viewClearSource:(void *)view;

/**
 * Draws the picture into the view and presents it, answering the nanoseconds it took or a negative
 * code.
 *
 * The duration is taken around the whole submission — the acquire, the pass and the present —
 * because a shorter one, read from inside the driver, would be a number that looks better and
 * describes nothing.
 */
+ (int64_t)viewDraw:(void *)view
            sourceX:(int32_t)sourceX
            sourceY:(int32_t)sourceY
        sourceWidth:(uint32_t)sourceWidth
       sourceHeight:(uint32_t)sourceHeight
       destinationX:(int32_t)destinationX
       destinationY:(int32_t)destinationY
   destinationWidth:(uint32_t)destinationWidth
  destinationHeight:(uint32_t)destinationHeight
             filter:(uint32_t)filter
         background:(uint32_t)background;

@end

/**
 * The constants the ABI documents, spelled for an Objective-C caller.
 *
 * They are repeated here rather than reached for through the C header so that a file which only names
 * a filter does not have to include the ABI to do it. The two must agree, and they do: the C header
 * is the authority and this is a transcription of five of its lines.
 */

/** The resampling filters. Nearest copies pixels rather than blending them. */
static const uint32_t ErlRasterFilterNearest = 0;
/** Bilinear blends the four neighbours. What a scaled picture wants. */
static const uint32_t ErlRasterFilterBilinear = 1;

/** The thermal codes, numbered the way Android's PowerManager reports them. */
static const uint32_t ErlRasterThermalNominal = 0;
static const uint32_t ErlRasterThermalFair = 1;
static const uint32_t ErlRasterThermalSerious = 2;
static const uint32_t ErlRasterThermalCritical = 3;
static const uint32_t ErlRasterThermalUnknown = 4;

/** The identifier of the CPU reference, which every build links. */
static NSString *const ErlRasterPipelineReference = @"cpu-scalar";

NS_ASSUME_NONNULL_END
