// Where React Native's autolinking finds this package.
//
// Apple needs the `podspecPath`: the podspec does not sit at the package root and the CLI only
// searches a fixed set of places for one. Naming it here is what makes `pod install` pick the pod
// up without the application's Podfile being edited by hand.
//
// Android needs the `packageName`, and it is not the Gradle namespace. Autolinking builds the
// `import` it writes into the generated `PackageList` from the namespace declared in
// `android/build.gradle`, which is `com.erl.raster` here; but the Kotlin package is `com.erl.mobile`,
// and it cannot be renamed, because the JNI entry points are derived from it
// (`Java_com_erl_mobile_ErlRasterNative_decodeImage`). Left unsaid, the generated `import` names a
// class that does not exist and the application does not compile. These two lines are the only
// place the two names are reconciled.
module.exports = {
  dependency: {
    platforms: {
      android: {
        packageName: 'com.erl.mobile',
      },
      ios: {
        podspecPath: 'ios/ErlRaster.podspec',
      },
    },
  },
};
