# V2 Execution Plan — Zero-Copy DMA Webcam

Orchestrator-owned. Supersedes v1 wire spec while carrying forward applicable gaps from `docs/GAP_LEDGER.md`. Grounded in `V2-DESIGN-A` (wire/crypto) and `V2-DESIGN-B` (host-verified feasibility).

## 1. Frozen v2 wire constants

| Constant | v1 | v2 |
| --- | --- | --- |
| `PROTOCOL_VERSION` / `packet::VERSION` | 1 | **2** |
| `HEADER_LEN` | 24 | **13** |
| TLS exporter label | `EXPORTER-shuttercast-v1` | **`EXPORTER-shuttercast-v2`** |
| mDNS TXT `v` | `"1"` | **`"2"`** |
| Max wire packet | 1240 B | **1229 B** (`13 + 1200 + 16`) |
| `MAX_UDP_PAYLOAD` / `MAX_USB_PAYLOAD` | 1200 / 60000 | **1200 / 1200** (uniform, 2048 B pinned RX slot) |
| Media transport | Udp / Tcp(cleartext in TLS) | **Udp (LAN) / Usb bulk `:4748` (sealed), TLS control `:4747`** |
| `StreamReady.encrypted` | conditional | **always true** |

**13-byte BE header:** `byte0 = 0x52` (magic nibble 5, version nibble 2); `bytes1..3 = kind(2)<<14 | session_id(14)`; `bytes3..7 = seq: u32` (media `[0,0x7FFF_FFFF)`, probe `0x8000_0000|n`); `bytes7..9 = frame_id: u16`; `byte9 = frag_index: u8` (0-based, no `frag_count`, max 256 fragments); `bytes10..12 = ts16: u16` (90 kHz); `byte12 = flags: u8` (same bits as v1; `FLAG_END` -> `FLAG_MARKER` = `1<<1`).

**AEAD v2:** `key_s2r = exporter[0..16]` (media), `key_r2s = exporter[16..32]` (probe + echo, both peers retain both). Nonce = `session_id: u16 BE || seq: u32 BE || domain: u8 (0x01 media, 0x02 probe, 0x03 echo) || epoch: u8 || 0u32`. AAD = exact 13-byte header. Echo is sealed with `key_r2s`, **never** `key_s2r`. Reassembly uses `FLAG_MARKER` + contiguous prefix `0..=end_index` + 30 ms timeout; serial 15-bit `frame_id` wrap; `ts16` for RFC 3550 jitter and wrap-extended PTS only (latency from authenticated probe echo / optional `capture_us` in `SenderStats`). No v1 downgrade (avoids plaintext-probe downgrade attack).

## 2. Host-verified feasibility gates (V2-DESIGN-B)

**Ships in v2 core (pure Rust / already available here):**
- 13-byte protocol + dual-key AEAD + authenticated probes/echoes (closes G23), marker-based depacketizer (G05/G24/G29), USB bulk `:4748` with two cached `adb forward`s (closes G33/G36), Goodbye (G01), audio de-scope (G02), DISCONT `Decoder::reset()` (G03), seq ceiling on both paths (G28), session end on all exit paths (G25), accurate `dropped_frames` (G06), Android 14 permission/FGS/encoder/Android-side HIL fixes (G08/G10/G34/G35/G43).
- **Bitstream copy elimination:** `Sender::push_video` borrow `&[u8]` + reuse fragment/seal buffers; receiver pinned RX slab + `recvmmsg` + `SO_INCOMING_CPU`; remove per-fragment `to_vec()` in `receiver.rs:492`, `packet.rs:400,438-441`, `decoder.rs:50-53`. Eliminates 3–4 CPU bitstream copies + 2 AES-GCM passes remain (unavoidable without HW crypto).
- **Linux vcam NV12 MMAP writer** (`V4L2_MEMORY_MMAP` + `VIDIOC_REQBUFS/QBUF/DQBUF/STREAMON`): removes NV12->YUYV swscale; one CPU pixel copy into mmap ring remains. **Known kernel risk (web-confirmed):** Ubuntu v4l2loopback `0.15.3-1ubuntu2` has a regression where a writer using MMAP gets `EFAULT` on every `VIDIOC_DQBUF` after a reader calls `REQBUFS` (LP bug #2193575, PR #656); `write()` is unaffected. Implement EFAULT recovery (re-`REQBUFS`) or keep `write()` fallback.
- **Slint GPU preview (Linux OpenGL only):** `slint::BorrowedOpenGLTextureBuilder` + `Window::set_rendering_notifier` `GL_TEXTURE_2D` RGBA in Slint's own GL context, GPU NV12->RGBA blit, graceful fallback to existing RGBA path on `SetRenderingNotifierError::Unsupported`.

**Gated (cannot run on this host without external deps — implement behind runtime capability detection / `cfg`, not blocking v2 HIL):**
- **Hardware H.264 decode:** installed FFmpeg 8.0.1 has **no `h264_vaapi` decoder**; `ffmpeg-next 9.1.0` has **no safe hwaccel API** (raw `ffmpeg::ffi` hwcontext symbols are bound). Requires rebuilding FFmpeg with `--enable-vaapi` (or `ffmpeg-sys-next` `build`+`build-vaapi`) + `libegl-dev`/`libgbm-dev`. Then `AV_PIX_FMT_VAAPI` -> `AV_PIX_FMT_DRM_PRIME` `av_hwframe_transfer_data` -> `AVDRMFrameDescriptor` fd export (handle swap, no pixel copy).
- **Windows MF zero-copy vcam:** `SetD3DManager` + `MFCreateDXGISurfaceBuffer` (requires D3D11VA + D3D-aware consumer).
- **macOS IOSurface vcam:** `CVPixelBufferCreateWithIOSurface` + mach-port sharing in `crates/vcam-dal` (verify `cidre 0.30.1` on macOS).

**Rejected as impossible / hallucinated for this stack:**
- AF_XDP / io_uring ZC RX on `iwlwifi` or `adb forward` TCP; pinned DMA ring on USB.
- `V4L2_MEMORY_DMABUF` writer on v4l2loopback 0.15.3 (`vidioc_reqbufs` returns `-EINVAL`; upstream PR #665 unmerged).
- Slint `Image::from_d3d_texture` / `from_metal_texture` / `slint::opengl` feature (do not exist in 1.19).
- "CPU completely out of pixel path" — replaced by measurable target: **0 CPU pixel copies on phone camera->encoder and hw-decoder->GPU-preview; 1 CPU pixel copy on Linux v4l2loopback MMAP; 3–4 CPU bitstream copies + 2 AES-GCM passes on encrypted UDP; 0 zero-copy RX on USB `adb forward`.**

## 3. Implementation waves (disjoint file ownership)

Orchestrator (me): owns `docs/V2_PLAN.md`, `docs/GAP_LEDGER.md`, `docs/CODEBASE_MAP.md`, `docs/SYMBOL_INDEX.md`, wave scheduling, merge arbitration, final verification. Subagents: no edits to those 4 docs, no commits.

| Wave | Subagents (parallel where disjoint) | Scope / closure |
| --- | --- | --- |
| **V2-W1 — Core wire + crypto** | `V2-CORE` (`crates/core/*`) + `V2-SPEC` (`docs/PROTOCOL.md`, `docs/ARCHITECTURE.md`, `README.md`, `SECURITY.md`, `CONTRIBUTING.md`, `CHANGELOG.md`) | T0–T6 from V2-DESIGN-A: 13-byte header, dual-key AEAD, marker depacketizer, `Transport::Usb`, authenticated probe/echo, Goodbye, audio de-scope, DISCONT flag producer, USB jitter backoff, pinned RX slab/recvmmsg + copy elimination, all core unit + session tests |
| **V2-W2 — Apps + codec + vcam** (after V2-W1 core API frozen) | `V2-DESKTOP` (`crates/desktop/*`, `crates/codec/*`) · `V2-ANDROID` (`crates/android/*`, `android/app/*`) · `V2-VCAM` (`crates/vcam/*`, `crates/vcam-dal/*`) · `V2-SYNTH` (`tools/synth/*`) | USB dual forward + `Transport::Usb` (G33/G36), `Decoder::reset` + `h264_access_units` contract (G03/G31), borrowed `push_video`, Android 14 HIL fixes (G08/G10/G34/G35/G43), GL preview + NV12 MMAP vcam, synth v2 sender + strict E2E |
| **V2-W3 — CI + index + release** | `V2-CI` (`.github/workflows/*`, `android/app/build.gradle.kts`, `scripts/code_index.py`, `scripts/macos-camera.sh`) | G13/G14/G20/G21/G22/G41/G42/G44: strict E2E, ffmpeg CLI, code_index semantic check in CI, Gradle 9 compat via `execOperations`, cross-check workspace, release artifact naming/signing |
| **V2-W4 — HIL regression** | `HIL-V2` (device + build artifacts only) | Re-run W1 scenario on iQOO I2127 with `--usb`, UDP LAN, forged probe injection, camera cycler 0/1/3, deny/grant CAMERA, loss/DISCONT recovery; record fps/latency/CPU vs v1 baseline |
| **V2-W5 — Orchestrator merge** | me | Regenerate `SYMBOL_INDEX.md`, patch Cards, run `fmt`/`clippy`/`build`/`test`/`--check`, emit closure report + gated feature backlog |

**Hard gates:** all `crates/core/tests/session.rs` v2 tests pass; `--check` clean (semantic); no silent E2E/reference skips in CI; HIL `--usb` yields `fps>0` and non-empty sink; forged probe cannot redirect media; ledger rows closed or explicitly gated with owner.
