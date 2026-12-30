# Shuttercast protocol, version 2

This document specifies the version 2 wire protocol between the **sender** (the
Android app or `shuttercast-synth`, acting as the TLS server) and the **receiver**
(the desktop app, acting as the TLS client). Version 2 is a breaking change from
version 1: the media header, key derivation, nonce layout, probe authentication
and USB media transport all change. The frozen wire constants are recorded in
`docs/V2_PLAN.md`.

| Concern | Choice |
| --- | --- |
| Discovery | mDNS / DNS-SD, service `_shuttercast._udp.local.`, TXT `v="2"` |
| Control | TCP with TLS 1.3 (TLS 1.2 permitted), port 4747 |
| Media, Wi-Fi (LAN) | UDP, one AEAD-sealed packet per datagram |
| Media, USB | USB bulk service on port 4748 over a second cached `adb forward`, `u16_be` length-prefixed AEAD-sealed packets |
| Control encoding | CBOR, `u32_be` length-prefixed TLS records |
| Media encryption | AES-128-GCM, dual keys exported from TLS (`EXPORTER-shuttercast-v2`), AAD = exact 13-byte header |
| Version negotiation | `hello.protocol` / `pair_request.protocol` = `2`; **no v1 downgrade** |

`PROTOCOL_VERSION` / `packet::VERSION` is `2`, `HEADER_LEN` is `13`, and the
maximum wire packet is **1229 bytes** (`13 + 1200 + 16`). `MAX_UDP_PAYLOAD` and
`MAX_USB_PAYLOAD` are both **1200 bytes**; the receiver uses a 2048-byte pinned
RX slot for either transport. `StreamReady.encrypted` is always `true`.

## 1. Discovery

The sender registers a DNS-SD service of type `_shuttercast._udp.local.` on its
control port. TXT properties:

| Key | Meaning |
| --- | --- |
| `v` | Protocol version, `"2"` |
| `id` | Device id, lowercase hex; the phone uses the SHA-256 fingerprint of its certificate |
| `name` | Human readable device name |
| `ip` | Advertised LAN IPv4/IPv6 address (refreshable when the phone's network changes) |
| `caps` | Comma separated video codecs, e.g. `h264,hevc,av1` |

The pairing code is **never** advertised in mDNS (or any unauthenticated
channel); desktop auto-scan can also be disabled in settings so the app does
not browse mDNS at all.

The receiver browses for the service type and ignores advertisements whose `v`
is not `"2"`. It may also connect directly to an address (`--connect`), which is
how USB works: the receiver asks `adb` to forward a local port to port 4747 on
the phone for TLS control, and caches a second `adb forward` to port 4748 for
sealed media. Both forwards reuse one local port per device serial and are
removed on teardown.

## 2. Security and pairing

The sender owns a persistent self-signed ECDSA P-256 certificate. Its
**fingerprint** is the SHA-256 digest of the DER encoding and is advertised as
`id` for TOFU pinning.

The pairing code is a six-digit value derived from the phone's **private TLS
key** (never from the public certificate/fingerprint) and the current 5-minute
time slot:

```
slot = floor(now_unix_seconds / 300)
pairing_code = zero_pad(u32_be(SHA-256(key_pem || u64_be(slot))[0..4]) mod 1000000, 6)
```

The sender shows the current code in its UI; it rotates every 5 minutes. The
receiver prompts the user to enter the code shown on the phone and sends it in
`pair_request.code`. The sender validates the current slot (and the previous
slot across a rollover boundary) before approving a new client; a wrong or
missing code is rejected with `pair_result.approved = false` and reason
`invalid or expired pairing code`. Already-approved `client_id` pairs do not
need the code. The phone-side approval policy is `ApprovalPolicy::Auto` once the
rotating code matches. The sender limits simultaneous connections via the
phone's Max connections setting.

TOFU: the receiver computes the certificate fingerprint and pins it for the
device id when first paired. If pinned, the fingerprint must match; if not,
entering the rotating code is the pairing gate. `client_id` (persistent random
32-character hex identifier) remains in `pair_request` for approved-device
bookkeeping on both sides.

Discovery is optional: the desktop has an Auto-scan setting (default off), and
the phone can disable LAN mDNS advertisement (connect by IP/port instead).

Media keys are derived from the TLS session with the RFC 5705 exporter:

```
exporter = TLS.export_keying_material("EXPORTER-shuttercast-v2", no context, 32)
key_s2r  = exporter[0..16]    // media, sender -> receiver
key_r2s  = exporter[16..32]   // probe and echo; both peers retain both keys
```

All media packets, probes and echoes are AEAD-sealed with AES-128-GCM. There is
no cleartext media mode and no cleartext probe fallback (section 4).

## 3. Control channel

Every record on the TLS connection is

```
u32_be  length      (bytes that follow, including the type byte, at most 2 MiB)
u8      type        0x01 control message
bytes   body        CBOR message
```

Record type `0x01` carries control messages. Record type `0x02` (v1 TCP media
inside TLS) is **not used** in v2: USB media is sealed with the media key and
framed on the separate bulk forward (section 4.4). `media_port` in
`start_stream` is the receiver's UDP media port for `udp`; in `stream_ready` it
is the sender's UDP media port for `udp`, or `4748` (the forwarded bulk service
port) for `usb`.

Messages are a CBOR map with a single key naming the message (serde externally
tagged enum, snake case). Unknown fields inside a message are ignored.

`cameras[].targets[]` is the **device-feasible video target list** enumerated by
the phone from Camera2 (`StreamConfigurationMap`, AE FPS ranges, high-speed
sizes/fixed HFR rates) filtered by the hardware H.264 encoder:
`{ width, height, fps, sensor_fps, max_bitrate_kbps }`. Normal targets have
`sensor_fps == fps` (15/24/30 on this device); fixed HFR targets expose the
sensor rate (e.g. `120`/`240`), and a divisible HFR sensor rate also offers a
lower display/playout `fps` (e.g. `sensor_fps: 120, fps: 60`). The desktop only
populates its UI from this list — it has no hardcoded resolution or frame-rate
table. `start_stream.video` carries `codec, width, height, fps, bitrate_kbps,
gop_seconds, low_latency, quality` where `quality` is one of `ultrafast`,
`superfast`, `fast`, `medium`, `slow`, `graphic` (default `fast`).

### Sender to receiver

| Message | Fields |
| --- | --- |
| `hello` | `protocol`, `device_id`, `device_name`, `model`, `os`, `app`, `cameras[]` (each with `id`, `label`, `facing`, `rotation`, `targets[]`), `video[]`, `audio[]` |
| `pair_result` | `approved`, `reason` |
| `stream_ready` | `session_id` (14-bit), `media_port`, `encrypted` (always `true`) |
| `stream_stopped` | `reason` |
| `pong` | `t1`, `t2`, `t3` (microseconds) |
| `camera_state` | `camera_id`, `rotation`, `mirror`, `torch`, `zoom` |
| `stats` | `fps`, `bitrate_kbps`, `dropped_frames`, optional `capture_us` |
| `error` | `code`, `message` |
| `goodbye` | none |

### Receiver to sender

| Message | Fields |
| --- | --- |
| `pair_request` | `client_id`, `client_name`, `protocol`, optional `code` (six-digit rotating pairing code) |
| `start_stream` | `video`, `audio`, `transport`, `media_port` |
| `stop_stream` | none |
| `keyframe_request` | none |
| `feedback` | `rtt_us`, `loss_permille`, `jitter_us`, `decode_us`, `received_kbps` |
| `ping` | `t1` |
| `set_camera` | `camera_id` |
| `set_torch` | `on` |
| `set_zoom` | `factor` |
| `set_mirror` | `on` |
| `set_rotation` | `quarter_turns` |
| `goodbye` | none |

`video` is `{ codec, width, height, fps, bitrate_kbps, gop_seconds, low_latency }`
with `codec` one of `h264`, `hevc`, `vp9`, `av1`. `transport` is `udp` or `usb`.
`audio` is `{ codec, sample_rate, channels, bitrate_kbps }` with `codec` `opus`,
or absent for video only; **`audio` must be absent in v2**. Both `Kind::Audio`
and `AudioCodec` are reserved in the v2 vocabulary; a v2 receiver rejects a
`start_stream` with audio (and drops/rejects any `Kind::Audio` packet) with an
`error`. Opus audio and a desktop virtual microphone are deferred to 0.2; see
[`docs/AUDIO_PLAN.md`](AUDIO_PLAN.md) for the integration plan.

### Handshake

1. The receiver opens the TLS connection on port 4747 and reads `hello`.
2. The receiver checks `hello.protocol == 2`, then the certificate fingerprint
   (section 2). On mismatch it sends `error` (`unsupported_version`) and closes.
3. The receiver sends `pair_request` (with `protocol = 2`) and reads
   `pair_result`.
4. For `usb`, the receiver establishes/caches the second `adb forward` to port
   4748. The receiver sends `start_stream` with `transport` `udp` or `usb` and
   reads `stream_ready` or `error`.
5. Media flows on UDP (`:4747` sender media socket) or on the sealed USB bulk
   forward (`:4748`). Either side may send control messages at any time.
6. Either side sends `goodbye` before closing. All exit paths end the session
   and release the media channel and USB forward state.

## 4. Media packets

Every media packet starts with a **13-byte big-endian header**:

| Offset | Size | Field | Meaning |
| --- | --- | --- | --- |
| `0` | 1 | magic / version | `0x52`: magic nibble `5` (high), version nibble `2` (low) |
| `1..3` | 2 | `kind(2) << 14 \| session_id(14)` | `kind`: 1 video, 2 audio (reserved/rejected), 3 probe; `session_id`: 14-bit value `0..=0x3FFF` chosen by the sender in `stream_ready`. Packets with another session id are discarded. |
| `3..7` | 4 | `seq: u32` | Media domain `[0, 0x7FFF_FFFF)`, monotonically increasing; probe and echo packets use `0x8000_0000 | n` where `n` is a 31-bit probe counter. |
| `7..9` | 2 | `frame_id: u16` | Serial 15-bit frame counter, wrapping modulo `2^15`; identifies fragments of one frame. |
| `9` | 1 | `frag_index: u8` | 0-based fragment index within the frame; there is **no `frag_count`**; at most 256 fragments per frame. |
| `10..12` | 2 | `ts16: u16` | 90 kHz capture timestamp (low 16 bits). Used only for RFC 3550 inter-arrival jitter and wrap-extended presentation timestamps, **not** for one-way latency. |
| `12` | 1 | `flags: u8` | Bit flags below. |

Flags (same bit positions as v1, with `FLAG_END` renamed `FLAG_MARKER`):

| Bit | Name | Meaning |
| --- | --- | --- |
| `1 << 0` | `FLAG_KEY` | Keyframe |
| `1 << 1` | `FLAG_MARKER` | Last fragment of the frame (replaces v1 `FLAG_END`) |
| `1 << 2` | `FLAG_CONFIG` | Codec configuration (SPS/PPS) precedes frame data in this fragment |
| `bits 3..4` | rotation | Quarter turns (0..3) |
| `1 << 5` | `FLAG_MIRROR` | Horizontal mirror |
| `1 << 6` | `FLAG_DISCONT` | Decoder discontinuity: receiver calls `Decoder::reset()` (`avcodec_flush_buffers`, non-terminal) before pushing this frame |
| `1 << 7` | `FLAG_ECHO` | Probe reply |

Frames are split into fragments of at most **1200 plaintext payload bytes** on
both UDP and USB. All fragments of a keyframe carry `FLAG_KEY`, and
`FLAG_CONFIG` is set on all keyframe fragments with the codec configuration
bytes placed in fragment 0, so any keyframe is self contained.
`FLAG_DISCONT` is produced by the sender by OR-ing a pending discontinuity into
the next keyframe; the pending flag is set on `KeyframeRequested` and on media
send failure.

### 4.1 AEAD

The sealed payload is `AES-128-GCM(key, nonce, aad = exact 13-byte header,
plaintext) || 16-byte tag`, so the maximum wire packet is
`13 + 1200 + 16 = 1229` bytes.

```
nonce (12 bytes) =
    session_id (u16 BE, 14-bit id zero-extended)   // 2 bytes
 || seq        (u32 BE, from header bytes 3..7)    // 4 bytes
 || domain     (u8)                                // 0x01 media, 0x02 probe, 0x03 echo
 || epoch      (u8)                                // session/key epoch, 0 for first session
 || 0x00000000 (u32)                               // 4 bytes
```

- Media (`kind = 1`, `seq < 0x8000_0000`, `domain = 0x01`) is sealed with
  `key_s2r`.
- Probes (receiver -> sender, `kind = 3`, `seq >= 0x8000_0000`, `domain = 0x02`)
  and echoes (sender -> receiver, `FLAG_ECHO`, `domain = 0x03`) are sealed with
  `key_r2s`. **Echoes are never sealed with `key_s2r`**, which would collide
  with media nonces. Both peers retain both keys.
- The AAD is the exact 13-byte header (for USB framing, the `u16_be` length
  prefix is **not** included in the AAD).
- A session ends before media `seq` reaches `0x7FFF_FFFF`, on both UDP and USB,
  so no nonce repeats within a session. Packets failing authentication are
  dropped without changing session state.

### 4.2 Reassembly

The receiver buffers fragments by `frame_id` (15-bit serial wrap). A frame is
emitted only when:

1. its fragments form a contiguous prefix `0..=end_index`, and
2. the fragment at `end_index` has `FLAG_MARKER` set.

A frame that stays incomplete for **30 ms** is dropped on UDP (the frozen LAN
budget; the timeout is polled on both UDP and USB paths). On USB the reassembly
budget is transport-adaptive as specified in section 4.4. After any loss, gap,
missing marker or timeout the receiver sets `waiting_for_key` and discards
non-key frames until the next keyframe, sending `keyframe_request` rate-limited
to one request per 500 ms. Ordinary late fragments that still arrive inside the
active timeout never expire or trigger `keyframe_request`; `FLAG_DISCONT` is
only armed by genuine sender drops or an explicit recovery request, not by USB
bulk pacing. The decoded frame queue holds at most 4 frames; when full the
depacketizer resets and requests a keyframe so latency does not grow and the
decoder never sees a broken reference chain.

### 4.3 Authenticated probes and timing

With UDP media the receiver sends a probe packet to the sender's media address
once per second: `kind = 3`, `seq = 0x8000_0000 | n`, payload = the receiver's
8-byte monotonic clock in microseconds. The sender authenticates the packet
(session id check plus `key_r2s` AEAD open, `domain = 0x02`) and replies with a
packet carrying `FLAG_ECHO`, the same 8 bytes and its own 8-byte clock, sealed
with `key_r2s` (`domain = 0x03`). Only after successful authentication may the
sender switch its media destination to the probe's source address; a forged
probe cannot redirect media or poison clock/RTT estimates.

Probes keep NAT and firewall mappings alive and provide round trip time and
clock offset. End-to-end latency is measured from the authenticated probe echo
(or the optional `capture_us` field in `SenderStats`), not from `ts16`; `ts16`
feeds RFC 3550 jitter and wrap-extended PTS.

### 4.4 USB bulk transport

In v2, `Transport::Usb` replaces v1's cleartext TCP-in-TLS media path. The
receiver sets up two cached `adb forward`s for the device serial:

| Forward | Phone service | Purpose |
| --- | --- | --- |
| first | `tcp:4747` | TLS control channel (CBOR records) |
| second | `tcp:4748` | USB bulk media stream, AEAD-sealed v2 packets |

Each sealed packet on the `:4748` byte stream is prefixed with:

```
u16_be  length     // bytes of the following sealed packet, at most 1229
bytes   packet     // 13-byte header || ciphertext || 16-byte tag
```

`MAX_USB_PAYLOAD` is 1200 (uniform with UDP) and there is no `frag_count` and
no TLS record wrapper on this stream. The receiver reads into a pinned 2048-byte
RX slab and runs the same header validation, AEAD open and marker-based
reassembly as UDP. USB has no zero-copy DMA ring: `adb forward` is a TCP byte
stream over USB.

Because a forced 720p IDR of 80–105 KB spans ~70–90 fragments and `adb forward`
serialises bulk transfers, the UDP 30 ms reassembly budget expires USB keyframes
before their marker arrives. For `Transport::Usb`, the receiver starts with a
**200 ms** budget and adapts it as
`clamp(max(8 * smoothed_rtt, 1.5 * slowest recent frame assembly), 150 ms, 400 ms)`,
shared by the 10 ms poll task and the bulk read loop. `Transport::Udp` always
uses the fixed **30 ms** budget. The sender gathers up to **96** sealed,
length-prefixed USB packets into a single `write_vectored` call so one frame
becomes one or two bulk writes instead of one syscall per fragment.

## 5. Feedback and rate control

Every 500 ms the receiver sends `feedback` with the round trip time, the packet
loss of the last interval in permille, the inter-arrival jitter (`ts16`, RFC
3550) and the time its decoder spent on the last frame.

The sender adjusts its encoder bitrate between a profile-dependent floor and
the bitrate requested in `start_stream`: it multiplies the target by 0.85 when
loss exceeds 20 permille (2 %) or sustained jitter/RTT congestion is present,
and by 1.05 on any clean interval (`loss < 5 permille`). It intentionally does
not require `received_kbps >= 90 %` of the target for growth: VBR encoders
legitimately under-deliver on idle scenes, and requiring that blocked recovery.
The `graphic` profile sets floor == ceiling (no down-adaptation). Loss triggers only the
receiver's `keyframe_request` (rate-limited to 1/500 ms); the sender does not
emit a duplicate keyframe request on feedback. `dropped_frames` counts media
actually dropped by the sender on both UDP and USB.

Either side sends `goodbye` on clean shutdown; media tasks end their session on
all exit paths (including write failure, sequence ceiling and task panic).

## 6. Versioning and negotiation

`hello.protocol` and `pair_request.protocol` carry `2`, and the mDNS TXT key
`v` carries `"2"`. A peer whose `PROTOCOL_VERSION` differs answers with `error`
(`unsupported_version`) and closes the connection. **Version 2 peers never
downgrade to version 1**, even if a peer advertises `v=1`: v1 probes and echoes
are unauthenticated, so a downgrade would re-enable forged-probe media
redirection and clock poisoning. Audio negotiation is likewise strict: v2 does
not accept `start_stream.audio`. Future compatible versions may add message
fields and TXT keys; peers ignore fields they do not know.
