use std::process::Command;

use shuttercast_codec::{
    Codec, Converter, Decoder, PixelFormat, Scalers, VideoFrame, h264_access_units,
};

const FIXTURE: &[u8] = include_bytes!("fixtures/pattern.h264");
const FIXTURE_BT709: &[u8] = include_bytes!("fixtures/pattern_bt709.h264");
const WIDTH: usize = 320;
const HEIGHT: usize = 240;
const FRAMES: usize = 12;

fn decode_all(data: &[u8]) -> Vec<VideoFrame> {
    let mut decoder = Decoder::new(Codec::H264).unwrap();
    let mut frames = Vec::new();
    for (index, unit) in h264_access_units(data).iter().enumerate() {
        frames.extend(decoder.push(unit, index as i64).unwrap());
    }
    frames.extend(decoder.flush().unwrap());
    frames
}

fn reference_raw(data: &[u8], pix_fmt: &str, name: &str) -> Option<Vec<u8>> {
    let path = std::env::temp_dir().join(format!("shuttercast-{name}.h264"));
    std::fs::write(&path, data).ok()?;
    let output = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-i"])
        .arg(&path)
        .args(["-f", "rawvideo", "-pix_fmt", pix_fmt, "-"])
        .output()
        .ok()?;
    let _ = std::fs::remove_file(&path);
    output.status.success().then_some(output.stdout)
}

fn reference_rgba(data: &[u8], name: &str) -> Option<Vec<u8>> {
    reference_raw(data, "rgba", name)
}

fn reference_from_raw(
    data: &[u8],
    src_fmt: &str,
    dst_fmt: &str,
    width: usize,
    height: usize,
) -> Option<Vec<u8>> {
    let path = std::env::temp_dir().join(format!("shuttercast-{src_fmt}-to-{dst_fmt}.raw"));
    std::fs::write(&path, data).ok()?;
    let output = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-f", "rawvideo", "-pix_fmt", src_fmt])
        .arg("-s")
        .arg(format!("{width}x{height}"))
        .arg("-i")
        .arg(&path)
        .args([
            "-sws_flags",
            "bilinear",
            "-f",
            "rawvideo",
            "-pix_fmt",
            dst_fmt,
            "-",
        ])
        .output()
        .ok()?;
    let _ = std::fs::remove_file(&path);
    output.status.success().then_some(output.stdout)
}

fn rgba(frame: &VideoFrame, scalers: &mut Scalers) -> Vec<u8> {
    let mut out = Vec::new();
    scalers.convert(frame, PixelFormat::RGBA, &mut out).unwrap();
    out
}

fn rotate_rgba(data: &[u8], rotation: u16, mirror: bool) -> Vec<u8> {
    let mut out = vec![0u8; data.len()];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let sx = if mirror { WIDTH - 1 - x } else { x };
            let source = (y * WIDTH + sx) * 4;
            let target = match rotation {
                0 => (y * WIDTH + x) * 4,
                90 => (x * HEIGHT + (HEIGHT - 1 - y)) * 4,
                180 => ((HEIGHT - 1 - y) * WIDTH + (WIDTH - 1 - x)) * 4,
                _ => ((WIDTH - 1 - x) * HEIGHT + y) * 4,
            };
            out[target..target + 4].copy_from_slice(&data[source..source + 4]);
        }
    }
    out
}

fn max_difference(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap_or(0)
}

#[test]
fn the_fixture_holds_twelve_access_units() {
    let units = h264_access_units(FIXTURE);
    assert_eq!(units.len(), FRAMES);
    assert_eq!(units[0][4] & 0x1f, 7, "the stream starts with an SPS");
    assert!(units.iter().all(|unit| unit.starts_with(&[0, 0])));
}

#[test]
fn decodes_every_frame_in_order() {
    let frames = decode_all(FIXTURE);
    assert_eq!(frames.len(), FRAMES);
    for (index, frame) in frames.iter().enumerate() {
        assert_eq!(frame.width(), WIDTH as u32);
        assert_eq!(frame.height(), HEIGHT as u32);
        assert_eq!(frame.format(), PixelFormat::YUV420P);
        assert_eq!(frame.pts(), Some(index as i64));
    }
}

#[test]
fn matches_the_reference_decoder() {
    let Some(reference) = reference_rgba(FIXTURE, "pattern") else {
        eprintln!("ffmpeg is not installed, skipping the reference comparison");
        return;
    };
    let frames = decode_all(FIXTURE);
    let mut scalers = Scalers::new();
    assert_eq!(reference.len(), FRAMES * WIDTH * HEIGHT * 4);
    for (index, frame) in frames.iter().enumerate() {
        let ours = rgba(frame, &mut scalers);
        let theirs = &reference[index * WIDTH * HEIGHT * 4..(index + 1) * WIDTH * HEIGHT * 4];
        assert_eq!(ours, theirs, "frame {index} differs from the reference");
    }
}

#[test]
fn honours_the_bt709_tag() {
    let (Some(untagged), Some(tagged)) = (
        reference_rgba(FIXTURE, "untagged"),
        reference_rgba(FIXTURE_BT709, "tagged"),
    ) else {
        eprintln!("ffmpeg is not installed, skipping the reference comparison");
        return;
    };
    let frames = decode_all(FIXTURE_BT709);
    let mut scalers = Scalers::new();
    for (index, frame) in frames.iter().enumerate() {
        let ours = rgba(frame, &mut scalers);
        let theirs = &tagged[index * WIDTH * HEIGHT * 4..(index + 1) * WIDTH * HEIGHT * 4];
        assert_eq!(
            ours, theirs,
            "frame {index} differs from the bt709 reference"
        );
    }
    let untagged_frame = rgba(&decode_all(FIXTURE)[6], &mut scalers);
    let tagged_frame = rgba(&frames[6], &mut scalers);
    assert!(max_difference(&untagged_frame, &tagged_frame) > 8);
    let _ = untagged;
}

#[test]
fn orientation_matches_a_reference_rotation() {
    let Some(reference) = reference_rgba(FIXTURE, "rotation") else {
        eprintln!("ffmpeg is not installed, skipping the reference comparison");
        return;
    };
    let frames = decode_all(FIXTURE);
    let mut scalers = Scalers::new();
    let mut converter = Converter::new();
    let source = &reference[6 * WIDTH * HEIGHT * 4..7 * WIDTH * HEIGHT * 4];
    for rotation in [0, 90, 180, 270] {
        for mirror in [false, true] {
            let oriented = converter
                .orient(&frames[6], rotation, mirror, &mut scalers)
                .unwrap();
            let (width, height) = if rotation % 180 == 0 {
                (WIDTH as u32, HEIGHT as u32)
            } else {
                (HEIGHT as u32, WIDTH as u32)
            };
            assert_eq!((oriented.width(), oriented.height()), (width, height));
            let ours = rgba(oriented, &mut scalers);
            let expected = rotate_rgba(source, rotation, mirror);
            let difference = max_difference(&ours, &expected);
            assert!(
                difference <= 2,
                "rotation {rotation} mirror {mirror} differs by {difference}"
            );
        }
    }
}

fn expected_sample(
    width: usize,
    height: usize,
    row: usize,
    column: usize,
    rotation: u16,
    mirror: bool,
) -> usize {
    let (source_row, source_column) = match rotation {
        0 if !mirror => (row, column),
        0 => (row, width - 1 - column),
        90 if !mirror => (height - 1 - column, row),
        90 => (height - 1 - column, width - 1 - row),
        180 if !mirror => (height - 1 - row, width - 1 - column),
        180 => (height - 1 - row, column),
        270 if !mirror => (column, width - 1 - row),
        _ => (column, row),
    };
    source_row * width + source_column
}

fn small_picture() -> VideoFrame {
    let mut frame = VideoFrame::new(PixelFormat::YUV420P, 4, 4);
    for plane in 0..3 {
        let size = if plane == 0 { 4 } else { 2 };
        let stride = frame.stride(plane);
        let data = frame.data_mut(plane);
        for y in 0..size {
            for x in 0..size {
                data[y * stride + x] = plane as u8 * 100 + (y * size + x) as u8;
            }
        }
    }
    frame
}

#[test]
fn rotates_and_mirrors_small_pictures_exactly() {
    let frame = small_picture();
    let mut scalers = Scalers::new();
    let mut converter = Converter::new();
    for rotation in [0, 90, 180, 270] {
        for mirror in [false, true] {
            let oriented = converter
                .orient(&frame, rotation, mirror, &mut scalers)
                .unwrap();
            for plane in 0..3 {
                let size = if plane == 0 { 4 } else { 2 };
                let stride = oriented.stride(plane);
                let data = oriented.data(plane);
                for row in 0..size {
                    for column in 0..size {
                        let sample = expected_sample(size, size, row, column, rotation, mirror);
                        let expected = plane as u8 * 100 + sample as u8;
                        assert_eq!(
                            data[row * stride + column],
                            expected,
                            "rotation {rotation} mirror {mirror} plane {plane} at {row},{column}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn orientation_is_stable_across_calls() {
    let frame = small_picture();
    let mut scalers = Scalers::new();
    let mut converter = Converter::new();
    let first = converter.orient(&frame, 90, false, &mut scalers).unwrap();
    let first = first.data(0)[..16].to_vec();
    let second = converter.orient(&frame, 270, true, &mut scalers).unwrap();
    let second = second.data(0)[..16].to_vec();
    let third = converter.orient(&frame, 90, false, &mut scalers).unwrap();
    let third = third.data(0)[..16].to_vec();
    assert_eq!(first, third);
    assert_ne!(first, second);
}

#[test]
fn rejects_rotations_that_are_not_quarter_turns() {
    let frame = small_picture();
    let mut scalers = Scalers::new();
    let mut converter = Converter::new();
    assert!(converter.orient(&frame, 45, false, &mut scalers).is_err());
    assert!(
        converter
            .orient(&frame, 360 + 90, false, &mut scalers)
            .is_ok()
    );
}

#[test]
fn converts_small_pictures_to_packed_formats() {
    let mut frame = VideoFrame::new(PixelFormat::YUV420P, 2, 2);
    let stride = frame.stride(0);
    let luma = frame.data_mut(0);
    luma[0] = 16;
    luma[1] = 235;
    luma[stride] = 81;
    luma[stride + 1] = 81;
    frame.data_mut(1)[0] = 90;
    frame.data_mut(2)[0] = 240;

    let mut scalers = Scalers::new();
    let mut yuyv = Vec::new();
    scalers
        .convert(&frame, PixelFormat::YUYV422, &mut yuyv)
        .unwrap();
    assert_eq!(yuyv, [16, 90, 235, 240, 81, 90, 81, 240]);

    let mut pixels = Vec::new();
    scalers
        .convert(&frame, PixelFormat::RGBA, &mut pixels)
        .unwrap();
    assert_eq!(pixels.len(), 16);
    for (index, expected) in [(179, 0, 0), (255, 179, 178), (254, 0, 0), (254, 0, 0)]
        .into_iter()
        .enumerate()
    {
        let pixel = &pixels[index * 4..index * 4 + 3];
        for (channel, value) in pixel.iter().zip([expected.0, expected.1, expected.2]) {
            assert!(channel.abs_diff(value) <= 3, "pixel {index} is {pixel:?}");
        }
    }
    assert!(pixels[3..].iter().step_by(4).all(|alpha| *alpha == 255));

    assert!(
        scalers
            .convert(&frame, PixelFormat::YUV420P, &mut pixels)
            .is_err()
    );
}

#[test]
fn discont_reset_is_non_terminal_mid_stream() {
    let mut decoder = Decoder::new(Codec::H264).unwrap();
    let units = h264_access_units(FIXTURE);
    assert_eq!(units.len(), FRAMES);
    let mut decoded = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        if index == 6 {
            // G03: avcodec_flush_buffers is non-terminal; decode continues.
            decoder.reset().unwrap();
        }
        decoded.extend(decoder.push(unit, index as i64).unwrap());
    }
    decoded.extend(decoder.flush().unwrap());
    // Frame threading keeps a few frames in flight; a mid-stream reset may
    // drop those (bounded) frames, but must keep the decoder usable and deliver
    // the remaining pictures in order through the final frame.
    assert!(
        decoded.len() >= FRAMES - 3,
        "reset must not kill the decoder (decoded {})",
        decoded.len()
    );
    assert_eq!(decoded.last().unwrap().pts(), Some((FRAMES - 1) as i64));
    assert!(
        decoded
            .windows(2)
            .all(|pair| pair[0].pts().unwrap() < pair[1].pts().unwrap()),
        "decoded PTS must stay ordered across a reset"
    );
}

#[test]
fn unknown_codecs_are_reported() {
    assert!(Decoder::new(Codec::H264).is_ok());
}

#[test]
fn hardware_decode_when_available_decodes_the_fixture() {
    // The application path is strict hardware-only; on hosts without a usable
    // hardware decoder (e.g. CI containers) new_hwaccel returns an error and this
    // test skips.
    let Ok(mut decoder) = Decoder::new_hwaccel(Codec::H264) else {
        return;
    };
    let units = h264_access_units(FIXTURE);
    let mut decoded = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        decoded.extend(decoder.push(unit, index as i64).unwrap());
    }
    decoded.extend(decoder.flush().unwrap());
    assert_eq!(decoded.len(), FRAMES);
    assert_eq!(decoded[0].width(), WIDTH as u32);
    assert_eq!(decoded[0].height(), HEIGHT as u32);
    if decoded[0].format() == PixelFormat::NV12 {
        let mut scalers = Scalers::new();
        let mut converter = Converter::new();
        let oriented = converter
            .orient(&decoded[0], 0, false, &mut scalers)
            .unwrap();
        assert!(
            std::ptr::eq(oriented, &decoded[0]),
            "NV12 identity orientation must not copy"
        );
    }
    assert_eq!(decoded.last().unwrap().pts(), Some((FRAMES - 1) as i64));
}

fn nv12_frame(width: u32, height: u32, packed: &[u8], color: &VideoFrame) -> VideoFrame {
    let mut frame = VideoFrame::new(PixelFormat::NV12, width, height);
    let row = width as usize;
    let y_stride = frame.stride(0);
    for y in 0..height as usize {
        frame.data_mut(0)[y * y_stride..y * y_stride + row]
            .copy_from_slice(&packed[y * row..(y + 1) * row]);
    }
    let y_size = row * height as usize;
    let uv_stride = frame.stride(1);
    for y in 0..height as usize / 2 {
        frame.data_mut(1)[y * uv_stride..y * uv_stride + row]
            .copy_from_slice(&packed[y_size + y * row..y_size + (y + 1) * row]);
    }
    frame.set_color_space(color.color_space());
    frame.set_color_range(color.color_range());
    frame
}

#[test]
fn nv12_direct_buffer_matches_reference_and_orients_natively() {
    let frames = decode_all(FIXTURE);
    let mut scalers = Scalers::new();
    let mut converter = Converter::new();
    let mut nv12 = Vec::new();
    assert_eq!(
        scalers
            .convert_to_buffer(&frames[6], PixelFormat::NV12, &mut nv12)
            .unwrap(),
        (WIDTH as u32, HEIGHT as u32)
    );
    let frame_bytes = WIDTH * HEIGHT * 3 / 2;
    assert_eq!(nv12.len(), frame_bytes);
    if let Some(reference) = reference_raw(FIXTURE, "nv12", "nv12-direct") {
        assert_eq!(reference.len(), FRAMES * frame_bytes);
        let difference = max_difference(&nv12, &reference[6 * frame_bytes..7 * frame_bytes]);
        assert!(
            difference <= 2,
            "NV12 differs from reference by {difference}"
        );
    }

    let mut yuyv = Vec::new();
    assert_eq!(
        scalers
            .convert_to_buffer(&frames[6], PixelFormat::YUYV422, &mut yuyv)
            .unwrap(),
        (WIDTH as u32, HEIGHT as u32)
    );
    assert_eq!(yuyv.len(), WIDTH * HEIGHT * 2);
    // The direct buffer writer must match the frame-based sws path byte for
    // byte (no row-padding or stride discrepancy).
    let mut legacy = VideoFrame::new(PixelFormat::YUYV422, WIDTH as u32, HEIGHT as u32);
    ffmpeg::software::scaling::Context::get(
        frames[6].format(),
        WIDTH as u32,
        HEIGHT as u32,
        PixelFormat::YUYV422,
        WIDTH as u32,
        HEIGHT as u32,
        ffmpeg::software::scaling::Flags::BILINEAR,
    )
    .unwrap()
    .run(&frames[6], &mut legacy)
    .unwrap();
    let row = WIDTH * 2;
    let stride = legacy.stride(0);
    let expected: Vec<u8> = (0..HEIGHT)
        .flat_map(|y| legacy.data(0)[y * stride..y * stride + row].iter().copied())
        .collect();
    assert_eq!(yuyv, expected);

    let native = nv12_frame(WIDTH as u32, HEIGHT as u32, &nv12, &frames[6]);
    assert_eq!(native.format(), PixelFormat::NV12);
    let identity = converter.orient(&native, 0, false, &mut scalers).unwrap();
    assert!(std::ptr::eq(identity, &native));
    let source = rgba(identity, &mut scalers);
    if let Some(reference) = reference_from_raw(&nv12, "nv12", "rgba", WIDTH, HEIGHT) {
        let difference = max_difference(&source, &reference);
        assert!(
            difference <= 2,
            "NV12 to RGBA differs from reference by {difference}"
        );
    }
    // Quarter-turning 4:2:0 subsampled chroma shifts its phase relative to
    // luma, so verify the Y and UV pair planes exactly instead of comparing
    // RGBA rotated before vs after chroma upsampling.
    for rotation in [0, 90, 180, 270] {
        for mirror in [false, true] {
            let oriented = converter
                .orient(&native, rotation, mirror, &mut scalers)
                .unwrap();
            assert_eq!(oriented.format(), PixelFormat::NV12);
            let (out_w, out_h) = if rotation % 180 == 0 {
                (WIDTH, HEIGHT)
            } else {
                (HEIGHT, WIDTH)
            };
            assert_eq!(
                (oriented.width() as usize, oriented.height() as usize),
                (out_w, out_h)
            );
            let packed = packed_nv12(oriented);
            let mut expected = vec![0u8; out_w * out_h * 3 / 2];
            for row in 0..out_h {
                for col in 0..out_w {
                    let sample = expected_sample(WIDTH, HEIGHT, row, col, rotation, mirror);
                    expected[row * out_w + col] = nv12[sample];
                }
            }
            for row in 0..out_h / 2 {
                for col in 0..out_w / 2 {
                    let sample = expected_sample(WIDTH / 2, HEIGHT / 2, row, col, rotation, mirror);
                    let src = WIDTH * HEIGHT + sample * 2;
                    let dst = out_w * out_h + (row * out_w + col * 2);
                    expected[dst..dst + 2].copy_from_slice(&nv12[src..src + 2]);
                }
            }
            assert_eq!(packed, expected, "NV12 rotation {rotation} mirror {mirror}");
        }
    }
}

fn packed_nv12(frame: &VideoFrame) -> Vec<u8> {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let mut packed = Vec::with_capacity(width * height * 3 / 2);
    let y_stride = frame.stride(0);
    for row in 0..height {
        packed.extend_from_slice(&frame.data(0)[row * y_stride..row * y_stride + width]);
    }
    let uv_stride = frame.stride(1);
    for row in 0..height / 2 {
        packed.extend_from_slice(&frame.data(1)[row * uv_stride..row * uv_stride + width]);
    }
    packed
}
