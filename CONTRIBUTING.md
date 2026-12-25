# Contributing

Thanks for helping to build Shuttercast.

## Prerequisites

- Rust stable with `rustfmt` and `clippy` (`rustup component add rustfmt clippy`),
  MSRV 1.88 (`rust-toolchain.toml` pins `stable`)
- FFmpeg development libraries and CLI: `libavcodec`, `libavformat`, `libavutil`,
  `libswscale`, `libswresample`, `libavfilter`, `libavdevice`, `libclang` for
  bindgen, plus `libfontconfig1-dev` (Slint on Linux CI) and `libx264-dev`
  (`libx264` needed by `tools/synth`). The `ffmpeg` CLI is used by
  `crates/codec/tests/decode.rs` for reference decoder comparisons. On Debian
  and Ubuntu:

  ```sh
  sudo apt-get install ffmpeg libavcodec-dev libavformat-dev libavutil-dev libswscale-dev \
    libswresample-dev libavfilter-dev libavdevice-dev libclang-dev \
    libfontconfig1-dev libx264-dev
  ```

- Linux only: `v4l2loopback` for the virtual webcam
  (`sudo modprobe v4l2loopback exclusive_caps=1`), and `adb` on the PATH for USB
  discovery and the two `adb forward` tunnels
- Android only: Android SDK, **NDK r30+** (`30.0.16248370`), platform
  `android-35`, build-tools `35.0.0`, **JDK 17**, **Gradle 8.11.1** (Gradle 9 is
  not compatible with `android/app/build.gradle.kts` unless the `execOperations`
  migration is complete), plus `rustup target add aarch64-linux-android`. Point
  `ANDROID_NDK_ROOT` / `ANDROID_NDK_HOME` at the installed r30 NDK.

  Slint's prebuilt Skia renderer requires NDK r30's `libc++_shared.so`, which
  exports `std::__ndk1::__hash_memory`; r27/r28/r29 build but crash at startup
  with `UnsatisfiedLinkError`. If you must use an older NDK, set
  `FORCE_SKIA_BUILD=1` to compile Skia from source instead of using the prebuilt
  library. Bundle the NDK's `libc++_shared.so` into `jniLibs/arm64-v8a/` when
  packaging a device build.

- macOS only: for the CoreMediaIO DAL plug-in, run `./scripts/macos-camera.sh`
  to build, ad-hoc sign and install `libshuttercast_dal.dylib`

## Everyday commands

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace
cargo test --workspace
python3 scripts/code_index.py --check
```

`cargo build --workspace` is a required prerequisite before running end-to-end
tests, because `tools/synth/tests/end_to_end.rs` spawns the built
`shuttercast-desktop` and `shuttercast-synth` binaries. Set
`SHUTTERCAST_E2E_STRICT=1` to make skipped E2E tests fail instead of passing
silently; CI sets this by default. Run `python3 scripts/code_index.py` (without
`--check`) to regenerate `docs/SYMBOL_INDEX.md` when you add or move symbols,
and `python3 scripts/code_index.py --gap-report` to list declared-but-unconsumed
public symbols, flags and CBOR messages.

## Releases

The release workflow names the macOS tarball for the native architecture
(`shuttercast-macos-arm64.tar.gz` or `shuttercast-macos-x86_64.tar.gz`) and
ships `scripts/macos-camera.sh` alongside the desktop binary. Android releases
are signed when these repository secrets are configured:
`ANDROID_KEYSTORE_BASE64` (base64-encoded `.jks`), `ANDROID_KEYSTORE_PASSWORD`,
`ANDROID_KEY_ALIAS`, and `ANDROID_KEY_PASSWORD`. Without them the workflow emits
a warning and produces an unsigned APK. Locally, provide the keystore via the
same environment variables (or `ANDROID_KEYSTORE_FILE` pointing to a `.jks`)
plus an init script configuring the `release` signing config.

## Commit messages

Use [Conventional Commits](https://www.conventionalcommits.org/): `feat:`,
`fix:`, `perf:`, `docs:`, `refactor:`, `test:`, `chore:`, with an optional
scope such as `core` or `vcam`. Keep the subject in the imperative mood and
under 72 characters.

## Pull requests

1. Open an issue first for anything larger than a bug fix.
2. Keep the change focused, and add tests for protocol and codec behaviour.
3. Make sure every command in [Everyday commands](#everyday-commands) passes
   (with `SHUTTERCAST_E2E_STRICT=1`).
4. Describe what you tested and on which platform.

## Protocol changes

The wire protocol is versioned. Any incompatible change needs a version bump
and an update to [docs/PROTOCOL.md](docs/PROTOCOL.md) in the same pull request,
plus matching updates to [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and
[SECURITY.md](SECURITY.md) when data flows or threat-model guarantees
change. Version 2 peers must not downgrade to version 1.
