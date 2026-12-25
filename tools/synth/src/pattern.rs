use ffmpeg::frame;

const BARS: [(u8, u8, u8); 8] = [
    (235, 128, 128),
    (210, 16, 146),
    (170, 166, 16),
    (145, 54, 34),
    (106, 202, 222),
    (81, 90, 240),
    (41, 240, 110),
    (16, 128, 128),
];

pub fn fill(frame: &mut frame::Video, index: u64) {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    for plane in 0..3 {
        let stride = frame.stride(plane);
        let data = frame.data_mut(plane);
        let (plane_width, plane_height) = if plane == 0 {
            (width, height)
        } else {
            (width / 2, height / 2)
        };
        for y in 0..plane_height {
            let row = &mut data[y * stride..y * stride + plane_width];
            for (x, value) in row.iter_mut().enumerate() {
                let bar = BARS[(x * 8 / plane_width.max(1)).min(7)];
                *value = match plane {
                    0 => bar.0,
                    1 => bar.1,
                    _ => bar.2,
                };
            }
        }
    }
    for bit in 0..8 {
        let on = (index >> bit) & 1 == 1;
        let luma = if on { 235 } else { 16 };
        rectangle(frame, 8 + bit * 24, 8, 16, 16, luma, 128, 128);
    }
    let square = 48.min(width / 2).min(height / 2);
    let x = (index as usize * 6) % (width - square).max(1);
    let y = (height - square) / 2;
    rectangle(frame, x & !1, y & !1, square, square, 235, 128, 128);
}

#[allow(clippy::too_many_arguments)]
fn rectangle(
    frame: &mut frame::Video,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    luma: u8,
    u: u8,
    v: u8,
) {
    let plane_width = frame.width() as usize;
    let plane_height = frame.height() as usize;
    let stride = frame.stride(0);
    let data = frame.data_mut(0);
    for row in y..(y + height).min(plane_height) {
        for column in x..(x + width).min(plane_width) {
            data[row * stride + column] = luma;
        }
    }
    for (plane, value) in [(1usize, u), (2usize, v)] {
        let stride = frame.stride(plane);
        let data = frame.data_mut(plane);
        for row in (y / 2)..((y + height) / 2).min(plane_height / 2) {
            for column in (x / 2)..((x + width) / 2).min(plane_width / 2) {
                data[row * stride + column] = value;
            }
        }
    }
}

pub fn write_packed(frame: &frame::Video, out: &mut impl std::io::Write) -> std::io::Result<()> {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    for plane in 0..3 {
        let stride = frame.stride(plane);
        let data = frame.data(plane);
        let (plane_width, plane_height) = if plane == 0 {
            (width, height)
        } else {
            (width / 2, height / 2)
        };
        for y in 0..plane_height {
            out.write_all(&data[y * stride..y * stride + plane_width])?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub fn counter(frame: &frame::Video) -> u64 {
    let stride = frame.stride(0);
    let data = frame.data(0);
    let mut value = 0u64;
    for bit in 0..8 {
        if data[12 * stride + 12 + bit * 24] > 128 {
            value |= 1 << bit;
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpeg::util::format::Pixel;

    #[test]
    fn the_counter_round_trips() {
        let mut frame = frame::Video::new(Pixel::YUV420P, 320, 240);
        for index in [0u64, 1, 2, 37, 128, 255] {
            fill(&mut frame, index);
            assert_eq!(counter(&frame), index);
        }
    }

    #[test]
    fn frames_differ_from_each_other() {
        let mut first = frame::Video::new(Pixel::YUV420P, 320, 240);
        let mut second = frame::Video::new(Pixel::YUV420P, 320, 240);
        fill(&mut first, 0);
        fill(&mut second, 1);
        let mut packed_first = Vec::new();
        let mut packed_second = Vec::new();
        write_packed(&first, &mut packed_first).unwrap();
        write_packed(&second, &mut packed_second).unwrap();
        assert_eq!(packed_first.len(), 320 * 240 * 3 / 2);
        assert_ne!(packed_first, packed_second);
    }
}
