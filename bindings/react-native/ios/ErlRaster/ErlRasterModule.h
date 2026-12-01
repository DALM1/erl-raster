#import <React/RCTBridgeModule.h>

NS_ASSUME_NONNULL_BEGIN

/**
 * The raster engine, reachable from JavaScript by identifier rather than by buffer, on the Apple side.
 *
 * The Apple counterpart of `ErlRasterModule.kt`. It exposes the same surface under the same name —
 * `ErlRaster` — with the same promises, so the platform-neutral JavaScript in `erlRasterRuntime.js`
 * reaches either one without a branch. What differs below the surface is only the platform's own
 * machinery: where Android decodes with `BitmapFactory` and reads its thermal state from
 * `PowerManager`, this decodes with ImageIO and reads the thermal state from `NSProcessInfo`.
 */
@interface ErlRasterModule : NSObject <RCTBridgeModule>

@end

NS_ASSUME_NONNULL_END
