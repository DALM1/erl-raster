#import <React/RCTViewManager.h>

NS_ASSUME_NONNULL_BEGIN

/**
 * Puts the engine's zero-copy presenter in the React Native tree, on the Apple side.
 *
 * The Apple counterpart of `ErlRasterViewManager.kt`. Like its Android twin it exposes a component
 * whose entire surface is an identifier, a sampler and a colour — no path, no uri, no pixel crossing
 * the bridge — and it is an ordinary legacy view manager rather than a codegen'd one, so the interop
 * layer turns it into a Fabric component without a spec or a descriptor.
 */
@interface ErlRasterViewManager : RCTViewManager

@end

NS_ASSUME_NONNULL_END
