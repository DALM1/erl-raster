#!/usr/bin/env bash
#
# Cross-compiles the ERL Raster engine for Apple's platforms and stages it where this package looks
# for it, as the static-library xcframework `ios/erl_raster.xcframework`.
#
#   ./scripts/build-ios.sh                              # device and simulator, arm64 each
#   ./scripts/build-ios.sh aarch64-apple-ios            # device only
#
# Required once, on the machine that builds:
#
#   rustup target add aarch64-apple-ios aarch64-apple-ios-sim
#
# The engine is linked *statically* on Apple, which is why this script produces `.a` files and not a
# `.dylib`. A dynamic library would have to be signed and embedded in the application bundle, and the
# loader would have to find it at launch; a static one is pulled into the app's own binary and there
# is nothing left to sign or to look for. The crate already carries a `staticlib` in its crate types
# for exactly this reason.
#
# The crate directory is found by walking up from this package until the engine's Cargo.toml shows
# up. Set `ERL_RASTER_DIR` to point somewhere else, which is what a consumer with the engine checked
# out separately does.

set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
package="$(cd "$here/.." && pwd)"
crate_root="${ERL_RASTER_DIR:-}"
if [ -z "$crate_root" ]; then
  probe="$package"
  while [ "$probe" != "/" ] && [ ! -f "$probe/crates/erl-raster-ffi/Cargo.toml" ]; do
    probe="$(cd "$probe/.." && pwd)"
  done
  crate_root="$probe"
fi
staging="$package/ios"
library_name="liberl_raster.a"
xcframework="$staging/erl_raster.xcframework"

targets=("$@")
if [ ${#targets[@]} -eq 0 ]; then
  targets=(aarch64-apple-ios aarch64-apple-ios-sim)
fi

if ! command -v cargo >/dev/null 2>&1; then
  echo "erl-raster: no cargo on the path. Install Rust, then run this again." >&2
  exit 1
fi

if [ ! -f "$crate_root/crates/erl-raster-ffi/Cargo.toml" ]; then
  echo "erl-raster: no engine at $crate_root. Point ERL_RASTER_DIR at the checkout." >&2
  exit 1
fi

if ! command -v xcodebuild >/dev/null 2>&1; then
  echo "erl-raster: no xcodebuild on the path, and it is what assembles the xcframework." >&2
  echo "erl-raster: install Xcode, then run this again." >&2
  exit 1
fi

# The two headers are what an Apple target compiles against, and `xcodebuild -create-xcframework`
# copies them into each slice so a consumer needs nothing else. They are taken from the package root,
# where they are the same files the Android side and the JavaScript side were built against.
headers="$(mktemp -d)"
trap 'rm -rf "$headers"' EXIT
cp "$package/erl_raster.h" "$package/erl_raster_view.h" "$headers/"

slices=()

for target in "${targets[@]}"; do
  if ! rustup target list --installed | grep -qx "$target"; then
    echo "erl-raster: the Rust target $target is not installed." >&2
    echo "erl-raster: run: rustup target add $target" >&2
    exit 1
  fi

  echo "erl-raster: building $target"
  (
    cd "$crate_root"
    cargo build --release -p erl-raster-ffi --target "$target"
  )

  library="$crate_root/target/$target/release/$library_name"
  if [ ! -f "$library" ]; then
    echo "erl-raster: $target built without producing $library_name" >&2
    exit 1
  fi

  slices+=(-library "$library" -headers "$headers")
done

# A stale xcframework would silently keep a slice that is no longer built, so it is replaced rather
# than merged into.
rm -rf "$xcframework"
echo "erl-raster: assembling $xcframework"
xcodebuild -create-xcframework "${slices[@]}" -output "$xcframework" >/dev/null

echo "erl-raster: staged into $xcframework"
find "$xcframework" -name "$library_name" -exec ls -l {} \;
