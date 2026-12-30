# Shuttercast

**Your phone is the webcam. No watermark, no paywall, no account.**

Shuttercast streams the camera of an Android phone to a computer and exposes it
as a regular webcam. It is free software under the GNU General Public License
v3.0: no watermarks, no locked resolutions, no subscriptions, no telemetry.

![The desktop app while streaming](docs/screenshots/desktop.png)

> Early development / Beta 1. Version 2 of the protocol and the zero-copy
> pipeline are in progress. The desktop and Android apps have been tested on
> Linux (VA-API hardware decode) and Android (iQOO I2127). Windows (D3D11VA)
> and macOS (VideoToolbox) hardware decode layers are implemented, but those
> backends and the Windows/macOS virtual cameras still await real-hardware
> validation. See the [roadmap](docs/ROADMAP.md) and the
> [v2 plan](docs/V2_PLAN.md).

## Download

The first build is on the [releases page](https://github.com/shubhu121/shuttercast/releases/tag/v0.1.0).

| Platform | File |
| --- | --- |
| Android, arm64 | [shuttercast-android-arm64.apk](https://github.com/shubhu121/shuttercast/releases/latest/download/shuttercast-android-arm64.apk) |
| Windows x64 | [shuttercast-windows-x86_64.zip](https://github.com/shubhu121/shuttercast/releases/latest/download/shuttercast-windows-x86_64.zip) |
| macOS, Apple silicon | [shuttercast-macos-arm64.dmg](https://github.com/shubhu121/shuttercast/releases/latest/download/shuttercast-macos-arm64.dmg) |
| Linux x64 | [shuttercast-linux-x86_64.tar.gz](https://github.com/shubhu121/shuttercast/releases/latest/download/shuttercast-linux-x86_64.tar.gz) |

Desktop packages include only the FFmpeg libraries the decoder/converter
actually uses (`avcodec`, `avutil`, `swscale`, `swresample`); unused
`avfilter`/`avdevice`/`avformat` libraries are trimmed from the Windows zip, and
the macOS and Linux bundles copy only the dylibs/libraries in the executable's
dependency closure. The Windows zip holds `shuttercast.exe` together with those
DLLs. The macOS app bundle is not signed, so the first launch takes a right-click
and Open. The Linux tarball is a self-contained portable bundle: a real ELF
`shuttercast` executable with an `$ORIGIN/lib` RPATH and its own FFmpeg/runtime
libraries in `lib/` — it does not depend on the distro's FFmpeg/libavutil
version.

## What works today

| Piece | State | How it was checked |
| --- | --- | --- |
| Protocol core (v2) | in progress | v1 baseline: 37 core unit and session tests over real TLS, UDP and TCP; v2 adds the 13-byte header, dual-key AEAD, authenticated probes, marker reassembly and `Transport::Usb` with new core tests |
| Desktop decoding | done (VA-API / D3D11VA / VideoToolbox) | decoded frames compared with the FFmpeg command line; VA-API hardware decode verified on Intel HD Graphics 4400; D3D11VA and VideoToolbox layers implemented, awaiting real Windows/macOS hardware validation |
| Linux virtual camera | done (NV12 MMAP default, YUYV fallback) | unit tests; the build sandbox has no loopback device, so it has not been driven on one. NV12 `V4L2_MEMORY_MMAP` is the default; `--vcam-format yuyv` selects the legacy YUYV path |
| Windows virtual camera | written | type-checked for Windows; not run on Windows |
| macOS virtual camera | written | type-checked for macOS; not run on macOS. `crates/vcam-dal` is a separate CoreMediaIO DAL plug-in process sharing frames over POSIX SHM |
| Desktop app | done | end-to-end with a synthetic phone; window rendered under Xvfb |
| Phone app | done (Android 14) | built and run on iQOO I2127: device-enumerated camera targets (including HFR), hardware H.264 encode, quality profiles, Wi-Fi and USB streaming |

## Design

| Layer | Choice |
| --- | --- |
| Core | Rust, shared by both ends ([crates/core](crates/core)) |
| User interface | [Slint](https://slint.dev) on Android and on the desktop |
| Video | Hardware H.264 encode on the phone, FFmpeg decode on the desktop |
| Transport | v2: UDP on Wi-Fi, sealed USB bulk on port 4748 with two cached `adb forward`s; TLS 1.3 (1.2 permitted) control channel on port 4747 |
| Encryption | AES-128-GCM dual keys (`key_s2r` media, `key_r2s` authenticated probes/echoes) exported from TLS with `EXPORTER-shuttercast-v2` |
| Discovery | mDNS with `v=2` and pairing by a six digit code (TOFU on the desktop) |
| Virtual webcam | v4l2loopback on Linux, Media Foundation on Windows, CoreMediaIO DAL plug-in on macOS |

Version 2 is a breaking wire change (`PROTOCOL_VERSION = 2`, 13-byte header,
1229-byte maximum wire packet) and there is **no downgrade to v1**. See
[docs/PROTOCOL.md](docs/PROTOCOL.md) for the full specification. Audio is
reserved and rejected in v2; Opus audio and a desktop virtual microphone are
planned for 0.2.

## How it works

```text
 Android phone, the sender                       Wi-Fi (UDP) or USB bulk :4748        Desktop, the receiver
 ┌───────────────────────────┐                   TLS 1.3 (1.2 permitted) :4747       ┌───────────────────────────────┐
 │ Camera2 → MediaCodec      │ ─────────────────────────────────────────────────────► │ pinned RX slab → 13-byte     │
 │ input surface (HW encode) │   13-byte header + AES-128-GCM sealed fragments        │ AEAD open → marker           │
 │ Slint UI, Rust core       │   mDNS v=2, six digit code pairing                     │ reassembly (30 ms)           │
 └───────────────────────────┘                                                        │ FFmpeg decode → Slint GPU    │
                                                                                      │ preview / NV12 MMAP vcam     │
                                                                                      └───────────────────────────────┘
```

**Zero-copy goals, honestly.** The phone camera feeds the MediaCodec input
surface directly (0 CPU pixel copies). On the desktop, v2 eliminates per-fragment
bitstream copies with a pinned RX slab and borrowed buffers, uses NV12 MMAP by
default for the Linux v4l2loopback writer (removing the NV12→YUYV swscale in
that path; 1 CPU pixel copy into the mmap ring remains), offers `--vcam-format yuyv`
as a fallback for devices that need YUYV, and aims for a GPU NV12→RGBA blit into
the Linux OpenGL Slint preview. Encrypted UDP still performs 2 AES-GCM passes
and 3–4 CPU bitstream copies; USB media over `adb forward` has no zero-copy DMA
ring.
Hardware H.264 decode (VA-API / D3D11VA / VideoToolbox) is implemented via
strict FFmpeg hwaccel selection (`get_format` only returns the platform
hardware pixel format) with a CPU transfer to the existing converter pipeline;
Linux VA-API has been hardware-validated, while Windows and macOS need real
hardware validation. v4l2loopback does not support a DMABUF writer, so the
virtual-camera sink still performs one CPU pixel copy.

## Getting started

### Desktop

Install the FFmpeg development libraries and Rust, then build:

```sh
cargo build --release -p shuttercast-desktop
```

On Linux, load the loopback module once so that a virtual camera exists
(`max_buffers=8` is required by guvcview, which queries at least 3 capture
buffers; browser WebRTC also works with it):

```sh
sudo modprobe v4l2loopback exclusive_caps=1 max_buffers=8 card_label=Shuttercast
```

The desktop writes NV12 (`V4L2_MEMORY_MMAP`) to v4l2loopback by default. If
your loopback device or camera app only supports YUYV, pass
`--vcam-format yuyv` to use the legacy YUYV writer instead.

On macOS, install the CoreMediaIO DAL plug-in from `scripts/macos-camera.sh`
(builds, ad-hoc signs and installs `libshuttercast_dal.dylib` as
`/Library/CoreMediaIO/Plug-Ins/DAL/Shuttercast.camera`; restart camera apps
after installing):

```sh
./scripts/macos-camera.sh
```

### Phone

The phone app is a Gradle project that builds the Rust library with the
Android NDK:

```sh
rustup target add aarch64-linux-android
cd android
gradle :app:assembleDebug
adb install app/build/outputs/apk/debug/app-debug.apk
```

Set `ANDROID_HOME` and `ANDROID_NDK_HOME` (or install the NDK through
`sdkmanager`). Gradle **8.11.1** and JDK **17** are expected (Gradle 9 is not
compatible with the current build script). The build also needs the SDK platform
`android-35` and `build-tools;35.0.0`, because Slint compiles a small Java
helper for its Android backend.

### Use it

1. Start Shuttercast on the phone and press Start. It shows this phone's LAN IP
   address and port (4747) for Wi-Fi; USB works through the cached `adb`
   forwards.
2. Start Shuttercast on the computer. The phone appears in the list (or connect
   directly to the shown IP:port).
3. Click it and confirm the pairing code on the computer. The first time a
   computer connects, the phone asks whether to allow it; allow it there too.
   The camera starts streaming.

For USB, enable USB debugging on the phone and plug it in. The phone appears
as a USB device when `adb` is on the PATH; the desktop caches two `adb forward`
tunnels, one for TLS control on port 4747 and one for sealed media on port 4748.

While the camera streams, the toolbar under the preview switches camera,
torch, mirror, rotation and zoom. The Details button adds a latency history,
and Fullscreen hides everything but the picture (`Esc` leaves it). Paired
phones are listed in the sidebar, where they can be forgotten, and Copy
diagnostics puts the stream statistics and the recent events on the clipboard.

The desktop app also runs without a window:

```sh
shuttercast --headless --connect 192.168.1.20:4747 --accept-new
shuttercast --headless --usb --sink-file out.yuv --duration 5
```

Useful flags: `--connect HOST:PORT`, `--usb [SERIAL]`, `--headless`,
`--vcam auto|none|DEVICE_ID`, `--vcam-format nv12|yuyv` (default `nv12`;
`yuyv` is the fallback for devices without NV12 MMAP support),
`--sink-file PATH`, `--width/--height/--fps/--bitrate`,
`--transport udp|usb`, `--accept-new`, `--duration SECONDS`, `--list-devices`,
`--log LEVEL` (`RUST_LOG` overrides `--log`).

## Repository layout

| Path | Contents |
| --- | --- |
| `crates/core` | v2 wire protocol, transport (UDP / USB bulk), discovery, TOFU pairing, AEAD, sender and receiver sessions |
| `crates/codec` | Desktop video decoding and pixel format conversion |
| `crates/vcam` | Virtual camera backends for Linux, Windows and macOS |
| `crates/vcam-dal` | macOS CoreMediaIO DAL plug-in process reading frames from `crates/vcam` via POSIX shared memory |
| `crates/desktop` | Desktop receiver application |
| `crates/android` | Android sender library: Slint UI, JNI bridge, streaming core |
| `android` | Gradle project: camera service, permissions, packaging |
| `tools/synth` | Synthetic phone sender used by end-to-end tests |
| `scripts/macos-camera.sh` | Builds, ad-hoc signs and installs/uninstalls the macOS DAL plug-in |

## Documentation

- [Protocol specification (v2)](docs/PROTOCOL.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Roadmap](docs/ROADMAP.md)
- [V2 execution plan](docs/V2_PLAN.md)
- [Contributing](CONTRIBUTING.md)
- [Security policy](SECURITY.md)

## License

Copyright © 2026 Shuttercast contributors.

This program is free software: you can redistribute it and/or modify it under
the terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. See [LICENSE](LICENSE).
