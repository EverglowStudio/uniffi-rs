# Running a generated SDK on a simulator

Use this small host to exercise a real library and its generated bindings in a disposable app.
Each invocation installs a unique debug app on an explicitly selected, booted simulator and
uninstalls it on exit. Use only synthetic data. The Android and HarmonyOS hosts request
no network permission.

Provide an example that returns one short, non-sensitive line per observation. Fail an assertion
by throwing. The host adds `PASS` only after the example has returned. Keep temporary databases
under the supplied directory and await resource cleanup before returning.

* Swift entry point: `func runExample(in directory: URL) async throws -> [String]`.
  Generate Swift, the header and a single module map from the same ARM64 simulator static library.
  Use Xcode with Swift 6, an iOS 17+ simulator and a Mac with Apple silicon.
  The example compiles as a library with complete concurrency checking. Import the system
  modules required by the static library (for example, `import SQLite3`).
* Kotlin entry point: `suspend fun runExample(directory: File): List<String>` in package
  `uniffi.example`. Generate Kotlin/JNA from the matching ARM64 Android shared library. Import
  the generated package and `kotlinx.coroutines.flow.first` as needed. Keep the original library
  filename expected by JNA. Kotlin warnings are errors. Use an ARM64 emulator
  with Android 15, SDK platform 35, build tools 35.0.0, command-line tools, platform tools,
  JDK 21 and Kotlin 2.2+. Install command-line tools under `cmdline-tools/latest` for D8. Set `ANDROID_HOME`, `JAVA_HOME`, `KOTLIN_HOME` and place `adb`,
  `java`, `keytool`, `openssl`, `unzip` and `kotlinc` on PATH. Point `JNA_AAR` at the JNA Android AAR (tested
  with 5.18.1) and `COROUTINES_JAR` at kotlinx-coroutines-core-jvm (tested with 1.10.2).
* In ArkTS, export `async function runExample(directory: string): Promise<string[]>`.
  Generate a standalone ARM64 HAR using `javascript build-ohos --har-out` for HarmonyOS
  6.0.0 (API 20). Import the declared package name directly in a single `.ets` file,
  including its `/platform` entry point for `releaseReference` if needed. Use the supplied
  app-private `filesDir` for storage. The HAR contains both the bindings and the shared libraries.
  See [HarmonyOS setup](#harmonyos-setup) below.

Run one of these commands from the repository root with Python 3.11+ and the inputs above.

```sh
python3 tools/mobile/run.py ios --device "$SIMULATOR_UDID" \
  --bindings out/swift --library out/libexample.a --example Example.swift
python3 tools/mobile/run.py android --device "$EMULATOR_SERIAL" \
  --bindings out/kotlin --library out/libexample.so --example Example.kt
python3 tools/mobile/run.py harmony --device 127.0.0.1:5555 \
  --library out/example.har --example Example.ets
```

The JSON result includes SHA-256 digests of the example and library. iOS and Android also
hash the generated sources, read a fresh report in the app sandbox and, on Android, check
the foreground accessibility tree. HarmonyOS reads the visible ArkUI report from the focused
window of this run's bundle and hashes its UTF-8 text, including the final `PASS` with no
trailing newline. It also reports the emulator, OS, API level and ABI. The runner never
boots a simulator, selects a device implicitly or signs with a distribution identity.

## Build from a Cargo library

Use the simulator and toolchain setup above, a library crate with a Cargo lock
file, and the path to the matching `uniffi-bindgen` executable. Android requires
`ANDROID_NDK_HOME` (tested with r27c) and the `aarch64-linux-android` Rust
target. For iOS install the `aarch64-apple-ios-sim` target. The build selects
`cdylib` for Android and `staticlib` for iOS without changing `Cargo.toml`.
For iOS, the build forwards the selected archive's `--print=native-static-libs`
report to Swift in link order. When running a prebuilt archive directly, pass
the corresponding list as `--native-static-libs="-framework CoreMedia -lc++"`
using the actual framework and library flags for that archive.

```sh
python3 tools/mobile/build.py android --device "$EMULATOR_SERIAL" \
  --manifest-path path/to/sdk/Cargo.toml --generator path/to/uniffi-bindgen --example Example.kt
python3 tools/mobile/build.py ios --device "$SIMULATOR_UDID" \
  --manifest-path path/to/sdk/Cargo.toml --generator path/to/uniffi-bindgen --example Example.swift
```

Use `--no-default-features` or `--features feature1,feature2` for a specific SDK
configuration. The script uses the Cargo lock file and generates bindings from
the very library that goes into the app. It keeps Cargo outputs in the project's
target directory and removes the temporary bindings when the app exits.

## HarmonyOS setup

Use the DevEco Studio command-line tools, including the bundled JBR and Node 18.
On macOS, configure the tool paths for an ARM64 phone emulator as follows.

```sh
studio=/Applications/DevEco-Studio.app/Contents
export DEVECO_SDK_HOME="$studio/sdk" JAVA_HOME="$studio/jbr/Contents/Home" NODE_HOME="$studio/tools/node"
export PATH="$JAVA_HOME/bin:$NODE_HOME/bin:$studio/tools/ohpm/bin:$studio/tools/hvigor/bin:$PATH"
export PATH="$DEVECO_SDK_HOME/default/openharmony/toolchains:$PATH"
hdc list targets
```

Start the emulator in Device Manager and unlock its screen. If necessary, connect the
running emulator using `hdc tconn 127.0.0.1:5555`, replacing the port with the one assigned
to your instance. Pass the local address shown by `hdc list targets` to `--device`.
Use a dedicated emulator that accepts unsigned debug HAPs and keep the app in the foreground.
The runner builds with `ohpm` and `hvigorw`, installs without replacement and uses
`uitest dumpLayout -b` for that bundle only. It removes its snapshot and uninstalls its
app on completion, including when the example throws. An exception reports its type only.
