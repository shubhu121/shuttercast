use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

pub const MAGIC: u8 = 0x5;
pub const VERSION: u8 = 2;
pub const HEADER_LEN: usize = 13;
pub const MAX_UDP_PAYLOAD: usize = 1200;
pub const MAX_USB_PAYLOAD: usize = 1200;
/// Compatibility alias for legacy callers; v2 USB uses the same 1200 B ceiling.
pub const MAX_TCP_PAYLOAD: usize = MAX_USB_PAYLOAD;
pub const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_FRAGMENTS: usize = 256;
/// Media sequences live in `[0, 0x7FFF_FFFF)`; probe sequences set bit 31.
pub const MAX_MEDIA_SEQ: u32 = 0x7FFF_FFFF;
pub const PROBE_SEQ_BIT: u32 = 0x8000_0000;
/// Serial `frame_id` wraps at 15 bits.
pub const FRAME_ID_MASK: u16 = 0x7FFF;

pub const FLAG_KEY: u8 = 1 << 0;
pub const FLAG_MARKER: u8 = 1 << 1;
#[deprecated(note = "renamed to FLAG_MARKER in v2")]
pub const FLAG_END: u8 = FLAG_MARKER;
pub const FLAG_CONFIG: u8 = 1 << 2;
pub const FLAG_MIRROR: u8 = 1 << 5;
pub const FLAG_DISCONT: u8 = 1 << 6;
pub const FLAG_ECHO: u8 = 1 << 7;
const ROTATION_SHIFT: u8 = 3;
const ROTATION_MASK: u8 = 0b11 << ROTATION_SHIFT;
const FRAME_FLAGS_MASK: u8 = FLAG_KEY | FLAG_CONFIG | FLAG_MIRROR | FLAG_DISCONT | ROTATION_MASK;
/// Upper bound on recycled fragment buffers: `max_pending` (8) frames of at
/// most `MAX_FRAGMENTS` fragments each. Steady-state reassembly keeps every
/// buffer in this pool instead of allocating/freeing per fragment.
const MAX_POOL_BUFFERS: usize = MAX_FRAGMENTS * 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Kind {
    Video = 0,
    /// One Opus packet per frame, sealed/framed like video and routed to the
    /// separate bounded audio queue.
    Audio = 1,
    Probe = 2,
}

impl Kind {
    fn from_u8(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Kind::Video),
            1 => Ok(Kind::Audio),
            2 => Ok(Kind::Probe),
            other => Err(Error::Protocol(format!("unknown packet kind {other}"))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Header {
    pub kind: Kind,
    /// 14-bit session identifier (masked with `0x3FFF` on the wire).
    pub session_id: u32,
    pub seq: u32,
    /// 15-bit serial frame identifier.
    pub frame_id: u16,
    /// 90 kHz 16-bit timestamp.
    pub ts16: u16,
    pub flags: u8,
    pub frag_index: u8,
}

impl Header {
    /// Exact 13-byte big-endian v2 header:
    /// `0x52 | kind(2)<<14 | session_id(14) | seq(32) | frame_id(16) |
    /// frag_index(8) | ts16(16) | flags(8)`.
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0] = (MAGIC << 4) | VERSION;
        let kind_and_session = ((self.kind as u16) << 14) | (self.session_id as u16 & 0x3FFF);
        out[1..3].copy_from_slice(&kind_and_session.to_be_bytes());
        out[3..7].copy_from_slice(&self.seq.to_be_bytes());
        out[7..9].copy_from_slice(&(self.frame_id & FRAME_ID_MASK).to_be_bytes());
        out[9] = self.frag_index;
        out[10..12].copy_from_slice(&self.ts16.to_be_bytes());
        out[12] = self.flags;
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_LEN {
            return Err(Error::Protocol(
                "media packet shorter than its header".into(),
            ));
        }
        if bytes[0] >> 4 != MAGIC {
            return Err(Error::Protocol("bad media packet magic".into()));
        }
        if bytes[0] & 0x0F != VERSION {
            return Err(Error::Protocol(format!(
                "unsupported packet version {}",
                bytes[0] & 0x0F
            )));
        }
        let kind_and_session = u16::from_be_bytes([bytes[1], bytes[2]]);
        let kind = Kind::from_u8((kind_and_session >> 14) as u8)?;
        let session_id = u32::from(kind_and_session & 0x3FFF);
        let seq = u32::from_be_bytes(bytes[3..7].try_into().unwrap());
        if (kind == Kind::Probe) != (seq & PROBE_SEQ_BIT != 0) {
            return Err(Error::Protocol(
                "packet seq space does not match its kind".into(),
            ));
        }
        Ok(Self {
            kind,
            session_id,
            seq,
            frame_id: u16::from_be_bytes(bytes[7..9].try_into().unwrap()) & FRAME_ID_MASK,
            frag_index: bytes[9],
            ts16: u16::from_be_bytes(bytes[10..12].try_into().unwrap()),
            flags: bytes[12],
        })
    }

    pub fn is_key(&self) -> bool {
        self.flags & FLAG_KEY != 0
    }

    pub fn is_marker(&self) -> bool {
        self.flags & FLAG_MARKER != 0
    }

    #[deprecated(note = "renamed to is_marker in v2")]
    pub fn is_end(&self) -> bool {
        self.is_marker()
    }

    pub fn has_config(&self) -> bool {
        self.flags & FLAG_CONFIG != 0
    }

    pub fn is_mirror(&self) -> bool {
        self.flags & FLAG_MIRROR != 0
    }

    pub fn is_discont(&self) -> bool {
        self.flags & FLAG_DISCONT != 0
    }

    pub fn is_echo(&self) -> bool {
        self.flags & FLAG_ECHO != 0
    }

    pub fn rotation(&self) -> u16 {
        u16::from((self.flags & ROTATION_MASK) >> ROTATION_SHIFT) * 90
    }
}

pub fn with_rotation(flags: u8, quarter_turns: u8) -> u8 {
    (flags & !ROTATION_MASK) | ((quarter_turns & 0b11) << ROTATION_SHIFT)
}

/// 15-bit serial ordering: `a` precedes `b` within half the wrap modulus.
pub fn is_older_u16(a: u16, b: u16) -> bool {
    let a = a & FRAME_ID_MASK;
    let b = b & FRAME_ID_MASK;
    a != b && (b.wrapping_sub(a) & FRAME_ID_MASK) < FRAME_ID_MASK.div_ceil(2)
}

/// Wrap-extends a 90 kHz 16-bit timestamp relative to the previous PTS.
pub fn extend_ts16(previous: u64, ts16: u16) -> u64 {
    let delta = ts16.wrapping_sub(previous as u16) as i16 as i64;
    (previous as i64 + delta).max(0) as u64
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub header: Header,
    pub payload: Vec<u8>,
}

impl Packet {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.payload.len());
        out.extend_from_slice(&self.header.encode());
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let header = Header::decode(bytes)?;
        Ok(Self {
            header,
            payload: bytes[HEADER_LEN..].to_vec(),
        })
    }
}

pub struct Fragmenter {
    session_id: u32,
    seq: u32,
    max_payload: usize,
}

impl Fragmenter {
    pub fn new(session_id: u32, max_payload: usize) -> Self {
        Self {
            session_id,
            seq: 0,
            max_payload: max_payload.max(1),
        }
    }

    pub fn seq(&self) -> u32 {
        self.seq
    }

    /// True once the media sequence ceiling `[0, 0x7FFF_FFFF)` is reached.
    pub fn exhausted(&self) -> bool {
        self.seq >= MAX_MEDIA_SEQ
    }

    pub fn split(
        &mut self,
        kind: Kind,
        frame_id: u16,
        ts16: u16,
        flags: u8,
        data: &[u8],
    ) -> Result<Vec<Packet>> {
        let mut out = Vec::new();
        self.split_into(kind, frame_id, ts16, flags, data, &mut out)?;
        Ok(out)
    }

    /// Same as `split`, but reuses `out` and its `payload` allocations across
    /// frames so the sender can keep scratch buffers.
    pub fn split_into(
        &mut self,
        kind: Kind,
        frame_id: u16,
        ts16: u16,
        flags: u8,
        data: &[u8],
        out: &mut Vec<Packet>,
    ) -> Result<()> {
        if self.exhausted() {
            return Err(Error::Protocol("media sequence space exhausted".into()));
        }
        let count = data.len().div_ceil(self.max_payload).max(1);
        if count > MAX_FRAGMENTS {
            return Err(Error::Protocol(format!(
                "frame of {} bytes needs {count} fragments (max {MAX_FRAGMENTS})",
                data.len()
            )));
        }
        if u64::from(self.seq) + count as u64 > u64::from(MAX_MEDIA_SEQ) {
            return Err(Error::Protocol("media sequence space exhausted".into()));
        }
        let frame_id = frame_id & FRAME_ID_MASK;
        let base_flags = flags & !FLAG_MARKER;
        out.reserve(count);

        if data.is_empty() {
            let header = Header {
                kind,
                session_id: self.session_id,
                seq: self.seq,
                frame_id,
                ts16,
                flags: base_flags | FLAG_MARKER,
                frag_index: 0,
            };
            fill_slot(out, 0, header, &[]);
            out.truncate(1);
            self.seq += 1;
            return Ok(());
        }
        for (index, chunk) in data.chunks(self.max_payload).enumerate() {
            let last = index + 1 == count;
            let header = Header {
                kind,
                session_id: self.session_id,
                seq: self.seq + index as u32,
                frame_id,
                ts16,
                flags: if last {
                    base_flags | FLAG_MARKER
                } else {
                    base_flags
                },
                frag_index: index as u8,
            };
            fill_slot(out, index, header, chunk);
        }
        out.truncate(count);
        self.seq += count as u32;
        Ok(())
    }
}

fn fill_slot(out: &mut Vec<Packet>, index: usize, header: Header, chunk: &[u8]) {
    if let Some(packet) = out.get_mut(index) {
        packet.header = header;
        packet.payload.clear();
        packet.payload.extend_from_slice(chunk);
    } else {
        out.push(Packet {
            header,
            payload: chunk.to_vec(),
        });
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub id: u16,
    pub ts16: u16,
    pub flags: u8,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn is_key(&self) -> bool {
        self.flags & FLAG_KEY != 0
    }

    pub fn has_config(&self) -> bool {
        self.flags & FLAG_CONFIG != 0
    }

    pub fn is_mirror(&self) -> bool {
        self.flags & FLAG_MIRROR != 0
    }

    pub fn is_discont(&self) -> bool {
        self.flags & FLAG_DISCONT != 0
    }

    pub fn rotation(&self) -> u16 {
        u16::from((self.flags & ROTATION_MASK) >> ROTATION_SHIFT) * 90
    }

    /// Wrap-extended 90 kHz PTS from the receiver's previous frame PTS.
    pub fn pts90(&self, previous: Option<u64>) -> u64 {
        extend_ts16(previous.unwrap_or(0), self.ts16)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RxStats {
    pub packets_received: u64,
    pub packets_lost: u64,
    pub packets_late: u64,
    pub frames_delivered: u64,
    pub frames_dropped: u64,
}

struct Pending {
    /// Growable fragment slots; completion is defined by `end_index` and a
    /// contiguous prefix `0..=end_index`, not by a wire `frag_count`.
    fragments: Vec<Option<Vec<u8>>>,
    received: usize,
    bytes: usize,
    end_index: Option<u8>,
    flags: u8,
    ts16: u16,
    first_seen: Instant,
}

pub struct Depacketizer {
    pending: BTreeMap<u16, Pending>,
    /// Recycled fragment buffers; cleared but retaining capacity.
    pool: Vec<Vec<u8>>,
    /// Reusable assembly buffer handed to `Frame` on delivery. Callers that
    /// discard an assembled frame before sending can return its allocation
    /// with `recycle_assembly`.
    assembly: Vec<u8>,
    newest_seen: Option<u16>,
    last_delivered: Option<u16>,
    waiting_for_key: bool,
    last_seq: Option<u32>,
    stats: RxStats,
    max_pending: usize,
    timeout: Duration,
    max_payload: usize,
    pending_bytes: usize,
}

impl Depacketizer {
    pub fn new(timeout: Duration) -> Self {
        Self::with_max_payload(timeout, MAX_USB_PAYLOAD)
    }

    pub fn with_max_payload(timeout: Duration, max_payload: usize) -> Self {
        Self {
            pending: BTreeMap::new(),
            pool: Vec::new(),
            assembly: Vec::new(),
            newest_seen: None,
            last_delivered: None,
            waiting_for_key: false,
            last_seq: None,
            stats: RxStats::default(),
            max_pending: 8,
            timeout,
            max_payload,
            pending_bytes: 0,
        }
    }

    /// Adjust the reassembly budget (e.g. transport-adaptive USB timeout).
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn stats(&self) -> RxStats {
        self.stats
    }

    pub fn waiting_for_key(&self) -> bool {
        self.waiting_for_key
    }

    pub fn reset(&mut self) {
        for (_, mut pending) in std::mem::take(&mut self.pending) {
            self.recycle_fragments(&mut pending.fragments);
        }
        self.pending_bytes = 0;
        self.waiting_for_key = true;
    }

    /// Return an assembled frame's buffer for reuse by a later `push`.
    pub(crate) fn recycle_assembly(&mut self, mut buf: Vec<u8>) {
        buf.clear();
        if buf.capacity() > self.assembly.capacity() {
            self.assembly = buf;
        }
    }

    fn recycle_buffer(&mut self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 {
            return;
        }
        buf.clear();
        if self.pool.len() < MAX_POOL_BUFFERS {
            self.pool.push(buf);
        }
    }

    fn recycle_fragments(&mut self, fragments: &mut [Option<Vec<u8>>]) {
        for slot in fragments.iter_mut() {
            if let Some(buf) = slot.take() {
                self.recycle_buffer(buf);
            }
        }
    }

    /// Remove a pending frame and recycle all of its fragment buffers.
    fn remove_pending(&mut self, frame_id: u16) -> Option<Pending> {
        let mut pending = self.pending.remove(&frame_id)?;
        self.pending_bytes -= pending.bytes;
        self.recycle_fragments(&mut pending.fragments);
        Some(pending)
    }

    pub fn push(&mut self, header: &Header, payload: &[u8], now: Instant) -> Option<Frame> {
        self.account_seq(header.seq);
        self.push_inner(header, payload, now)
    }

    /// Reassemble without touching sequence-loss counters. Used when the
    /// receiver tracks the shared media sequence across packet kinds itself.
    pub(crate) fn push_reassembled(
        &mut self,
        header: &Header,
        payload: &[u8],
        now: Instant,
    ) -> Option<Frame> {
        self.push_inner(header, payload, now)
    }

    fn push_inner(&mut self, header: &Header, payload: &[u8], now: Instant) -> Option<Frame> {
        if payload.len() > self.max_payload {
            self.stats.frames_dropped += 1;
            self.reset();
            return None;
        }

        let frame_id = header.frame_id & FRAME_ID_MASK;
        if let Some(newest) = self.newest_seen
            && is_older_u16(frame_id, newest)
        {
            if self
                .last_delivered
                .is_none_or(|d| is_older_u16(d, frame_id))
            {
                self.waiting_for_key = true;
            }
            return None;
        }
        self.newest_seen = Some(frame_id);

        if let Some(delivered) = self.last_delivered {
            let expected = (delivered + 1) & FRAME_ID_MASK;
            if is_older_u16(expected, frame_id) {
                let span = (frame_id.wrapping_sub(expected)) & FRAME_ID_MASK;
                let known = self
                    .pending
                    .keys()
                    .copied()
                    .filter(|k| (k.wrapping_sub(expected) & FRAME_ID_MASK) < span)
                    .count() as u16;
                if known < span {
                    self.waiting_for_key = true;
                }
            }
        }

        if header.is_key() {
            self.waiting_for_key = false;
            let stale: Vec<u16> = self
                .pending
                .keys()
                .copied()
                .filter(|k| is_older_u16(*k, frame_id))
                .collect();
            for key in stale {
                if self.remove_pending(key).is_some() {
                    self.stats.frames_dropped += 1;
                }
            }
        } else if self.waiting_for_key {
            self.stats.frames_dropped += 1;
            return None;
        }

        let index = header.frag_index as usize;
        let entry = self.pending.entry(frame_id).or_insert_with(|| Pending {
            fragments: vec![None; index + 1],
            received: 0,
            bytes: 0,
            end_index: None,
            flags: header.flags,
            ts16: header.ts16,
            first_seen: now,
        });

        // Marker must be the final fragment; a second or conflicting marker,
        // or a fragment past the marker, invalidates the frame.
        if let Some(end) = entry.end_index
            && (header.frag_index > end || (header.is_marker() && end != header.frag_index))
        {
            self.drop_pending(frame_id);
            return None;
        }
        if header.is_marker() {
            let extra = entry
                .fragments
                .iter()
                .enumerate()
                .skip(index + 1)
                .any(|(_, slot)| slot.is_some());
            if extra {
                self.drop_pending(frame_id);
                return None;
            }
            entry.end_index = Some(header.frag_index);
        }
        if entry.fragments.len() <= index {
            entry.fragments.resize(index + 1, None);
        }
        if let Some(existing) = entry.fragments[index].as_ref() {
            if existing.len() != payload.len() {
                self.drop_pending(frame_id);
                return None;
            }
            // Idempotent duplicate; reuse the existing buffer without copying.
        } else {
            // Directly pop from `self.pool` so the borrow of `self.pending`
            // and the borrow of `self.pool` stay disjoint.
            let mut buf = self.pool.pop().unwrap_or_default();
            buf.clear();
            buf.extend_from_slice(payload);
            entry.fragments[index] = Some(buf);
            entry.received += 1;
            entry.bytes += payload.len();
            self.pending_bytes += payload.len();
            if index == 0 {
                entry.flags = header.flags;
                entry.ts16 = header.ts16;
            } else {
                entry.flags |= header.flags & FRAME_FLAGS_MASK;
            }
        }
        let complete = entry
            .end_index
            .is_some_and(|end| (0..=end as usize).all(|i| entry.fragments[i].is_some()));
        if !complete {
            self.evict_excess();
            return None;
        }

        let mut pending = self.pending.remove(&frame_id)?;
        self.pending_bytes -= pending.bytes;
        let older: Vec<u16> = self
            .pending
            .keys()
            .copied()
            .filter(|k| is_older_u16(*k, frame_id))
            .collect();
        let had_loss = !older.is_empty();
        for key in older {
            if self.remove_pending(key).is_some() {
                self.stats.frames_dropped += 1;
            }
        }
        if !header.is_key() && (self.waiting_for_key || had_loss) {
            self.recycle_fragments(&mut pending.fragments);
            self.waiting_for_key = true;
            self.stats.frames_dropped += 1;
            return None;
        }

        let end = pending.end_index.unwrap() as usize;
        let data = if end == 0 {
            // Single-fragment frame: hand the pooled fragment buffer straight
            // to the caller without copying, and pool the assembly buffer's
            // capacity instead.
            let old_assembly = std::mem::take(&mut self.assembly);
            self.recycle_buffer(old_assembly);
            pending.fragments[0].take().unwrap_or_default()
        } else {
            let total = pending.fragments[..=end]
                .iter()
                .map(|fragment| fragment.as_ref().map_or(0, Vec::len))
                .sum();
            let mut data = std::mem::take(&mut self.assembly);
            data.clear();
            data.reserve(total);
            for fragment in pending.fragments[..=end].iter().flatten() {
                data.extend_from_slice(fragment);
            }
            self.recycle_fragments(&mut pending.fragments);
            data
        };
        self.stats.frames_delivered += 1;
        self.last_delivered = Some(frame_id);
        Some(Frame {
            id: frame_id,
            ts16: pending.ts16,
            flags: pending.flags,
            data,
        })
    }

    pub fn poll(&mut self, now: Instant) -> bool {
        let expired: Vec<u16> = self
            .pending
            .iter()
            .filter(|(_, pending)| {
                now.saturating_duration_since(pending.first_seen) >= self.timeout
            })
            .map(|(key, _)| *key)
            .collect();
        for key in &expired {
            if self.remove_pending(*key).is_some() {
                self.stats.frames_dropped += 1;
            }
        }
        if !expired.is_empty() {
            self.waiting_for_key = true;
        }
        !expired.is_empty()
    }

    fn drop_pending(&mut self, frame_id: u16) {
        if self.remove_pending(frame_id).is_some() {
            self.stats.frames_dropped += 1;
        }
        self.waiting_for_key = true;
    }

    fn evict_excess(&mut self) {
        while self.pending.len() > self.max_pending || self.pending_bytes > MAX_PENDING_BYTES {
            let Some(oldest) = self.pending.keys().copied().reduce(|oldest, key| {
                if is_older_u16(key, oldest) {
                    key
                } else {
                    oldest
                }
            }) else {
                break;
            };
            self.remove_pending(oldest);
            self.stats.frames_dropped += 1;
            self.waiting_for_key = true;
        }
    }

    fn account_seq(&mut self, seq: u32) {
        self.stats.packets_received += 1;
        match self.last_seq {
            None => self.last_seq = Some(seq),
            Some(last) => {
                // Media sequences occupy the 31-bit space `[0, 0x7FFF_FFFF)`.
                let delta = seq.wrapping_sub(last) & MAX_MEDIA_SEQ;
                if delta == 0 || delta >= MAX_MEDIA_SEQ / 2 {
                    self.stats.packets_late += 1;
                } else {
                    if delta > 1 {
                        self.stats.packets_lost += u64::from(delta - 1);
                    }
                    self.last_seq = Some(seq);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(kind: Kind, flags: u8) -> Header {
        Header {
            kind,
            session_id: 0x1234,
            seq: 9,
            frame_id: 7,
            ts16: 1234,
            flags,
            frag_index: 1,
        }
    }

    fn fragment_header(frame_id: u16, frag_index: u8, flags: u8, seq: u32) -> Header {
        Header {
            seq,
            frame_id,
            frag_index,
            ..header(Kind::Video, flags)
        }
    }

    #[test]
    fn header_round_trips_exact_13_bytes() {
        let original = header(Kind::Video, FLAG_KEY | FLAG_MARKER | FLAG_CONFIG);
        let bytes = original.encode();
        assert_eq!(bytes.len(), HEADER_LEN);
        assert_eq!(bytes[0], 0x52);
        assert_eq!(&bytes[1..3], &[0x12, 0x34]);
        assert_eq!(&bytes[3..7], &9u32.to_be_bytes());
        assert_eq!(&bytes[7..9], &7u16.to_be_bytes());
        assert_eq!(bytes[9], 1);
        assert_eq!(&bytes[10..12], &1234u16.to_be_bytes());
        assert_eq!(bytes[12], FLAG_KEY | FLAG_MARKER | FLAG_CONFIG);
        assert_eq!(Header::decode(&bytes).unwrap(), original);

        let probe = Header {
            kind: Kind::Probe,
            session_id: 0x3FFF,
            seq: PROBE_SEQ_BIT | 17,
            frame_id: 0,
            ts16: 0,
            flags: FLAG_ECHO,
            frag_index: 0,
        };
        let bytes = probe.encode();
        assert_eq!(&bytes[1..3], &[0xBF, 0xFF]);
        assert_eq!(Header::decode(&bytes).unwrap(), probe);

        let masked = Header {
            session_id: 0xFFFF_FFFF,
            frame_id: 0xFFFF,
            ..header(Kind::Video, 0)
        };
        let decoded = Header::decode(&masked.encode()).unwrap();
        assert_eq!(decoded.session_id, 0x3FFF);
        assert_eq!(decoded.frame_id, 0x7FFF);
    }

    #[test]
    fn rotation_is_carried_in_two_flag_bits() {
        for quarter_turns in 0..4u8 {
            let flags = with_rotation(FLAG_KEY, quarter_turns);
            let decoded = Header::decode(&header(Kind::Video, flags).encode()).unwrap();
            assert_eq!(decoded.rotation(), u16::from(quarter_turns) * 90);
            assert!(decoded.is_key());
        }
        assert_eq!(with_rotation(0xff, 1) & !ROTATION_MASK, 0xe7);
    }

    #[test]
    fn malformed_headers_are_rejected() {
        let good = header(Kind::Video, 0).encode();
        assert!(Header::decode(&good[..HEADER_LEN - 1]).is_err());
        for first in [0x00, 0x42, 0x51, 0x62, 0xFF] {
            let mut bad = good;
            bad[0] = first;
            assert!(Header::decode(&bad).is_err(), "accepted byte0 {first:#04x}");
        }
        let mut bad_kind = good;
        bad_kind[1] = 0xC0; // kind 3
        assert!(Header::decode(&bad_kind).is_err());
        let mut media_with_probe_seq = good;
        media_with_probe_seq[3] = 0x80;
        assert!(Header::decode(&media_with_probe_seq).is_err());
        let mut probe_with_media_seq = header(Kind::Probe, 0).encode();
        probe_with_media_seq[3] = 0x00;
        assert!(Header::decode(&probe_with_media_seq).is_err());
        // frag_index has no frag_count counterpart, so all 256 indices are legal.
        for frag_index in [0u8, 255] {
            let mut ok = good;
            ok[9] = frag_index;
            assert_eq!(Header::decode(&ok).unwrap().frag_index, frag_index);
        }
    }

    #[test]
    fn frames_of_every_size_survive_fragmentation() {
        for size in [0, 1, 1199, 1200, 1201, 2400, 100_000] {
            let data: Vec<u8> = (0..size).map(|i| (i * 31 % 251) as u8).collect();
            let mut fragmenter = Fragmenter::new(42, MAX_UDP_PAYLOAD);
            let packets = fragmenter
                .split(Kind::Video, 3, 99, FLAG_KEY | FLAG_MARKER, &data)
                .unwrap();
            for (index, packet) in packets.iter().enumerate() {
                assert_eq!(packet.header.frag_index, index as u8);
                assert_eq!(packet.header.seq, index as u32);
                assert_eq!(packet.header.is_marker(), index + 1 == packets.len());
                assert!(packet.payload.len() <= MAX_UDP_PAYLOAD);
            }
            assert_eq!(fragmenter.seq(), packets.len() as u32);

            let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
            let now = Instant::now();
            let mut delivered = None;
            for packet in &packets {
                let encoded = packet.encode();
                let decoded = Packet::decode(&encoded).unwrap();
                delivered = depacketizer
                    .push(&decoded.header, &decoded.payload, now)
                    .or(delivered);
            }
            let frame = delivered.expect("frame should be delivered");
            assert_eq!(frame.data, data);
            assert_eq!(frame.id, 3);
            assert_eq!(frame.ts16, 99);
            assert!(frame.is_key());
            assert_eq!(depacketizer.stats().frames_delivered, 1);
            assert_eq!(depacketizer.stats().packets_lost, 0);
        }
    }

    #[test]
    fn split_into_reuses_packet_slots() {
        let mut fragmenter = Fragmenter::new(1, 10);
        let mut scratch = Vec::new();
        fragmenter
            .split_into(Kind::Video, 0, 0, FLAG_KEY, &[1; 25], &mut scratch)
            .unwrap();
        let first_ptr = scratch[0].payload.as_ptr();
        let first_cap = scratch[0].payload.capacity();
        fragmenter
            .split_into(Kind::Video, 1, 1, 0, &[2; 30], &mut scratch)
            .unwrap();
        assert_eq!(scratch.len(), 3);
        assert_eq!(scratch[0].payload.as_ptr(), first_ptr);
        assert_eq!(scratch[0].payload.capacity(), first_cap);
        assert!(scratch.iter().all(|p| p.payload == [2; 10]));
    }

    #[test]
    fn fragmenter_refuses_more_than_256_fragments_and_reports_exhaustion() {
        let max_frame = vec![0u8; MAX_UDP_PAYLOAD * MAX_FRAGMENTS];
        let mut fragmenter = Fragmenter::new(1, MAX_UDP_PAYLOAD);
        let packets = fragmenter
            .split(Kind::Video, 0, 0, FLAG_KEY, &max_frame)
            .unwrap();
        assert_eq!(packets.len(), 256);
        assert_eq!(packets[255].header.frag_index, 255);
        assert!(packets[255].header.is_marker());

        let too_big = vec![0u8; MAX_UDP_PAYLOAD * MAX_FRAGMENTS + 1];
        let seq_before = fragmenter.seq();
        assert!(fragmenter.split(Kind::Video, 1, 1, 0, &too_big).is_err());
        assert_eq!(fragmenter.seq(), seq_before);

        let mut near_end = Fragmenter::new(1, 10);
        near_end.seq = MAX_MEDIA_SEQ - 2;
        assert!(!near_end.exhausted());
        assert!(
            near_end
                .split(Kind::Video, 0, 0, FLAG_KEY, &[1; 30])
                .is_err()
        );
        near_end.seq = MAX_MEDIA_SEQ - 1;
        let ok = near_end
            .split(Kind::Video, 0, 0, FLAG_KEY, &[1; 10])
            .unwrap();
        assert_eq!(ok.len(), 1);
        assert!(near_end.exhausted());
        assert!(near_end.split(Kind::Video, 1, 1, 0, &[2; 1]).is_err());
    }

    #[test]
    fn marker_requires_a_contiguous_prefix_in_any_arrival_order() {
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        let mk = |frag_index: u8, marker: bool| Header {
            frag_index,
            flags: FLAG_KEY | if marker { FLAG_MARKER } else { 0 },
            ..header(Kind::Video, 0)
        };
        assert!(depacketizer.push(&mk(2, true), &[3], now).is_none());
        assert!(depacketizer.push(&mk(0, false), &[1], now).is_none());
        let frame = depacketizer
            .push(&mk(1, false), &[2], now)
            .expect("contiguous prefix completes");
        assert_eq!(frame.data, [1, 2, 3]);
        assert_eq!(depacketizer.stats().frames_delivered, 1);
    }

    #[test]
    fn lost_marker_or_hole_expires_the_frame() {
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let start = Instant::now();
        let mk = |frag_index: u8, marker: bool| Header {
            frag_index,
            flags: FLAG_KEY | if marker { FLAG_MARKER } else { 0 },
            ..header(Kind::Video, 0)
        };
        assert!(depacketizer.push(&mk(0, false), &[1], start).is_none());
        assert!(depacketizer.push(&mk(1, false), &[2], start).is_none());
        assert!(!depacketizer.poll(start + Duration::from_millis(10)));
        assert!(depacketizer.poll(start + Duration::from_millis(31)));
        assert_eq!(depacketizer.stats().frames_dropped, 1);
        assert!(depacketizer.waiting_for_key());

        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        assert!(depacketizer.push(&mk(0, false), &[1], start).is_none());
        assert!(depacketizer.push(&mk(2, true), &[3], start).is_none());
        assert!(!depacketizer.poll(start + Duration::from_millis(29)));
        assert!(depacketizer.poll(start + Duration::from_millis(30)));
        assert!(depacketizer.waiting_for_key());
    }

    #[test]
    fn marker_must_be_the_last_fragment() {
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        let mk = |frag_index: u8, marker: bool| Header {
            frag_index,
            flags: FLAG_KEY | if marker { FLAG_MARKER } else { 0 },
            ..header(Kind::Video, 0)
        };
        assert!(depacketizer.push(&mk(3, false), &[4], now).is_none());
        assert!(depacketizer.push(&mk(1, true), &[2], now).is_none());
        assert!(depacketizer.waiting_for_key());
        assert_eq!(depacketizer.stats().frames_dropped, 1);

        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        assert!(depacketizer.push(&mk(2, true), &[3], now).is_none());
        assert!(depacketizer.push(&mk(1, true), &[2], now).is_none());
        assert!(depacketizer.waiting_for_key());
        assert_eq!(depacketizer.stats().frames_dropped, 1);
    }

    #[test]
    fn a_lost_fragment_stops_delivery_until_the_next_keyframe() {
        let mut fragmenter = Fragmenter::new(1, 100);
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        let push_all =
            |depacketizer: &mut Depacketizer, packets: &[Packet], skip: Option<usize>| {
                let mut out = None;
                for (index, packet) in packets.iter().enumerate() {
                    if Some(index) == skip {
                        continue;
                    }
                    out = depacketizer
                        .push(&packet.header, &packet.payload, now)
                        .or(out);
                }
                out
            };

        let key = fragmenter
            .split(Kind::Video, 0, 0, FLAG_KEY, &[1; 250])
            .unwrap();
        assert!(push_all(&mut depacketizer, &key, None).is_some());

        let broken = fragmenter.split(Kind::Video, 1, 1, 0, &[2; 250]).unwrap();
        assert!(push_all(&mut depacketizer, &broken, Some(1)).is_none());

        let dependent = fragmenter.split(Kind::Video, 2, 2, 0, &[3; 50]).unwrap();
        assert!(push_all(&mut depacketizer, &dependent, None).is_none());
        assert!(depacketizer.waiting_for_key());

        let recovery = fragmenter
            .split(Kind::Video, 3, 3, FLAG_KEY, &[4; 50])
            .unwrap();
        let frame = push_all(&mut depacketizer, &recovery, None).expect("keyframe recovers");
        assert_eq!(frame.id, 3);
        assert!(!depacketizer.waiting_for_key());

        let stats = depacketizer.stats();
        assert_eq!(stats.frames_delivered, 2);
        assert_eq!(stats.frames_dropped, 2);
        assert_eq!(stats.packets_lost, 1);
    }

    #[test]
    fn incomplete_frames_time_out() {
        let mut fragmenter = Fragmenter::new(1, 100);
        let packets = fragmenter
            .split(Kind::Video, 0, 0, FLAG_KEY, &[7; 250])
            .unwrap();
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let start = Instant::now();
        depacketizer.push(&packets[0].header, &packets[0].payload, start);
        assert!(!depacketizer.poll(start + Duration::from_millis(10)));
        assert!(depacketizer.poll(start + Duration::from_millis(31)));
        assert!(depacketizer.waiting_for_key());
        assert_eq!(depacketizer.stats().frames_dropped, 1);
    }

    #[test]
    fn gaps_and_late_frames_are_treated_as_loss() {
        let mut fragmenter = Fragmenter::new(1, 100);
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        let key = fragmenter
            .split(Kind::Video, 0, 0, FLAG_KEY, &[1; 10])
            .unwrap();
        let second = fragmenter.split(Kind::Video, 1, 1, 0, &[2; 10]).unwrap();
        let third = fragmenter.split(Kind::Video, 2, 2, 0, &[3; 10]).unwrap();
        let fourth = fragmenter.split(Kind::Video, 3, 3, 0, &[4; 10]).unwrap();
        let fifth = fragmenter.split(Kind::Video, 4, 4, 0, &[5; 10]).unwrap();
        let recovery = fragmenter
            .split(Kind::Video, 5, 5, FLAG_KEY, &[6; 10])
            .unwrap();

        depacketizer.push(&key[0].header, &key[0].payload, now);
        assert!(
            depacketizer
                .push(&second[0].header, &second[0].payload, now)
                .is_some()
        );
        assert!(
            depacketizer
                .push(&third[0].header, &third[0].payload, now)
                .is_some()
        );

        assert!(
            depacketizer
                .push(&key[0].header, &key[0].payload, now)
                .is_none()
        );
        assert!(
            !depacketizer.waiting_for_key(),
            "a duplicate of a delivered frame is harmless"
        );

        assert!(
            depacketizer
                .push(&fifth[0].header, &fifth[0].payload, now)
                .is_none()
        );
        assert!(depacketizer.waiting_for_key(), "frame 3 never arrived");
        assert!(
            depacketizer
                .push(&fourth[0].header, &fourth[0].payload, now)
                .is_none()
        );
        assert!(depacketizer.waiting_for_key());

        assert!(
            depacketizer
                .push(&recovery[0].header, &recovery[0].payload, now)
                .is_some()
        );
        assert!(!depacketizer.waiting_for_key());
        let stats = depacketizer.stats();
        assert_eq!(stats.packets_late, 2);
        assert_eq!(stats.packets_lost, 1);
        assert_eq!(stats.frames_delivered, 4);
    }

    #[test]
    fn fragments_that_disagree_about_the_frame_are_refused() {
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        let mut first = header(Kind::Video, FLAG_KEY | FLAG_MARKER);
        first.frag_index = 2;
        assert!(depacketizer.push(&first, &[1; 4], now).is_none());
        first.frag_index = 1;
        assert!(depacketizer.push(&first, &[2; 4], now).is_none());
        assert!(depacketizer.waiting_for_key());
        assert_eq!(depacketizer.stats().frames_delivered, 0);

        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let mut second = header(Kind::Video, FLAG_KEY);
        second.frag_index = 0;
        assert!(depacketizer.push(&second, &[1; 10], now).is_none());
        assert!(depacketizer.push(&second, &[2; 4], now).is_none());
        assert!(depacketizer.waiting_for_key());
        assert_eq!(depacketizer.stats().frames_delivered, 0);
    }

    #[test]
    fn duplicate_fragments_are_idempotent() {
        let mut fragmenter = Fragmenter::new(1, 10);
        let packets = fragmenter
            .split(Kind::Video, 0, 0, FLAG_KEY, &[9; 25])
            .unwrap();
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        let mut delivered = None;
        for packet in &packets {
            delivered = depacketizer
                .push(&packet.header, &packet.payload, now)
                .or(delivered);
            delivered = depacketizer
                .push(&packet.header, &packet.payload, now)
                .or(delivered);
        }
        assert_eq!(delivered.unwrap().data, [9; 25]);
        assert_eq!(depacketizer.stats().frames_delivered, 1);
        assert_eq!(depacketizer.stats().frames_dropped, 0);
    }

    #[test]
    fn fragment_pool_and_assembly_buffer_are_reused_across_frames() {
        let mut dep = Depacketizer::with_max_payload(Duration::from_millis(30), 10);
        let now = Instant::now();
        let key = FLAG_KEY;

        // Out-of-order keyframe: marker (2), then 0, then 1.
        assert!(
            dep.push(
                &fragment_header(1, 2, key | FLAG_MARKER, 2),
                &[7, 8, 9],
                now
            )
            .is_none()
        );
        assert!(
            dep.push(&fragment_header(1, 0, key, 0), &[1, 2], now)
                .is_none()
        );
        let first = dep
            .push(&fragment_header(1, 1, key, 1), &[3, 4, 5], now)
            .expect("contiguous prefix completes");
        assert_eq!(first.data, [1, 2, 3, 4, 5, 7, 8, 9]);
        assert_eq!(dep.pool.len(), 3);
        let mut recycled: Vec<(*const u8, usize)> = dep
            .pool
            .iter()
            .map(|buf| (buf.as_ptr(), buf.capacity()))
            .collect();
        recycled.sort_by_key(|(ptr, _)| *ptr);
        let assembly_ptr = first.data.as_ptr();
        let assembly_cap = first.data.capacity();
        dep.recycle_assembly(first.data);
        assert_eq!(dep.assembly.as_ptr(), assembly_ptr);
        assert_eq!(dep.assembly.capacity(), assembly_cap);

        // The second frame checks out those exact fragment buffers and reuses
        // the recycled assembly buffer, without any new allocation.
        assert!(
            dep.push(&fragment_header(2, 0, key, 3), &[10, 20], now)
                .is_none()
        );
        assert_eq!(dep.pool.len(), 2);
        assert!(
            dep.push(
                &fragment_header(2, 2, key | FLAG_MARKER, 5),
                &[70, 80, 90],
                now
            )
            .is_none()
        );
        assert_eq!(dep.pool.len(), 1);
        let second = dep
            .push(&fragment_header(2, 1, key, 4), &[30, 40, 50], now)
            .expect("contiguous prefix completes");
        assert_eq!(second.data, [10, 20, 30, 40, 50, 70, 80, 90]);
        assert_eq!(second.data.as_ptr(), assembly_ptr);
        assert_eq!(second.data.capacity(), assembly_cap);
        let mut recycled_again: Vec<(*const u8, usize)> = dep
            .pool
            .iter()
            .map(|buf| (buf.as_ptr(), buf.capacity()))
            .collect();
        recycled_again.sort_by_key(|(ptr, _)| *ptr);
        assert_eq!(recycled, recycled_again);
        assert_eq!(dep.stats().frames_delivered, 2);
        assert_eq!(dep.pending_bytes, 0);
    }

    #[test]
    fn fragment_pool_recycles_on_timeout_reset_conflict_eviction_and_loss() {
        let mut dep = Depacketizer::with_max_payload(Duration::from_millis(30), 10);
        let start = Instant::now();
        let key = FLAG_KEY;

        // Timeout returns both checked-out buffers.
        assert!(
            dep.push(&fragment_header(1, 0, key, 0), &[1, 2], start)
                .is_none()
        );
        assert!(
            dep.push(&fragment_header(1, 2, key | FLAG_MARKER, 1), &[7], start)
                .is_none()
        );
        assert!(dep.pool.is_empty());
        assert!(dep.poll(start + Duration::from_millis(31)));
        assert_eq!(dep.pool.len(), 2);
        assert_eq!(dep.pending_bytes, 0);

        // Reset returns buffers from still-pending frames.
        assert!(
            dep.push(&fragment_header(2, 0, key, 2), &[1], start)
                .is_none()
        );
        assert!(dep.pool.len() == 1);
        dep.reset();
        assert_eq!(dep.pool.len(), 2);
        assert_eq!(dep.pending_bytes, 0);
        assert!(dep.waiting_for_key());

        // A conflicting marker drops the frame and recycles its two buffers.
        let mut ptrs_before: Vec<*const u8> = dep.pool.iter().map(|b| b.as_ptr()).collect();
        ptrs_before.sort();
        assert!(
            dep.push(&fragment_header(3, 0, key, 3), &[1], start)
                .is_none()
        );
        assert!(
            dep.push(&fragment_header(3, 2, key | FLAG_MARKER, 4), &[3], start)
                .is_none()
        );
        assert_eq!(dep.pool.len(), 0);
        assert!(
            dep.push(&fragment_header(3, 1, key | FLAG_MARKER, 5), &[2], start)
                .is_none()
        );
        let mut ptrs_after: Vec<*const u8> = dep.pool.iter().map(|b| b.as_ptr()).collect();
        ptrs_after.sort();
        assert_eq!(ptrs_after, ptrs_before);
        assert_eq!(dep.pending_bytes, 0);

        // Recover with a keyframe, then check that evicting the oldest pending
        // frame returns its buffer to the pool.
        let mut seq = 6;
        assert!(
            dep.push(&fragment_header(4, 0, key | FLAG_MARKER, seq), &[4], start)
                .is_some()
        );
        seq += 1;
        let original_ptrs: Vec<*const u8> = dep.pool.iter().map(|b| b.as_ptr()).collect();
        for id in 5..14u16 {
            assert!(
                dep.push(&fragment_header(id, 0, 0, seq), &[id as u8], start)
                    .is_none()
            );
            seq += 1;
        }
        assert_eq!(dep.pending.len(), 8);
        dep.reset();
        assert_eq!(dep.pending_bytes, 0);
        for ptr in original_ptrs {
            assert!(
                dep.pool.iter().any(|buf| buf.as_ptr() == ptr),
                "evicted/reset fragment buffer must be recycled"
            );
        }

        // Recover with a keyframe, then complete a non-key frame while an older
        // frame is still pending: the loss check must recycle all fragments.
        assert!(
            dep.push(
                &fragment_header(19, 0, key | FLAG_MARKER, seq),
                &[19],
                start
            )
            .is_some()
        );
        seq += 1;
        let pool_before = dep.pool.len();
        assert!(
            dep.push(&fragment_header(20, 0, 0, seq), &[1, 2], start)
                .is_none()
        );
        assert!(
            dep.push(&fragment_header(21, 0, 0, seq + 1), &[3, 4], start)
                .is_none()
        );
        assert!(
            dep.push(&fragment_header(21, 1, FLAG_MARKER, seq + 2), &[5], start)
                .is_none()
        );
        assert_eq!(dep.pool.len(), pool_before);
        assert_eq!(dep.pending_bytes, 0);
        // Older pending frame 20 plus the completed-but-lossy frame 21.
        assert_eq!(dep.stats().frames_dropped, 5);
    }

    #[test]
    fn out_of_order_duplicates_and_multiple_frames_share_the_pool() {
        let mut fragmenter = Fragmenter::new(1, 10);
        let mut dep = Depacketizer::with_max_payload(Duration::from_millis(30), 10);
        let now = Instant::now();
        let mut expected_pool = Vec::new();
        for (id, flags) in [(0u16, FLAG_KEY), (1, 0), (2, FLAG_KEY), (3, 0)] {
            let packets = fragmenter
                .split(Kind::Video, id, id, flags, &[id as u8; 25])
                .unwrap();
            // Out-of-order with duplicates before the completing fragment.
            let order: Vec<usize> = vec![2, 0, 2, 0, 1];
            let mut delivered = None;
            for index in order {
                let packet = &packets[index];
                delivered = dep.push(&packet.header, &packet.payload, now).or(delivered);
            }
            let frame = delivered.expect("frame should complete");
            assert_eq!(frame.data, [id as u8; 25]);
            assert_eq!(frame.id, id);
            assert_eq!(dep.pending_bytes, 0);
            expected_pool.push(frame.data.capacity());
        }
        assert_eq!(dep.stats().frames_delivered, 4);
        assert_eq!(dep.stats().frames_dropped, 0);
        assert_eq!(dep.pool.len(), 3);
        assert_eq!(dep.pending_bytes, 0);
        assert!(expected_pool.iter().all(|cap| *cap == 25));
    }

    #[test]
    fn oversized_fragments_are_refused() {
        let mut depacketizer = Depacketizer::with_max_payload(Duration::from_millis(30), 100);
        let now = Instant::now();
        let mut header = header(Kind::Video, FLAG_KEY | FLAG_MARKER);
        header.frag_index = 0;
        assert!(depacketizer.push(&header, &[0; 101], now).is_none());
        assert!(depacketizer.waiting_for_key());
        header.frame_id += 1;
        assert!(depacketizer.push(&header, &[7; 100], now).is_some());
    }

    #[test]
    fn frame_id_and_seq_wrap_are_handled() {
        assert!(!is_older_u16(5, 5));
        assert!(is_older_u16(4, 5));
        assert!(!is_older_u16(5, 4));
        assert!(is_older_u16(0x7FFE, 0x0001));
        assert!(!is_older_u16(0x0001, 0x7FFE));
        assert!(is_older_u16(0x7FFF, 0));

        let mut fragmenter = Fragmenter::new(1, 100);
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        for (id, flags) in [(0x7FFE, FLAG_KEY), (0x7FFF, 0), (0, 0), (1, FLAG_KEY)] {
            let packets = fragmenter
                .split(Kind::Video, id, 0, flags, &[id as u8; 50])
                .unwrap();
            let mut delivered = None;
            for packet in &packets {
                delivered = depacketizer
                    .push(&packet.header, &packet.payload, now)
                    .or(delivered);
            }
            let frame = delivered.expect("wrap-safe serial must deliver");
            assert_eq!(frame.id, id);
            assert_eq!(frame.data, [id as u8; 50]);
        }
        let stale = fragmenter
            .split(Kind::Video, 0x7FFF, 0, 0, &[0xFF; 50])
            .unwrap();
        assert!(
            depacketizer
                .push(&stale[0].header, &stale[0].payload, now)
                .is_none(),
            "stale wrapped frame must be ignored"
        );
    }

    #[test]
    fn seq_accounting_is_wrap_safe() {
        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        let mk = |seq: u32, frame_id: u16| Header {
            seq,
            frame_id,
            flags: FLAG_KEY | FLAG_MARKER,
            frag_index: 0,
            ..header(Kind::Video, 0)
        };
        assert!(
            depacketizer
                .push(&mk(MAX_MEDIA_SEQ - 2, 10), &[1], now)
                .is_some()
        );
        assert!(depacketizer.push(&mk(1, 11), &[2], now).is_some());
        assert_eq!(depacketizer.stats().packets_lost, 3);
        assert_eq!(depacketizer.stats().packets_late, 0);
        assert!(
            depacketizer
                .push(&mk(MAX_MEDIA_SEQ - 3, 10), &[3], now)
                .is_none()
        );
        assert_eq!(depacketizer.stats().packets_late, 1);
        assert_eq!(depacketizer.stats().packets_lost, 3);
    }

    #[test]
    fn audio_frames_fragment_out_of_order_and_recover_after_loss() {
        let mut fragmenter = Fragmenter::new(0x2ABC, 100);
        let data: Vec<u8> = (0..250).map(|i| (i * 17 % 251) as u8).collect();
        let packets = fragmenter
            .split(Kind::Audio, 7, 1234, FLAG_KEY, &data)
            .unwrap();
        assert_eq!(packets.len(), 3);
        assert!(packets.iter().all(|p| p.header.kind == Kind::Audio));

        let mut depacketizer = Depacketizer::new(Duration::from_millis(30));
        let now = Instant::now();
        let mut delivered = None;
        for index in [2usize, 0, 1] {
            let encoded = packets[index].encode();
            let decoded = Packet::decode(&encoded).unwrap();
            assert_eq!(decoded.header.kind, Kind::Audio);
            delivered = depacketizer
                .push(&decoded.header, &decoded.payload, now)
                .or(delivered);
        }
        let frame = delivered.expect("reordered audio fragments must reassemble");
        assert_eq!(frame.id, 7);
        assert_eq!(frame.ts16, 1234);
        assert!(frame.is_key());
        assert_eq!(frame.data, data);
        assert_eq!(depacketizer.stats().frames_delivered, 1);

        // Lose an audio packet and its fragments; the next KEY-marked Opus
        // packet is independently decodable and resumes delivery.
        let lost = fragmenter
            .split(Kind::Audio, 8, 1300, FLAG_KEY, &[0x44; 250])
            .unwrap();
        assert!(
            depacketizer
                .push(&lost[0].header, &lost[0].payload, now)
                .is_none()
        );
        assert!(depacketizer.poll(now + Duration::from_millis(31)));
        let next = fragmenter
            .split(Kind::Audio, 9, 1400, FLAG_KEY, &[0x55; 32])
            .unwrap();
        let frame = depacketizer
            .push(&next[0].header, &next[0].payload, now)
            .expect("next key-marked audio frame must recover");
        assert_eq!(frame.id, 9);
        assert_eq!(frame.data, [0x55; 32]);
        assert!(!depacketizer.waiting_for_key());
    }

    #[test]
    fn ts16_extension_handles_90khz_wrap() {
        assert_eq!(extend_ts16(0xFFF0, 0x0010), 0x10010);
        assert_eq!(extend_ts16(0x0010, 0xFFF0), 0);
        let frame = Frame {
            id: 1,
            ts16: 0x0010,
            flags: 0,
            data: vec![],
        };
        assert_eq!(frame.pts90(Some(0xFFF0)), 0x10010);
        assert_eq!(frame.pts90(None), 0x0010);
    }
}
