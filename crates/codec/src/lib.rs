mod audio;
mod converter;
mod decoder;

pub use audio::{AudioDecoder, AudioFrame, OPUS_CHANNELS, OPUS_SAMPLE_RATE};
pub use converter::{Converter, Scalers};
pub use decoder::{Codec, Decoder, hardware_acceleration_name};
pub use ffmpeg::frame::Video as VideoFrame;
pub use ffmpeg::util::format::Pixel as PixelFormat;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("ffmpeg error: {0}")]
    Ffmpeg(#[from] ffmpeg::Error),
    #[error("hardware acceleration is required but unavailable: {0}")]
    HardwareAcceleration(String),
    #[error("the codec {0:?} is not available in this FFmpeg build")]
    Unavailable(Codec),
    #[error("pixel format {0:?} cannot be written as packed bytes")]
    UnsupportedFormat(PixelFormat),
    #[error("rotation must be a multiple of 90 degrees, got {0}")]
    InvalidRotation(u16),
    #[error("the Opus decoder is not available in this FFmpeg build")]
    OpusUnavailable,
    #[error("expected mono audio, got {0} channels")]
    UnsupportedAudioChannels(u16),
    #[error("unsupported audio sample format {0:?}")]
    UnsupportedAudioFormat(ffmpeg::util::format::Sample),
    #[error("invalid OpusHead extradata: {0}")]
    InvalidOpusHead(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn h264_access_units(data: &[u8]) -> Vec<&[u8]> {
    let codes = start_codes(data);
    let mut units = Vec::new();
    let mut current: Option<usize> = None;
    let mut current_has_vcl = false;
    for (index, &(code_start, payload_start)) in codes.iter().enumerate() {
        let end = codes.get(index + 1).map_or(data.len(), |next| next.0);
        if payload_start >= end {
            continue;
        }
        let nal = &data[payload_start..end];
        let is_vcl = matches!(nal[0] & 0x1f, 1..=5);
        let starts_picture =
            is_vcl && !matches!(first_mb_in_slice(nal), Some(macroblock) if macroblock > 0);
        if let Some(start) = current
            && current_has_vcl
            && (starts_picture || !is_vcl)
        {
            units.push(&data[start..code_start]);
            current = None;
            current_has_vcl = false;
        }
        current.get_or_insert(code_start);
        current_has_vcl |= is_vcl;
    }
    if let Some(start) = current {
        units.push(&data[start..]);
    }
    units
}

fn first_mb_in_slice(nal: &[u8]) -> Option<u32> {
    let mut rbsp = [0u8; 8];
    let mut len = 0;
    let mut zeros = 0;
    for &byte in nal.iter().skip(1) {
        if len == rbsp.len() {
            break;
        }
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        rbsp[len] = byte;
        len += 1;
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    let mut bit = 0;
    let bit_at = |index: usize| (rbsp[index / 8] >> (7 - index % 8)) & 1;
    let mut leading = 0;
    while bit < len * 8 && bit_at(bit) == 0 {
        leading += 1;
        bit += 1;
        if leading > 16 {
            return None;
        }
    }
    if bit >= len * 8 {
        return None;
    }
    bit += 1;
    let mut value = 1u32;
    for _ in 0..leading {
        if bit >= len * 8 {
            return None;
        }
        value = (value << 1) | u32::from(bit_at(bit));
        bit += 1;
    }
    Some(value - 1)
}

fn start_codes(data: &[u8]) -> Vec<(usize, usize)> {
    let mut codes = Vec::new();
    let mut index = 0;
    while index + 2 < data.len() {
        if data[index] == 0 && data[index + 1] == 0 && data[index + 2] == 1 {
            let code_start = if index > 0 && data[index - 1] == 0 {
                index - 1
            } else {
                index
            };
            codes.push((code_start, index + 3));
            index += 3;
        } else {
            index += 1;
        }
    }
    codes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_units_group_parameter_sets_with_their_slice() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3, 0, 0, 0, 1, 0x41, 4, 0, 0,
            1, 0x41, 5, 0, 0, 0, 1, 0x67, 6, 0, 0, 1, 0x65, 7,
        ];
        let units = h264_access_units(&stream);
        assert_eq!(units.len(), 4);
        assert_eq!(units[0], &stream[0..17]);
        assert_eq!(units[1], &stream[17..23]);
        assert_eq!(units[2], &stream[23..28]);
        assert_eq!(units[3], &stream[28..]);
    }

    #[test]
    fn slices_of_one_picture_stay_together() {
        let stream = [
            0, 0, 1, 0x65, 0x80, 0, 0, 1, 0x65, 0x40, 0, 0, 1, 0x41, 0x80, 0, 0, 1, 0x41, 0x60, 0,
            0, 1, 0x41, 0x80,
        ];
        let units = h264_access_units(&stream);
        assert_eq!(units.len(), 3);
        assert_eq!(units[0], &stream[0..10]);
        assert_eq!(units[1], &stream[10..20]);
        assert_eq!(units[2], &stream[20..]);
    }

    #[test]
    fn first_mb_is_read_as_an_exp_golomb_code() {
        assert_eq!(first_mb_in_slice(&[0x65, 0x80]), Some(0));
        assert_eq!(first_mb_in_slice(&[0x65, 0x40]), Some(1));
        assert_eq!(first_mb_in_slice(&[0x65, 0x60]), Some(2));
        assert_eq!(first_mb_in_slice(&[0x65, 0x20]), Some(3));
        assert_eq!(first_mb_in_slice(&[0x65, 0x00, 0x00, 0x03, 0x80]), None);
        assert_eq!(first_mb_in_slice(&[0x65]), None);
        assert_eq!(first_mb_in_slice(&[0x65, 0x00]), None);
    }

    #[test]
    fn empty_and_prefix_free_input_is_handled() {
        assert!(h264_access_units(&[]).is_empty());
        assert!(h264_access_units(&[1, 2, 3]).is_empty());
        assert_eq!(h264_access_units(&[0, 0, 1, 0x41, 0x80]).len(), 1);
    }
}
