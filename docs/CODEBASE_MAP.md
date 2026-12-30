# Codebase Map — shuttercast

**Single entry point for understanding the code.** Read this before opening source files.
Companion artifacts: `docs/SYMBOL_INDEX.md` (generated `symbol -> path:line`) and `docs/UNDERSTANDING_ALGORITHM.md` (build/query/refresh method).

## 0. One-paragraph overview

Shuttercast turns a phone into a webcam over LAN/USB without accounts or watermarks (protocol **v2**). The phone (Android Kotlin Camera2 `createInputSurface` -> MediaCodec H.264 -> JNI -> `shuttercast-core` sender) pairs via a 6-digit code over mDNS + TLS TOFU, then streams dual-key AES-128-GCM sealed **13-byte-header** packets over UDP (LAN) or dedicated USB bulk `:4748`. The desktop receiver (`shuttercast-core` pinned RX slab -> marker depacketizer -> `shuttercast-codec` FFmpeg decode -> Slint OpenGL GPU preview or `SharedPixelBuffer` fallback, and `shuttercast-vcam` / `shuttercast-vcam-dal` virtual camera) displays and forwards frames. `tools/synth` is a synthetic sender for E2E tests. See `docs/V2_PLAN.md` for zero-copy feasibility gates.

```text
  Android app (Camera2 input surface -> MediaCodec)   tools/synth (libx264)
        | JNI direct_bytes: crates/android                  |
        +--------------------> shuttercast-core <----------+
                              (mDNS v2, TLS control :4747,
                               CBOR, 13-byte AEAD media, probes, rate control)
                                      |  UDP :4747 (LAN) / USB bulk :4748 + dual adb forward
                                      v
                              shuttercast-core (receiver, pinned RX slab)
                                      |
                       +--------------+--------------+
                       v                             v
              shuttercast-codec (FFmpeg,        Slint GPU preview
              Decoder::reset on DISCONT)        (BorrowedOpenGLTextureBuilder / RGBA fallback)
                       |
                       +--> shuttercast-vcam (Linux YUYV write / NV12 MMAP, Windows MF, macOS SHM)
                            shuttercast-vcam-dal (macOS DAL plugin, via SHM)
```

## 1. Workspace dependency graph (from manifests)

```text
desktop -> core, codec, vcam
android -> core
synth   -> core
core    -> (leaf)
codec   -> (leaf)
vcam    -> (leaf)
vcam-dal -> (leaf; shares frames with vcam via shared memory, NOT a Cargo dep)
```

7 workspace members, `edition = 2024`, MSRV `1.88`, license GPL-3.0-only, version `0.1.0`, `resolver = "3"` (`Cargo.toml:1-18`). No `[features]` sections; crate-level `slint`/`tokio` features are set per crate. Toolchain `stable` + rustfmt + clippy (`rust-toolchain.toml`).

## 2. Subsystem Cards

<!-- Cards in order: meta, core, codec, vcam, desktop, android, synth -->

### Card: meta (workspace, docs, CI)

**Scope.** Root manifests, documentation, CI/CD, release pipelines, and the generated indexing tooling.

**API anchors.**
- `Cargo.toml:1` workspace members and shared package/dependency definitions; `Cargo.toml:27` `[profile.dev.package."*"] debug = false`; `Cargo.toml:29` release profile (`opt-level 3`, `lto thin`, `codegen-units 1`, `strip`).
- `rust-toolchain.toml:1` stable channel with `rustfmt`, `clippy`.
- `scripts/code_index.py:1` structural indexer (`python3 scripts/code_index.py` -> `docs/SYMBOL_INDEX.md`; `--check` validates `path:line` anchors **semantically** and reports changed subsystems via `docs/.code_index_snapshot.json`; `--gap-report` flags declared-but-unconsumed public symbols/flags/messages).
- `docs/V2_PLAN.md` orchestrator-owned v2 execution plan + host-verified zero-copy feasibility gates.
- `docs/GAP_LEDGER.md` orchestrator-owned 44-gap + HIL-01..07 ledger.
- `scripts/macos-camera.sh` builds, ad-hoc signs, installs/uninstalls `libshuttercast_dal.dylib` as `/Library/CoreMediaIO/Plug-Ins/DAL/Shuttercast.camera`.

**What is documented where (read these, not the code, for these questions).**

| Need | File | Contents |
| --- | --- | --- |
| Purpose, status, usage, CLI | `README.md` | Tagline, "what works today" matrix, design rationale, sender->receiver diagram, getting started, 6-digit pairing, USB `adb forward`, headless mode, repo layout |
| Component data flow, latency budget, CPU accounting | `docs/ARCHITECTURE.md` | 7-crate table (incl. `vcam-dal`), v2 flows (`13-byte AEAD -> pinned RX slab -> marker depacketizer -> FFmpeg -> GPU preview / NV12 MMAP vcam`), honest CPU-path accounting, 22-45ms LAN budget |
| Wire protocol v2 spec | `docs/PROTOCOL.md` | mDNS `v="2"`, ECDSA P-256 cert + 6-digit code, TOFU, TLS records, 13-byte BE header, `EXPORTER-shuttercast-v2` dual keys + nonce domains, authenticated probe/echo, marker reassembly, `Transport::Usb` bulk `:4748`, rate control, no v1 downgrade |
| Scope / versions | `docs/ROADMAP.md` | v2 core/app/CI/HIL items, Gated HW decode & platform zero-copy, rejected DMABUF/Slint D3D/USB DMA, DAL plug-in vs Camera Extension |
| Threat model | `SECURITY.md` | desktop 6-digit TOFU as sole gate, dual-key AEAD nonce domains, authenticated probes, audio reserved, nonce limits |
| Contribution rules | `CONTRIBUTING.md` | NDK r30+ (`FORCE_SKIA_BUILD=1` fallback), JDK17/Gradle 8.11.1, `libfontconfig1-dev`/`libx264-dev`, `cargo build --workspace`, `python3 scripts/code_index.py --check`, `SHUTTERCAST_E2E_STRICT=1` |

**Invariants & gotchas (v2 state).**
- Protocol changes must update `docs/PROTOCOL.md` in the same PR (`CONTRIBUTING.md`).
- **Android NDK r30+ required** for Slint prebuilt Skia (`__hash_memory` symbol); NDK <=29 crashes at `NativeActivity.onCreate` with `UnsatisfiedLinkError`. Fast fallback: FNV-1a shim in `crates/android/src/lib.rs` + bundled `libc++_shared.so`.
- v2 deliberately breaks v1 (no downgrade); `PROTOCOL_VERSION=2`, no compatibility shim.
- External deps: FFmpeg dev libs (`libav*-dev`, `libclang-dev`), `ffmpeg` CLI for reference tests, `v4l2loopback` on Linux (0.15.3 rejects DMABUF writer; LP #2193575 MMAP EFAULT), Android SDK/NDK r30 + JDK17 + Gradle 8.11.1, `FFMPEG_DIR` BtbN DLLs on Windows, `brew install ffmpeg` on macOS. Control port 4747, USB bulk 4748, mDNS on LAN.

**CI/CD and verification commands.**

| Workflow | Triggers | Jobs -> commands -> artifacts |
| --- | --- | --- |
| `.github/workflows/ci.yml` | push `main`, all PRs | Ubuntu `rust`: `SHUTTERCAST_E2E_STRICT=1`, `ffmpeg` CLI, `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo build --workspace`, `cargo test --workspace`, `python3 scripts/code_index.py --check`; Windows+macOS `cross-check`: `cargo check --workspace --exclude shuttercast-android` with FFmpeg dev libs |
| `.github/workflows/android.yml` | push `main`, PR touching `android/**`, `crates/android/**`, `Cargo.toml`, `Cargo.lock` | JDK17 + `aarch64-linux-android` + NDK 30.0.16248370 + Gradle 8.11.1 -> `gradle --no-daemon :app:assembleDebug` -> `shuttercast-android-debug` APK |
| `.github/workflows/release.yml` | tag `v*`, `workflow_dispatch` | `linux`: release build -> `shuttercast-linux-x86_64.tar.gz`; `windows`: BtbN FFmpeg DLLs -> `.zip`; `macos`: `shuttercast-macos-${ARCH}.tar.gz` + `scripts/macos-camera.sh`; `android`: signed `assembleRelease` (secrets) -> APK; `draft`: `softprops/action-gh-release@v2` |

Everyday local gate (`CONTRIBUTING.md`): `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo build --workspace`, `cargo test --workspace`, `python3 scripts/code_index.py --check`.
Index maintenance: `python3 scripts/code_index.py` / `--check` / `--gap-report`.

**Entry points.**
- `crates/desktop/src/main.rs` -> bin `shuttercast` (GUI + headless receiver; `--connect`, `--usb`, `--headless`, `--vcam`, `--sink-file`, `--width/height/fps/bitrate`, `--transport udp|usb`, `--accept-new`, `--duration`, `--list-devices`, `--log`; `RUST_LOG` overrides `--log`).
- `tools/synth/src/main.rs` -> bin `shuttercast-synth` (synthetic phone sender; `--bind`, `--transport udp|usb`, `--width/height/fps/bitrate`, `--frames`, `--dump-yuv`, `--identity`, `--seconds`, `--rotation`, `--mirror`, `--log`).
- `crates/android/src/lib.rs` -> `cdylib` `libshuttercast_android.so` loaded by Android `NativeActivity` via JNI.
- `crates/vcam-dal/src/lib.rs` -> `cdylib` `libshuttercast_dal.dylib`, CoreMediaIO DAL plug-in exporting `CMIOPluginInitialize`.
- `crates/core`, `crates/codec`, `crates/vcam` -> libraries only. No `examples/` directory.

**Routes.**
| Task | Minimal anchors |
| --- | --- |
| Understand purpose / status / scope | `README.md` -> `docs/ROADMAP.md` -> `docs/ARCHITECTURE.md` |
| Understand protocol / security | `docs/PROTOCOL.md` -> `SECURITY.md` -> `docs/SYMBOL_INDEX.md` (core anchors) |
| Build everything | `rust-toolchain.toml` -> `Cargo.toml` -> `CONTRIBUTING.md` -> `.github/workflows/ci.yml` -> `.github/workflows/android.yml` -> `scripts/macos-camera.sh` |
| Run tests / CI locally | `.github/workflows/ci.yml` -> `CONTRIBUTING.md` -> test files in `crates/core/tests/`, `crates/codec/tests/`, `tools/synth/tests/` |
| Add a crate | `Cargo.toml` -> `crates/<name>/Cargo.toml` -> `scripts/code_index.py` (`SUBSYSTEMS`, `crate_graph`) -> regenerate `docs/SYMBOL_INDEX.md` -> update `README.md` + `docs/ARCHITECTURE.md` |
| Cut a release | `Cargo.toml` -> `CHANGELOG.md` -> `.github/workflows/release.yml` -> `docs/ROADMAP.md` (signed-release gap) |

### Card: core (`crates/core`, protocol v2)

**Scope.** Shared v2 protocol engine: mDNS v2 discovery, cert identity + TOFU pinning, TLS 1.2/1.3 CBOR control, TLS exporter -> dual AES-128-GCM keys, **13-byte media header** fragmentation/reassembly with `FLAG_MARKER`, authenticated UDP probes/echoes, dedicated USB bulk media (`:4748`), feedback/rate control, `Sender`/`Receiver` state machines. Leaf crate; used by `desktop`, `android`, `synth`. **Sender = TLS server (phone/synth); Receiver = TLS client (desktop)** (`docs/V2_PLAN.md`, `docs/PROTOCOL.md`).

**API anchors.** All paths below are under `crates/core/src/`:
| File | Purpose | Key items (`file:line`) |
| --- | --- | --- |
| `lib.rs` | Root, constants | `PROTOCOL_VERSION=2:23`, `DEFAULT_PORT=4747:24`, `MEDIA_PORT_USB=4748:25`, `MDNS_SERVICE_TYPE:26` |
| `error.rs` | Error enum | `Error:4`, `Result:25` |
| `clock.rs` | Process-local monotonic us clock | `monotonic_us:4` |
| `session.rs` | Wire vocabulary | `VideoCodec:7`, `AudioCodec:41` (reserved), `Transport:46` (`Udp`,`Usb`,deprecated `Tcp`), `Facing:136`, `CameraInfo:143`, `Video/AudioCapability:151,159`, `Video/AudioConfig:166,177` |
| `control.rs` | CBOR `Message` + length-prefixed TLS records | `RECORD_CONTROL=0x01:9`, `RECORD_MEDIA=0x02:10`, `MAX_RECORD_LEN:11`, `Message:15`, `Hello:39`..`ErrorMessage:149` (`SenderStats:140` with `capture_us`), `encode:154`, `decode:161`, `write_record:166`, `write_message:183`, `RecordReader:192` (`read:201`, `read_message:217`) |
| `packet.rs` | 13-byte header, frag/defrag, stats | `MAGIC=0x5:6`, `VERSION=2:7`, `HEADER_LEN=13:8`, `MAX_UDP_PAYLOAD=1200:9`, `MAX_USB_PAYLOAD=1200:10`, `MAX_FRAGMENTS=256:14`, `MAX_MEDIA_SEQ:16`, `PROBE_SEQ_BIT:17`, flags:21-28, `Kind:35`, `Header:54` (`encode:71`, `decode:84`, `is_marker:123`, `is_discont:140`, `is_echo:144`), `Packet:171`, `Fragmenter:193` (`split:217`, `split_into:232`, `exhausted:213`), `Frame:310` (`pts90:339`), `RxStats:345`, `Depacketizer:365` (`push:412`, `poll:582`, `reset:406`) |
| `crypto.rs` | Dual-key AEAD, pairing code | `EXPORTER_LABEL=b"EXPORTER-shuttercast-v2":7`, `TAG_LEN=16:8`, domains:11,13,15, `MediaKey:18` (`seal:31`, `open:47`), `nonce:72`, `derive_keys:84`, `fingerprint:98`, `pairing_code:104` |
| `tls.rs` | Identity + rustls configs + verifier | `SERVER_NAME:14`, `FingerprintSlot:16`, `Identity:19`, `server_config:73`, `client_config:84`, `FingerprintVerifier` |
| `discovery.rs` | mDNS v2 advertise/browse | `DiscoveredDevice:11` (`protocol: u16`), `Advertiser:20` (`start:26`, `stop:64`), `Browser:70` (`poll:90`) |
| `rate.rs` | Loss + jitter/RTT backoff | `JITTER_BACKOFF_US:4`, `BACKOFF_STREAK:6`, `RateController:9` (`on_feedback:34`) |
| `sender.rs` | TLS-server session | `ClientApproval:69`, `ApprovalPolicy:88`, `SenderConfig:92`, `SenderEvent:115`, `Shared:186`, `MediaKeys:261`, `Sender:330` (`start:338`, `pairing_code:406`, `media_port:420`, `set_codec_config:432`, `send_camera_state:438`, `push_video:445`, `push_audio:505` errors, `stop:509`), `accept_loop:522`, `serve:574`, `handle:661`, `start_session:808`, `supervise:925`, `run_udp_media:1012`, `run_usb_media:1143`, `run_tcp_media:1240`, `take_stats:1313` |
| `receiver.rs` | TLS-client session | `TrustStore:40`, `ReceiverConfig:65`, `ConnectOptions:71` (`media_addr`), `PairingDecision:83`, `ReceiverEvent:89`, `ReceiverStats:99`, `DecodeTimeReporter:115`, `Commands:124`, `Receiver:139` (`connect:152`, `take_frames:401`, `send:409`, `stats:439`, `close:462`), `read_message:488`, `Pipeline:515` (`handle_datagram:553`, `handle_record:588`, `handle_video:615`, `handle_probe:653`, `measure_clock:698`, `poll:724`), `run_writer:769`, `run_udp:796`, `run_usb_bulk:819`, `run_feedback:892`, `run_control:968` |

**Edges.** Out: `docs/PROTOCOL.md` (spec); no internal crate deps. In: `desktop`, `android`, `synth`.

**Flow traces.**
1. *Handshake*: `connect (crates/core/src/receiver.rs:152)` -> `client_config (crates/core/src/tls.rs:84)` -> TCP+TLS -> `derive_keys (crates/core/src/crypto.rs:84)` retains `key_s2r`/`key_r2s` -> `read_message (crates/core/src/receiver.rs:518)` [expects `Hello.protocol==2`] -> TOFU pin or `pairing_code (crates/core/src/crypto.rs:104)` + `confirm` -> `PairRequest`/`PairResult` -> `StartStream{transport, media_port}` -> `StreamReady{session_id,media_port,encrypted:true}`. Sender: `start (crates/core/src/sender.rs:338)` -> `accept_loop:522` -> `serve:574` -> `handle:661` -> `start_session:808` binds UDP or USB bulk `:4748`.
2. *Sender media*: `push_video (crates/core/src/sender.rs:445)` [keyframe prepends config + `FLAG_KEY|FLAG_CONFIG|FLAG_DISCONT` (from `pending_discont`); `frame_id: u16`, `ts16` 90kHz] -> `MediaChannel::push` (cap 8 -> `KeyframeRequested`) -> `run_udp_media:1012` or `run_usb_media:1143` or `run_tcp_media:1240` -> `split_into (crates/core/src/packet.rs:236)` -> `seal (crates/core/src/crypto.rs:31, DOMAIN_MEDIA, epoch)` -> UDP `send_to` / USB `u16_be len` + `write_vectored` / sealed `RECORD_MEDIA`.
3. *Receiver media*: `run_udp:796` / `run_usb_bulk:819` / `run_control:968` -> `handle_datagram:553` or `handle_record:588` -> `Header::decode (crates/core/src/packet.rs:88)` + `open (crates/core/src/crypto.rs:47, DOMAIN_MEDIA, epoch)` -> `handle_video:615` [RFC 3550 jitter on `ts16`, `pts90` extended PTS] -> `push (crates/core/src/packet.rs:412)` [marker + contiguous prefix, 30ms `poll:582`, ≤8 pending/16MiB] -> `frames.try_send` (cap 4).
4. *Authenticated probes / feedback*: `run_feedback (crates/core/src/receiver.rs:892, 500ms)` -> `Message::Feedback` + 1 Hz sealed probe (`seq=PROBE_SEQ_BIT|n`, 8B `t1`, `key_r2s`, `DOMAIN_PROBE`); sender `run_udp_media (crates/core/src/sender.rs:1012)` verifies source IP + `session_id` + seq monotonic + GCM open, responds with `FLAG_ECHO` sealed `t1||t2` under `key_r2s`/`DOMAIN_ECHO` and switches destination to probe source; `handle_probe (crates/core/src/receiver.rs:740)` verifies echo before `measure_clock:698`. Sender `on_feedback (crates/core/src/sender.rs:281)` -> `on_feedback (crates/core/src/rate.rs:34)` -> `SenderEvent::BitrateChanged`.
5. *Control*: `send (crates/core/src/receiver.rs:409)` -> `run_writer:769` [sends `Message::Goodbye` with ≤200ms bound on close] -> `write_message (crates/core/src/control.rs:187)` -> `handle (crates/core/src/sender.rs:661)`.

**Invariants & gotchas.**
- TLS record = `u32_be len` (≤2 MiB) | `u8 type` (0x01 control, 0x02 legacy sealed media) | CBOR `Message`.
- **13-byte BE media header:** `byte0=0x52` (magic nibble 5 | version 2), `bytes1..3=(kind(2)<<14)|session_id(14)` (Video=0, Audio=1 reserved, Probe=2), `bytes3..7=seq u32` (media `<0x7FFF_FFFF`, probe `>=0x8000_0000`), `bytes7..9=frame_id u16` (15-bit serial), `byte9=frag_index u8` (0-based, no `frag_count`, ≤256), `bytes10..12=ts16 u16` (90 kHz), `byte12=flags u8` (`KEY 1<<0`, `MARKER 1<<1`, `CONFIG 1<<2`, rotation `<<3`, `MIRROR 1<<5`, `DISCONT 1<<6`, `ECHO 1<<7`). Max wire packet 1229 B.
- **AEAD:** `EXPORTER-shuttercast-v2` -> `key_s2r` (media), `key_r2s` (probe+echo; both peers keep both). Nonce = `session_id(u16 BE)||seq(u32 BE)||domain||epoch||0u32`; `DOMAIN_MEDIA=0x01`, `DOMAIN_PROBE=0x02`, `DOMAIN_ECHO=0x03`; AAD = exact 13-byte header. Echo is **never** sealed with `key_s2r` (no media nonce collision).
- Reassembly uses `FLAG_MARKER` + contiguous prefix `0..=end_index`, not `frag_count`; gap/30ms timeout/queue overflow -> `waiting_for_key` + receiver keyframe request (1/500ms). `end_session_for` on all media task exit paths; `fragmenter.exhausted()` enforced on UDP/USB/TCP.
- Rate control: 500ms feedback; loss >20‰ or 2 consecutive intervals with `jitter_us>20ms` / `rtt_us>2*baseline` -> ×0.85; clean link -> ×1.05; clamp `[floor, ceiling]`.
- **Transport invariant:** `Transport::Usb` REQUIRES `ConnectOptions.media_addr = Some(bulk_addr)`; sender listens on `StartStream.media_port` (default 4748), receiver dials it; two `adb forward`s (:4747 control, :4748 bulk). No v1 downgrade (rejects `protocol != 2`). `Kind::Audio`/`AudioCodec` reserved: `StartStream.audio.is_some()` -> `Message::Error{code:"audio_unsupported"}` and `push_audio` always errors.
- **Surprises:** `FingerprintVerifier` accepts any cert; TOFU enforced after TLS; pinning keyed by `hello.device_id`. `Receiver::close` sends `Goodbye` directly (≤200ms) before flipping `closed`. `clock::monotonic_us` is process-local; cross-device latency uses `capture_us` + authenticated `measure_clock` offset. `Frame.ts16` on receiver holds wrap-extended 90 kHz PTS (`pts90(prev)`).

**Tests.** `crates/core/tests/session.rs` (23 real TLS + loopback UDP/USB bulk tests incl. forged-probe rejection, authenticated probe/echo, Goodbye, USB timeout/write failure, seq exhaustion, DISCONT, audio rejection, accurate drops) + 46 inline unit tests (packet 19, crypto 7, rate 6, control 6, discovery 3, session 2, tls 3). Run `cargo test -p shuttercast-core` (69 passed).

**Routes.**
| Task | Ordered minimal anchors |
| --- | --- |
| Change 13-byte header / frag / reassembly | `docs/PROTOCOL.md` -> `crates/core/src/packet.rs:6-28,54-99,193-260,365-590` -> `crates/core/src/sender.rs:1012-1109` -> `crates/core/src/receiver.rs:553-650` |
| Change AEAD / probe auth | `crates/core/src/crypto.rs:7-110` -> `crates/core/src/sender.rs:1012-1109` -> `crates/core/src/receiver.rs:740-710,892-967` |
| Change handshake / pairing | `crates/core/src/receiver.rs:152-390` -> `crates/core/src/tls.rs:84-151` -> `crates/core/src/sender.rs:561-774` -> `crates/core/src/control.rs:15-150` |
| Debug latency / jitter / rate | `crates/core/src/receiver.rs:615-710,892-967` -> `crates/core/src/rate.rs:9-60` -> `crates/core/src/sender.rs:271-285,1280` |
| Add a control command | `crates/core/src/control.rs:15-150` -> `crates/core/src/receiver.rs:124-130,409-458` -> `crates/core/src/sender.rs:661-774` |
| Change discovery / mDNS v2 | `crates/core/src/discovery.rs:11-110` -> `crates/core/src/lib.rs:26` -> `crates/core/src/sender.rs:338-399` |

### Card: desktop (`crates/desktop`, bin `shuttercast`)

**Scope.** Receiver application: Slint GUI + headless mode, mDNS/USB discovery, pairing approval UI, Tokio `Receiver` session, dedicated FFmpeg decode thread, preview and virtual-camera/file sinks, TOML config/pinned-device persistence. Depends on `core`, `codec`, `vcam`.

**API anchors.**
| File | Purpose | Key items (`file:line`) |
| --- | --- | --- |
| `build.rs` | Compile Slint | `main:1`, `slint_build::compile("ui/app.slint"):2` |
| `src/main.rs` | CLI, logging, config+CLI overrides, headless entry | `Options:20`, `main:66`, `resolve_address:118`, `run_headless:136` |
| `src/config.rs` | Config + trust store | `RESOLUTIONS`/`FRAME_RATES`/`BITRATES:12-14`, `Config:18` (`video:51`, `transport:63`, index helpers:71,78,85), `random_id:108`, `TrustedDevice:135`, `Stored:142`, `FileTrustStore:155` (`load:161`, `paired:191`, `forget:197`, `save:204`, `TrustStore` impl:228), `Store:255` (`open:261`, `config:273`, `save:285`) |
| `src/app.rs` | GUI controller: 22 callback bindings, discovery, pairing, session lifecycle | `Session:25`, `App:32`, `codec_of:55`, `run:64` (22 `on_*` at :110-210), `set:258`, `status:267`, `log:272`, `refresh_paired:294`, `refresh_devices:308`, `connect:363`, `establish:390`, `teardown:532`, `decide:552`, `frame_tick:559`, `stats_tick:575`, `settings_changed:629`, `camera_changed:671`, `torch_changed:685`, `mirror_changed:692`, `rotate:699`, `zoom_changed:706`, `forget_requested`/`forget_confirmed:719,735`, `auto_connect_changed:744`, `copy_diagnostics:751` |
| `src/pipeline.rs` | Decode thread + sinks | `PreviewFrame:14`, `PreviewSlot:20` (`set:24`, `take:28`), `FrameSink:33`, `FileSink:39`, `VirtualCameraSink:62`, `sinks:110`, `PipelineHandle::join:140`, `PipelineInput:147`, `spawn:158`, `run:168` |
| `src/usb.rs` | `adb devices -l` + `adb forward` | `PHONE_PORT:3`, `UsbDevice:6`, `list:12`, `parse_line:34`, `forward:47` |
| `ui/app.slint` | Dark dashboard (39 in-out props, 22 callbacks, 2 timers) | `DeviceItem:3`, `PairedItem:10`, `StatTile:15`, `Chip:55`, `LinkTile:80`, `AppWindow:101`, properties:110-148, callbacks:150-171, timers:173-187, Esc `FocusScope`:193-212 |

**Edges.** Out: `core::{receiver, discovery, session, control}`, `codec`, `vcam`, `slint`, `arboard`, `clap`, `dirs`, `toml`, `tokio`. In: none (binary).

**Flow traces.**
1. *Startup*: `main (crates/desktop/src/main.rs:66)` -> `Options::parse:67` -> `Store::open (crates/desktop/src/config.rs:262)` -> CLI overrides (`crates/desktop/src/main.rs:76-93`) -> `run_headless:136` or `app::run (crates/desktop/src/app.rs:64)` -> Tokio runtime (2 workers, `:67-70`) -> `AppWindow::new:71` -> `App` + `Browser::start:86` -> 22 callback registrations `:110-210` -> 1500ms discovery loop `:212-221` -> `--connect`/`--usb` bootstrap `:229-249` -> `ui.run():251` -> `teardown():252`.
2. *Discovery/connect/pairing*: `App::refresh_devices (crates/desktop/src/app.rs:308)` [`Browser::poll` + `spawn_blocking(usb::list)`] -> auto-connect if `last_address` present `(:351-360)` or UI `on_connect_requested:110` -> `App::connect:363` -> `App::establish:390` -> `Receiver::connect:408` -> if `--accept-new` `PairingDecision::Accept:409`, else `upgrade_in_event_loop` code dialog `:412-418` + `block_in_place(decision_rx.blocking_recv):419-423` -> UI `on_pairing_accepted/rejected:131-138` -> `App::decide:552` -> `refresh_paired:428` -> `take_frames`/`take_events:431-436` -> `pipeline::sinks:437` + `pipeline::spawn:438-447` -> `ReceiverEvent` drain loop `:502-528`.
3. *Media/control*: `Receiver` frame mpsc -> `pipeline::run (crates/desktop/src/pipeline.rs:494, blocking_recv)` -> `Decoder::push:192` (on error `Message::KeyframeRequest:196`) -> `Converter::orient:200` (XOR `mirror` AtomicBool + `rotation` AtomicU8) -> `scalers.convert(YUYV422)` -> `FrameSink::write` (`VirtualCameraSink:81` / `FileSink:51`) `:213-224` -> `scalers.convert(RGBA)` -> `PreviewSlot::set:225-238` -> `decode_time.report:240`. UI 33ms `frame_tick` (`crates/desktop/src/app.rs:559`) and 500ms `stats_tick:575` pull preview/stats into Slint. Toolbar callbacks -> `App::camera_changed:671`, `torch_changed:685`, `mirror_changed:692`, `rotate:699`, `zoom_changed:706`, `settings_changed:629` (persist + teardown/reconnect on stream param change `:652-667`).

**Invariants & gotchas.**
- Config dir `dirs::config_dir()/shuttercast`: `config.toml` (`Config`, `#[serde(default)]`, random 32-char `client_id`) + `trusted.toml` (`FileTrustStore`, untagged `Stored` supports legacy bare fingerprint). `Config::transport()` maps `"tcp"|"usb"` -> `Transport::Usb`, else `Udp`; `--transport udp|usb`.
- **USB transport invariant (G33/G36):** `usb.rs` caches TWO fixed `adb forward` mappings per serial (`:4747` TLS control, `:4748` USB bulk), reuses them on every discovery tick, persists identity as `usb:<serial>`, and removes forwards on teardown. `--usb` forces `Transport::Usb` + `ConnectOptions.media_addr = Some(bulk)`. `adb` calls run via `spawn_blocking`.
- Threading: Slint UI thread (callbacks/timers must not block; `App::set` uses `invoke_from_event_loop`), Tokio 2 workers (network/mDNS/events), dedicated `"shuttercast-decoder"` thread with `blocking_recv`, GPU preview notifier (`crates/desktop/src/gpu_preview.rs`) on `BeforeRendering` with `BorrowedOpenGLTextureBuilder` + CPU RGBA fallback.
- **Surprises**: (1) `Receiver::connect` calls `confirm` synchronously, so `establish` uses bounded `wait_for_pairing()` (8 s `recv_timeout`) -> `PairingDecision::Reject`; headless uses `--accept-new`. (2) `connecting: AtomicBool` CAS guard + `auto_connect_tried` reset on teardown. (3) Desktop applies its own `mirror`/`rotation` on top of phone-sent rotation/mirror -> transforms stack. (4) `App::log` ring = 24 lines; `copy_diagnostics` copies full diagnostics via `arboard`. (5) Sink/decoder errors are `tracing::warn!` only.

**Build/run.** FFmpeg dev libs, then `cargo build --release -p shuttercast-desktop`; Linux vcam `sudo modprobe v4l2loopback exclusive_caps=1 card_label=Shuttercast`; `shuttercast --list-devices`; headless `shuttercast --headless --connect 192.168.1.20:4747 --accept-new [--sink-file out.yuv] [--duration N]`; `--log` overridden by `RUST_LOG`.

**Routes.**
| Task | Ordered minimal anchors |
| --- | --- |
| Add UI setting | `crates/desktop/ui/app.slint:134-136,586-612` -> `crates/desktop/src/app.rs:147-150,629-669` -> `crates/desktop/src/config.rs:12-14,18-30,50-90,273-288` -> `crates/desktop/src/main.rs:76-93` -> `crates/desktop/src/app.rs:390-402,437-447` |
| Add button/action | `crates/desktop/ui/app.slint:150-171,410-422` -> `crates/desktop/src/app.rs:110-210,257-292` -> handler e.g. `crates/desktop/src/app.rs:671-717` |
| Debug phone connection / pairing | `crates/desktop/src/app.rs:212-221,308-361` -> `crates/desktop/src/usb.rs:12-62` -> `crates/desktop/ui/app.slint:241-270,650-708` -> `crates/desktop/src/app.rs:363-388,390-430,552-557` -> `crates/desktop/src/config.rs:155-253` |
| Change mode (headless/USB/transport/params) | `crates/desktop/src/main.rs:20-64,66-134,136-229` -> `crates/desktop/src/usb.rs:3,12-32,47-62` -> `crates/desktop/src/config.rs:50-69` -> `crates/desktop/src/app.rs:390-449` -> `crates/desktop/src/pipeline.rs:110-133,158-246` |
| Change config persistence | `crates/desktop/src/config.rs:16-48,142-158,160-226,228-289` -> `crates/desktop/src/main.rs:74-93,150-154` -> `crates/desktop/src/app.rs:479-487,629-668,692-697,719-749` |

### Card: android (`crates/android` + `android/app`)

**Scope.** Sender application on phone (protocol v2): Kotlin `NativeActivity` + Camera2 `createInputSurface()` -> hardware MediaCodec H.264 foreground service, Rust `cdylib` with Slint phone UI (LAN IP + port card) and `shuttercast-core::Sender`, bidirectional JNI bridge with cached `Global<JClass>`. HIL-validated on iQOO I2127 Android 14: 720p30 stable 27–30 fps / 0 drops; HFR 120 Hz sensor + stride 2 sources 57–59 fps at 720p60.

**API anchors.**
| File | Purpose | Key items (`file:line`) |
| --- | --- | --- |
| `crates/android/src/lib.rs` | Android entry + Skia/NDK r30 shim | `_ZNSt6__ndk113__hash_memoryEPKvm` (FNV-1a 64-bit), `__android_log_write`, custom `tracing::Subscriber`, `android_main:140` (`bridge::set_jvm(app.vm_as_ptr())`, `bridge::cache_commands_class()`, `slint::android::init`) |
| `crates/android/src/bridge.rs` | JNI both directions, zero-copy ByteBuffer | `set_jvm:32`, `cache_commands_class:44`, `JNI_OnLoad:70`, `start_camera:102`, `push_video:351`, `report_error:373`, `report_permission_result:389`, `direct_bytes:403` (JNI `get_direct_buffer_address`, no copy) |
| `crates/android/src/phone.rs` | Sender singleton, identity/approval files, UI, event dispatch | `start:122`, `set_cameras:154`, `push_video:212`, `report_error:223`, `report_permission_result:235`, `run_ui:248`, `serve_locked:330`, `events:396`, `settings_changed:484` (`FileClients`, `identity_at`, `INITIAL_CAMERAS`) |
| `crates/android/ui/app.slint` | Status/pairing code, Start/Stop, camera cycler | `AppWindow`, `toggle-requested`/`settings-changed` |
| `android/app/.../MainActivity.kt` | Permissions, multicast lock, Wi-Fi IPv4, camera info | `onCreate:20`, `onRequestPermissionsResult`, `localAddress`, `cameraInfo` (calls `Native.setCameraInfo` BEFORE `Native.start`, G08) |
| `android/app/.../Native.kt` | Loads `.so`, declares JNI funcs | `System.loadLibrary`, `start`, `setCameraInfo`, `setCodecConfig`, `pushVideo`, `reportError`, `reportPermissionResult` |
| `android/app/.../Commands.kt` | Rust->Kotlin `@JvmStatic` facade + `Log.i/e` | `reportError`, `startCamera:24`, `stopCamera`, `stopStream`, `shutdownCameraService`, `requestKeyFrame`, `setBitrate`, `setTorch/Zoom/Mirror/Rotation` |
| `android/app/.../CameraService.kt` | Foreground Camera2->MediaCodec H.264 encoder | `onStartCommand:93`, `start`, `chooseStreamingConfig` (exact `[fps,fps]` AE range, HFR 120 Hz stride 2, bitrate ceiling 12000), `onOutputBufferAvailable:231`, `stopStream` |
| `android/app/build.gradle.kts` | Gradle + Rust/NDK build, `.so` + `libc++_shared.so` copy, `execOperations` | `rustTargets`, `ndkHome`, `CargoBuildTask`, `copyNativeLibraries`, `preBuild` |
| `android/app/src/main/AndroidManifest.xml` | Permissions, `NativeActivity`, `CameraService` (foreground `camera`) | permissions, MainActivity, CameraService |

**Edges.** Out: `core::{sender, session}`, `jni`, `slint`, `tokio`; JNI to Kotlin `Commands.kt`. In: Kotlin `Native.kt` -> Rust JNI symbols.

**Flow traces.**
1. *Startup*: `onCreate (android/app/src/main/java/app/shuttercast/MainActivity.kt:31)` -> `Native.setCameraInfo(cameraInfo())` (stages cameras in `INITIAL_CAMERAS`) -> `Native.start(...)` -> `android_main (crates/android/src/lib.rs:140)` sets JVM + cached `Commands` class -> `start (crates/android/src/phone.rs:313)` -> `serve_locked:330` (`SenderConfig`, `ApprovalPolicy::Auto`, v2 `Sender::start` binds control :4747) -> `events:396` spawned.
2. *Events -> JNI -> Kotlin*: `events:396` on `SenderEvent::StreamStarted` -> `start_camera (crates/android/src/bridge.rs:102)` uses cached `Global<JClass>` (fixes `FindClass` from Tokio thread, HIL-08) -> `startCamera (android/app/src/main/java/app/shuttercast/Commands.kt:24)` checks CAMERA grant -> `onStartCommand (android/app/src/main/java/app/shuttercast/CameraService.kt:93)` -> `chooseStreamingConfig` -> `createInputSurface()` + capture session (normal or constrained HFR burst).
3. *Encoded frames -> Rust*: `onOutputBufferAvailable (android/app/src/main/java/app/shuttercast/CameraService.kt:231)` -> `BUFFER_FLAG_CODEC_CONFIG` / csd-0 -> `Native.setCodecConfig`; else `Native.pushVideo(direct ByteBuffer, ...)` -> `push_video (crates/android/src/bridge.rs:351)` -> `direct_bytes:403` (zero copy) -> `push_video (crates/android/src/phone.rs:426)` -> `Sender::push_video (crates/core/src/sender.rs:445)` with clock::monotonic_us() capture timestamp.

**Invariants & gotchas.**
- `Context.filesDir`: `identity.pem` + `identity.key` (persistent self-signed cert, pairing code 6 digits), `clients.txt` (approved `client_id`s); `allowBackup=false`.
- **NDK r30+ required** for Slint prebuilt Skia (`__hash_memory`); local NDK 26/29 shim in `lib.rs` + bundled `libc++_shared.so` in `jniLibs/arm64-v8a/` also work. Gradle 8.11.1 + JDK 17.
- **JNI class caching mandatory**: `FindClass` on a Tokio attached thread uses system class loader and fails to resolve `app.shuttercast.Commands`; `Global<JClass>` cached in `JNI_OnLoad` (main thread). Rust tracing forwarded to `logcat -s Shuttercast` via `__android_log_write`.
- `CameraService.stopStream()` releases camera/encoder while keeping FGS alive between streams (Android 14 blocks FGS restart, HIL-09); exact `[fps,fps]` AE range avoids AE `[14,30]` 16.6 fps throttling (HIL-11); 640×360@60 rejected by iQOO HFR HAL.

**Build/run.** `rustup target add aarch64-linux-android`; NDK r30+, JDK 17, Gradle 8.11.1; `cd android && JAVA_HOME=/usr/lib/jvm/java-17-openjdk-amd64 gradle --no-daemon :app:assembleDebug`; `adb install -r app/build/outputs/apk/debug/app-debug.apk`; grant `CAMERA` + `POST_NOTIFICATIONS`.

**Routes.**
| Task | Ordered minimal anchors |
| --- | --- |
| Debug Android JNI / camera stream | `android/app/src/main/java/app/shuttercast/MainActivity.kt:31` -> `crates/android/src/lib.rs:140` -> `crates/android/src/bridge.rs:44,70,102,351,403` -> `crates/android/src/phone.rs:313,212,330,396` -> `android/app/src/main/java/app/shuttercast/Commands.kt:24` -> `android/app/src/main/java/app/shuttercast/CameraService.kt:93,231` |
| Change fps / resolution / encoder | `android/app/src/main/java/app/shuttercast/CameraService.kt` `chooseStreamingConfig`, `frameRateRange`, `onOutputBufferAvailable:231` |
| Change config / persistence | `crates/android/src/phone.rs:313,154,330` -> `crates/android/src/bridge.rs:70,102` -> `android/app/src/main/java/app/shuttercast/MainActivity.kt:31` |

### Card: codec (`crates/codec`)

**Scope.** Desktop-side video decode and conversion: low-delay FFmpeg decoding, Annex-B H.264 access-unit splitting, YUV420P rotation/mirror, sws scaling to packed `YUYV422`/`RGBA` without row padding. Leaf crate (`ffmpeg-next`, `libc`, `thiserror`).

**API anchors.**
| File | Purpose | Key items (`file:line`) |
| --- | --- | --- |
| `src/lib.rs` | Error, re-exports, H.264 access-unit splitter | `Error:10` (`Ffmpeg`,`Unavailable`,`UnsupportedFormat`,`InvalidRotation`), `Result:21`, `h264_access_units:23`, private `first_mb_in_slice:54`, `start_codes:95`, unit tests:114-161 |
| `src/decoder.rs` | Low-delay single-threaded decoder | `Codec:9` (`H264`,`Hevc`,`Vp9`,`Av1`), `Codec::id:17`, `Decoder:27`, `new:33`, `push(&[u8], pts: i64):49`, `flush:70`, `drain:78`, `is_again:92` (`EAGAIN`/`Eof` non-fatal) |
| `src/converter.rs` | sws scaling, color matrix/range, rotation/mirror, packed output | `Scalers:32` (`new:38`, `convert:42`, `scale:72`, `Matrix::for_frame:110`, `apply_matrix:125`, `needs_matrix:146`, `bytes_per_pixel:153`), `Converter:163` (`new:169`, `orient(&Video, rotation: u16, mirror: bool, &mut Scalers):173`, `copy_color:230`, `transform:235`, `transform_plane:260`) |

**Edges.** Out: `ffmpeg-next` (`sws_*` FFI in `converter.rs:125-144`), `libc`. In: `crates/desktop/src/pipeline.rs`.

**Flow trace.** `pipeline::run (crates/desktop/src/pipeline.rs:494)` -> `Decoder::push(&frame.data, i64::from(frame.timestamp_us)) (crates/codec/src/decoder.rs:49)` [owned `Packet`, `send_packet:56`, `EAGAIN` -> `drain:78`, outputs YUV420P `frame::Video`; decode error -> `Message::KeyframeRequest` at `pipeline.rs:196`] -> `orient (crates/codec/src/converter.rs:184)` [quarter turns `rotation*90`, XOR mirror; non-YUV420P scaled to `self.i420` scratch via `scale:72`; block 16-row transpose in `transform:235`/`transform_plane:260`] -> `Scalers::convert (crates/codec/src/converter.rs:42)` [cached `Scaler` by `Key {src,dst,Matrix}`, `Flags::BILINEAR:97`, `apply_matrix:125`, **strips FFmpeg row padding** copying `row*height` with `row = width*bytes_per_pixel(target)` at :50,61-67; allow-list `YUYV422|UYVY422` 2B, `RGB24|BGR24` 3B, `RGBA|BGRA` 4B] -> `Vec<u8> yuyv` to `FrameSink::write` and `Vec<u8> rgba` to `PreviewSlot::set`.

**Invariants & gotchas.** Reassembled `Frame` bytes are Annex-B H.264 with SPS/PPS on keyframe; `timestamp_us: u32` becomes decoder PTS `i64`; outputs have **no row padding** (packed `w*h*2` YUYV / `w*h*4` RGBA). `Decoder::push` returns `Ok(Vec::new())` if `Packet::data_mut()` is `None`. `orient` requires quarter-turn rotations (`Error::InvalidRotation`); scratch frame is reused so calls must stay deterministic. `converter.rs:125-144` uses raw `sws_getCoefficients`/`sws_setColorspaceDetails` FFI.

**Tests.** `crates/codec/tests/decode.rs` (11 tests on `fixtures/pattern.h264`, `pattern_bt709.h264` 320x240x12: access-unit split, frame order/PTS, exact RGBA vs CLI `ffmpeg` reference (skips if `ffmpeg` absent), BT.709 tag, 4 rotations x mirror, small-picture exact transform, scratch determinism, non-quarter-turn rejection, packed format bytes, codec IDs) + `src/lib.rs:114-161` (4 unit tests). Run `cargo test -p shuttercast-codec`.

**Routes.**
| Task | Ordered minimal anchors |
| --- | --- |
| Change decode / error recovery | `crates/desktop/src/pipeline.rs:356-363` -> `crates/codec/src/decoder.rs:33-92` -> `crates/codec/src/lib.rs:23-95` |
| Change rotation / mirror / scaling / pixel format | `crates/codec/src/converter.rs:153,42-67,173-275` -> `crates/desktop/src/pipeline.rs:200-238` -> `crates/codec/tests/decode.rs:130-297` |

### Card: vcam + vcam-dal (`crates/vcam`, `crates/vcam-dal`)

**Scope.** OS virtual camera sinks. `vcam` exposes `devices()`, `open()`, `hint()`, `trait VirtualCamera` with 4 backends: Linux v4l2loopback, macOS POSIX SHM publisher, Windows Media Foundation software camera, unsupported stub. `vcam-dal` is a **separate macOS CoreMediaIO DAL plugin process** reading that SHM (no Cargo dep on `vcam`). Both leaf crates.

**API anchors.**
| File | Purpose | Key items (`file:line`) |
| --- | --- | --- |
| `vcam/src/lib.rs` | Common contract + `cfg` dispatch | `Error:20` (`Io`,`NotFound`,`NotVirtual`,`FormatRejected`,`FrameSize`,`Unsupported`,`Platform`), `PixelFormat::Yuyv:40` (`bytes_per_pixel:45`), `Format:53` (`new:60`, `frame_size:68 = w*h*2`), `Device:74`, `trait VirtualCamera:79` (`format:80`, `write:82 -> Result<bool>`, `close:84`), `devices:87`, `open:91`, `hint:95` |
| `vcam/src/linux.rs` | v4l2loopback, hand-rolled ioctls | `Loopback:132`, `write:143` (`WouldBlock`->`Ok(false)`), `close:165`, `devices:170` (scan `/dev/video0..63`, driver `"v4l2loopback"`), `open:193` (`VIDIOC_S_FMT` YUYV), `hint:228`; `ioc:52`, `VIDIOC_QUERYCAP:56`, `VIDIOC_S_FMT:62`, `request_format:112`, `read_format:128`, `open_device:85`; tests:241-314 |
| `vcam/src/macos.rs` | POSIX SHM publisher `/shuttercast-vcam` | `DEVICE_ID="dal":9`, `SUPPORTED:20` (640x360,1280x720,1920x1080), `Header:26` (48B, `HEADER_SIZE:39`), `Publisher:129` (`unsafe impl Send:139`, `shutdown:142`, `Drop:169`), `write:180`, `close:207`, `devices:212`, `open:222`, `hint:260`, `create_mapping:75`, `slot_stride:45`, `total_len:49`, tests:267-295 |
| `vcam/src/windows.rs` | In-process MF/COM virtual camera | `CAMERA_ID="mf":51`, `MIN_BUILD=22000:53`, `FRAME_RATE=30:55`, `CAMERA_CLSID:57`, `Com<T>:61`, `lock:86`, `with_mf:94`, `Shared:109` (`now:139`, `publish:143`, `take:154`), `Slot:117`, `build_media_type:164`, `build_stream_descriptor:186`, `build_sample:205`, `ClassFactory:229`, `Activate:265`, `Stream:581` (`RequestSample:681`, `SetStreamState:705`), `Source:738` (`Start:847`, `Stop:910`, `Shutdown:934`), `create_source:982`, `create_camera:1028`, `keep_camera:1049`, `worker_main:1117`, `Worker::stop:1150`, `WindowsCamera:1165` (`write:1177`), `build_number:1206`, `supported:1233`, `devices:1237`, `open:1248`, `hint:1307` |
| `vcam/src/unsupported.rs` | Stub | `devices:3`, `open:7`, `hint:11` |
| `vcam-dal/src/shm.rs` | SHM reader (mirrors `vcam/src/macos.rs`) | `NAME:5`, `MAGIC="SCVC":6`, `VERSION=1:7`, `FPS=30:8`, `SLOT_HEADER=8:9`, `MAX_SLOTS=8:10`, `Header:14` (`HEADER_SIZE:27`), `slot_stride:33`, `supported:37`, `Reader:41` (`open:63`, `dims:143`, `is_current:147`, `pending:158`, `read_into:170`, `Drop:211`, `probe:217`) |
| `vcam-dal/src/lib.rs` | CoreMediaIO DAL plugin C ABI | `FPS:30`, `CODEC_YUVS='yuvs':37`, `QUEUE_CAPACITY=30:31`, `ObjKind:115`, `Queue:124`, `Clock:132`, `get_device_property:307`, `get_stream_property:360`, `query_interface:420`, `initialize_with_object_id:467`, `teardown:514`, `object_get_property_data:619`, `device_start_stream:704`, `device_stop_stream:737`, `stream_copy_buffer_queue:767`, `pump_once:829`, `pump_loop:936`, `plugin_ref:972`, `struct Interface:980`, `static INTERFACE:1040`, `CMIOPluginInitialize:1070` |
| `vcam-dal/src/ffi.rs` | Raw C ABI to Apple frameworks | `array_with_one:42`, `#[link(name="CoreMediaIO")]:47` (`CMIOObjectCreate:49`, `CMIOStreamClockCreate:65`, `CMIOStreamClockPostTimingEvent:75`, `CMIOSampleBufferCreateForImageBuffer:84`), CoreMedia:95, CoreFoundation:107 |

**Edges.** `desktop/src/pipeline.rs` -> `vcam` -> Linux `/dev/videoN` or Windows MF COM or macOS SHM -> `vcam-dal` (CoreMediaIO host process) -> camera apps. `scripts/macos-camera.sh:114-161` builds/codesigns/installs `libshuttercast_dal.dylib` as `/Library/CoreMediaIO/Plug-Ins/DAL/Shuttercast.camera`.

**Flow traces.**
1. *Common*: `write (crates/desktop/src/pipeline.rs:112)` [reopens `vcam::open` if `format` changed] -> `VirtualCamera::write(&yuyv)`; backend must enforce `frame.len() == w*h*2` (`Error::FrameSize`) and copy bytes before returning; `Ok(false)` = backpressure (dropped counter).
2. *Linux*: `open (crates/vcam/src/linux.rs:569)` -> `open_device:85` (`O_NONBLOCK|O_CLOEXEC`) -> `query_capability:102` (`VIDIOC_QUERYCAP`, driver `"v4l2loopback"`, `V4L2_CAP_VIDEO_OUTPUT`) -> `request_format:112` + `ioctl(VIDIOC_S_FMT)` YUYV -> verify negotiated w/h/fourcc/sizeimage -> `Loopback::write:143` loops `libc::write:152` (`EINTR` retry, `WouldBlock` -> `Ok(false)`).
3. *Windows*: `open:1248` -> `worker_main:1117` (`CoInitializeEx`, `MFStartup`) -> `keep_camera:1049` (`CoRegisterClassObject`) -> `create_camera:1028` (`MFCreateVirtualCamera`) -> `WindowsCamera::write:1177` -> `Shared::publish:143` (`Arc<[u8]>` copy, 100ns timestamp) -> COM `Stream::RequestSample:681` -> `Shared::take:154` -> `build_sample:205` (`MFVideoFormat_YUY2`, stride `w*2`, 30fps, `SAMPLE_DURATION=333_333`).
4. *macOS*: `open (crates/vcam/src/macos.rs:222)` -> `create_mapping:75` (`shm_open("/shuttercast-vcam", O_CREAT|O_EXCL, 0o600)`, `ftruncate`, `mmap`) -> `Publisher::write:180` [3 slots, seqlock store `index*2+1` (Release) -> `copy_nonoverlapping` -> `index*2+2` -> `header.published.store(index+1, Release)`] -> **process boundary** -> `CMIOPluginInitialize (crates/vcam-dal/src/lib.rs:1070)` -> `initialize_with_object_id:467` / `get_stream_property:360` -> `device_start_stream:704` spawns `pump_loop:936` -> `shm::Reader::open (crates/vcam-dal/src/shm.rs:63)` -> `pending:158` -> `pump_once (crates/vcam-dal/src/lib.rs:829)` [`cv::PixelBuf` `yuvs`, `reader.read_into (shm.rs:170)` seqlock Acquire + row copy honoring `bytes_per_row()`, `CMIOStreamClockPostTimingEvent:871` at 30fps scale 3000, `CMIOSampleBufferCreateForImageBuffer:888`, `SimpleQueue::enqueue:912`, `altered:924`].
5. *SHM contract*: name `/shuttercast-vcam`, magic `"SCVC"` BE, version 1, 48-byte `Header`, `48 + 3*(8 + align8(w*h*2))`, mode `0600`; no frame PTS in SHM (DAL synthesizes 30fps PTS); publisher unlinks only if creator.

**Invariants & gotchas.** Unsafe/FFI heavy: `unsafe impl Send` for raw-pointer holders (`macos.rs:139`, `shm.rs:53`, `windows.rs:69`), raw `libc::ioctl`/`write` with hand-computed ioctl numbers (`linux.rs:52-100`, guarded by tests:247-253), `sws_*` FFI, Apple framework `#[link]` externs. macOS SHM seqlock is asymmetric (writer `2*i+1`/`2*i+2`, reader expects `before == published*2` at `shm.rs:189`); `Header.epoch` unused; `MAX_SLOTS=8` reader vs `SLOTS=3` writer; `macos.rs:237` zero-fills whole SHM on every `open()` (two publishers clobber each other; stale SHM reused on crash via `EEXIST`). `scripts/macos-camera.sh:9` `PLUGIN_TYPE_UUID` must match `CMIOPluginInitialize` check (`lib.rs:1077-1080`); requires macOS >= 12 and restarting camera apps. Windows requires build >= 22000 (Windows 11); COM/MF lifecycle lives on worker thread. `Ok(false)` on Linux `WouldBlock`, Windows slot overwritten, macOS/DAL queue full -> dropped frame, not an error.

**Tests.** Inline: `vcam/src/linux.rs:241-314`, `vcam/src/macos.rs:267-295`, `codec/tests/decode.rs` (see codec card). Linux/macOS/Windows vcam are type-checked across platforms in CI (`.github/workflows/ci.yml:36-47`), but only Linux unit-tested; no loopback device in CI.

**Routes.**
| Task | Ordered minimal anchors |
| --- | --- |
| Change resolution / FPS | `crates/vcam/src/lib.rs:53` -> `crates/vcam/src/macos.rs:20,18,222` -> `crates/vcam-dal/src/shm.rs:37,8,63,170` -> `crates/vcam-dal/src/lib.rs:30,829,245` -> `crates/vcam/src/windows.rs:55,164,1248` -> `crates/vcam/src/linux.rs:112,193` -> `crates/desktop/src/pipeline.rs:212,81` -> `tools/synth/src/main.rs:27,186` |
| Add a pixel format | `crates/vcam/src/lib.rs:40,45,53` -> `crates/codec/src/converter.rs:153,42,99,146` -> `crates/desktop/src/pipeline.rs:212,214,226` -> `crates/vcam/src/linux.rs:112`, `macos.rs:233`, `vcam-dal/src/shm.rs:113`, `vcam-dal/src/lib.rs:37,834`, `vcam/src/windows.rs:168,174` -> `crates/codec/tests/decode.rs:256` |
| Debug vcam Linux | `crates/vcam/src/linux.rs:170,85,102,228` -> `:193,143` -> `crates/desktop/src/pipeline.rs:110,81,214` -> `crates/vcam/src/lib.rs:20` -> `crates/desktop/src/main.rs:95` -> `README.md:65` |
| Debug vcam macOS | `crates/desktop/src/app.rs:102` / `crates/vcam/src/macos.rs:212,64` -> `scripts/macos-camera.sh:114,134,9` -> `crates/vcam/src/macos.rs:222,75,180,142` -> `crates/vcam-dal/src/shm.rs:63,158,170` -> `crates/vcam-dal/src/lib.rs:1070,467,704,936,829,767` -> `crates/vcam-dal/src/ffi.rs:47` |
| Debug vcam Windows | `crates/vcam/src/windows.rs:1206,53,1237,1307` -> `:1248,1117,1049,1028` -> `:1177,143` -> `:681,154,205` -> `:164,982,847,934,1150` |
| Fix FFI / SHM crash | `crates/vcam/src/macos.rs:26,39,45,75,180` -> `crates/vcam-dal/src/shm.rs:14,63,170` -> `crates/vcam-dal/src/lib.rs:980,619,841,514` -> `crates/vcam-dal/src/ffi.rs:47-121` -> platform FFI (`crates/codec/src/converter.rs:125`, `crates/vcam/src/linux.rs:93`, `crates/vcam/src/windows.rs:205`) |

### Card: synth (`tools/synth`, bin `shuttercast-synth`)

**Scope.** Synthetic "phone" sender for E2E tests and benchmarking: generates packed YUV420P test pattern (color bars + bit counter + moving square), encodes H.264 with `libx264` (no B-frames, low-delay), pushes encoded frames into `shuttercast-core::Sender`. Depends on `core`, `ffmpeg-next`, `clap`, `anyhow`, `tokio`.

**API anchors.**
| File | Purpose | Key items (`file:line`) |
| --- | --- | --- |
| `src/main.rs` | CLI, encoder, event loop | `Options:24` (`bind,width,height,fps,bitrate,frames,dump_yuv,identity,seconds,rotation,mirror,log`), `Stream:51`, `new:60` (libx264 YUV420P, GOP=fps, no B-frames, `GLOBAL_HEADER`, `veryfast`/`zerolatency`/`forced-idr`), `config:103` (extradata), `set_bitrate:107`, `encode:111`, `load_identity:143`, `main:160`, `SenderConfig:170`, `Sender::start:196`, event match:204-235 (`StreamStarted:209`, `StreamStopped:219`, `KeyframeRequested:223`, `BitrateChanged:228`), ticker:236 |
| `src/pattern.rs` | YUV420P pattern generator | `BARS:3`, `fill:14`, `rectangle:49`, `write_packed:79`, unit tests:111-136 |

**Edges.** Out: `core::sender::Sender` (`start:269`, `set_codec_config:347`, `push_video:351`), `core::{clock, session}`, `ffmpeg-next`. In: `tools/synth/tests/end_to_end.rs` (spawns the binary).

**Flow trace.** `main (tools/synth/src/main.rs:160)` -> `Sender::start (crates/core/src/sender.rs:338)`; on `SenderEvent::StreamStarted (main.rs:209)` -> `Stream::new (main.rs:60)` + `Sender::set_codec_config (crates/core/src/sender.rs:432)` with `encoder.extradata (main.rs:103)` (SPS/PPS). Each `1/fps` tick (`main.rs:201,236`) -> `Stream::encode:111` -> `pattern::fill (tools/synth/src/pattern.rs:14)` + optional `write_packed:79` -> `frame.set_pts(Some(index)):116`, first frame `picture::Type::I` -> `encoder.send_frame:123` / `receive_packet:127` -> `Sender::push_video (crates/core/src/sender.rs:445)` with `packet.data()`, `clock::monotonic_us()`, `is_key()`, rotation/mirror -> `MediaChannel::push:121` (cap 8). Events: `KeyframeRequested:223` -> `force_key`, `BitrateChanged:228` -> `Stream::set_bitrate:107`.

**Invariants & gotchas.** `timestamp_us` is `u32` wrapping microseconds; keyframes carry `FLAG_KEY|FLAG_CONFIG` with extradata prepended by core. `needs libx264` encoder in system FFmpeg. Decoder failure only logs (`main.rs:240`); encoder creation failure logs and drops stream (`main.rs:216`); `Sender::push_video` returns `Error::NotStreaming` with no client.

**Tests.** `tools/synth/tests/end_to_end.rs` (2 tests): spawns `CARGO_BIN_EXE_shuttercast-synth --bind 127.0.0.1:0 ... --dump-yuv`, parses port from stdout (`Phone::start:17`, `:46-52`), runs sibling `target/.../shuttercast --headless --connect ... --vcam none --sink-file ...` (`desktop_binary:75`, `run_desktop:97`), asserts `frames >= 55`, strictly increasing counter, worst luma PSNR > 30 dB (`check_stream:145`). `the_pipeline_delivers_every_frame_and_remembers_the_phone:176` (two runs: accept-new then trusted); `a_phone_with_other_certificate_is_refused:197`. **Skips** if desktop binary not built; requires `cargo build --workspace` first. Run `cargo test -p shuttercast-synth`.

**Routes.**
| Task | Ordered minimal anchors |
| --- | --- |
| Change encoder / bitrate / keyframes | `tools/synth/src/main.rs:24,60-102,111-141,209-235` -> `crates/core/src/sender.rs:421,434,148` -> `tools/synth/tests/end_to_end.rs:17,145` |
| Change test pattern | `tools/synth/src/pattern.rs:3-97,111-136` -> `tools/synth/src/main.rs:111-127` |

## 3. Master task -> minimal anchors routing table

Use this first (before opening any source file). Card routes above give more detail.

| Task | Start here (ordered anchors) |
| --- | --- |
| **Change the wire protocol / add a control message** | `docs/PROTOCOL.md` -> `crates/core/src/control.rs:15-36` -> `crates/core/src/receiver.rs:351-402,729-779` -> `crates/core/src/sender.rs:561-774` -> `crates/core/tests/session.rs` -> `docs/ARCHITECTURE.md` + `CONTRIBUTING.md` (bump version in same PR) |
| **Change pairing / trust / identity** | `docs/PROTOCOL.md:33-64` -> `crates/core/src/crypto.rs:66-80` -> `crates/core/src/tls.rs:19-151` -> `crates/core/src/receiver.rs:134-205` -> `crates/core/src/sender.rs:561-647` -> `crates/desktop/src/config.rs:155-253` / `crates/android/src/phone.rs:40-87` |
| **Debug video latency / jitter / dropped frames** | `docs/ARCHITECTURE.md:51-59` -> `crates/core/src/receiver.rs:515-622,646-727` -> `crates/core/src/rate.rs:22-40` -> `crates/desktop/src/pipeline.rs:334-246` -> `crates/desktop/src/app.rs:575-626` |
| **Change frame format / resolution / FPS end-to-end** | `crates/codec/src/converter.rs:153,42` -> `crates/desktop/src/pipeline.rs:200-238` -> `crates/vcam/src/lib.rs:40-68` -> `crates/vcam/src/{linux,macos,windows}.rs` -> `crates/vcam-dal/src/shm.rs:37,113` -> `crates/desktop/src/config.rs:12-14` -> `tools/synth/src/main.rs:24,186` / `android/app/src/main/java/app/shuttercast/CameraService.kt:325-360` |
| **Add a desktop UI setting / button** | `crates/desktop/ui/app.slint:110-171` -> `crates/desktop/src/app.rs:110-210,258-292,629-717` -> `crates/desktop/src/config.rs:12-30,50-90,273-288` |
| **Add a phone UI action / camera control** | `crates/android/ui/app.slint:63-78` -> `crates/android/src/phone.rs:173-230,370-382` -> `crates/android/src/bridge.rs:27-176` -> `android/app/src/main/java/app/shuttercast/Commands.kt:10-56` -> `android/app/src/main/java/app/shuttercast/CameraService.kt:446-480` |
| **Debug phone connection / pairing** | `crates/desktop/src/app.rs:308-430,552-557` -> `crates/desktop/src/usb.rs:12-62` -> `crates/android/src/phone.rs:113-126,248-350` -> `crates/core/src/receiver.rs:134-205` -> `crates/core/src/sender.rs:498-647` |
| **Debug virtual camera (Linux / macOS / Windows)** | Routes in Card `vcam` above; common entry `crates/desktop/src/pipeline.rs:112,93` |
| **Fix an FFI / SHM crash** | `crates/vcam/src/macos.rs:26,75,180` -> `crates/vcam-dal/src/shm.rs:14,63,170` -> `crates/vcam-dal/src/lib.rs:980,619,841` -> `crates/vcam-dal/src/ffi.rs:47` (or `crates/vcam/src/linux.rs:93`, `windows.rs:205`, `crates/codec/src/converter.rs:125`) |
| **Run full verification** | `.github/workflows/ci.yml` -> `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo build --workspace`, `cargo test --workspace` (build workspace first so `tools/synth/tests/end_to_end.rs` finds the desktop binary) |

## 4. Maintenance

After editing code, run `python3 scripts/code_index.py --check` (validates every `path:line` anchor in `docs/*.md` and lists changed subsystems), then `python3 scripts/code_index.py` to refresh `docs/SYMBOL_INDEX.md`, and re-map only the changed Cards. See `docs/UNDERSTANDING_ALGORITHM.md` for the full algorithm.
