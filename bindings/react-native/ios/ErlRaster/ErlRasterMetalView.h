#import <UIKit/UIKit.h>

#import "ErlRasterNative.h"

NS_ASSUME_NONNULL_BEGIN

@class ErlRasterBuffer;

/** How the picture is fitted into the view. */
typedef NS_ENUM(NSInteger, ErlRasterContentFit) {
  /** The whole picture is shown, centred, with the background around the edges it misses. */
  ErlRasterContentFitContain = 0,
  /** The picture fills the view and the overhang on each side is cropped away. */
  ErlRasterContentFitCover = 1,
};

/**
 * Opaque black, packed the way the ABI packs a colour: `0xAARRGGBB`.
 *
 * Spelled through `0xFF000000u` because the literal does not fit in a signed 32-bit int, and the
 * conversion back is what makes it the same value Android's `-0x1000000` is.
 */
static const NSInteger ErlRasterDefaultBackground = (NSInteger)(int32_t)0xFF000000u;

/**
 * A picture on the screen, drawn by the engine rather than by Core Animation.
 *
 * This is the zero-copy half of the library's story, and the Apple counterpart of `ErlRasterView` on
 * Android. The measured half takes a host buffer, computes into another one and hands it back, which
 * is what makes it byte-exact and what makes it expensive: an image that goes through it crosses the
 * bus twice. This view takes a picture *once*, into a texture the GPU holds, and every later frame —
 * a resize, a scroll, a re-crop — presents it without moving a byte of it.
 *
 * What replaces Android's `SurfaceView` here is a `CAMetalLayer`, and it is the whole of the
 * difference between the two sides. Android owns the surface, so the view is told when one arrives and
 * when it goes; on Apple the layer is a property of the view itself, created from `+layerClass` and
 * owned by Core Animation, so the only moment it does not exist is the moment the view does not. The
 * lifecycle below follows from that: the native view is built when there is a laid-out size to build
 * it for, and released when the view leaves the window, which is the nearest thing this platform has
 * to a surface being destroyed.
 *
 * Every native call below is made on the main thread, which is where UIKit lays a view out and the
 * only thread a `CAMetalLayer` may be used on, so a single view is never driven from two threads at
 * once.
 */
@interface ErlRasterMetalView : UIView

/**
 * Shows the picture, or clears the view when it is `nil`.
 *
 * A picture the registry no longer holds is answered `nil` by the caller, which is what a view asked
 * for an identifier nobody holds should show: nothing, rather than a stale frame.
 */
- (void)setPicture:(nullable ErlRasterBuffer *)picture;

/** Sets the sampler. Nearest copies pixels, bilinear blends them; a thumbnail wants the latter. */
@property (nonatomic, assign) NSInteger filter;

/** Sets whether the picture is fitted inside the view or cropped to fill it. */
@property (nonatomic, assign) ErlRasterContentFit contentFit;

/** Sets the colour the rest of the view is filled with, packed as the ABI packs a colour. */
@property (nonatomic, assign) NSInteger background;

/** The nanoseconds the most recent draw took, or zero when nothing has been drawn yet. */
- (uint64_t)lastDrawNanoseconds;

/** The reason the most recent operation failed, or `nil` when nothing has failed. */
- (nullable NSString *)lastErrorMessage;

@end

NS_ASSUME_NONNULL_END
