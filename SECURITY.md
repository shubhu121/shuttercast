# Security policy

## Threat model

The sender runs on the phone and listens on the local network. Anyone on the
same network can reach it, so the protocol assumes an untrusted network:

- The control channel is TLS 1.3 (or 1.2) with a self-signed ECDSA P-256
  certificate. The receiver pins the certificate fingerprint on first use after
  the user confirms a six digit code that both sides derive from the
  certificate DER (`zero_pad(u32_be(SHA-256(cert DER)[0..4]) mod 1_000_000, 6)`).
  **Desktop confirmation of this code is the sole pairing gate**: the sender
  uses `ApprovalPolicy::Auto` and does not run a separate phone-side approval
  step. A pinned device with a changed certificate is refused.
- The receiver's `client_id` is a persistent random identifier carried in
  `pair_request` and stored in paired-device bookkeeping on both sides. It is
  not sent in the clear and is not treated as an independent approval gate;
  authorization comes from TOFU pinning plus the six digit code.
- Media keys come from the TLS session via RFC 5705 with the label
  `EXPORTER-shuttercast-v2` (32 bytes): `key_s2r = exporter[0..16]` seals media
  and `key_r2s = exporter[16..32]` seals probes and echoes. Both peers retain
  both keys. They never travel on the network.
- Every media packet, probe and echo is AES-128-GCM authenticated with a 12-byte
  nonce `session_id(u16 BE) || seq(u32 BE) || domain(u8) || epoch(u8) || 0u32`
  and AAD = exact 13-byte header. **Nonce domains are disjoint**: `0x01` media
  (`seq < 0x8000_0000`, `key_s2r`), `0x02` probe and `0x03` echo
  (`seq = 0x8000_0000 | n`, `key_r2s`). Echoes are never sealed with `key_s2r`,
  avoiding nonce collisions with media.
- Probes and echoes are authenticated: the sender verifies the 14-bit
  `session_id` and opens the packet with `key_r2s` before changing its media
  destination or updating clock/RTT estimates. A forged probe cannot redirect
  media or poison timing.
- Media runs over UDP on Wi-Fi or over the sealed USB bulk forward on port 4748
  (`u16_be` length prefix, not included in the AAD); TLS control stays on port
  4747. There is no cleartext media or unauthenticated probe fallback.
- Version 2 peers **never downgrade to version 1**, whose plaintext probes
  enable a forged-probe redirection attack.
- Nothing is sent to the internet. Shuttercast has no accounts, no telemetry
  and no update pings.

## Known limits

- Audio is reserved and rejected in version 2; full Opus audio and a desktop
  virtual microphone are planned for 0.2.
- The media nonce is derived from a per-session packet counter and 8-bit epoch.
  A session ends before media `seq` reaches `0x7FFF_FFFF`, and before the epoch
  wraps, so no nonce repeats within a session.
- The receiver accepts any self-signed certificate during TLS and enforces the
  fingerprint pin after the handshake; certificate name and validity dates are
  not checked.

## Reporting a vulnerability

Please report security issues privately through GitHub's
[private vulnerability reporting](https://docs.github.com/code-security/security-advisories/guidance-on-reporting-and-writing-information-about-vulnerabilities/privately-reporting-a-security-vulnerability)
on this repository. Do not open a public issue for a vulnerability.

Include the affected version or commit, the platform, and steps to reproduce.
You can expect an acknowledgement within a week.
