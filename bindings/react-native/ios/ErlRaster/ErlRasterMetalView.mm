#import "ErlRasterMetalView.h"

#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#import <math.h>

#import "ErlRasterBuffers.h"
#import "ErlRasterNative.h"

// The Apple counterpart of `ErlRasterView.kt`, and the only file on this side that names a
// `CAMetalLayer`.
//
// The Android view is a `SurfaceView`, and the whole of its lifecycle comes from that: the platform
// owns the surface, so the view is told when one arrives (`surfaceChanged`) and when it goes
// (`surfaceDestroyed`), and those are the two moments the native handle is built and dropped. Apple
// has no such callback, because a layer is not a surface: it is a property of the view itself,
// created from `+layerClass` and owned by Core Animation. The nearest two moments are therefore the
// ones below — a laid-out size is what a swapchain needs, so the handle is built when the view first
// has one, and a view that leaves the window is the closest thing this platform has to a surface
// being destroyed, so the handle is dropped there.
//
// Two calling rules hold, and both come from the platform rather than from taste.
//
// **Every native call is made on the main thread.** UIKit lays a view out there and a `CAMetalLayer`
// may only be driven from there, so a single view is never reached from two threads at once. The
// property setters arrive on the main thread for the same reason, and the draw they trigger happens
// inline on it.
//
// **The layer's `drawableSize` is set before the native view is built against it.** The driver reads
// the layer's own size to size a swapchain image, and the ABI documents that the size it is handed
// must already be the layer's. A view that set one without the other would draw into an image of the
// wrong extent, which is why the two are written together in one place below.

/// What a draw is given: which part of the picture to show, and where that part lands in the view.
typedef struct {
  int32_t sourceX;
  int32_t sourceY;
  uint32_t sourceWidth;
  uint32_t sourceHeight;
  int32_t destinationX;
  int32_t destinationY;
  uint32_t destinationWidth;
  uint32_t destinationHeight;
} ErlRasterPlacement;

/// Rounds the way Kotlin's `roundToInt` does, which is to the nearest, halves away from zero.
static inline int32_t ErlRasterRound(double value) {
  return (int32_t)llround(value);
}

/// A rounded size, never below one pixel: a zero-extent rectangle is not something the ABI accepts.
static inline NSInteger ErlRasterAtLeastOne(double value) {
  const NSInteger rounded = (NSInteger)llround(value);
  return rounded < 1 ? 1 : rounded;
}

/// The tag every line from this view is written under, matching the one the Android side uses.
static NSString *const ErlRasterViewTag = @"ErlRasterView";

@implementation ErlRasterMetalView {
  /// The native view, or null when there is no laid-out size to draw into.
  void *_handle;

  /// The layer's size in physical pixels, which is what a destination rectangle is measured in.
  uint32_t _drawableWidth;
  uint32_t _drawableHeight;

  /// The picture to show, and whether the view has already been given it.
  ErlRasterBuffer *_picture;
  BOOL _uploaded;

  /// What the last draw cost, and what went wrong if anything did.
  uint64_t _lastDrawNs;
  NSString *_lastError;
}

+ (Class)layerClass {
  // The layer is the drawing surface, so the view is a `CAMetalLayer` wearing a `UIView`. This is the
  // one line that replaces Android's `SurfaceView`: everything else follows from there being a layer
  // rather than a surface to be told about.
  return CAMetalLayer.class;
}

- (instancetype)initWithFrame:(CGRect)frame {
  self = [super initWithFrame:frame];
  if (self == nil) {
    return nil;
  }
  _filter = (NSInteger)ErlRasterFilterBilinear;
  _contentFit = ErlRasterContentFitContain;
  _background = ErlRasterDefaultBackground;
  [self configureLayer];
  return self;
}

// -------------------------------------------------------------------------------------------------
// The layer
// -------------------------------------------------------------------------------------------------

/// Gives the layer the device it draws with and the properties the presenter expects.
///
/// Called from the initialiser and again when the view enters a window, because a layer that has not
/// been laid out yet may still have no device: this is the earliest a `CAMetalLayer` can be given one.
- (void)configureLayer {
  CAMetalLayer *layer = (CAMetalLayer *)self.layer;
  if (layer.device == nil) {
    layer.device = MTLCreateSystemDefaultDevice();
  }
  // Opaque and framebuffer-only, which is what the presenter expects: it writes every pixel of the
  // drawable itself, so nothing behind it needs to be composited and no read-back is wanted.
  layer.opaque = YES;
  layer.framebufferOnly = YES;
  layer.contentsScale = self.contentScaleFactor > 0 ? self.contentScaleFactor : self.traitCollection.displayScale;
  self.opaque = YES;
}

- (void)layoutSubviews {
  [super layoutSubviews];
  [self prepare];
  [self draw];
}

- (void)didMoveToWindow {
  [super didMoveToWindow];
  if (self.window == nil) {
    // The view is off screen. A surface would have been destroyed here, so the native view goes with
    // it: keeping one alive behind a window that is gone is a swapchain nothing will draw into.
    [self releaseView];
    return;
  }
  [self configureLayer];
  [self setNeedsLayout];
}

// -------------------------------------------------------------------------------------------------
// What the view manager sets
// -------------------------------------------------------------------------------------------------

- (void)setPicture:(nullable ErlRasterBuffer *)picture {
  // The buffer, not its identifier, is what is kept: a view showing a picture keeps it alive even
  // after the caller has released the name it was filed under, which is what a list that recycles
  // tiles depends on.
  _picture = picture;
  // A new picture is not in the texture yet, and the frame that showed the old one has to be replaced
  // rather than left on the screen while a smaller one is uploaded behind it.
  _uploaded = NO;
  [self draw];
}

- (void)setFilter:(NSInteger)filter {
  if (_filter == filter) {
    return;
  }
  _filter = filter;
  [self draw];
}

- (void)setContentFit:(ErlRasterContentFit)contentFit {
  if (_contentFit == contentFit) {
    return;
  }
  _contentFit = contentFit;
  [self draw];
}

- (void)setBackground:(NSInteger)background {
  if (_background == background) {
    return;
  }
  _background = background;
  [self draw];
}

- (uint64_t)lastDrawNanoseconds {
  return _lastDrawNs;
}

- (nullable NSString *)lastErrorMessage {
  return _lastError;
}

// -------------------------------------------------------------------------------------------------
// The native view
// -------------------------------------------------------------------------------------------------

/// Builds or resizes the native view for the current laid-out size, and answers whether it is ready.
///
/// The size is taken here rather than in the initialiser because a swapchain of zero extent is refused
/// by the driver and a view has no extent until it has been laid out once. A view that has been
/// collapsed to nothing releases what it holds instead: there is no frame to draw, and the next real
/// layout builds it again.
- (BOOL)prepare {
  CAMetalLayer *layer = (CAMetalLayer *)self.layer;
  CGFloat scale = self.contentScaleFactor;
  if (scale <= 0) {
    scale = self.traitCollection.displayScale;
  }
  if (scale <= 0) {
    scale = 1;
  }
  const CGSize bounds = self.bounds.size;
  const uint32_t width = (uint32_t)llround(bounds.width * scale);
  const uint32_t height = (uint32_t)llround(bounds.height * scale);

  if (width == 0 || height == 0) {
    [self releaseView];
    return NO;
  }

  // The driver reads the layer's own drawable size, so the two are written together and before the
  // native view is built against them.
  layer.drawableSize = CGSizeMake(width, height);
  layer.contentsScale = scale;
  _drawableWidth = width;
  _drawableHeight = height;

  if (_handle == NULL) {
    if (!ErlRasterNative.available) {
      [self fail:@"the erl-raster native library is not part of this build for this ABI"];
      return NO;
    }
    void *handle = NULL;
    // Zero is `ERL_RASTER_OK`; anything else is a negative code and the view stays unbuilt.
    const int32_t code = [ErlRasterNative viewCreate:layer width:width height:height handle:&handle];
    if (code != 0 || handle == NULL) {
      [self fail:[NSString stringWithFormat:@"the view could not be created (code %d)", code]];
      return NO;
    }
    _handle = handle;
    _lastError = nil;
    NSLog(@"[%@] created for a %ux%u layer", ErlRasterViewTag, width, height);
    return YES;
  }

  const int32_t code = [ErlRasterNative viewResize:_handle width:width height:height];
  if (code != 0) {
    [self fail:[NSString stringWithFormat:@"the view could not be resized to %ux%u (code %d)",
                                          width, height, code]];
    return NO;
  }
  return YES;
}

/// Releases the native view. The layer is the view's own and is not released here.
- (void)releaseView {
  void *handle = _handle;
  _handle = NULL;
  _uploaded = NO;
  if (handle == NULL) {
    return;
  }
  [ErlRasterNative viewDestroy:handle];
  NSLog(@"[%@] released", ErlRasterViewTag);
}

// -------------------------------------------------------------------------------------------------
// Drawing
// -------------------------------------------------------------------------------------------------

/// Draws what the view holds, uploading the picture first when the device does not have it yet.
///
/// A call with nothing to draw is not skipped: the frame that came before is still on the screen, and
/// leaving it there while the view is asked to be empty is how a list ends up showing a thumbnail
/// under the picture that replaced it.
- (void)draw {
  if (_handle == NULL) {
    return;
  }

  ErlRasterBuffer *picture = _picture;
  if (picture == nil) {
    [ErlRasterNative viewClearSource:_handle];
    _uploaded = NO;
    [self submit:ErlRasterPlacement{0}];
    return;
  }
  if (!_uploaded && ![self upload:picture]) {
    return;
  }
  [self submit:[self placementOfWidth:(int32_t)picture.width height:(int32_t)picture.height]];
}

/// Hands the picture to the native view. Answers whether the view now holds it.
///
/// The picture is named by its identifier rather than handed over blind, which is what lets a second
/// view of the same picture borrow the texture the first one uploaded instead of uploading a copy of
/// its own. The native side answers how many bytes it moved, and the log says which of the two things
/// happened: an upload, or a borrowing of one that was already there.
- (BOOL)upload:(ErlRasterBuffer *)picture {
  const uint32_t width = picture.width;
  const uint32_t height = picture.height;
  if (width == 0 || height == 0 || picture.bytes < (uint64_t)width * height * 4ull) {
    [self fail:[NSString stringWithFormat:@"a %ux%u picture is smaller than the %llu bytes the "
                                          @"view would read",
                                          width, height, (unsigned long long)picture.bytes]];
    return NO;
  }
  const int64_t moved = [ErlRasterNative viewSetSource:_handle
                                            identifier:picture.identifier
                                                pixels:picture.pixels
                                                 width:width
                                                height:height];
  if (moved < 0) {
    [self fail:[NSString stringWithFormat:@"the picture could not be uploaded (code %lld)",
                                          (long long)moved]];
    return NO;
  }
  _uploaded = YES;
  _lastError = nil;
  if (moved > 0) {
    NSLog(@"[%@] uploaded %ux%u, %lld bytes", ErlRasterViewTag, width, height, (long long)moved);
  } else {
    NSLog(@"[%@] borrowed %ux%u from the device, no bytes moved", ErlRasterViewTag, width, height);
  }
  return YES;
}

/// Runs one draw and keeps what it cost. This is the only call a frame pays for.
- (void)submit:(ErlRasterPlacement)placement {
  const int64_t elapsed = [ErlRasterNative viewDraw:_handle
                                             sourceX:placement.sourceX
                                             sourceY:placement.sourceY
                                         sourceWidth:placement.sourceWidth
                                        sourceHeight:placement.sourceHeight
                                        destinationX:placement.destinationX
                                        destinationY:placement.destinationY
                                    destinationWidth:placement.destinationWidth
                                   destinationHeight:placement.destinationHeight
                                              filter:(uint32_t)_filter
                                          background:(uint32_t)_background];
  if (elapsed < 0) {
    [self fail:[NSString stringWithFormat:@"the draw failed with code %lld", (long long)elapsed]];
    return;
  }
  _lastDrawNs = (uint64_t)elapsed;
  _lastError = nil;
  // One line per presented frame, which is what a probe reads. It is the only number this path can
  // report: the picture was moved in by `upload`, and a draw that moves nothing is the whole point.
  NSLog(@"[%@] drew %ux%u at %d,%d as %ux%u in %lluµs",
        ErlRasterViewTag,
        placement.sourceWidth,
        placement.sourceHeight,
        placement.destinationX,
        placement.destinationY,
        placement.destinationWidth,
        placement.destinationHeight,
        (unsigned long long)(elapsed / 1000));
}

/// What the draw is given: which part of the picture to show, then where that part lands.
///
/// The two rectangles are answered together because they have to agree, and that is the whole
/// difficulty of a fitting. `contain` shows the whole picture, enlarged or reduced until one of its
/// edges reaches the view, centred, with the background left around the other pair. `cover` fills the
/// view, which means cropping: the picture is enlarged until *both* edges reach, and the overhang on
/// each side is dropped.
///
/// The crop is named as a source rectangle rather than as a destination hanging off the view, because
/// the native draw clips the destination against the view while still mapping the whole source onto
/// what survives the clip: a destination of minus two hundred pixels would come back as a picture
/// squashed into the view rather than as one cropped by it. So `cover` hands over the view unchanged
/// and narrows the source to the middle that actually lands inside it.
- (ErlRasterPlacement)placementOfWidth:(int32_t)sourceWidth height:(int32_t)sourceHeight {
  ErlRasterPlacement placement = {0};
  if (sourceWidth <= 0 || sourceHeight <= 0 || _drawableWidth == 0 || _drawableHeight == 0) {
    return placement;
  }

  const double viewWidth = (double)_drawableWidth;
  const double viewHeight = (double)_drawableHeight;
  const double byWidth = viewWidth / (double)sourceWidth;
  const double byHeight = viewHeight / (double)sourceHeight;
  const BOOL cover = _contentFit == ErlRasterContentFitCover;
  const double scale = cover ? (byWidth > byHeight ? byWidth : byHeight)
                             : (byWidth < byHeight ? byWidth : byHeight);

  // The picture at that scale, as a floating point frame, so the cropping below is not read off a
  // rounded number: a pixel of error here is a pixel of the picture shown twice or not at all.
  const double scaledWidth = sourceWidth * scale;
  const double scaledHeight = sourceHeight * scale;

  if (!cover) {
    placement.sourceX = 0;
    placement.sourceY = 0;
    placement.sourceWidth = (uint32_t)sourceWidth;
    placement.sourceHeight = (uint32_t)sourceHeight;
    placement.destinationX = ErlRasterRound((viewWidth - scaledWidth) / 2.0);
    placement.destinationY = ErlRasterRound((viewHeight - scaledHeight) / 2.0);
    placement.destinationWidth = (uint32_t)ErlRasterAtLeastOne(scaledWidth);
    placement.destinationHeight = (uint32_t)ErlRasterAtLeastOne(scaledHeight);
    return placement;
  }

  const double sourceX = (scaledWidth > viewWidth ? (scaledWidth - viewWidth) / 2.0 : 0.0) / scale;
  const double sourceY = (scaledHeight > viewHeight ? (scaledHeight - viewHeight) / 2.0 : 0.0) / scale;
  const double sourceRightBy = sourceX + viewWidth / scale;
  const double sourceBottomBy = sourceY + viewHeight / scale;
  const double sourceRight = sourceRightBy < (double)sourceWidth ? sourceRightBy : (double)sourceWidth;
  const double sourceBottom = sourceBottomBy < (double)sourceHeight ? sourceBottomBy : (double)sourceHeight;
  placement.sourceX = ErlRasterRound(sourceX);
  placement.sourceY = ErlRasterRound(sourceY);
  placement.sourceWidth = (uint32_t)ErlRasterAtLeastOne(sourceRight - sourceX);
  placement.sourceHeight = (uint32_t)ErlRasterAtLeastOne(sourceBottom - sourceY);
  placement.destinationX = 0;
  placement.destinationY = 0;
  placement.destinationWidth = _drawableWidth;
  placement.destinationHeight = _drawableHeight;
  return placement;
}

/// Records a failure and says so once, so a reader of the console has a reason rather than a blank.
- (void)fail:(NSString *)reason {
  _lastError = reason;
  NSLog(@"[%@] %@", ErlRasterViewTag, reason);
}

@end
