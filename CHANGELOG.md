# Changelog

All notable changes to this project are documented in this file. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-24

### Added

- v2 protocol core (in progress): 13-byte big-endian media header with `0x52`
  magic/version byte, 14-bit `session_id`, media/probe `seq` domains, `frame_id: u16`,
  0-based `frag_index` without `frag_count`, `ts16` at 90 kHz, `FLAG_MARKER`
  replacing `FLAG_END`, 1229-byte maximum wire packet and uniform 1200-byte
  UDP/USB payloads.
- Dual-key AEAD: `EXPORTER-shuttercast-v2` exports `key_s2r` (media) and
  `key_r2s` (probes and echoes), with nonce domain separation (`0x01` media,
  `0x02` probe, `0x03` echo) and the exact 13-byte header as AAD.
- Authenticated probes and echoes (closes the forged-probe media-redirection
  gap), marker-based reassembly with contiguous-prefix validation, 30 ms
  timeout and 15-bit `frame_id` wrap, and `Transport::Usb` sealed bulk media on
  port 4748 with a `u16_be` length prefix and two cached `adb forward`s.
- Pinned RX slab with `recvmmsg` / `SO_INCOMING_CPU` and borrowed `push_video`
  buffers to remove per-fragment bitstream copies; Linux NV12
  `V4L2_MEMORY_MMAP` vcam writer and Linux OpenGL Slint GPU preview (gated
  hardware decode / DMABUF / D3D / IOSurface paths remain capability-gated).
- `FLAG_DISCONT` → non-terminal `Decoder::reset()`, `Goodbye` on clean shutdown,
  seq ceilings on both media paths and accurate `dropped_frames`.

### Changed

- mDNS TXT `v` bumped to `"2"`; `Transport::Tcp` cleartext-in-TLS media
  replaced by sealed USB bulk; `StreamReady.encrypted` is always `true`.
- Version negotiation is strict: v2 peers answer `unsupported_version` and
  never downgrade to v1 (v1 has unauthenticated probes).
- Confirmation of the six digit desktop TOFU code is the sole pairing gate
  (`ApprovalPolicy::Auto` on the phone).
- Audio (`Kind::Audio` / `AudioCodec`) is reserved and rejected in v2; Opus
  audio and the desktop virtual microphone are deferred to 0.2.

## [0.1.0]

### Added

- Protocol core (v1): 24-byte media packet framing and marker-free
  reassembly, CBOR control messages, TLS 1.3 (1.2 permitted) pairing with trust
  on first use and six digit code, AES-128-GCM media encryption, mDNS
  discovery, sender and receiver sessions over UDP and TCP, rate control.
- Desktop decoding: FFmpeg decoders for H.264, HEVC, VP9 and AV1, rotation and
  mirroring in the YUV domain, conversion to YUYV and RGBA with BT.601 and
  BT.709 handling.
- Virtual camera abstraction with a v4l2loopback backend for Linux, plus
  type-checked Windows Media Foundation and macOS POSIX SHM backends and the
  separate CoreMediaIO DAL plug-in (`crates/vcam-dal`, installed via
  `scripts/macos-camera.sh`).
- Desktop application: Slint window with discovery, pairing by code, live
  preview, quick actions, latency history, event log and diagnostics; headless
  mode; USB through `adb forward`.
- Desktop quick actions (camera, torch, mirror, rotation, zoom, fullscreen),
  paired phone management, automatic reconnect and diagnostics export.
- Phone approval prompt for new computers, a list of known computers, live
  sending statistics and a torch switch.
- Synthetic phone sender and end-to-end tests that compare every delivered
  frame with the source.
- Android application: Slint UI and streaming core in Rust, Camera2 and
  MediaCodec service in Kotlin, Gradle project.

### Changed

- A computer that is not known yet needs approval on the phone. Approved
  computers are remembered by name and can be forgotten from the phone.
