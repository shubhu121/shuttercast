# Roadmap

The goal of 1.0 is a product that is as easy as DroidCam and free of its
limits: every camera, every resolution, no watermark, no paywall, on Linux,
Windows and macOS. The v2 execution plan and feasibility gates are tracked in
[docs/V2_PLAN.md](V2_PLAN.md).

## 0.1, in progress — v2 core (zero-copy DMA webcam)

- [x] v1 baseline: protocol core with tests (framing, control messages, TLS
      pairing, encrypted media, mDNS discovery, UDP and TCP sessions, rate
      control), desktop decoding and pixel conversion, virtual camera
      abstraction and Linux backend, desktop application, synthetic phone
      sender and end-to-end tests
- [x] Windows and macOS virtual camera backends, type-checked only
- [x] Android application: camera service, hardware encoder, Slint UI,
      compiled for arm64 but not yet run on a phone
- [ ] **v2 core wire and crypto**: 13-byte BE header, `EXPORTER-shuttercast-v2`
      dual-key AEAD, disjoint nonce domains, authenticated probe/echo (no v1
      downgrade), marker-based reassembly with 30 ms timeout and 15-bit
      `frame_id` wrap, `Transport::Usb` bulk `:4748` with `u16_be` length prefix
      and two cached `adb forward`s, TLS control `:4747`, mDNS `v=2`, Goodbye,
      audio reserved/rejected, `FLAG_DISCONT` → `Decoder::reset()`, sequence
      ceilings, accurate `dropped_frames`, pinned RX slab / `recvmmsg` /
      borrowed bitstream buffers
- [ ] **v2 apps, codec and vcam**: USB dual forward wiring, borrowed
      `push_video`, Android 14 permission/FGS/encoder fixes, NV12 `V4L2_MEMORY_MMAP`
      writer for Linux v4l2loopback (1 CPU pixel copy into the mmap ring
      remains), Linux OpenGL Slint GPU preview (`BorrowedOpenGLTextureBuilder`,
      RGBA fallback), strict v2 synthetic sender and E2E
- [ ] **v2 CI, index and HIL regression**: strict E2E and reference checks in
      CI, semantic `code_index.py --check`, workspace cross-check, release
      artifact names/signing, HIL `--usb` + UDP LAN + forged-probe + camera
      cycler 0/1/3 regression on iQOO I2127
- [ ] Run the phone app and the Windows and macOS cameras on real hardware

## Gated (requires external dependencies / capability detection; not blocking v2 HIL)

- [ ] Hardware H.264 decode: installed FFmpeg 8.0.1 has no `h264_vaapi`
      decoder and `ffmpeg-next 9.1.0` has no safe hwaccel API. Needs FFmpeg
      rebuilt with `--enable-vaapi` (or `ffmpeg-sys-next` VAAPI build) plus
      `libegl-dev`/`libgbm-dev`, then `AV_PIX_FMT_VAAPI` → `AV_PIX_FMT_DRM_PRIME`
      fd export for zero-copy GPU preview.
- [ ] Windows MF zero-copy vcam: `SetD3DManager` + `MFCreateDXGISurfaceBuffer`
      (requires D3D11VA and a D3D-aware camera consumer).
- [ ] macOS IOSurface vcam: `CVPixelBufferCreateWithIOSurface` + mach-port
      sharing in `crates/vcam-dal` (verify `cidre` on macOS).
- **Out of scope / rejected for this stack**: `V4L2_MEMORY_DMABUF` writer on
      v4l2loopback 0.15.3 (`vidioc_reqbufs` returns `-EINVAL`), pinned DMA ring
      on USB / `adb forward`, AF_XDP or io_uring ZC RX on `iwlwifi`, Slint
      `Image::from_d3d_texture` / `from_metal_texture` / `slint::opengl`
      feature (none exist in Slint 1.19).

## 0.2

- [ ] Audio: Opus from the phone, virtual microphone on the desktop (reserved
      and rejected in v2)
- [x] Implement hardware decode paths (VA-API, D3D11VA, VideoToolbox) with
      strict platform pixel-format selection; Linux VA-API validated on Intel
      HD Graphics 4400, Windows/macOS pending real-hardware validation
- [ ] Signed releases for Linux, Windows, macOS and Android
- [ ] Migrate the macOS camera from the existing CoreMediaIO **DAL plug-in**
      (`crates/vcam-dal`, installed into
      `/Library/CoreMediaIO/Plug-Ins/DAL/Shuttercast.camera` by
      `scripts/macos-camera.sh`, requiring admin install and camera app restart)
      to a **CoreMediaIO camera extension** (`.appex`, sandboxed, system
      extension approval). These are distinct mechanisms; the DAL plug-in is
      what exists today, the camera extension is the future target.

## 0.3

- [ ] Camera controls: exposure, focus mode, white balance
- [ ] Adaptive resolution and frame rate on weak networks
- [ ] Background mode and autostart on the desktop
- [ ] Translations

## 1.0

- [ ] Installer and driver packages for each platform
- [ ] Automatic updates
- [ ] Documentation for troubleshooting and corporate networks
