#import "ErlRasterModule.h"

#import <CoreGraphics/CoreGraphics.h>
#import <ImageIO/ImageIO.h>
#import <UIKit/UIKit.h>
#import <math.h>
#import <sys/sysctl.h>

#import "ErlRasterBuffers.h"
#import "ErlRasterNative.h"

// The Apple counterpart of `ErlRasterModule.kt`.
//
// The pixels never cross the bridge, on this platform as on the other. A caller hands the module a
// file path, gets back an integer naming a buffer living in native memory, and hands a path back when
// it wants the result written out. Nothing here marshals an image through JavaScript, because the
// cost of doing so would exceed everything the engine saves.
//
// Three properties are worth stating outright, and they are the same three the Android module states.
//
// **Every operation runs on this module's own thread.** `methodQueue` below is a serial queue, so a
// runtime handle is never driven from two threads at once. Nothing here touches the JavaScript thread
// and nothing here touches the main thread.
//
// **The thermal state is read at the moment of the call.** The arbitration refuses to act on a profile
// taken in another thermal state, and it can only know that if it is told the truth each time. Apple
// reports four states, `NSProcessInfo`'s, and they map onto the ABI's codes one for one.
//
// **A missing library is not a failure.** On Apple the engine is a static library, so its presence was
// decided by the linker; what can still be wrong is the ABI version, and that is what `available`
// answers. A build whose version is not the one this package was written against answers
// `available: false` and every call rejects with a message that says so, so the caller keeps the path
// it had before rather than acting on an ABI it does not understand.
//
// One thing is worth stating because it fails silently. A profile is keyed by device, platform and
// thermal state, so the identity below has to agree to the letter with the one `erl-raster-bench`
// writes for the same device. The benchmark reads `hw.machine` and `kern.osproductversion` on Apple,
// which is what this module reads too. A profile whose keys do not match is simply not found, and the
// runtime then reports itself untrusted: it falls back to the CPU reference rather than acting on
// numbers taken in another condition, which is the honest outcome and the one this note exists to
// make unsurprising.

/// The model of the machine, as the platform names it: `hw.machine`, e.g. `iPhone15,3`.
///
/// The model identifier rather than `UIDevice.model`, which answers `iPhone` for every phone and
/// would make every device's profile collide with every other one's.
static NSString *ErlRasterDeviceName(void) {
  size_t size = 0;
  if (sysctlbyname("hw.machine", NULL, &size, NULL, 0) != 0 || size == 0) {
    return @"unknown";
  }
  char *machine = (char *)malloc(size);
  if (machine == NULL) {
    return @"unknown";
  }
  NSString *name = nil;
  if (sysctlbyname("hw.machine", machine, &size, NULL, 0) == 0) {
    name = [NSString stringWithUTF8String:machine];
  }
  free(machine);
  return name.length > 0 ? name : @"unknown";
}

/// The platform and its version, spelled the way the other platforms spell theirs.
static NSString *ErlRasterPlatformName(void) {
  return [NSString stringWithFormat:@"iOS %@", UIDevice.currentDevice.systemVersion];
}

/// The thermal state, in the codes the ABI documents.
///
/// Apple reports four states and the ABI knows five; the fifth, `unknown`, is what a reading that
/// cannot be taken falls back to, and it is deliberately not `nominal`. The four that do exist map
/// onto the ABI's codes in order.
static uint32_t ErlRasterThermalCode(void) {
  switch (NSProcessInfo.processInfo.thermalState) {
    case NSProcessInfoThermalStateNominal:
      return ErlRasterThermalNominal;
    case NSProcessInfoThermalStateFair:
      return ErlRasterThermalFair;
    case NSProcessInfoThermalStateSerious:
      return ErlRasterThermalSerious;
    case NSProcessInfoThermalStateCritical:
      return ErlRasterThermalCritical;
  }
  return ErlRasterThermalUnknown;
}

/// The largest edge of the file as it is stored, which is what a full-size decode should land at.
static NSInteger ErlRasterNaturalMaxDimension(CGImageSourceRef source) {
  CFDictionaryRef properties = CGImageSourceCopyPropertiesAtIndex(source, 0, NULL);
  if (properties == NULL) {
    return 0;
  }
  NSDictionary *dictionary = (__bridge_transfer NSDictionary *)properties;
  const NSInteger width = [dictionary[(id)kCGImagePropertyPixelWidth] integerValue];
  const NSInteger height = [dictionary[(id)kCGImagePropertyPixelHeight] integerValue];
  return width > height ? width : height;
}

/// Decodes a file the way a viewer would, and answers an image the caller owns.
///
/// ImageIO does here what `BitmapFactory` plus `ExifInterface` do on Android, in one call: the
/// thumbnail path subsamples, and the transform option stands the result upright from the file's EXIF
/// header, so a photograph taken in portrait does not arrive on its side. `box` is the longest edge
/// the decode should land at, or zero for the file's own size.
///
/// One difference from the Android decoder is worth naming. Android can only subsample in powers of
/// two, so its result lands at or above the box; ImageIO takes an exact maximum, so its result lands
/// at the box. Both satisfy the contract — the decode never lands *below* what was asked for, which is
/// the property that keeps the engine from having to enlarge a picture it should have read smaller.
static CGImageRef ErlRasterCreateDecodedImage(NSString *path, NSInteger box) {
  NSURL *url = [NSURL fileURLWithPath:path];
  CGImageSourceRef source = CGImageSourceCreateWithURL((__bridge CFURLRef)url, NULL);
  if (source == NULL) {
    return NULL;
  }

  const NSInteger limit = box > 0 ? box : ErlRasterNaturalMaxDimension(source);
  NSMutableDictionary *options = [NSMutableDictionary dictionary];
  // `FromImageAlways` is what makes ImageIO produce a picture from the file rather than hand back a
  // cached thumbnail, and `WithTransform` is what applies the EXIF orientation.
  options[(id)kCGImageSourceCreateThumbnailFromImageAlways] = @YES;
  options[(id)kCGImageSourceCreateThumbnailWithTransform] = @YES;
  options[(id)kCGImageSourceShouldCacheImmediately] = @YES;
  if (limit > 0) {
    options[(id)kCGImageSourceThumbnailMaxPixelSize] = @(limit);
  }

  CGImageRef image = CGImageSourceCreateThumbnailAtIndex(source, 0, (__bridge CFDictionaryRef)options);
  CFRelease(source);
  return image;
}

/// Draws an image into a buffer of packed RGBA8, premultiplied — the layout the engine takes.
///
/// The colour space is sRGB, the same one Android's `ARGB_8888` bitmap is in, so a picture decoded on
/// one platform carries the same values as the same picture decoded on the other.
static BOOL ErlRasterDrawImageIntoBuffer(CGImageRef image,
                                         const uint8_t *pixels,
                                         size_t width,
                                         size_t height) {
  CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
  if (space == NULL) {
    return NO;
  }
  CGContextRef context = CGBitmapContextCreate((void *)pixels,
                                               width,
                                               height,
                                               8,
                                               width * 4,
                                               space,
                                               (CGBitmapInfo)((uint32_t)kCGImageAlphaPremultipliedLast | (uint32_t)kCGBitmapByteOrder32Big));
  CGColorSpaceRelease(space);
  if (context == NULL) {
    return NO;
  }
  // Copy rather than blend, so the destination is the picture and not the picture over whatever the
  // allocation happened to hold.
  CGContextSetBlendMode(context, kCGBlendModeCopy);
  CGContextDrawImage(context, CGRectMake(0, 0, (CGFloat)width, (CGFloat)height), image);
  CGContextRelease(context);
  return YES;
}

/// An image borrowing a buffer of packed RGBA8, so an encoded file is written where the engine left it.
///
/// The image does not own the memory: the data provider is given no release callback, so the buffer
/// must outlive the image. Callers keep the buffer alive across the encode for exactly that reason.
static CGImageRef ErlRasterCreateImageFromBuffer(const uint8_t *pixels, size_t width, size_t height) {
  CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
  if (space == NULL) {
    return NULL;
  }
  CGDataProviderRef provider = CGDataProviderCreateWithData(NULL, pixels, width * height * 4, NULL);
  if (provider == NULL) {
    CGColorSpaceRelease(space);
    return NULL;
  }
  CGImageRef image = CGImageCreate(width,
                                   height,
                                   8,
                                   32,
                                   width * 4,
                                   space,
                                   (CGBitmapInfo)((uint32_t)kCGImageAlphaPremultipliedLast | (uint32_t)kCGBitmapByteOrder32Big),
                                   provider,
                                   NULL,
                                   false,
                                   kCGRenderingIntentDefault);
  CGDataProviderRelease(provider);
  CGColorSpaceRelease(space);
  return image;
}

/// Writes an image to a file as PNG or JPEG, and answers how many bytes were written, or zero.
///
/// The destination's directory is created first, which is what makes a caller free to name a file in a
/// subtree that does not exist yet — the shape the thumbnail path wants, since the caller names a file
/// inside the scratch directory rather than the directory itself.
static NSUInteger ErlRasterWriteImage(CGImageRef image,
                                      NSString *path,
                                      NSString *format,
                                      NSInteger quality) {
  NSString *directory = [path stringByDeletingLastPathComponent];
  if (directory.length > 0) {
    [[NSFileManager defaultManager] createDirectoryAtPath:directory
                              withIntermediateDirectories:YES
                                               attributes:nil
                                                    error:NULL];
  }

  const BOOL isPng = [format caseInsensitiveCompare:@"png"] == NSOrderedSame;
  // The uniform type identifiers of the two formats, spelled as the literals ImageIO documents
  // rather than reached for through a framework: they are stable strings, and naming them here keeps
  // this file from importing an entire module for two of them.
  CFStringRef type = isPng ? CFSTR("public.png") : CFSTR("public.jpeg");
  NSURL *url = [NSURL fileURLWithPath:path];
  CGImageDestinationRef destination = CGImageDestinationCreateWithURL((__bridge CFURLRef)url, type, 1, NULL);
  if (destination == NULL) {
    return 0;
  }
  const NSInteger clamped = quality < 1 ? 1 : (quality > 100 ? 100 : quality);
  NSDictionary *properties =
      @{ (__bridge NSString *)kCGImageDestinationLossyCompressionQuality: @((double)clamped / 100.0) };
  CGImageDestinationAddImage(destination, image, (__bridge CFDictionaryRef)properties);
  const BOOL wrote = CGImageDestinationFinalize(destination);
  CFRelease(destination);
  if (!wrote) {
    return 0;
  }
  NSDictionary *attributes = [[NSFileManager defaultManager] attributesOfItemAtPath:path error:NULL];
  return (NSUInteger)[attributes[NSFileSize] unsignedLongLongValue];
}

@implementation ErlRasterModule {
  /// The runtime, opened on first use and closed when the module is torn down.
  uint64_t _handle;
}

- (dispatch_queue_t)methodQueue {
  // One thread, so a handle is never driven from two at once. The engine is single threaded by
  // construction, and this is the one place that is enforced.
  return dispatch_queue_create("com.erl.raster.module", DISPATCH_QUEUE_SERIAL);
}

+ (BOOL)requiresMainQueueSetup {
  // Nothing here reaches for UIKit at construction time; `UIDevice` is only read when an operation
  // asks for the platform's name, from the queue above.
  return NO;
}

RCT_EXPORT_MODULE(ErlRaster)

// -------------------------------------------------------------------------------------------------
// Lifecycle and introspection
// -------------------------------------------------------------------------------------------------

- (void)invalidate {
  [ErlRasterBuffers releaseAll];
  const uint64_t handle = _handle;
  _handle = 0;
  if (handle != 0) {
    [ErlRasterNative close:handle];
  }
}

/// Refuses a call cleanly when the linked library is not the ABI this package was written against.
- (BOOL)requireLibrary:(RCTPromiseRejectBlock)reject {
  if ([ErlRasterNative available]) {
    return YES;
  }
  reject(@"erl_raster_unavailable",
         @"the erl-raster native library is not part of this build for this ABI",
         nil);
  return NO;
}

/// The runtime, opened on first use and closed when the module goes away.
- (uint64_t)runtime {
  if (_handle != 0) {
    return _handle;
  }
  _handle = [ErlRasterNative openDevice:ErlRasterDeviceName()
                               platform:ErlRasterPlatformName()
                                thermal:ErlRasterThermalCode()
                                profile:nil];
  return _handle;
}

/// Announces a frame and answers the runtime, keeping the two inseparable.
///
/// The library is told the thermal state before every operation rather than once at start-up, because
/// a phone heats up while it is used and a runtime that was told `nominal` an hour ago would keep
/// acting on measurements that no longer apply.
- (uint64_t)frame {
  const uint64_t runtime = [self runtime];
  [ErlRasterNative beginFrame:runtime thermal:ErlRasterThermalCode() cold:NO critical:NO];
  return runtime;
}

/// Builds the answer every measured operation reports alongside its result.
- (NSDictionary *)resultOf:(int64_t)elapsedNs {
  const uint64_t runtime = _handle;
  NSString *backend = [ErlRasterNative lastBackend:runtime];
  return @{
    @"elapsedNs" : @((double)elapsedNs),
    @"backend" : backend ?: (id)[NSNull null],
    @"transferredBytes" : @((double)[ErlRasterNative lastTransferredBytes:runtime]),
    @"synchronised" : @([ErlRasterNative lastSynchronised:runtime]),
    @"trusted" : @([ErlRasterNative isTrusted:runtime]),
  };
}

/// The pipelines a runtime holds, in order, as the array every caller expects.
- (NSArray<NSString *> *)pipelineNamesOf:(uint64_t)runtime {
  const int32_t count = [ErlRasterNative pipelineCount:runtime];
  NSMutableArray<NSString *> *names = [NSMutableArray arrayWithCapacity:(NSUInteger)(count > 0 ? count : 0)];
  for (int32_t index = 0; index < count; index++) {
    [names addObject:[ErlRasterNative pipeline:runtime index:(uint32_t)index] ?: @""];
  }
  return names;
}

RCT_EXPORT_METHOD(isAvailable:(RCTPromiseResolveBlock)resolve reject:(RCTPromiseRejectBlock)reject) {
  if (![ErlRasterNative available]) {
    resolve(@{
      @"available" : @NO,
      @"reason" : @"the erl-raster native library is not part of this build for this ABI",
    });
    return;
  }
  resolve(@{ @"available" : @YES, @"abiVersion" : @([ErlRasterNative abiVersion]) });
}

/**
 * Opens the runtime with a profile, or without one.
 *
 * A profile is a file the benchmark produced on this device, and `profileThermal` is the state it was
 * taken in. Passing the wrong one is not an error the module can detect: the runtime will simply
 * report itself untrusted, which is the honest answer and the one a caller can act on.
 */
RCT_EXPORT_METHOD(open:(NSString *)profile
        profileThermal:(nonnull NSNumber *)profileThermal
               resolve:(RCTPromiseResolveBlock)resolve
                reject:(RCTPromiseRejectBlock)reject) {
  if (![self requireLibrary:reject]) {
    return;
  }
  if (_handle != 0) {
    [ErlRasterNative close:_handle];
    _handle = 0;
  }
  _handle = [ErlRasterNative openDevice:ErlRasterDeviceName()
                               platform:ErlRasterPlatformName()
                                thermal:profileThermal.unsignedIntValue
                                profile:profile];
  if (_handle == 0) {
    reject(@"erl_raster", @"the erl-raster runtime could not be opened", nil);
    return;
  }
  resolve(@{
    @"pipelines" : [self pipelineNamesOf:_handle],
    @"device" : ErlRasterDeviceName(),
    @"platform" : ErlRasterPlatformName(),
    @"thermal" : @(ErlRasterThermalCode()),
  });
}

/** Releases the runtime and every buffer it was asked to hold. */
RCT_EXPORT_METHOD(close:(RCTPromiseResolveBlock)resolve reject:(RCTPromiseRejectBlock)reject) {
  [ErlRasterBuffers releaseAll];
  if (_handle != 0) {
    [ErlRasterNative close:_handle];
    _handle = 0;
  }
  resolve(@{});
}

/**
 * The directory the module is allowed to write into.
 *
 * A thumbnail is produced by naming its destination, and JavaScript has no way to name a path this
 * application may write to: the module owns that answer, so it hands it over. The directory is the
 * application's own caches, which the system is free to reclaim and which needs no permission.
 */
RCT_EXPORT_METHOD(scratchDirectory:(RCTPromiseResolveBlock)resolve
                           reject:(RCTPromiseRejectBlock)reject) {
  NSArray<NSString *> *paths = NSSearchPathForDirectoriesInDomains(NSCachesDirectory, NSUserDomainMask, YES);
  NSString *caches = paths.firstObject;
  if (caches.length == 0) {
    reject(@"erl_raster", @"the caches directory is not available", nil);
    return;
  }
  NSString *directory = [caches stringByAppendingPathComponent:@"erl-raster"];
  NSError *error = nil;
  if (![[NSFileManager defaultManager] createDirectoryAtPath:directory
                                 withIntermediateDirectories:YES
                                                  attributes:nil
                                                       error:&error]) {
    reject(@"erl_raster", @"the scratch directory could not be created", error);
    return;
  }
  resolve(@{ @"path" : directory });
}

/** The pipelines this build linked, the CPU reference first. */
RCT_EXPORT_METHOD(pipelineNames:(RCTPromiseResolveBlock)resolve reject:(RCTPromiseRejectBlock)reject) {
  if (![self requireLibrary:reject]) {
    return;
  }
  const uint64_t runtime = [self runtime];
  resolve(@{ @"pipelines" : [self pipelineNamesOf:runtime] });
}

/** What the engine is doing: which pipeline ran last, how long it took, and whether it is trusted. */
RCT_EXPORT_METHOD(status:(RCTPromiseResolveBlock)resolve reject:(RCTPromiseRejectBlock)reject) {
  if (![self requireLibrary:reject]) {
    return;
  }
  const uint64_t runtime = [self runtime];
  NSString *backend = [ErlRasterNative lastBackend:runtime];
  NSString *error = [ErlRasterNative lastError:runtime];
  resolve(@{
    @"device" : ErlRasterDeviceName(),
    @"platform" : ErlRasterPlatformName(),
    @"thermal" : @(ErlRasterThermalCode()),
    @"backend" : backend ?: (id)[NSNull null],
    @"elapsedNs" : @((double)[ErlRasterNative lastElapsedNs:runtime]),
    @"transferredBytes" : @((double)[ErlRasterNative lastTransferredBytes:runtime]),
    @"synchronised" : @([ErlRasterNative lastSynchronised:runtime]),
    @"trusted" : @([ErlRasterNative isTrusted:runtime]),
    @"error" : error ?: (id)[NSNull null],
  });
}

// -------------------------------------------------------------------------------------------------
// Native buffers
// -------------------------------------------------------------------------------------------------

/**
 * Decodes an image into native memory and answers the identifier of the buffer holding it.
 *
 * `maxDimension` is the longest edge the decode should land at, or zero for the image's own size. The
 * buffer holds premultiplied RGBA8, which is the layout the engine takes, and it is the caller's to
 * release.
 */
RCT_EXPORT_METHOD(decodeImage:(NSString *)path
                 maxDimension:(nonnull NSNumber *)maxDimension
                      resolve:(RCTPromiseResolveBlock)resolve
                       reject:(RCTPromiseRejectBlock)reject) {
  if (![self requireLibrary:reject]) {
    return;
  }
  if (![[NSFileManager defaultManager] fileExistsAtPath:path]) {
    reject(@"erl_raster", [NSString stringWithFormat:@"no such file: %@", path], nil);
    return;
  }
  CGImageRef decoded = ErlRasterCreateDecodedImage(path, maxDimension.integerValue);
  if (decoded == NULL) {
    reject(@"erl_raster", [NSString stringWithFormat:@"the image could not be decoded: %@", path], nil);
    return;
  }

  const size_t width = CGImageGetWidth(decoded);
  const size_t height = CGImageGetHeight(decoded);
  ErlRasterBuffer *held = [ErlRasterBuffers allocateWidth:(uint32_t)width height:(uint32_t)height];
  const BOOL drawn = held != nil && ErlRasterDrawImageIntoBuffer(decoded, held.pixels, width, height);
  if (!drawn) {
    const uint32_t identifier = held.identifier;
    CGImageRelease(decoded);
    if (identifier != 0) {
      [ErlRasterBuffers release:identifier];
    }
    reject(@"erl_raster",
           [NSString stringWithFormat:@"the image could not be read into memory: %@", path],
           nil);
    return;
  }
  CGImageRelease(decoded);

  resolve(@{ @"id" : @(held.identifier), @"width" : @(width), @"height" : @(height) });
}

/** Releases a buffer. Releasing an identifier that is not held does nothing. */
RCT_EXPORT_METHOD(release:(nonnull NSNumber *)identifier
                  resolve:(RCTPromiseResolveBlock)resolve
                   reject:(RCTPromiseRejectBlock)reject) {
  [ErlRasterBuffers release:identifier.unsignedIntValue];
  resolve(@{ @"released" : @YES });
}

/**
 * Scales a buffer into a new one of exactly the requested size, and answers the new identifier.
 *
 * The whole source is fitted into the whole target. The output is a new buffer so the caller keeps
 * both, which is what a cache of thumbnails wants.
 */
RCT_EXPORT_METHOD(resample:(nonnull NSNumber *)sourceId
              sourceWidth:(nonnull NSNumber *)sourceWidth
             sourceHeight:(nonnull NSNumber *)sourceHeight
                    width:(nonnull NSNumber *)width
                   height:(nonnull NSNumber *)height
                   filter:(nonnull NSNumber *)filter
                  resolve:(RCTPromiseResolveBlock)resolve
                   reject:(RCTPromiseRejectBlock)reject) {
  if (![self requireLibrary:reject]) {
    return;
  }
  const uint32_t identifier = sourceId.unsignedIntValue;
  ErlRasterBuffer *source = [ErlRasterBuffers find:identifier];
  if (source == nil) {
    reject(@"erl_raster", [NSString stringWithFormat:@"no buffer with identifier %u", identifier], nil);
    return;
  }
  const uint32_t sourcePixelWidth = sourceWidth.unsignedIntValue;
  const uint32_t sourcePixelHeight = sourceHeight.unsignedIntValue;
  const uint64_t sourceBytes = (uint64_t)sourcePixelWidth * sourcePixelHeight * 4ull;
  if (source.bytes < sourceBytes) {
    reject(@"erl_raster",
           [NSString stringWithFormat:@"buffer %u holds %llu bytes, which is less than %llu",
                                      identifier,
                                      (unsigned long long)source.bytes,
                                      (unsigned long long)sourceBytes],
           nil);
    return;
  }

  const uint64_t runtime = [self frame];
  const uint32_t targetWidth = width.unsignedIntValue;
  const uint32_t targetHeight = height.unsignedIntValue;
  ErlRasterBuffer *target = [ErlRasterBuffers allocateWidth:targetWidth height:targetHeight];
  if (target == nil) {
    reject(@"erl_raster", @"the target buffer could not be allocated", nil);
    return;
  }
  const int64_t elapsed = [ErlRasterNative resample:runtime
                                              source:source.pixels
                                         sourceWidth:sourcePixelWidth
                                        sourceHeight:sourcePixelHeight
                                              pixels:target.pixels
                                               width:targetWidth
                                              height:targetHeight
                                        destinationX:0
                                        destinationY:0
                                    destinationWidth:targetWidth
                                   destinationHeight:targetHeight
                                              filter:filter.unsignedIntValue];
  if (elapsed < 0) {
    [ErlRasterBuffers release:target.identifier];
    reject(@"erl_raster",
           [NSString stringWithFormat:@"the resample failed with code %lld: %@",
                                      (long long)elapsed,
                                      [ErlRasterNative lastError:runtime] ?: @""],
           nil);
    return;
  }

  NSMutableDictionary *answer = [[self resultOf:elapsed] mutableCopy];
  answer[@"id"] = @(target.identifier);
  answer[@"width"] = @(targetWidth);
  answer[@"height"] = @(targetHeight);
  resolve(answer);
}

/**
 * The whole thumbnail path in one call: read, scale, write.
 *
 * This is the shape a list wants. The caller passes two paths and a box, and gets back a file whose
 * longest edge is at most `maxWidth` by `maxHeight` while the aspect ratio is preserved. The source
 * is stood upright first, so the box measures the image the way it is seen rather than the way it is
 * stored. The decode lands as close to the target as the decoder allows, and the engine does the rest
 * of the scaling.
 */
RCT_EXPORT_METHOD(thumbnail:(NSString *)sourcePath
                 targetPath:(NSString *)targetPath
                   maxWidth:(nonnull NSNumber *)maxWidth
                  maxHeight:(nonnull NSNumber *)maxHeight
                     filter:(nonnull NSNumber *)filter
                     format:(NSString *)format
                    quality:(nonnull NSNumber *)quality
                    resolve:(RCTPromiseResolveBlock)resolve
                     reject:(RCTPromiseRejectBlock)reject) {
  if (![self requireLibrary:reject]) {
    return;
  }
  const NSInteger box = maxWidth.integerValue > maxHeight.integerValue ? maxWidth.integerValue
                                                                      : maxHeight.integerValue;
  if (box <= 0) {
    reject(@"erl_raster", @"the thumbnail box must be positive", nil);
    return;
  }
  if (![[NSFileManager defaultManager] fileExistsAtPath:sourcePath]) {
    reject(@"erl_raster", [NSString stringWithFormat:@"no such file: %@", sourcePath], nil);
    return;
  }
  CGImageRef decoded = ErlRasterCreateDecodedImage(sourcePath, box);
  if (decoded == NULL) {
    reject(@"erl_raster",
           [NSString stringWithFormat:@"the image could not be decoded: %@", sourcePath],
           nil);
    return;
  }

  const uint32_t sourceWidth = (uint32_t)CGImageGetWidth(decoded);
  const uint32_t sourceHeight = (uint32_t)CGImageGetHeight(decoded);
  // The box is a ceiling rather than a size to grow into: an image already smaller than the box keeps
  // its own dimensions instead of being enlarged to fill it.
  const double byWidth = (double)maxWidth.integerValue / (double)sourceWidth;
  const double byHeight = (double)maxHeight.integerValue / (double)sourceHeight;
  double scale = byWidth < byHeight ? byWidth : byHeight;
  if (scale > 1.0) {
    scale = 1.0;
  }
  const uint32_t targetWidth = (uint32_t)(sourceWidth * scale < 1.0 ? 1 : (int64_t)llround(sourceWidth * scale));
  const uint32_t targetHeight =
      (uint32_t)(sourceHeight * scale < 1.0 ? 1 : (int64_t)llround(sourceHeight * scale));

  // Neither buffer is filed under an identifier: nothing here hands one back, and a thumbnail that
  // left the picture and its result in the registry would keep a screen-sized allocation alive for
  // every image a list ever asked for. The two are held to the end of the method rather than to their
  // last use, because the encoder below borrows their memory.
  __attribute__((objc_precise_lifetime)) ErlRasterBuffer *source =
      [ErlRasterBuffers directWidth:sourceWidth height:sourceHeight];
  if (source == nil || !ErlRasterDrawImageIntoBuffer(decoded, source.pixels, sourceWidth, sourceHeight)) {
    CGImageRelease(decoded);
    reject(@"erl_raster", @"the image could not be read into memory", nil);
    return;
  }
  CGImageRelease(decoded);

  __attribute__((objc_precise_lifetime)) ErlRasterBuffer *target =
      [ErlRasterBuffers directWidth:targetWidth height:targetHeight];
  if (target == nil) {
    reject(@"erl_raster", @"the thumbnail buffer could not be allocated", nil);
    return;
  }

  const uint64_t runtime = [self frame];
  const int64_t elapsed = [ErlRasterNative resample:runtime
                                              source:source.pixels
                                         sourceWidth:sourceWidth
                                        sourceHeight:sourceHeight
                                              pixels:target.pixels
                                               width:targetWidth
                                              height:targetHeight
                                        destinationX:0
                                        destinationY:0
                                    destinationWidth:targetWidth
                                   destinationHeight:targetHeight
                                              filter:filter.unsignedIntValue];
  if (elapsed < 0) {
    reject(@"erl_raster",
           [NSString stringWithFormat:@"the resample failed with code %lld: %@",
                                      (long long)elapsed,
                                      [ErlRasterNative lastError:runtime] ?: @""],
           nil);
    return;
  }

  CGImageRef encoded = ErlRasterCreateImageFromBuffer(target.pixels, targetWidth, targetHeight);
  if (encoded == NULL) {
    reject(@"erl_raster", @"the thumbnail image could not be built", nil);
    return;
  }
  const NSUInteger bytes = ErlRasterWriteImage(encoded, targetPath, format, quality.integerValue);
  CGImageRelease(encoded);
  if (bytes == 0) {
    reject(@"erl_raster",
           [NSString stringWithFormat:@"the thumbnail could not be encoded: %@", targetPath],
           nil);
    return;
  }

  NSMutableDictionary *answer = [[self resultOf:elapsed] mutableCopy];
  answer[@"path"] = targetPath;
  answer[@"width"] = @(targetWidth);
  answer[@"height"] = @(targetHeight);
  answer[@"bytes"] = @((double)bytes);
  resolve(answer);
}

@end
