#import "ErlRasterViewManager.h"

#import <React/RCTConvert.h>
#import <React/RCTLog.h>

#import "ErlRasterBuffers.h"
#import "ErlRasterMetalView.h"

// The Apple counterpart of `ErlRasterViewManager.kt`.
//
// The component is handed the *identifier* of a picture the module already holds — the integer
// `decodeImage` or `resample` answered — and nothing else. No path is read here, nothing is decoded
// here, and no pixel crosses the bridge: the picture was produced in native memory, and the view
// draws it from that same memory.
//
// The one thing that differs from the Android manager is how it is reached. Android's copy is
// registered by an application adding `ErlRasterPackage` to its package list; on Apple there is no
// package to add, and `RCT_EXPORT_MODULE` is what puts the manager where the bridge finds it. The
// name below is the same string the JavaScript side asks `requireNativeComponent` for, so the two
// platforms expose one component with one name.

@implementation ErlRasterViewManager

RCT_EXPORT_MODULE(ErlRasterView)

- (UIView *)view {
  return [[ErlRasterMetalView alloc] init];
}

/**
 * Shows the picture behind an identifier, or clears the view when there is none.
 *
 * An identifier that is not held is not an error: it is what a caller that released the picture
 * while the view was still showing it leaves behind, and the honest answer is an empty view rather
 * than a crash or a stale frame. `0` is the default the property starts at, and it means nothing is
 * shown.
 */
RCT_CUSTOM_VIEW_PROPERTY(sourceId, NSNumber, ErlRasterMetalView)
{
  const NSInteger identifier = json ? [RCTConvert NSInteger:json] : 0;
  if (identifier <= 0) {
    [view setPicture:nil];
    return;
  }
  ErlRasterBuffer *picture = [ErlRasterBuffers find:(uint32_t)identifier];
  if (picture == nil) {
    RCTLogWarn(@"[ErlRasterView] no picture is held for identifier %ld", (long)identifier);
  }
  // A picture that is not held is answered nil by `find:`, which draws nothing — the same answer as
  // an identifier of zero, and the right one for a view asked for something nobody holds.
  [view setPicture:picture];
}

/**
 * Sets the sampler: nearest copies pixels and bilinear blends them.
 *
 * The two codes are the ABI's, shared with the measured path, so a caller that knows one knows the
 * other. Unknown values are refused by the native side rather than guessed at, and a draw that fails
 * says so on the console and leaves the frame that was on the screen alone.
 */
RCT_EXPORT_VIEW_PROPERTY(filter, NSInteger)

/**
 * Sets whether the picture is fitted inside the view or cropped to fill it.
 *
 * The names are the ones React Native's own image components use, spelled the same way, so a caller
 * moving between them does not have to learn a second vocabulary. Anything that is not `cover` is the
 * default — including the null the property arrives as when a caller never sets it: showing the
 * picture whole is the only behaviour that can never lose part of it, and an unknown value is not a
 * reason to crop.
 */
RCT_CUSTOM_VIEW_PROPERTY(contentFit, NSString, ErlRasterMetalView)
{
  NSString *fit = json ? [RCTConvert NSString:json] : nil;
  view.contentFit = [fit caseInsensitiveCompare:@"cover"] == NSOrderedSame ? ErlRasterContentFitCover
                                                                         : ErlRasterContentFitContain;
}

/** Sets the colour the rest of the view is filled with, packed as the ABI packs a colour. */
RCT_EXPORT_VIEW_PROPERTY(background, NSInteger)

@end
