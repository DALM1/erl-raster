#import <Foundation/Foundation.h>

NS_ASSUME_NONNULL_BEGIN

/**
 * A picture the engine holds: the name it is filed under, its memory, and the size that memory is
 * laid out for.
 *
 * This is the Apple counterpart of the Android `ErlRasterBuffer`, and it exists for the same reason.
 * The identifier lives here rather than only as a key of the table, because the picture is not the
 * only thing that needs it: a view showing the picture has to name it again, and that name is what
 * lets two views of one picture share a single upload to the device.
 *
 * The memory and the size travel together because the bytes alone cannot say how they are laid out.
 * Two numbers passed in from outside could name a rectangle that is not the one in the memory they
 * point at, and nothing in the ABI would notice.
 *
 * The object owns its pixels: they are allocated when it is built and freed when it goes, and because
 * a view holds the object rather than the identifier, a picture a view is showing stays alive even
 * after the caller has released the name it was filed under.
 */
@interface ErlRasterBuffer : NSObject

/**
 * The name this picture is filed and shown under, or zero when it is filed under none.
 *
 * Zero is the honest answer for the memory that never leaves the call that made it: nothing hands
 * such a buffer an identifier, and nothing will ever show it. A buffer that *is* handed an
 * identifier is one a caller can release and a view can name.
 */
@property (nonatomic, readonly) uint32_t identifier;

/** Packed RGBA8, premultiplied, `bytes` long. */
@property (nonatomic, readonly) uint8_t *pixels;

@property (nonatomic, readonly) uint32_t width;
@property (nonatomic, readonly) uint32_t height;

/** How many bytes `pixels` points at, which is `width * height * 4`. */
@property (nonatomic, readonly) uint64_t bytes;

- (instancetype)initWithIdentifier:(uint32_t)identifier
                             width:(uint32_t)width
                            height:(uint32_t)height NS_DESIGNATED_INITIALIZER;

- (instancetype)init NS_UNAVAILABLE;

@end

/**
 * The pictures the engine holds, by the identifier a caller was given.
 *
 * A table of its own rather than a field of the module, because two things read it and only one of
 * them is the module. The module fills it when it decodes or resamples; the view that puts a picture
 * on the screen reads it by the identifier it was handed, from the thread the view lives on, without
 * asking the module anything. A view manager that reached for the module would be doing a registry
 * lookup — and possibly a module construction — on the main thread for every picture a list shows,
 * which is the kind of cost this library exists to remove.
 *
 * The identifier is a name, not a handle. What keeps the memory alive is a strong reference to the
 * buffer, so the object graph does the bookkeeping that Android's map does by holding its values.
 *
 * Nothing here marshals pixels. The table exists so that an image can be produced in native memory and
 * shown from that same memory, with no copy of it ever passing through JavaScript.
 */
@interface ErlRasterBuffers : NSObject

/**
 * A buffer the engine can be given an address of, filed under a new identifier.
 *
 * Filed rather than merely allocated because this is the one path whose memory the caller will name
 * again: a buffer that is handed an identifier is one the caller has to be able to release. Answers
 * `nil` for a size of zero, which is a buffer with no pixels to show and no surface the ABI would
 * accept.
 */
+ (nullable ErlRasterBuffer *)allocateWidth:(uint32_t)width height:(uint32_t)height;

/**
 * A buffer the caller owns outright and that is filed under nothing.
 *
 * Used for the memory that never leaves the call that made it — the two buffers a thumbnail is
 * computed between, for instance. Filing those would keep a screen-sized allocation alive for every
 * image a list ever asked for, which is the pressure this library was built to avoid.
 */
+ (nullable ErlRasterBuffer *)directWidth:(uint32_t)width height:(uint32_t)height;

/** The picture behind an identifier, or `nil` when it is not held. */
+ (nullable ErlRasterBuffer *)find:(uint32_t)identifier;

/** Drops one identifier. A view still showing the picture is not affected: it holds the buffer. */
+ (void)release:(uint32_t)identifier;

/** Drops every identifier, which is what a torn-down module leaves behind. */
+ (void)releaseAll;

@end

NS_ASSUME_NONNULL_END
