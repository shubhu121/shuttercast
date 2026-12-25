# Architecture

## Components

| Crate | Role |
| --- | --- |
| `shuttercast-core` | The v2 protocol: 13-byte header, dual-key AEAD, authenticated probes, marker-based depacketizer, UDP and USB bulk transports, mDNS discovery, TOFU pairing, sender and receiver sessions. Used by the phone, synth and desktop so both ends always agree on the wire format. |
| `shuttercast-codec` | Desktop decoding: FFmpeg decoders, pixel format conversion, rotation and mirroring. |
| `shuttercast-vcam` | Virtual camera backends, one per operating system, behind one interface (`VirtualCamera`). On macOS this publishes frames to POSIX shared memory. |
| `shuttercast-vcam-dal` | Separate macOS CoreMediaIO DAL plug-in process (`libshuttercast_dal.dylib`) that reads `shuttercast-vcam`'s shared memory and feeds camera apps. No Cargo dependency on `vcam`; `scripts/macos-camera.sh` installs it. |
| `shuttercast-desktop` | The desktop application: Slint UI, discovery, session management, decode pipeline, preview and virtual camera sinks. |
| `shuttercast-android` | The phone application library: Slint UI, JNI bridge to the Kotlin camera service, sender session. |
| `shuttercast-synth` | A synthetic phone sender that produces test video for end-to-end tests and benchmarks. |

## Data flow on the desktop (v2)

```text
Camera2 → MediaCodec → JNI (&[u8]) → core sender: 13-byte header + AES-128-GCM
  → UDP :4747 (LAN)  OR  USB bulk :4748 (u16_be length prefix, second adb forward)
  → pinned RX slab (recvmmsg, SO_INCOMING_CPU on UDP; 2048 B slot)
  → header check + AEAD open (AAD = 13-byte header, key_s2r)
  → marker-based depacketizer (30 ms timeout, keyframe sync)
  → frame queue (4 frames) → FFmpeg decoder (reset on FLAG_DISCONT)
  → NV12 rotation/mirror → ┬─► Linux OpenGL Slint GPU preview (NV12→RGBA blit; RGBA fallback)
                           └─► virtual camera: Linux NV12 MMAP v4l2loopback / YUYV / Windows MF / macOS SHM → DAL plug-in
```

The control connection runs on a Tokio runtime over TLS on port 4747 (TLS 1.3,
1.2 permitted). Decoding runs on its own thread because FFmpeg is synchronous.
The frame queue is short on purpose: when it is full the receiver drops the
frame, resets the depacketizer, asks the phone for a keyframe (rate-limited to
1/500 ms) and waits for it, so latency never grows and the decoder never sees a
broken reference chain. On USB bulk, the media byte stream uses the same sealed
packet format with a `u16_be` length prefix; a 10 ms poll drives the 30 ms
incomplete-frame timeout on both UDP and USB.

## Data flow on the phone

```text
Camera2 ─► MediaCodec input surface ─► MediaCodec ─► JNI (direct ByteBuffer, borrowed &[u8])
           (hardware encoder)         (Annex B)          └─► core: borrow, fragment (≤1200 B),
                                                              13-byte header, AEAD seal, send
                                                              (UDP LAN or USB bulk :4748)
```

The camera feeds the encoder surface directly, so frames are never copied
through application memory. `Sender::push_video` borrows the encoded slice and
reuses fragment/seal buffers, removing the v1 per-fragment allocations. The
phone UI shows status and settings; it does not render a preview, which lets the
screen stay off while streaming. `ApprovalPolicy::Auto` is used: the desktop's
six digit TOFU code confirmation is the pairing gate.

### Pieces of the phone application

| Piece | Where | Role |
| --- | --- | --- |
| UI and streaming core | `crates/android`, a `cdylib` loaded by the activity | Slint window, sender session, TLS, mDNS, packetisation, AEAD sealing |
| Camera service | `CameraService.kt` | Camera2 into the MediaCodec input surface, hardware H.264 encoder, torch and zoom |
| Bridge | `bridge.rs`, `Native.kt`, `Commands.kt` | Encoded frames pass from Kotlin to Rust as direct byte buffers; control passes back as static calls |
| Activity | `MainActivity.kt` | Permissions, multicast lock, Wi-Fi address, camera list |

The activity extends `NativeActivity`, which is the activity type the Slint
Android backend supports. The service runs in the foreground with the camera
type so that streaming continues when the window is not in front.

### Virtual camera sinks

| Platform | Backend | Notes |
| --- | --- | --- |
| Linux | `v4l2loopback` | v2 NV12 `V4L2_MEMORY_MMAP` writer (`VIDIOC_REQBUFS/QBUF/DQBUF/STREAMON`) removes the NV12→YUYV swscale; **one CPU pixel copy into the mmap ring remains**. `V4L2_MEMORY_DMABUF` is not supported by v4l2loopback 0.15.3. |
| Windows | Media Foundation software camera | In-process MF/COM virtual camera publishing `MFVideoFormat_YUY2` frames. Zero-copy `SetD3DManager` / `MFCreateDXGISurfaceBuffer` is gated on D3D11VA and a D3D-aware consumer. |
| macOS | POSIX SHM + `shuttercast-vcam-dal` | Publisher writes 3 seqlock-protected slots to `/shuttercast-vcam`; the separate DAL plug-in process reads them and posts 30 fps CMSampleBuffers. IOSurface sharing is gated on macOS verification. |

## CPU-path accounting (v2 targets)

Per `docs/V2_PLAN.md` §2, the measurable targets replace the earlier claim of
"CPU completely out of the pixel path":

| Path | CPU copies / passes |
| --- | --- |
| Phone camera → hardware encoder | 0 CPU pixel copies (Camera2 `Surface` → MediaCodec input `Surface`) |
| Encrypted UDP RX bitstream | 3–4 CPU bitstream copies + 2 AES-GCM passes remain (unavoidable without HW crypto); pinned RX slab + `recvmmsg` + borrowed buffers remove the v1 per-fragment `to_vec()` copies |
| USB `adb forward` RX | 0 zero-copy RX: `adb forward` is a TCP byte stream over USB, with no pinned DMA ring |
| Hardware decoder → GPU preview | Goal of 0 CPU pixel copies via `AV_PIX_FMT_DRM_PRIME` / `AVDRMFrameDescriptor` fd export and GPU NV12→RGBA blit in Slint's OpenGL context; **gated** on rebuilding FFmpeg with `--enable-vaapi` plus `libegl-dev`/`libgbm-dev` and a safe hwaccel API. Not available on this host (installed FFmpeg 8.0.1 has no `h264_vaapi` decoder; `ffmpeg-next 9.1.0` has no safe hwaccel API). |
| Software decode → Linux OpenGL preview | GPU NV12→RGBA blit via `slint::BorrowedOpenGLTextureBuilder` + `Window::set_rendering_notifier` (`GL_TEXTURE_2D` RGBA), with graceful fallback to the existing RGBA path on `SetRenderingNotifierError::Unsupported` |
| Linux `v4l2loopback` MMAP vcam | 1 CPU pixel copy into the mmap ring (NV12→YUYV swscale eliminated) |

Slint 1.19 has no `Image::from_d3d_texture`, `Image::from_metal_texture` or
`slint::opengl` feature; GPU preview is Linux OpenGL only.

## Latency budget on a LAN

Measured end-to-end latency comes from the authenticated probe echo (or the
optional `capture_us` in `SenderStats`); `ts16` (90 kHz) is used only for
RFC 3550 jitter and wrap-extended PTS, never as a one-way clock.

| Stage | Typical |
| --- | --- |
| Camera exposure and encoder | 15 to 25 ms |
| Wi-Fi (UDP) / USB bulk | 2 to 8 ms |
| Reassembly window | 0 ms in order, up to 30 ms after a loss |
| Software decode (default on this host) | 3 to 8 ms |
| Convert / GPU blit and present | 2 to 4 ms |
| **Total (typical LAN)** | **22 to 45 ms** |

Hardware decode, when the gated dependencies are available, reduces the decode
stage and removes the CPU pixel copy on the preview path; it is not part of the
current host-verified baseline.

## Security

The control channel is TLS with a self-signed certificate that the receiver
pins after the user confirms a six digit code (TOFU; the sole pairing gate).
Two AES-128-GCM keys are exported from the TLS session under
`EXPORTER-shuttercast-v2`: `key_s2r` seals media, `key_r2s` seals probes and
echoes under separate nonce domains. Probes and echoes are authenticated, so
forged probes cannot redirect media. Version 2 never downgrades to v1. Audio
is reserved and rejected in v2. See [SECURITY.md](../SECURITY.md) and
[docs/PROTOCOL.md](PROTOCOL.md).

## Why these choices

**A small custom protocol instead of WebRTC.** WebRTC brings ICE, DTLS, SRTP
and a large dependency tree. On a LAN they buy nothing, and they cost binary
size, startup time and CPU on the phone. A 13-byte header, hardware encoders
and a tight 30 ms jitter window give lower latency with far less code.

**Slint for both user interfaces.** One language and one component model for
the phone and the desktop, with a Rust core underneath. The UI is compiled to
native code and rendered without a browser engine. GPU texture sharing is
currently Linux OpenGL only.

**FFmpeg for decoding.** One decoder library covers H.264, HEVC, VP9 and AV1 on
all three desktop operating systems. Hardware decode uses raw FFmpeg hwaccel
FFI with a strict platform selection: VA-API (`AV_PIX_FMT_VAAPI`) on Linux,
D3D11VA (`AV_PIX_FMT_D3D11`) on Windows, and VideoToolbox
(`AV_PIX_FMT_VIDEOTOOLBOX`) on macOS, followed by `av_hwframe_transfer_data`
into the common converter pipeline. Linux VA-API is hardware-validated; the
Windows and macOS layers compile in CI and await real-hardware validation.

**ring for cryptography.** Smaller than the alternatives and it builds without
a C toolchain on every target. The TLS provider is swappable if post-quantum
key exchange becomes a requirement.
