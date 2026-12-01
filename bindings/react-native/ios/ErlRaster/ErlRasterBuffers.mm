#import "ErlRasterBuffers.h"

#import <stdlib.h>
#import <string.h>

@implementation ErlRasterBuffer {
  uint8_t *_pixels;
}

- (instancetype)initWithIdentifier:(uint32_t)identifier
                             width:(uint32_t)width
                            height:(uint32_t)height {
  self = [super init];
  if (self == nil) {
    return nil;
  }
  if (width == 0 || height == 0) {
    return nil;
  }
  _identifier = identifier;
  _width = width;
  _height = height;
  _bytes = (uint64_t)width * (uint64_t)height * 4ull;
  // Zeroed rather than merely allocated, so that a buffer a caller has not filled yet shows black
  // instead of whatever the allocator was holding. Nothing above this depends on it; the point is
  // that a decode interrupted halfway is a picture with a black edge rather than a picture with a
  // previous screenshot in it.
  _pixels = (uint8_t *)calloc(1, (size_t)_bytes);
  if (_pixels == NULL) {
    return nil;
  }
  return self;
}

- (uint8_t *)pixels {
  return _pixels;
}

- (void)dealloc {
  free(_pixels);
  _pixels = NULL;
}

@end

/// The identifiers handed out so far. One, because zero is what a caller starts with.
static uint32_t ErlRasterNextIdentifier = 1;

/// The pictures, by identifier.
static NSMutableDictionary<NSNumber *, ErlRasterBuffer *> *ErlRasterHeld(void) {
  static NSMutableDictionary *held;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    held = [NSMutableDictionary dictionary];
  });
  return held;
}

/**
 * The queue every access to the table and to the counter goes through.
 *
 * Concurrent for reads and a barrier for writes, which is the shape Android gets from
 * `ConcurrentHashMap` and an `AtomicInteger`: the module fills the table from its own thread while
 * views read it from the main one, and neither may see a half-applied change. A serial queue would
 * also be correct and would make every lookup wait behind an unrelated write; this one does not.
 */
static dispatch_queue_t ErlRasterBufferQueue(void) {
  static dispatch_queue_t queue;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    queue = dispatch_queue_create("com.erl.raster.buffers", DISPATCH_QUEUE_CONCURRENT);
  });
  return queue;
}

@implementation ErlRasterBuffers

+ (nullable ErlRasterBuffer *)allocateWidth:(uint32_t)width height:(uint32_t)height {
  __block ErlRasterBuffer *buffer = nil;
  dispatch_barrier_sync(ErlRasterBufferQueue(), ^{
    const uint32_t identifier = ErlRasterNextIdentifier++;
    buffer = [[ErlRasterBuffer alloc] initWithIdentifier:identifier width:width height:height];
    if (buffer != nil) {
      ErlRasterHeld()[@(identifier)] = buffer;
    }
  });
  return buffer;
}

+ (nullable ErlRasterBuffer *)directWidth:(uint32_t)width height:(uint32_t)height {
  // Zero as the identifier is what says "this one is filed under nothing": it enters no table, so no
  // caller can name it and nothing has to release it.
  return [[ErlRasterBuffer alloc] initWithIdentifier:0 width:width height:height];
}

+ (nullable ErlRasterBuffer *)find:(uint32_t)identifier {
  if (identifier == 0) {
    return nil;
  }
  __block ErlRasterBuffer *buffer = nil;
  dispatch_sync(ErlRasterBufferQueue(), ^{
    buffer = ErlRasterHeld()[@(identifier)];
  });
  return buffer;
}

+ (void)release:(uint32_t)identifier {
  if (identifier == 0) {
    return;
  }
  dispatch_barrier_sync(ErlRasterBufferQueue(), ^{
    [ErlRasterHeld() removeObjectForKey:@(identifier)];
  });
}

+ (void)releaseAll {
  dispatch_barrier_sync(ErlRasterBufferQueue(), ^{
    [ErlRasterHeld() removeAllObjects];
  });
}

@end
