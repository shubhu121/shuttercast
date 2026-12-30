# Audio integration plan (0.2)

Status: implemented core/protocol + Android sender + desktop Opus decode/output
(default audio disabled; `--audio on` enables it). Virtual microphone sink and
full DSP effects runtime remain follow-up work. The goal is low-latency
one-way phone microphone audio to the desktop (monitor/WAV/null today,
virtual microphone device later), using Opus with the same authenticated
transport as video.

## Goals & non-goals

- **Goals**: phone mic -> desktop with <100 ms end-to-end latency, Opus 16/24/48
  kHz mono/stereo, mute/unmute and gain control from the desktop, same TLS 1.3 +
  AEAD transport, USB and Wi-Fi support, no extra accounts/cloud.
- **Non-goals**: two-way calls, mixing multiple phones, audio recording UI in
  the first cut, Bluetooth SCO routing beyond Android's normal capture path.

## Protocol (v2 extension, wire-compatible when omitted)

1. `Hello.audio[]` already carries `AudioCapability { codec: Opus, sample_rate,
   channels }`; advertise 48000 Hz mono (and optionally 2 channels later).
2. `StartStream.audio: Option<AudioConfig>` becomes active:
   `{ codec: Opus, sample_rate: 48000, channels: 1, bitrate_kbps: 32 }`.
   Keep `audio_unsupported` only when the phone has no audio capability.
3. Add `Kind::Audio = 1` media frames using the existing 13-byte header and
   dual-key AEAD. Each frame is one Opus packet (20 ms, sequence in `seq`,
   90 kHz `ts16` from monotonic capture time, `FLAG_KEY` on config/headers if
   needed). Reuse the existing fragmenter/reassembler for large frames; Opus
   packets are normally <1200 B so one UDP/USB frame each.
4. Add control messages:
   - `SetAudioMute { muted: bool }`, `SetAudioGain { gain: f32 }`
   - `AudioState { muted, gain }` sender -> receiver
   - `KeyframeRequest` / `Feedback` unchanged; feedback can stay video-only
     initially (audio bitrate is fixed/low) and later add audio loss fields with
     recommended Opus FEC if needed.
5. Start/stop: audio starts/stops with `StartStream`/`StopStream` on the same
   control connection. `StreamReady` remains one session id; receiver must
   accept audio frames interleaved with video frames and route by `Kind`.

## Android sender (`CameraService` + `crates/android`)

1. Request `RECORD_AUDIO` permission in `MainActivity` alongside `CAMERA`;
   surface denial in phone UI. Add `FOREGROUND_SERVICE_MICROPHONE` if required
   for the existing foreground service.
2. Capture with `AudioRecord` (`MediaRecorder.AudioSource.VOICE_COMMUNICATION`
   or `CAMERA`/`UNPROCESSED` when available; 48 kHz mono PCM16, 20 ms = 960
   samples). Dedicated `HandlerThread("shuttercast-audio")`; do not run on the
   camera encoder callback thread.
3. Encode with `MediaCodec` Opus (`audio/opus`) if present on device; fallback to
   AAC is **not** in v2 wire capability. If hardware/software Opus MediaCodec is
   unavailable, bundle a small native `libopus` encoder via NDK/JNI and encode
   PCM in 20 ms frames (preferred for deterministic Android support).
4. Hand packets to Rust through a new JNI `Native.pushAudio(direct ByteBuffer,
   size, timestampUs, flags)`; reuse `push_video`'s direct-buffer pattern.
   In `phone.rs`, call `Sender::push_audio(data, monotonic_us())` and count
   audio frames/bytes in live stats.
5. Start/stop audio in lockstep with video (`StreamStarted`/`StreamStopped`),
   release AudioRecord/MediaCodec on `stopStream`, keep mic muted until a
   stream is active. Respect `SetAudioMute` atomically.
6. Phone UI: add a mic mute Button/Pill and show audio stats (opus kbps/frames)
   in the streaming card. Keep pairing/settings rules unchanged.

## Desktop receiver (`crates/codec`, `crates/desktop`)

1. Enable `ffmpeg` decoder for Opus in `crates/codec` (add decoder API or
   separate `AudioDecoder` using `ffmpeg::codec::decoder::Audio`); parse Opus
   extradata / `OpusHead` if negotiated, 48 kHz mono float/s16 output.
2. In `crates/core/src/receiver.rs`, route `Kind::Audio` frames to a bounded
   audio queue (e.g. 4–8 frames = 80–160 ms) separate from video frames to
   avoid head-of-line blocking video if the audio sink stalls.
3. Output path in `crates/desktop`:
   - **Virtual microphone**: Linux PipeWire/Pulse `pw-loopback`/`pactl load-module
     module-pipe-source` or ALSA `snd-aloop`; Windows WASAPI/Media Foundation
     virtual audio device; macOS CoreAudio/BGM/HAL plug-in. First release can
     pair with an external virtual mic device configured as the sink (similar
     to vcam choice) and document it.
   - **Monitoring**: optional cpal output with mute/gain; default off.
4. Decode on a dedicated audio thread, prebuffer 2–3 Opus frames (40–60 ms),
   resample only if the OS device is not 48 kHz; use 48 kHz throughout to avoid
   resampling.
5. Config/CLI/UI: `--audio on|off`, `--audio-bitrate 32`, settings mini window
   toggles "Microphone" and gain/mute; stats show audio kbps and jitter/loss.
6. Security: audio frames inherit the same paired/rotating-code TLS session;
   never advertise mic state or data over mDNS; phone shows active mic icon
   and allows instant mute.

## Tests & milestones

1. **Protocol**: core round-trip test with `Kind::Audio` packet tamper/reorder,
   `StartStream.audio` accepted/rejected paths, queue overflow drops oldest.
2. **Android**: synthetic AudioRecord/Opus unit test, permission-denied error,
   start/stop with stream generation, phone HIL with mic mute/gain.
3. **Desktop**: FFmpeg Opus decode fixture, audio sink file/null test, latency
   measurement (<100 ms target) and CPU budget (<5% one core at 32 kbps).
4. **CI**: cross-platform `cargo check`, no heavy codec new dependency in
   default build unless feature-gated; update protocol docs and settings UI.
