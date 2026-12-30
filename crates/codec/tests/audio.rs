use shuttercast_codec::{AudioDecoder, OPUS_CHANNELS, OPUS_SAMPLE_RATE};

// 20 ms mono Opus packets encoding a 440 Hz sine at 48 kHz / 32 kbps.
// Generated once with libopus and embedded so the tests need no fixtures,
// network access, or external tools.
const PACKETS: [&[u8]; 4] = [
    &[
        0x78, 0x81, 0x7b, 0xc6, 0x11, 0x76, 0xf4, 0x75, 0x00, 0x00, 0x07, 0x8e, 0xca, 0x69, 0xdb,
        0xbb, 0xcc, 0x48, 0xdc, 0x16, 0xbd, 0x9b, 0xd3, 0x58, 0x27, 0x78, 0x93, 0xbc, 0x37, 0x44,
        0x5e, 0xcf, 0x2d, 0x97, 0x00, 0x69, 0x80, 0x11, 0x80, 0x2c, 0x03, 0x38, 0xab, 0x45, 0x61,
        0xfd, 0x89, 0xb7, 0x7e, 0x0d, 0x17, 0xbf, 0x20, 0xa5, 0x2b, 0xb5, 0xea, 0x2b, 0x5e, 0xd3,
        0xa7, 0x48, 0xd1, 0x18, 0xf2, 0x0b, 0x5c, 0x01, 0x4f, 0x5f, 0xa1, 0x96, 0x21, 0xae, 0xde,
        0xe0, 0x53, 0x00, 0xd6, 0x65, 0x65, 0x3f, 0x1f, 0xa6, 0xcb, 0xb9, 0x77, 0xbf, 0x97, 0x62,
        0xc1, 0x12, 0xcf, 0x8d, 0xc2, 0x7d, 0xfd, 0x00, 0x80, 0xff, 0xfa, 0xc6, 0x88, 0xb6, 0xde,
        0x10, 0xb8, 0x4f, 0xc6, 0x23, 0x6b, 0xea, 0x87, 0xc9, 0x05,
    ],
    &[
        0x78, 0x9e, 0x1e, 0xa1, 0xe7, 0xfc, 0x95, 0x4d, 0x4e, 0xaa, 0x18, 0x0a, 0xca, 0x5d, 0x07,
        0x64, 0x44, 0x34, 0x94, 0x45, 0x3e, 0x66, 0x66, 0xca, 0x44, 0xed, 0x1f, 0x0d, 0x44, 0x6b,
        0xf3, 0x4f, 0xcc, 0xa5, 0x55, 0x45, 0x41, 0x9e, 0xb4, 0xf3, 0xfc, 0x13, 0x38, 0x65, 0x79,
        0xed, 0x99, 0xf0, 0x1b, 0x7f, 0xbd, 0x3c, 0x92, 0x73, 0xd5, 0xee, 0x8f, 0xeb, 0xab, 0x76,
        0x32, 0xa5, 0xf4, 0xa1, 0x0c, 0x35, 0xbe, 0xab, 0xbb, 0x61, 0x99, 0xbf, 0xbd,
    ],
    &[
        0x78, 0x99, 0xc2, 0x5f, 0x75, 0x9c, 0xfc, 0x4b, 0x3a, 0x45, 0xab, 0x5a, 0x7e, 0x7d, 0x7b,
        0x37, 0x7c, 0x02, 0xb4, 0x4a, 0x61, 0xf0, 0x89, 0x27, 0x87, 0xce, 0x50, 0xfb, 0xe3, 0xc3,
        0x04, 0xcb, 0xaf, 0x99, 0x64, 0x7c, 0x17, 0x1a, 0x33, 0x8d, 0xeb, 0xae, 0xba, 0x19, 0x9b,
        0xdb, 0xe1, 0xd7, 0x19, 0xb5, 0xc8, 0xa1, 0x79, 0xd6, 0x1c, 0xb3, 0x68, 0xe5, 0x2b, 0x25,
        0x98, 0x0c, 0x5c, 0xbd, 0x64, 0x08, 0x11, 0xbb, 0x14, 0xd0, 0xbb, 0x08, 0x0d, 0xf9, 0xff,
        0xdb, 0x05,
    ],
    &[
        0x78, 0x06, 0x30, 0x66, 0x81, 0x73, 0xc6, 0xc0, 0x49, 0xb8, 0xcb, 0xca, 0x44, 0x98, 0x89,
        0x1e, 0x7a, 0xb4, 0x28, 0xd1, 0xd0, 0x02, 0x42, 0xb9, 0x24, 0x40, 0x87, 0xf4, 0x96, 0x19,
        0x70, 0x95, 0x5b, 0xad, 0xb9, 0x80, 0x86, 0xa8, 0x04, 0xcd, 0x4f, 0xd5, 0x87, 0x8a, 0x4c,
        0x37, 0x5e, 0x14, 0xdd, 0x81, 0x84, 0xcd, 0x65, 0x75, 0x21,
    ],
];

// OpusHead for mono 48 kHz input with pre-skip 312 samples, matching PACKETS.
const OPUS_HEAD: [u8; 19] = [
    b'O', b'p', b'u', b's', b'H', b'e', b'a', b'd', 1, 1, 0x38, 0x01, 0x80, 0xbb, 0x00, 0x00, 0x00,
    0x00, 0x00,
];

// First samples after the 312-sample pre-skip, matching FFmpeg's reference
// decode of these packets.
const REFERENCE_PREFIX: [f32; 8] = [
    0.004_200_844,
    0.011_096_876,
    0.018_989_632,
    0.026_068_708,
    0.033_087_704,
    0.038_975_697,
    0.045_134_105,
    0.050_691_24,
];

#[test]
fn reports_the_fixed_output_format() {
    let decoder = AudioDecoder::new().expect("Opus decoder is available");
    assert_eq!(decoder.sample_rate(), OPUS_SAMPLE_RATE);
    assert_eq!(decoder.channels(), OPUS_CHANNELS);
    assert_eq!(OPUS_SAMPLE_RATE, 48_000);
    assert_eq!(OPUS_CHANNELS, 1);
}

#[test]
fn decoder_and_frames_can_move_to_an_audio_thread() {
    fn assert_send<T: Send>() {}
    assert_send::<AudioDecoder>();
    assert_send::<shuttercast_codec::AudioFrame>();
}

#[test]
fn decodes_every_fixture_packet_to_20ms_of_mono_pcm() {
    let mut decoder = AudioDecoder::new().unwrap();
    let mut all = Vec::new();
    for (index, packet) in PACKETS.iter().enumerate() {
        let frames = decoder.push(packet, index as i64).unwrap();
        assert_eq!(frames.len(), 1, "one Opus packet decodes to one frame");
        let frame = &frames[0];
        assert_eq!(frame.pts(), Some(index as i64));
        assert_eq!(frame.len(), 960, "20 ms at 48 kHz");
        assert!(!frame.is_empty());
        let samples = frame.samples();
        assert!(samples.iter().all(|sample| sample.is_finite()));
        let peak = samples
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        assert!(
            peak > 0.05,
            "decoded sine should have audible energy, peak {peak}"
        );
        all.extend_from_slice(samples);
    }
    assert!(decoder.flush().unwrap().is_empty());
    assert_eq!(all.len(), PACKETS.len() * 960);
    for (decoded, expected) in all[312..320].iter().zip(REFERENCE_PREFIX) {
        assert!(
            (decoded - expected).abs() < 1e-5,
            "decoded {decoded} differs from reference {expected}"
        );
    }
}

#[test]
fn opus_head_trims_pre_skip_from_the_first_decoded_frame() {
    let mut decoder = AudioDecoder::with_extradata(&OPUS_HEAD).unwrap();
    let frames = decoder.push(PACKETS[0], 42).unwrap();
    assert_eq!(frames.len(), 1);
    let first = &frames[0];
    assert_eq!(first.pts(), Some(42));
    assert_eq!(first.len(), 960 - 312);
    for (decoded, expected) in first.samples()[..8].iter().zip(REFERENCE_PREFIX) {
        assert!(
            (decoded - expected).abs() < 1e-5,
            "decoded {decoded} differs from reference {expected}"
        );
    }
    for (index, packet) in PACKETS.iter().enumerate().skip(1) {
        let frames = decoder.push(packet, index as i64).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 960);
    }
    assert_eq!(decoder.flush().unwrap().len(), 0);
}

#[test]
fn rejects_non_mono_or_malformed_opus_head() {
    let mut stereo = OPUS_HEAD;
    stereo[9] = 2;
    assert!(AudioDecoder::with_extradata(&stereo).is_err());
    assert!(AudioDecoder::with_extradata(b"not opus").is_err());
}

#[test]
fn reset_keeps_the_decoder_usable_for_later_packets() {
    let mut decoder = AudioDecoder::new().unwrap();
    for packet in &PACKETS[..2] {
        assert_eq!(decoder.push(packet, 0).unwrap().len(), 1);
    }
    decoder.reset().unwrap();
    for (index, packet) in PACKETS.iter().enumerate() {
        let frames = decoder.push(packet, index as i64).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), 960);
        assert_eq!(frames[0].pts(), Some(index as i64));
    }
    assert!(decoder.flush().unwrap().is_empty());
}

#[test]
fn flush_is_terminal_and_idempotent() {
    let mut decoder = AudioDecoder::new().unwrap();
    assert_eq!(decoder.push(PACKETS[0], 0).unwrap().len(), 1);
    assert!(decoder.flush().unwrap().is_empty());
    assert!(decoder.flush().unwrap().is_empty());
}

#[test]
fn empty_packet_is_a_noop() {
    let mut decoder = AudioDecoder::new().unwrap();
    assert!(decoder.push(&[], 0).unwrap().is_empty());
    assert_eq!(decoder.push(PACKETS[0], 1).unwrap()[0].len(), 960);
}
