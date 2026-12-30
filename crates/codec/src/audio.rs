use ffmpeg::ChannelLayout;
use ffmpeg::Dictionary;
use ffmpeg::codec::Id;
use ffmpeg::codec::decoder::Audio as FfmpegAudio;
use ffmpeg::codec::packet::Mut as _;
use ffmpeg::frame;
use ffmpeg::util::format::Sample;

use crate::{Error, Result};

/// Sample rate produced by [`AudioDecoder`].
pub const OPUS_SAMPLE_RATE: u32 = 48_000;
/// Channel count produced by [`AudioDecoder`].
pub const OPUS_CHANNELS: u16 = 1;

/// One decoded mono audio frame at [`OPUS_SAMPLE_RATE`].
#[derive(Clone, Debug, PartialEq)]
pub struct AudioFrame {
    samples: Vec<f32>,
    pts: Option<i64>,
}

impl AudioFrame {
    /// Presentation timestamp of the input Opus packet.
    pub fn pts(&self) -> Option<i64> {
        self.pts
    }

    /// Mono f32 PCM samples in `[-1.0, 1.0]`.
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    /// Consumes the frame and returns its mono f32 PCM samples.
    pub fn into_samples(self) -> Vec<f32> {
        self.samples
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

/// Software Opus decoder configured for 48 kHz mono output.
///
/// Each call to [`Self::push`] accepts one raw Opus packet (not an Ogg/WebM
/// container) and returns zero or more decoded PCM frames. The packet's `pts`
/// is carried onto every frame emitted for it.
pub struct AudioDecoder {
    decoder: FfmpegAudio,
    finished: bool,
    /// Reusable refcounted packet buffer, matching [`crate::Decoder`].
    packet: ffmpeg::Packet,
    packet_capacity: usize,
}

impl AudioDecoder {
    /// Opens the FFmpeg Opus decoder for 48 kHz mono PCM output.
    pub fn new() -> Result<Self> {
        Self::open(None)
    }

    /// Opens the FFmpeg Opus decoder using an `OpusHead` identification header.
    ///
    /// The header must describe a mono stream (mapping family 0). FFmpeg
    /// applies its pre-skip; a container's final end trimming is not available
    /// from `OpusHead` alone and remains the caller's concern.
    pub fn with_extradata(extradata: &[u8]) -> Result<Self> {
        validate_opus_head(extradata)?;
        Self::open(Some(extradata))
    }

    fn open(extradata: Option<&[u8]>) -> Result<Self> {
        ffmpeg::init()?;
        let found = ffmpeg::codec::decoder::find(Id::OPUS).ok_or(Error::OpusUnavailable)?;
        let mut context = ffmpeg::codec::context::Context::new();
        unsafe {
            let ctx = context.as_mut_ptr();
            (*ctx).sample_rate = OPUS_SAMPLE_RATE as libc::c_int;
            (*ctx).ch_layout = ChannelLayout::MONO.into();
            (*ctx).request_sample_fmt =
                Sample::F32(ffmpeg::util::format::sample::Type::Planar).into();
        }
        if let Some(header) = extradata {
            context.set_extradata(Some(header));
        }
        let mut decoder = context.decoder();
        decoder.set_packet_time_base(ffmpeg::Rational::new(1, OPUS_SAMPLE_RATE as i32));
        let decoder = decoder.open_as_with(found, Dictionary::new())?.audio()?;
        Ok(Self {
            decoder,
            finished: false,
            packet: ffmpeg::Packet::empty(),
            packet_capacity: 0,
        })
    }

    /// Decoder output sample rate in Hz (always 48 kHz).
    pub fn sample_rate(&self) -> u32 {
        self.decoder.rate()
    }

    /// Decoder output channel count (always mono).
    pub fn channels(&self) -> u16 {
        self.decoder.channels()
    }

    /// Decodes one raw Opus packet with timestamp `pts`.
    pub fn push(&mut self, data: &[u8], pts: i64) -> Result<Vec<AudioFrame>> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        // A decoder may keep a reference to the packet buffer; only overwrite
        // the scratch packet when its refcount is exactly one.
        let writable = unsafe {
            let ptr = self.packet.as_mut_ptr();
            !(*ptr).buf.is_null()
                && (*ptr).side_data_elems == 0
                && ffmpeg::ffi::av_buffer_is_writable((*ptr).buf) == 1
        };
        if !writable || self.packet_capacity < data.len() {
            self.packet = ffmpeg::Packet::new(data.len());
            self.packet_capacity = data.len();
        }
        let packet = &mut self.packet;
        unsafe {
            let ptr = packet.as_mut_ptr();
            (*ptr).size = data.len() as libc::c_int;
            // FFmpeg bitstream readers may overread up to
            // AV_INPUT_BUFFER_PADDING_SIZE bytes; keep that tail zeroed.
            if !(*ptr).data.is_null() {
                std::ptr::write_bytes(
                    (*ptr).data.add(data.len()),
                    0,
                    ffmpeg::ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize,
                );
            }
        }
        match packet.data_mut() {
            Some(buffer) => buffer.copy_from_slice(data),
            None => return Ok(Vec::new()),
        }
        packet.set_pts(Some(pts));
        unsafe {
            let ptr = packet.as_mut_ptr();
            (*ptr).dts = ffmpeg::ffi::AV_NOPTS_VALUE;
            (*ptr).flags = 0;
            (*ptr).duration = 0;
            (*ptr).pos = -1;
            (*ptr).stream_index = 0;
        }
        match self.decoder.send_packet(packet) {
            Ok(()) => {
                let frames = drain_raw(&mut self.decoder)?;
                convert(frames, Some(pts))
            }
            Err(err) if is_again(&err) => {
                let mut frames = convert(drain_raw(&mut self.decoder)?, None)?;
                self.decoder.send_packet(packet)?;
                frames.extend(convert(drain_raw(&mut self.decoder)?, Some(pts))?);
                Ok(frames)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Non-terminal reset for discontinuities, without sending EOF.
    pub fn reset(&mut self) -> Result<()> {
        let _ = drain_raw(&mut self.decoder);
        self.decoder.flush();
        self.finished = false;
        Ok(())
    }

    /// Terminal finish: sends EOF and drains buffered PCM frames.
    pub fn flush(&mut self) -> Result<Vec<AudioFrame>> {
        if !self.finished {
            self.decoder.send_eof()?;
            self.finished = true;
        }
        convert(drain_raw(&mut self.decoder)?, None)
    }
}

fn validate_opus_head(extradata: &[u8]) -> Result<()> {
    if extradata.len() < 19 || &extradata[..8] != b"OpusHead" {
        return Err(Error::InvalidOpusHead(
            "expected a complete OpusHead header",
        ));
    }
    if extradata[8] >> 4 != 0 {
        return Err(Error::InvalidOpusHead("unsupported OpusHead version"));
    }
    let channels = extradata[9];
    if channels != 1 {
        return Err(Error::UnsupportedAudioChannels(u16::from(channels)));
    }
    if extradata[18] != 0 {
        return Err(Error::InvalidOpusHead(
            "only Opus mapping family 0 is supported",
        ));
    }
    Ok(())
}

fn drain_raw(decoder: &mut FfmpegAudio) -> Result<Vec<frame::Audio>> {
    let mut frames = Vec::new();
    loop {
        let mut holder = frame::Audio::empty();
        match decoder.receive_frame(&mut holder) {
            Ok(()) => frames.push(holder),
            Err(err) if is_again(&err) || matches!(err, ffmpeg::Error::Eof) => break,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(frames)
}

fn convert(frames: Vec<frame::Audio>, pts: Option<i64>) -> Result<Vec<AudioFrame>> {
    frames
        .iter()
        .map(|frame| {
            let mut converted = convert_frame(frame)?;
            if let Some(pts) = pts {
                converted.pts = Some(pts);
            }
            Ok(converted)
        })
        .collect()
}

fn convert_frame(frame: &frame::Audio) -> Result<AudioFrame> {
    if frame.channels() != OPUS_CHANNELS {
        return Err(Error::UnsupportedAudioChannels(frame.channels()));
    }
    let samples = match frame.format() {
        Sample::F32(ffmpeg::util::format::sample::Type::Planar)
        | Sample::F32(ffmpeg::util::format::sample::Type::Packed) => {
            frame.plane::<f32>(0)[..frame.samples()].to_vec()
        }
        Sample::I16(ffmpeg::util::format::sample::Type::Planar)
        | Sample::I16(ffmpeg::util::format::sample::Type::Packed) => frame.plane::<i16>(0)
            [..frame.samples()]
            .iter()
            .map(|sample| f32::from(*sample) / 32_768.0)
            .collect(),
        format => return Err(Error::UnsupportedAudioFormat(format)),
    };
    Ok(AudioFrame {
        samples,
        pts: frame.pts(),
    })
}

fn is_again(err: &ffmpeg::Error) -> bool {
    matches!(err, ffmpeg::Error::Other { errno } if *errno == libc::EAGAIN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpeg::util::format::sample::Type;

    #[test]
    fn converts_planar_float_frames() {
        let mut frame = frame::Audio::new(Sample::F32(Type::Planar), 4, ChannelLayout::MONO);
        frame
            .plane_mut::<f32>(0)
            .copy_from_slice(&[0.0, 0.25, -0.5, 1.0]);
        frame.set_pts(Some(7));
        let converted = convert_frame(&frame).unwrap();
        assert_eq!(converted.pts(), Some(7));
        assert_eq!(converted.samples(), &[0.0, 0.25, -0.5, 1.0]);
    }

    #[test]
    fn converts_packed_i16_frames() {
        let mut frame = frame::Audio::new(Sample::I16(Type::Packed), 3, ChannelLayout::MONO);
        frame
            .plane_mut::<i16>(0)
            .copy_from_slice(&[0, 16_384, -32_768]);
        let converted = convert_frame(&frame).unwrap();
        assert_eq!(converted.samples(), &[0.0, 0.5, -1.0]);
    }

    #[test]
    fn rejects_non_mono_frames() {
        let mut frame = frame::Audio::new(Sample::F32(Type::Planar), 4, ChannelLayout::STEREO);
        frame.plane_mut::<f32>(0).fill(0.0);
        frame.plane_mut::<f32>(1).fill(0.0);
        assert!(matches!(
            convert_frame(&frame),
            Err(Error::UnsupportedAudioChannels(2))
        ));
    }

    #[test]
    fn validates_mono_opus_head() {
        let header = [
            b'O', b'p', b'u', b's', b'H', b'e', b'a', b'd', 1, 1, 0x38, 0x01, 0x80, 0xbb, 0x00,
            0x00, 0, 0, 0,
        ];
        assert!(validate_opus_head(&header).is_ok());
        assert!(matches!(
            validate_opus_head(&header[..18]),
            Err(Error::InvalidOpusHead(_))
        ));
        let mut stereo = header;
        stereo[9] = 2;
        assert!(matches!(
            validate_opus_head(&stereo),
            Err(Error::UnsupportedAudioChannels(2))
        ));
        let mut mapping = header;
        mapping[18] = 1;
        assert!(matches!(
            validate_opus_head(&mapping),
            Err(Error::InvalidOpusHead(_))
        ));
    }
}
