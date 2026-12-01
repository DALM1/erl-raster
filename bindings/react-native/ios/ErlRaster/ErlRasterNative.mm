#import "ErlRasterNative.h"

#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#import <time.h>

#include "erl_raster.h"
#include "erl_raster_view.h"

// The Objective-C implementation of the C ABI, and the Apple counterpart of `ErlRasterNative.kt`.
//
// This is the only file on this side that names an `erl_raster_*` symbol. Everything above it — the
// module, the buffers, the view — talks to the engine through the selectors declared in the header
// beside it, so the ABI is reachable from one place and the platform code is reachable from another.
// That is the same division the Android half keeps, with a different mechanism: Kotlin crosses
// through JNI entry points named after its own methods, and Objective-C++ crosses a static library
// directly, because there is nothing between the two that a linker needs a name-mangler for.
//
// Four rules hold here, and each one is here because the alternative is a crash or a lie.
//
// **A handle is a pointer, and zero is null.** The header hands the ABI a `uint64_t` and the header
// documents it as an opaque value, so the two representations are converted in exactly one place
// below. A zero handle is the null pointer, which the ABI accepts on `close` and refuses elsewhere,
// and every function that can be reached with one is the ABI's to check rather than this file's.
//
// **A failure is a code, never an exception.** The measured path answers a duration or a negative
// code, and the pairing is kept: a caller reads a value below zero as the code the ABI returned, and
// the reason is read afterwards through `lastError:` if it wants one. Nothing here raises.
//
// **A string out of the ABI is copied out through a fixed buffer.** The ABI writes text into the
// caller's buffer and answers the length it needed, so the length is what decides whether the copy
// happened or the answer is empty. The buffers below are sized for the longest identifier the ABI
// documents with room to spare, and a longer one is truncated by the ABI rather than overrunning.
//
// **The duration of a draw is taken here.** `erl_raster_view_draw` answers a code, not a time: the
// engine has no clock of its own, and a stamp read inside it would measure the engine rather than the
// frame. So the clock is read around the call, exactly as the JNI side reads it around its own, which
// is what keeps the two platforms' numbers comparable.

/// The monotonic clock, in nanoseconds.
///
/// `CLOCK_MONOTONIC` is the right one for a duration: it does not jump when the wall clock is set,
/// and it does advance while the process is running, which is all a duration needs. Nothing here is a
/// timestamp that has to survive a suspend, so the fact that it stops during sleep costs nothing.
static uint64_t ErlRasterNowNanoseconds(void) {
  struct timespec now;
  clock_gettime(CLOCK_MONOTONIC, &now);
  return (uint64_t)now.tv_sec * 1000000000ull + (uint64_t)now.tv_nsec;
}

/// The ABI's runtime behind a handle.
static inline ErlRasterRuntime *ErlRasterRuntimeOf(uint64_t handle) {
  return (ErlRasterRuntime *)(uintptr_t)handle;
}

/// The ABI's view behind a pointer.
static inline ErlRasterView *ErlRasterViewOf(void *view) {
  return (ErlRasterView *)view;
}

@implementation ErlRasterNative

+ (BOOL)available {
  // On Apple the engine is a static library, so whether it is in the build was decided by the linker
  // rather than at run time: a build without it does not link. What can still be wrong is the
  // version, and that is what this answers. It is the one check the Android side cannot make — a
  // `.so` either loads or does not — and the one this side cannot skip.
  return erl_raster_abi_version() == ERL_RASTER_ABI_VERSION;
}

+ (uint32_t)abiVersion {
  return (uint32_t)erl_raster_abi_version();
}

#pragma mark - The measured path

+ (uint64_t)openDevice:(NSString *)device
              platform:(NSString *)platform
               thermal:(uint32_t)thermal
               profile:(nullable NSString *)profile {
  ErlRasterRuntime *runtime = NULL;
  const char *profileText = profile.length > 0 ? profile.UTF8String : NULL;
  const size_t profileLength = profileText != NULL ? strlen(profileText) : 0;
  const int32_t code = erl_raster_open(
      device.UTF8String, platform.UTF8String, thermal, profileText, profileLength, &runtime);
  if (code != ERL_RASTER_OK || runtime == NULL) {
    return 0;
  }
  return (uint64_t)(uintptr_t)runtime;
}

+ (void)close:(uint64_t)handle {
  erl_raster_close(ErlRasterRuntimeOf(handle));
}

+ (int32_t)beginFrame:(uint64_t)handle
              thermal:(uint32_t)thermal
                 cold:(BOOL)cold
             critical:(BOOL)critical {
  return erl_raster_begin_frame(
      ErlRasterRuntimeOf(handle), thermal, cold ? 1 : 0, critical ? 1 : 0);
}

+ (int64_t)blur:(uint64_t)handle
         pixels:(uint8_t *)pixels
          width:(uint32_t)width
         height:(uint32_t)height
              x:(int32_t)x
              y:(int32_t)y
    regionWidth:(uint32_t)regionWidth
   regionHeight:(uint32_t)regionHeight
         radius:(uint32_t)radius
         passes:(uint32_t)passes {
  uint64_t elapsed = 0;
  const int32_t code = erl_raster_blur(ErlRasterRuntimeOf(handle),
                                       pixels,
                                       width,
                                       height,
                                       x,
                                       y,
                                       regionWidth,
                                       regionHeight,
                                       radius,
                                       passes,
                                       &elapsed);
  return code == ERL_RASTER_OK ? (int64_t)elapsed : (int64_t)code;
}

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
             filter:(uint32_t)filter {
  uint64_t elapsed = 0;
  const int32_t code = erl_raster_resample(ErlRasterRuntimeOf(handle),
                                          source,
                                          sourceWidth,
                                          sourceHeight,
                                          pixels,
                                          width,
                                          height,
                                          destinationX,
                                          destinationY,
                                          destinationWidth,
                                          destinationHeight,
                                          filter,
                                          &elapsed);
  return code == ERL_RASTER_OK ? (int64_t)elapsed : (int64_t)code;
}

+ (int32_t)pipelineCount:(uint64_t)handle {
  return erl_raster_pipeline_count(ErlRasterRuntimeOf(handle));
}

+ (nullable NSString *)pipeline:(uint64_t)handle index:(uint32_t)index {
  char buffer[128];
  const int32_t needed = erl_raster_pipeline(ErlRasterRuntimeOf(handle), index, buffer, sizeof buffer);
  // A non-positive answer means the index was out of range or the arguments were unusable, and there
  // is no text to read: the buffer holds whatever the previous call left in it, not a name.
  if (needed <= 0) {
    return nil;
  }
  return [NSString stringWithUTF8String:buffer];
}

+ (nullable NSString *)lastBackend:(uint64_t)handle {
  char buffer[128];
  const int32_t needed = erl_raster_last_backend(ErlRasterRuntimeOf(handle), buffer, sizeof buffer);
  // An empty string is the ABI's answer for "nothing has run yet", and the null this returns is the
  // same fact spelled for a caller: there is no pipeline to name.
  if (needed <= 1) {
    return nil;
  }
  return [NSString stringWithUTF8String:buffer];
}

+ (uint64_t)lastElapsedNs:(uint64_t)handle {
  return erl_raster_last_elapsed_ns(ErlRasterRuntimeOf(handle));
}

+ (uint64_t)lastTransferredBytes:(uint64_t)handle {
  return erl_raster_last_transferred_bytes(ErlRasterRuntimeOf(handle));
}

+ (BOOL)lastSynchronised:(uint64_t)handle {
  // Positive is the answer; a negative code, which is what a null handle produces, is not "true".
  return erl_raster_last_synchronised(ErlRasterRuntimeOf(handle)) > 0;
}

+ (BOOL)isTrusted:(uint64_t)handle {
  return erl_raster_is_trusted(ErlRasterRuntimeOf(handle)) == 1;
}

+ (nullable NSString *)lastError:(uint64_t)handle {
  char buffer[256];
  const int32_t needed = erl_raster_last_error(ErlRasterRuntimeOf(handle), buffer, sizeof buffer);
  if (needed <= 1) {
    return nil;
  }
  return [NSString stringWithUTF8String:buffer];
}

#pragma mark - The display path

+ (int32_t)viewCreate:(CAMetalLayer *)layer
                width:(uint32_t)width
               height:(uint32_t)height
               handle:(void *_Nullable *_Nonnull)handle {
  if (handle == NULL) {
    return ERL_RASTER_INVALID_ARGUMENT;
  }
  // The layer is borrowed rather than taken: its owner is the view that made it, and the C view keeps
  // the pointer only for as long as its owner keeps the layer. The borrow is what the ABI documents,
  // so nothing is retained here and nothing is released in `viewDestroy:`.
  ErlRasterView *view = NULL;
  const int32_t code = erl_raster_view_create((__bridge void *)layer, width, height, &view);
  if (code != ERL_RASTER_OK) {
    return code;
  }
  *handle = (void *)view;
  return ERL_RASTER_OK;
}

+ (void)viewDestroy:(void *)view {
  erl_raster_view_destroy(ErlRasterViewOf(view));
}

+ (int32_t)viewResize:(void *)view width:(uint32_t)width height:(uint32_t)height {
  return erl_raster_view_resize(ErlRasterViewOf(view), width, height);
}

+ (int64_t)viewSetSource:(void *)view
              identifier:(uint64_t)identifier
                  pixels:(const uint8_t *)pixels
                   width:(uint32_t)width
                  height:(uint32_t)height {
  uint64_t uploaded = 0;
  const int32_t code = erl_raster_view_set_source(
      ErlRasterViewOf(view), identifier, pixels, width, height, &uploaded);
  // Zero is the interesting answer rather than a failure: another view already uploaded this picture
  // under the same identifier, so this one borrowed that texture and moved nothing.
  return code == ERL_RASTER_OK ? (int64_t)uploaded : (int64_t)code;
}

+ (int32_t)viewClearSource:(void *)view {
  return erl_raster_view_clear_source(ErlRasterViewOf(view));
}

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
         background:(uint32_t)background {
  const uint64_t started = ErlRasterNowNanoseconds();
  const int32_t code = erl_raster_view_draw(ErlRasterViewOf(view),
                                            sourceX,
                                            sourceY,
                                            sourceWidth,
                                            sourceHeight,
                                            destinationX,
                                            destinationY,
                                            destinationWidth,
                                            destinationHeight,
                                            filter,
                                            background,
                                            NULL,
                                            NULL);
  if (code != ERL_RASTER_OK) {
    return (int64_t)code;
  }
  return (int64_t)(ErlRasterNowNanoseconds() - started);
}

@end
