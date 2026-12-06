require 'json'

package = JSON.parse(File.read(File.join(__dir__, '..', 'package.json')))

# The Apple half of the React Native binding.
#
# Four things are worth knowing before reading it.
#
# **The engine is a static-library xcframework, and it is staged rather than compiled here.** There is
# no C++ to build and no source to compile: `npx erl-raster-build-ios` cross-compiles the Rust crate
# for each Apple platform and drops `erl_raster.xcframework` beside this file, and CocoaPods links it.
# A consumer with no Rust toolchain uses the framework that was staged, which is the intent: the
# library is usable without the toolchain that produced it. A consumer with no staged framework at
# all gets a link error at build time rather than a stub that refuses at run time.
#
# **The C headers travel with the pod.** `erl_raster.h` and `erl_raster_view.h` are copies of the ones
# at the package root, and they are here because CocoaPods will not let a pod reach outside its own
# directory. They are the ABI this pod is written against, so they are public headers.
#
# **Nothing here is codegen'd.** The module and the view manager are ordinary legacy React Native
# components, which the new architecture's interop layer turns into a Fabric component and a Turbo
# module. That is deliberate: a codegen'd pair would need a spec on the JavaScript side and a
# descriptor on the C++ side to expose one integer, a sampler and a colour.
#
# **The frameworks below are what the Rust engine links against once it is in the application's own
# binary.** Metal and QuartzCore are the driver, CoreGraphics is what the decoder draws into, IOSurface
# is what a swapchain image is, and CoreVideo is what ImageIO reaches for on the way. Under-declaring
# them produces an undefined symbol at link time, which is the failure this list exists to prevent.

Pod::Spec.new do |s|
  s.name             = 'ErlRaster'
  s.version          = package['version']
  s.summary          = 'The zero-copy display path and the raster module of the ERL Raster engine.'
  s.description      = <<-DESC
    The Apple half of the ERL Raster React Native binding. It links the same Rust engine the Android
    side links, through the same C ABI, and hands its presenter a CAMetalLayer instead of a surface.
  DESC
  s.homepage         = package['homepage']
  s.license          = { :type => 'MIT OR Apache-2.0' }
  s.author           = package['author']
  s.platforms        = { :ios => '16.4' }
  s.source           = { :git => package['repository']['url'], :tag => "v#{s.version}" }

  # Git installs are rooted at the repository; React Native path installs are rooted at this folder.
  ios_roots = ['', 'bindings/react-native/ios/']
  s.source_files = ios_roots.map { |root| "#{root}ErlRaster/**/*.{h,mm,m}" }
  s.public_header_files = ios_roots.flat_map do |root|
    ["#{root}ErlRaster/erl_raster.h", "#{root}ErlRaster/erl_raster_view.h"]
  end

  s.vendored_frameworks = ios_roots.map { |root| "#{root}erl_raster.xcframework" }

  s.frameworks = 'Metal', 'QuartzCore', 'CoreGraphics', 'CoreVideo', 'IOSurface', 'UIKit', 'Foundation'
  s.libraries  = 'c++'

  s.dependency 'React-Core'
end
