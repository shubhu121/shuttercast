use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{SHA256, digest};

use crate::error::{Error, Result};
use crate::packet::HEADER_LEN;

pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-shuttercast-v2";
pub const TAG_LEN: usize = 16;

/// AEAD domain separation: sender-to-receiver media.
pub const DOMAIN_MEDIA: u8 = 0x01;
/// AEAD domain separation: authenticated receiver-to-sender probes.
pub const DOMAIN_PROBE: u8 = 0x02;
/// AEAD domain separation: authenticated sender-to-receiver probe echoes.
pub const DOMAIN_ECHO: u8 = 0x03;

#[derive(Clone)]
pub struct MediaKey {
    key: LessSafeKey,
}

impl MediaKey {
    pub fn new(bytes: &[u8; 16]) -> Self {
        let unbound =
            UnboundKey::new(&AES_128_GCM, bytes).expect("AES-128-GCM accepts a 16 byte key");
        Self {
            key: LessSafeKey::new(unbound),
        }
    }

    pub fn seal(
        &self,
        header: &[u8; HEADER_LEN],
        payload: &mut Vec<u8>,
        domain: u8,
        epoch: u8,
    ) -> Result<()> {
        self.key
            .seal_in_place_append_tag(
                nonce(header, domain, epoch),
                Aad::from(&header[..]),
                payload,
            )
            .map_err(|_| Error::Tls("cannot seal a media packet".into()))
    }

    pub fn open(
        &self,
        header: &[u8; HEADER_LEN],
        payload: &mut Vec<u8>,
        domain: u8,
        epoch: u8,
    ) -> Result<()> {
        let len = self.open_in_place_slice(header, payload.as_mut_slice(), domain, epoch)?;
        payload.truncate(len);
        Ok(())
    }

    /// Authenticate and decrypt `payload` in place, returning the plaintext
    /// length. Lets receive paths decrypt directly in their network buffer
    /// without copying ciphertext into a scratch `Vec`.
    pub fn open_in_place_slice(
        &self,
        header: &[u8; HEADER_LEN],
        payload: &mut [u8],
        domain: u8,
        epoch: u8,
    ) -> Result<usize> {
        let plain = self
            .key
            .open_in_place(
                nonce(header, domain, epoch),
                Aad::from(&header[..]),
                payload,
            )
            .map_err(|_| Error::Protocol("media packet failed authentication".into()))?;
        Ok(plain.len())
    }
}

/// `session_id: u16 BE || seq: u32 BE || domain || epoch || 0u32`.
///
/// The 14-bit `session_id` is taken from the top two bytes of the v2 header
/// (masking off the 2-bit `kind` field), `seq` from bytes 3..7.
pub fn nonce(header: &[u8; HEADER_LEN], domain: u8, epoch: u8) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[0] = header[1] & 0x3F;
    bytes[1] = header[2];
    bytes[2..6].copy_from_slice(&header[3..7]);
    bytes[6] = domain;
    bytes[7] = epoch;
    Nonce::assume_unique_for_key(bytes)
}

/// Returns `(key_s2r, key_r2s)`. Both peers retain both keys: `key_s2r` seals
/// media, `key_r2s` seals probes and echoes (never `key_s2r` for echoes).
pub fn derive_keys(secret: &[u8]) -> Result<(MediaKey, MediaKey)> {
    if secret.len() < 32 {
        return Err(Error::Tls("exported keying material is too short".into()));
    }
    let mut sender_to_receiver = [0u8; 16];
    let mut receiver_to_sender = [0u8; 16];
    sender_to_receiver.copy_from_slice(&secret[..16]);
    receiver_to_sender.copy_from_slice(&secret[16..32]);
    Ok((
        MediaKey::new(&sender_to_receiver),
        MediaKey::new(&receiver_to_sender),
    ))
}

pub fn fingerprint(certificate_der: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(digest(&SHA256, certificate_der).as_ref());
    out
}

pub const DEFAULT_PAIRING_CODE_ROTATION_SECS: u64 = 300;

/// Legacy deterministic code used only when code rotation is disabled.
pub fn pairing_code(fingerprint: &[u8; 32]) -> String {
    let value = u32::from_be_bytes([
        fingerprint[0],
        fingerprint[1],
        fingerprint[2],
        fingerprint[3],
    ]) % 1_000_000;
    format!("{value:06}")
}

fn rotating_code_for_slot(secret: &[u8], slot: u64) -> String {
    let slot_bytes = slot.to_be_bytes();
    let mut input = Vec::with_capacity(secret.len() + slot_bytes.len());
    input.extend_from_slice(secret);
    input.extend_from_slice(&slot_bytes);
    let digest = digest(&SHA256, &input);
    let value = u32::from_be_bytes([
        digest.as_ref()[0],
        digest.as_ref()[1],
        digest.as_ref()[2],
        digest.as_ref()[3],
    ]) % 1_000_000;
    format!("{value:06}")
}

pub fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Rotating six-digit code derived from a private secret (the phone's TLS
/// private key), never from the public certificate fingerprint. The code
/// changes every `rotation_secs` seconds.
pub fn rotating_code_at(secret: &[u8], rotation_secs: u64, unix_secs: u64) -> String {
    let rotation = rotation_secs.max(1);
    rotating_code_for_slot(secret, unix_secs / rotation)
}

pub fn current_pairing_code(secret: &[u8], rotation_secs: u64) -> String {
    rotating_code_at(secret, rotation_secs, now_unix_secs())
}

/// Accepts the current code and the previous slot's code, giving clients a
/// short grace period across a 5-minute rollover.
pub fn verify_pairing_code(secret: &[u8], code: &str, rotation_secs: u64, unix_secs: u64) -> bool {
    let rotation = rotation_secs.max(1);
    let slot = unix_secs / rotation;
    let candidate = code.trim();
    candidate == rotating_code_for_slot(secret, slot)
        || slot > 0 && candidate == rotating_code_for_slot(secret, slot - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{FLAG_KEY, Header, Kind};

    fn header(kind: Kind, session_id: u32, seq: u32) -> [u8; HEADER_LEN] {
        Header {
            kind,
            session_id,
            seq,
            frame_id: 1,
            ts16: 0,
            flags: FLAG_KEY,
            frag_index: 0,
        }
        .encode()
    }

    #[test]
    fn exporter_label_is_v2() {
        assert_eq!(EXPORTER_LABEL, b"EXPORTER-shuttercast-v2");
        assert_eq!((DOMAIN_MEDIA, DOMAIN_PROBE, DOMAIN_ECHO), (1, 2, 3));
    }

    #[test]
    fn nonce_layout_is_session_seq_domain_epoch_zero() {
        let raw = header(Kind::Video, 0x1234, 0x89AB_CDEF);
        let bytes = nonce(&raw, DOMAIN_ECHO, 7).as_ref().to_vec();
        assert_eq!(
            bytes,
            vec![0x12, 0x34, 0x89, 0xAB, 0xCD, 0xEF, 0x03, 0x07, 0, 0, 0, 0]
        );
        let probe = header(Kind::Probe, 0x1234, 0x8000_0001);
        let probe_bytes = nonce(&probe, DOMAIN_PROBE, 0).as_ref().to_vec();
        assert_eq!(
            probe_bytes,
            vec![0x12, 0x34, 0x80, 0x00, 0x00, 0x01, 0x02, 0, 0, 0, 0, 0]
        );
        assert_ne!(bytes, probe_bytes);
    }

    #[test]
    fn sealed_packets_open_with_the_same_key() {
        let (sender, _) = derive_keys(&[7u8; 32]).unwrap();
        let (receiver, _) = derive_keys(&[7u8; 32]).unwrap();
        let raw = header(Kind::Video, 5, 11);
        let mut payload = b"a picture".to_vec();
        sender.seal(&raw, &mut payload, DOMAIN_MEDIA, 0).unwrap();
        assert_eq!(payload.len(), 9 + TAG_LEN);
        receiver.open(&raw, &mut payload, DOMAIN_MEDIA, 0).unwrap();
        assert_eq!(payload, b"a picture");
    }

    #[test]
    fn open_in_place_slice_matches_vec_open_and_detects_tampering() {
        let (sender, _) = derive_keys(&[23u8; 32]).unwrap();
        let (receiver, _) = derive_keys(&[23u8; 32]).unwrap();
        let raw = header(Kind::Video, 5, 11);
        // Seal into a standalone ciphertext slice and place it into a larger
        // buffer to exercise decrypting an arbitrary sub-slice in place.
        let mut ciphertext = b"a picture".to_vec();
        sender.seal(&raw, &mut ciphertext, DOMAIN_MEDIA, 0).unwrap();
        let mut wire = vec![0u8; HEADER_LEN + ciphertext.len() + 5];
        wire[..HEADER_LEN].copy_from_slice(&raw);
        wire[HEADER_LEN..HEADER_LEN + ciphertext.len()].copy_from_slice(&ciphertext);

        let plain_len = receiver
            .open_in_place_slice(
                &raw,
                &mut wire[HEADER_LEN..HEADER_LEN + ciphertext.len()],
                DOMAIN_MEDIA,
                0,
            )
            .unwrap();
        assert_eq!(plain_len, 9);
        assert_eq!(&wire[HEADER_LEN..HEADER_LEN + plain_len], b"a picture");
        // Bytes past the ciphertext/tag in the receive buffer are untouched.
        assert_eq!(&wire[HEADER_LEN + ciphertext.len()..], &[0u8; 5]);

        // Short ciphertext and tampering must be rejected without exposing data.
        assert!(
            receiver
                .open_in_place_slice(&raw, &mut wire[HEADER_LEN..HEADER_LEN + 3], DOMAIN_MEDIA, 0)
                .is_err()
        );
        let mut tampered = ciphertext.clone();
        tampered[0] ^= 1;
        assert!(
            receiver
                .open_in_place_slice(&raw, &mut tampered, DOMAIN_MEDIA, 0)
                .is_err()
        );
        let mut wrong_domain = ciphertext;
        assert!(
            receiver
                .open_in_place_slice(&raw, &mut wrong_domain, DOMAIN_ECHO, 0)
                .is_err()
        );
    }

    #[test]
    fn dual_keys_are_distinct_and_isolated_by_direction() {
        let mut secret = [0u8; 32];
        for (index, byte) in secret.iter_mut().enumerate() {
            *byte = index as u8;
        }
        let (key_s2r, key_r2s) = derive_keys(&secret).unwrap();
        let (other_s2r, _) = derive_keys(&secret).unwrap();
        let (_, other_r2s) = derive_keys(&secret).unwrap();
        assert!(derive_keys(&[0u8; 31]).is_err());

        let raw = header(Kind::Video, 9, 1);
        let mut s2r = b"media".to_vec();
        key_s2r.seal(&raw, &mut s2r, DOMAIN_MEDIA, 0).unwrap();
        other_s2r.open(&raw, &mut s2r, DOMAIN_MEDIA, 0).unwrap();
        let mut wrong = b"media".to_vec();
        key_s2r.seal(&raw, &mut wrong, DOMAIN_MEDIA, 0).unwrap();
        assert!(key_r2s.open(&raw, &mut wrong, DOMAIN_MEDIA, 0).is_err());

        let mut r2s = b"probe".to_vec();
        key_r2s.seal(&raw, &mut r2s, DOMAIN_PROBE, 0).unwrap();
        other_r2s.open(&raw, &mut r2s, DOMAIN_PROBE, 0).unwrap();
        assert!(key_s2r.open(&raw, &mut r2s, DOMAIN_PROBE, 0).is_err());
    }

    #[test]
    fn domain_and_epoch_disjointness_blocks_cross_protocol_replay() {
        let (key_s2r, key_r2s) = derive_keys(&[11u8; 32]).unwrap();
        let raw = header(Kind::Probe, 0x1234, 0x8000_0005);
        let pairs: [(u8, u8); 6] = [
            (DOMAIN_MEDIA, 0),
            (DOMAIN_PROBE, 0),
            (DOMAIN_ECHO, 0),
            (DOMAIN_MEDIA, 1),
            (DOMAIN_PROBE, 1),
            (DOMAIN_ECHO, 1),
        ];
        let mut nonces = Vec::new();
        for (domain, epoch) in pairs {
            let seal_key = if domain == DOMAIN_PROBE {
                &key_r2s
            } else {
                &key_s2r
            };
            let mut sealed = b"authenticated".to_vec();
            seal_key.seal(&raw, &mut sealed, domain, epoch).unwrap();
            nonces.push(nonce(&raw, domain, epoch).as_ref().to_vec());
            for (other_domain, other_epoch) in pairs {
                if (domain, epoch) == (other_domain, other_epoch) {
                    seal_key
                        .open(&raw, &mut sealed, other_domain, other_epoch)
                        .unwrap();
                    assert_eq!(sealed, b"authenticated");
                } else {
                    let mut tampered = sealed.clone();
                    assert!(
                        seal_key
                            .open(&raw, &mut tampered, other_domain, other_epoch)
                            .is_err(),
                        "domain/epoch ({domain},{epoch}) opened as ({other_domain},{other_epoch})"
                    );
                }
            }
        }
        for (i, a) in nonces.iter().enumerate() {
            for b in &nonces[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[test]
    fn echo_is_never_under_key_s2r() {
        let mut secret = [0u8; 32];
        for (index, byte) in secret.iter_mut().enumerate() {
            *byte = 19 + index as u8;
        }
        let (key_s2r, key_r2s) = derive_keys(&secret).unwrap();
        let echo = header(Kind::Probe, 5, 0x8000_0001);
        let mut payload = b"echo body".to_vec();
        key_r2s.seal(&echo, &mut payload, DOMAIN_ECHO, 0).unwrap();

        let mut tampered = payload.clone();
        assert!(key_s2r.open(&echo, &mut tampered, DOMAIN_ECHO, 0).is_err());
        let mut wrong_domain = payload.clone();
        assert!(
            key_r2s
                .open(&echo, &mut wrong_domain, DOMAIN_PROBE, 0)
                .is_err()
        );
        key_r2s.open(&echo, &mut payload, DOMAIN_ECHO, 0).unwrap();
        assert_eq!(payload, b"echo body");
    }

    #[test]
    fn aad_and_ciphertext_tampering_is_detected() {
        let (sender, _) = derive_keys(&[3u8; 32]).unwrap();
        let (receiver, _) = derive_keys(&[3u8; 32]).unwrap();
        let raw = header(Kind::Video, 1, 1);
        let mut payload = b"a picture".to_vec();
        sender.seal(&raw, &mut payload, DOMAIN_MEDIA, 0).unwrap();
        payload[0] ^= 1;
        assert!(receiver.open(&raw, &mut payload, DOMAIN_MEDIA, 0).is_err());

        let mut payload = b"a picture".to_vec();
        sender.seal(&raw, &mut payload, DOMAIN_MEDIA, 0).unwrap();
        let other = header(Kind::Video, 1, 2);
        assert!(
            receiver
                .open(&other, &mut payload, DOMAIN_MEDIA, 0)
                .is_err()
        );

        let mut payload = b"a picture".to_vec();
        sender.seal(&raw, &mut payload, DOMAIN_MEDIA, 0).unwrap();
        let mut altered_header = raw;
        altered_header[12] ^= FLAG_KEY;
        assert!(
            receiver
                .open(&altered_header, &mut payload, DOMAIN_MEDIA, 0)
                .is_err()
        );
    }

    #[test]
    fn audio_packet_tampering_and_kind_swap_are_detected() {
        let (sender, _) = derive_keys(&[29u8; 32]).unwrap();
        let (receiver, _) = derive_keys(&[29u8; 32]).unwrap();
        let raw = header(Kind::Audio, 0x2ABC, 77);
        let mut payload = b"opus packet".to_vec();
        sender.seal(&raw, &mut payload, DOMAIN_MEDIA, 3).unwrap();

        let mut tampered = payload.clone();
        tampered[0] ^= 0x80;
        assert!(receiver.open(&raw, &mut tampered, DOMAIN_MEDIA, 3).is_err());

        // Changing Audio (kind 1) to Video (kind 0) changes the AAD even
        // though the nonce strips the kind bits.
        let mut swapped_kind = raw;
        swapped_kind[1] ^= 0x40;
        let mut copy = payload.clone();
        assert!(
            receiver
                .open(&swapped_kind, &mut copy, DOMAIN_MEDIA, 3)
                .is_err()
        );
        let mut wrong_epoch = payload.clone();
        assert!(
            receiver
                .open(&raw, &mut wrong_epoch, DOMAIN_MEDIA, 2)
                .is_err()
        );
        receiver.open(&raw, &mut payload, DOMAIN_MEDIA, 3).unwrap();
        assert_eq!(payload, b"opus packet");
    }

    #[test]
    fn rotating_codes_change_every_interval_and_accept_previous_slot() {
        let secret = b"private-phone-key";
        let a = rotating_code_at(secret, 300, 600);
        let b = rotating_code_at(secret, 300, 900);
        assert_eq!(a.len(), 6);
        assert_ne!(a, b);
        assert_eq!(a, rotating_code_at(secret, 300, 899));
        assert!(verify_pairing_code(secret, &a, 300, 1199));
        assert!(!verify_pairing_code(secret, &a, 300, 1200));
        assert!(verify_pairing_code(secret, &b, 300, 1200));
        assert!(!verify_pairing_code(secret, "000000", 300, 1200) || b == "000000");
    }

    #[test]
    fn pairing_codes_are_six_digits_and_stable() {
        let mut fp = [0u8; 32];
        fp[0..4].copy_from_slice(&12_345_678u32.to_be_bytes());
        assert_eq!(pairing_code(&fp), "345678");
        fp[0..4].copy_from_slice(&1_000u32.to_be_bytes());
        assert_eq!(pairing_code(&fp), "001000");
        assert_eq!(fingerprint(b"abc"), fingerprint(b"abc"));
        assert_ne!(fingerprint(b"abc"), fingerprint(b"abd"));
    }
}
