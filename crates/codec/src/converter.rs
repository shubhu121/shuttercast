#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

use ffmpeg::frame;
use ffmpeg::software::scaling::{Context as Scaler, Flags};
use ffmpeg::util::format::Pixel;
use ffmpeg::{color, ffi};
use libc::c_int;

use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Matrix {
    None,
    Bt601,
    Bt709,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    source: i32,
    source_width: u32,
    source_height: u32,
    target: i32,
    target_width: u32,
    target_height: u32,
    matrix: Matrix,
}

#[derive(Default)]
pub struct Scalers {
    contexts: HashMap<Key, Scaler>,
}

impl Scalers {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn convert(
        &mut self,
        source: &frame::Video,
        target: Pixel,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        self.convert_to_buffer(source, target, out)?;
        Ok(())
    }

    /// Converts `source` to packed `target` bytes at an explicit `(width, height)`,
    /// allowing a single-pass resize + pixel format conversion.
    pub fn convert_to_size(
        &mut self,
        source: &frame::Video,
        target: Pixel,
        width: u32,
        height: u32,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        self.convert_to_buffer_sized(source, target, width, height, out)?;
        Ok(())
    }

    /// Scales/converts `source` directly into packed `out` bytes with no
    /// intermediate `frame::Video` or row-copy loop. Supports packed RGB/YUV
    /// formats plus semi-planar NV12 (Y plane followed by interleaved UV).
    /// Returns the output `(width, height)`.
    pub fn convert_to_buffer(
        &mut self,
        source: &frame::Video,
        target: Pixel,
        out: &mut Vec<u8>,
    ) -> Result<(u32, u32)> {
        self.convert_to_buffer_sized(source, target, source.width(), source.height(), out)
    }

    fn convert_to_buffer_sized(
        &mut self,
        source: &frame::Video,
        target: Pixel,
        width: u32,
        height: u32,
        out: &mut Vec<u8>,
    ) -> Result<(u32, u32)> {
        let layout = packed_layout(target, width, height)?;
        // libswscale's vectorized writers may touch up to a full SIMD block
        // past the end of the destination rows, so keep tail padding in the
        // allocation and truncate to the exact packed size afterwards.
        const TAIL_PADDING: usize = 128;
        let padded = layout.len + TAIL_PADDING;
        if out.capacity() < padded {
            out.reserve(padded - out.len());
        }
        out.resize(padded, 0);

        let scaler = scaler_for(
            &mut self.contexts,
            source,
            target,
            width,
            height,
            Matrix::for_frame(source),
        )?;
        // SAFETY: `source` is a valid AVFrame with populated data/linesize
        // arrays; `out` is sized for `layout` and lives for the duration of
        // `sws_scale`, so every destination pointer/stride is in bounds.
        unsafe {
            let input = &*source.as_ptr();
            let src_data: [*const u8; 4] = [
                input.data[0].cast_const(),
                input.data[1].cast_const(),
                input.data[2].cast_const(),
                input.data[3].cast_const(),
            ];
            let src_stride = [
                input.linesize[0],
                input.linesize[1],
                input.linesize[2],
                input.linesize[3],
            ];
            let mut dst_data = [std::ptr::null_mut::<u8>(); 4];
            let mut dst_stride = [0 as c_int; 4];
            for plane in 0..layout.offsets.len() {
                dst_data[plane] = out.as_mut_ptr().add(layout.offsets[plane]);
                dst_stride[plane] = layout.strides[plane];
            }
            let written = ffi::sws_scale(
                scaler.as_mut_ptr(),
                src_data.as_ptr(),
                src_stride.as_ptr(),
                0,
                source.height() as c_int,
                dst_data.as_ptr(),
                dst_stride.as_ptr(),
            );
            if written < 0 {
                return Err(ffmpeg::Error::from(written).into());
            }
        }
        out.truncate(layout.len);
        Ok((width, height))
    }
}

struct PackedLayout {
    offsets: [usize; 2],
    strides: [c_int; 2],
    len: usize,
}

/// Byte layout of a packed output buffer. For packed formats only plane 0 is
/// populated; for NV12 plane 0 is luma and plane 1 is interleaved UV.
fn packed_layout(target: Pixel, width: u32, height: u32) -> Result<PackedLayout> {
    if target == Pixel::NV12 {
        let y_stride = width as usize;
        let uv_stride = (width.div_ceil(2) * 2) as usize;
        let uv_height = height.div_ceil(2) as usize;
        let y_size = y_stride * height as usize;
        return Ok(PackedLayout {
            offsets: [0, y_size],
            strides: [y_stride as c_int, uv_stride as c_int],
            len: y_size + uv_stride * uv_height,
        });
    }
    let row = width as usize * bytes_per_pixel(target)?;
    Ok(PackedLayout {
        offsets: [0, 0],
        strides: [row as c_int, 0],
        len: row * height as usize,
    })
}

fn scaler_for<'a>(
    contexts: &'a mut HashMap<Key, Scaler>,
    source: &frame::Video,
    target: Pixel,
    width: u32,
    height: u32,
    matrix: Matrix,
) -> Result<&'a mut Scaler> {
    let key = Key {
        source: source.format() as i32,
        source_width: source.width(),
        source_height: source.height(),
        target: target as i32,
        target_width: width,
        target_height: height,
        matrix,
    };
    match contexts.entry(key) {
        Entry::Occupied(entry) => Ok(entry.into_mut()),
        Entry::Vacant(entry) => {
            let mut scaler = Scaler::get(
                source.format(),
                source.width(),
                source.height(),
                target,
                width,
                height,
                Flags::BILINEAR,
            )?;
            if needs_matrix(target) {
                apply_matrix(&mut scaler, matrix, source.color_range());
            }
            Ok(entry.insert(scaler))
        }
    }
}

fn scale(
    contexts: &mut HashMap<Key, Scaler>,
    source: &frame::Video,
    destination: &mut frame::Video,
    matrix: Matrix,
) -> Result<()> {
    let scaler = scaler_for(
        contexts,
        source,
        destination.format(),
        destination.width(),
        destination.height(),
        matrix,
    )?;
    scaler.run(source, destination)?;
    Ok(())
}

impl Matrix {
    fn for_frame(frame: &frame::Video) -> Matrix {
        match frame.color_space() {
            color::Space::BT709 => Matrix::Bt709,
            color::Space::BT470BG | color::Space::SMPTE170M => Matrix::Bt601,
            _ => {
                if frame.width() >= 1280 || frame.height() > 576 {
                    Matrix::Bt709
                } else {
                    Matrix::Bt601
                }
            }
        }
    }
}

fn apply_matrix(scaler: &mut Scaler, matrix: Matrix, range: color::Range) {
    let coefficients = match matrix {
        Matrix::None => return,
        Matrix::Bt601 => unsafe { ffi::sws_getCoefficients(ffi::SWS_CS_ITU601) },
        Matrix::Bt709 => unsafe { ffi::sws_getCoefficients(ffi::SWS_CS_ITU709) },
    };
    let source_range = i32::from(range == color::Range::JPEG);
    unsafe {
        ffi::sws_setColorspaceDetails(
            scaler.as_mut_ptr(),
            coefficients,
            source_range,
            coefficients,
            0,
            0,
            1 << 16,
            1 << 16,
        );
    }
}

fn needs_matrix(pixel: Pixel) -> bool {
    matches!(
        pixel,
        Pixel::RGB24 | Pixel::BGR24 | Pixel::RGBA | Pixel::BGRA | Pixel::ARGB | Pixel::ABGR
    )
}

fn bytes_per_pixel(pixel: Pixel) -> Result<usize> {
    match pixel {
        Pixel::YUYV422 | Pixel::UYVY422 => Ok(2),
        Pixel::RGB24 | Pixel::BGR24 => Ok(3),
        Pixel::RGBA | Pixel::BGRA => Ok(4),
        other => Err(Error::UnsupportedFormat(other)),
    }
}

#[derive(Default)]
pub struct Converter {
    i420: Option<frame::Video>,
    oriented: Option<frame::Video>,
}

impl Converter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn orient<'a>(
        &'a mut self,
        frame: &'a frame::Video,
        rotation: u16,
        mirror: bool,
        scalers: &mut Scalers,
    ) -> Result<&'a frame::Video> {
        let rotation = rotation % 360;
        if !matches!(rotation, 0 | 90 | 180 | 270) {
            return Err(Error::InvalidRotation(rotation));
        }
        // YUV420P and NV12 are native YUV layouts: the identity orientation
        // returns the source untouched (zero copies). NV12 plane transforms
        // operate on 2-byte UV pairs, so odd dimensions fall back to I420.
        let native = match frame.format() {
            Pixel::YUV420P => true,
            Pixel::NV12 => {
                (rotation == 0 && !mirror)
                    || (frame.width().is_multiple_of(2) && frame.height().is_multiple_of(2))
            }
            _ => false,
        };
        let source = if native {
            frame
        } else {
            let reusable = self.i420.as_ref().is_some_and(|scratch| {
                scratch.width() == frame.width() && scratch.height() == frame.height()
            });
            if !reusable {
                self.i420 = Some(frame::Video::new(
                    Pixel::YUV420P,
                    frame.width(),
                    frame.height(),
                ));
            }
            let scratch = self.i420.as_mut().expect("scratch frame was just created");
            scale(&mut scalers.contexts, frame, scratch, Matrix::None)?;
            copy_color(frame, scratch);
            self.i420.as_ref().expect("scratch frame was just filled")
        };
        if rotation == 0 && !mirror {
            return Ok(source);
        }
        let (width, height) = if rotation == 90 || rotation == 270 {
            (source.height(), source.width())
        } else {
            (source.width(), source.height())
        };
        let format = source.format();
        let reusable = self.oriented.as_ref().is_some_and(|oriented| {
            oriented.format() == format && oriented.width() == width && oriented.height() == height
        });
        if !reusable {
            self.oriented = Some(frame::Video::new(format, width, height));
        }
        let target = self
            .oriented
            .as_mut()
            .expect("oriented frame was just created");
        if format == Pixel::NV12 {
            transform_nv12(source, target, rotation, mirror);
        } else {
            transform(source, target, rotation, mirror);
        }
        copy_color(frame, target);
        Ok(self
            .oriented
            .as_ref()
            .expect("oriented frame was just filled"))
    }
}

fn copy_color(source: &frame::Video, target: &mut frame::Video) {
    target.set_color_space(source.color_space());
    target.set_color_range(source.color_range());
}

fn transform(source: &frame::Video, target: &mut frame::Video, rotation: u16, mirror: bool) {
    let width = source.width() as usize;
    let height = source.height() as usize;
    for plane in 0..3 {
        let (plane_width, plane_height) = if plane == 0 {
            (width, height)
        } else {
            (width / 2, height / 2)
        };
        let source_stride = source.stride(plane);
        let target_stride = target.stride(plane);
        transform_plane(
            source.data(plane),
            source_stride,
            plane_width,
            plane_height,
            target.data_mut(plane),
            target_stride,
            rotation,
            mirror,
        );
    }
}

/// A sample type a picture plane can be transposed over: `u8` for luma or
/// planar chroma, `[u8; 2]` for NV12 interleaved UV pairs (so U/V never swap).
trait PlaneSample: Copy {
    const SSE2_TILE: bool;
}

impl PlaneSample for u8 {
    const SSE2_TILE: bool = true;
}

impl PlaneSample for [u8; 2] {
    const SSE2_TILE: bool = false;
}

fn as_pairs(data: &[u8]) -> &[[u8; 2]] {
    debug_assert_eq!(data.len() % 2, 0);
    // SAFETY: `[u8; 2]` has alignment 1 and size 2, and `data` has even length.
    unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<[u8; 2]>(), data.len() / 2) }
}

fn as_pairs_mut(data: &mut [u8]) -> &mut [[u8; 2]] {
    debug_assert_eq!(data.len() % 2, 0);
    // SAFETY: `[u8; 2]` has alignment 1 and size 2, and `data` has even length.
    unsafe { std::slice::from_raw_parts_mut(data.as_mut_ptr().cast::<[u8; 2]>(), data.len() / 2) }
}

fn transform_nv12(source: &frame::Video, target: &mut frame::Video, rotation: u16, mirror: bool) {
    let width = source.width() as usize;
    let height = source.height() as usize;
    let (src_y_stride, dst_y_stride) = (source.stride(0), target.stride(0));
    transform_plane(
        source.data(0),
        src_y_stride,
        width,
        height,
        target.data_mut(0),
        dst_y_stride,
        rotation,
        mirror,
    );
    let (src_uv_stride, dst_uv_stride) = (source.stride(1) / 2, target.stride(1) / 2);
    transform_plane(
        as_pairs(source.data(1)),
        src_uv_stride,
        width / 2,
        height / 2,
        as_pairs_mut(target.data_mut(1)),
        dst_uv_stride,
        rotation,
        mirror,
    );
}

#[allow(clippy::too_many_arguments)]
fn transform_plane<T: PlaneSample>(
    source: &[T],
    source_stride: usize,
    width: usize,
    height: usize,
    target: &mut [T],
    target_stride: usize,
    rotation: u16,
    mirror: bool,
) {
    fn row<T: Copy>(plane: &[T], stride: usize, y: usize, width: usize) -> &[T] {
        &plane[y * stride..y * stride + width]
    }
    fn reverse<T: Copy>(target: &mut [T], stride: usize, y: usize, width: usize, source: &[T]) {
        let out = &mut target[y * stride..y * stride + width];
        for (out, value) in out.iter_mut().zip(source.iter().rev()) {
            *out = *value;
        }
    }
    match rotation {
        0 if !mirror => {
            for y in 0..height {
                target[y * target_stride..y * target_stride + width].copy_from_slice(row(
                    source,
                    source_stride,
                    y,
                    width,
                ));
            }
        }
        0 => {
            for y in 0..height {
                reverse(
                    target,
                    target_stride,
                    y,
                    width,
                    row(source, source_stride, y, width),
                );
            }
        }
        180 if !mirror => {
            for y in 0..height {
                let source_row = row(source, source_stride, height - 1 - y, width);
                reverse(target, target_stride, y, width, source_row);
            }
        }
        180 => {
            for y in 0..height {
                target[y * target_stride..y * target_stride + width].copy_from_slice(row(
                    source,
                    source_stride,
                    height - 1 - y,
                    width,
                ));
            }
        }
        90 => rotate_plane(
            source,
            source_stride,
            width,
            height,
            target,
            target_stride,
            true,
            mirror,
        ),
        _ => rotate_plane(
            source,
            source_stride,
            width,
            height,
            target,
            target_stride,
            false,
            mirror,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn rotate_plane<T: PlaneSample>(
    source: &[T],
    source_stride: usize,
    width: usize,
    height: usize,
    target: &mut [T],
    target_stride: usize,
    clockwise: bool,
    mirror: bool,
) {
    let (base_row, step, reverse_rows, dst_col_offset) = match (clockwise, mirror) {
        (true, false) => (0isize, 1isize, true, true),
        (true, true) => (width as isize - 1, -1isize, true, true),
        (false, false) => (width as isize - 1, -1isize, false, false),
        (false, true) => (0isize, 1isize, false, false),
    };
    let dst_col = |y0: usize, bh: usize| {
        if dst_col_offset { height - y0 - bh } else { y0 }
    };
    for y0 in (0..height).step_by(8) {
        let bh = 8.min(height - y0);
        for x0 in (0..width).step_by(8) {
            let bw = 8.min(width - x0);
            #[cfg(target_arch = "x86_64")]
            if bw == 8 && bh == 8 && T::SSE2_TILE {
                // SAFETY: T is u8 (stride/size in bytes), and both planes are
                // full `frame::Video` plane slices whose computed offsets stay
                // within their extents.
                unsafe {
                    transpose_8x8_tile(
                        source
                            .as_ptr()
                            .cast::<u8>()
                            .add((y0 * source_stride + x0) * std::mem::size_of::<T>()),
                        source_stride * std::mem::size_of::<T>(),
                        target
                            .as_mut_ptr()
                            .cast::<u8>()
                            .offset(
                                (base_row + x0 as isize * step)
                                    * (target_stride * std::mem::size_of::<T>()) as isize,
                            )
                            .add(dst_col(y0, bh) * std::mem::size_of::<T>()),
                        target_stride * std::mem::size_of::<T>(),
                        step,
                        reverse_rows,
                    );
                }
                continue;
            }
            // UV-pair tiles and edge tiles use the scalar transpose.
            for i in 0..bw {
                let row = (base_row + (x0 + i) as isize * step) as usize;
                for j in 0..bh {
                    let sy = if reverse_rows {
                        y0 + bh - 1 - j
                    } else {
                        y0 + j
                    };
                    target[row * target_stride + dst_col(y0, bh) + j] =
                        source[sy * source_stride + x0 + i];
                }
            }
        }
    }
}

/// 8x8 byte transpose with SSE2 (baseline on x86_64, no runtime dispatch).
/// `src` points at the 8x8 source tile, `dst` at target row `base_row` of the
/// tile's first column; `dst_step` is `+1` or `-1` target rows per tile column.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn transpose_8x8_tile(
    src: *const u8,
    src_stride: usize,
    dst: *mut u8,
    dst_stride: usize,
    dst_step: isize,
    reverse_rows: bool,
) {
    // SAFETY: caller guarantees `src` and `dst` points to full 8x8 tiles with
    // valid strides; all offsets stay within the plane allocations.
    unsafe {
        let row = |k: usize| -> *const u8 {
            src.add((if reverse_rows { 7 - k } else { k }) * src_stride)
        };
        let r0 = _mm_loadl_epi64(row(0) as *const __m128i);
        let r1 = _mm_loadl_epi64(row(1) as *const __m128i);
        let r2 = _mm_loadl_epi64(row(2) as *const __m128i);
        let r3 = _mm_loadl_epi64(row(3) as *const __m128i);
        let r4 = _mm_loadl_epi64(row(4) as *const __m128i);
        let r5 = _mm_loadl_epi64(row(5) as *const __m128i);
        let r6 = _mm_loadl_epi64(row(6) as *const __m128i);
        let r7 = _mm_loadl_epi64(row(7) as *const __m128i);

        let a0 = _mm_unpacklo_epi8(r0, r1);
        let a1 = _mm_unpacklo_epi8(_mm_srli_si128::<4>(r0), _mm_srli_si128::<4>(r1));
        let a2 = _mm_unpacklo_epi8(r2, r3);
        let a3 = _mm_unpacklo_epi8(_mm_srli_si128::<4>(r2), _mm_srli_si128::<4>(r3));
        let a4 = _mm_unpacklo_epi8(r4, r5);
        let a5 = _mm_unpacklo_epi8(_mm_srli_si128::<4>(r4), _mm_srli_si128::<4>(r5));
        let a6 = _mm_unpacklo_epi8(r6, r7);
        let a7 = _mm_unpacklo_epi8(_mm_srli_si128::<4>(r6), _mm_srli_si128::<4>(r7));

        let b0 = _mm_unpacklo_epi16(a0, a2);
        let b1 = _mm_unpacklo_epi16(a1, a3);
        let b2 = _mm_unpacklo_epi16(a4, a6);
        let b3 = _mm_unpacklo_epi16(a5, a7);

        let c01 = _mm_unpacklo_epi32(b0, b2);
        let c23 = _mm_unpackhi_epi32(b0, b2);
        let c45 = _mm_unpacklo_epi32(b1, b3);
        let c67 = _mm_unpackhi_epi32(b1, b3);
        let columns = [
            c01,
            _mm_srli_si128::<8>(c01),
            c23,
            _mm_srli_si128::<8>(c23),
            c45,
            _mm_srli_si128::<8>(c45),
            c67,
            _mm_srli_si128::<8>(c67),
        ];
        for (k, column) in columns.iter().enumerate() {
            _mm_storel_epi64(
                dst.offset(k as isize * dst_step * dst_stride as isize) as *mut __m128i,
                *column,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_to_size_downscales_yuv420p_to_rgba_and_reuses_cached_scaler() {
        let source = {
            let mut frame = frame::Video::new(Pixel::YUV420P, 1920, 1080);
            frame.data_mut(0).fill(128);
            frame.data_mut(1).fill(128);
            frame.data_mut(2).fill(128);
            frame.set_color_space(color::Space::BT709);
            frame
        };
        let mut scalers = Scalers::new();
        let mut out = vec![0xAA; 7];
        for _ in 0..2 {
            scalers
                .convert_to_size(&source, Pixel::RGBA, 960, 540, &mut out)
                .expect("single-pass downscale to RGBA succeeds");
            assert_eq!(out.len(), 960 * 540 * 4);
            assert!(
                out.as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| (110..=146).contains(&pixel[0]))
            );
            assert_eq!(scalers.contexts.len(), 1);
        }
        let key = Key {
            source: Pixel::YUV420P as i32,
            source_width: 1920,
            source_height: 1080,
            target: Pixel::RGBA as i32,
            target_width: 960,
            target_height: 540,
            matrix: Matrix::for_frame(&source),
        };
        assert!(scalers.contexts.contains_key(&key));
    }

    #[test]
    fn convert_uses_source_dimensions() {
        let mut source = frame::Video::new(Pixel::YUV420P, 64, 48);
        source.data_mut(0).fill(128);
        source.data_mut(1).fill(128);
        source.data_mut(2).fill(128);
        let mut scalers = Scalers::new();
        let mut out = Vec::new();
        scalers
            .convert(&source, Pixel::RGBA, &mut out)
            .expect("conversion succeeds");
        assert_eq!(out.len(), 64 * 48 * 4);
        assert_eq!(scalers.contexts.len(), 1);
        assert!(
            scalers
                .contexts
                .keys()
                .any(|key| key.target_width == 64 && key.target_height == 48)
        );
    }

    fn nv12_picture(width: u32, height: u32, y: u8, u: u8, v: u8) -> frame::Video {
        let mut frame = frame::Video::new(Pixel::NV12, width, height);
        frame.data_mut(0).fill(y);
        for pair in frame.data_mut(1).as_chunks_mut::<2>().0 {
            pair[0] = u;
            pair[1] = v;
        }
        frame.set_color_space(color::Space::SMPTE170M);
        frame.set_color_range(color::Range::MPEG);
        frame
    }

    #[test]
    fn nv12_identity_orientation_returns_source_unchanged() {
        let frame = nv12_picture(16, 12, 100, 90, 200);
        let mut scalers = Scalers::new();
        let mut converter = Converter::new();
        let oriented = converter
            .orient(&frame, 0, false, &mut scalers)
            .expect("NV12 identity orientation succeeds");
        assert!(std::ptr::eq(oriented, &frame));
        assert_eq!(oriented.format(), Pixel::NV12);
        assert!(scalers.contexts.is_empty(), "no swscale work for identity");
    }

    #[test]
    fn nv12_rotation_and_mirror_transform_luma_and_uv_pairs() {
        let (width, height) = (16usize, 12usize);
        let mut frame = frame::Video::new(Pixel::NV12, width as u32, height as u32);
        let y_stride = frame.stride(0);
        let uv_stride = frame.stride(1);
        for row in 0..height {
            for col in 0..width {
                frame.data_mut(0)[row * y_stride + col] = (row * width + col) as u8;
            }
        }
        for row in 0..height / 2 {
            for col in 0..width / 2 {
                let index = row * uv_stride + col * 2;
                let pair = (row * (width / 2) + col) as u8;
                frame.data_mut(1)[index] = pair;
                frame.data_mut(1)[index + 1] = pair.wrapping_add(100);
            }
        }
        let sample =
            |w: usize, h: usize, row: usize, col: usize, rotation: u16, mirror: bool| match (
                rotation, mirror,
            ) {
                (0, false) => (row, col),
                (0, true) => (row, w - 1 - col),
                (90, false) => (h - 1 - col, row),
                (90, true) => (h - 1 - col, w - 1 - row),
                (180, false) => (h - 1 - row, w - 1 - col),
                (180, true) => (h - 1 - row, col),
                (270, false) => (col, w - 1 - row),
                _ => (col, row),
            };
        let mut scalers = Scalers::new();
        let mut converter = Converter::new();
        for rotation in [0, 90, 180, 270] {
            for mirror in [false, true] {
                let oriented = converter
                    .orient(&frame, rotation, mirror, &mut scalers)
                    .expect("NV12 transform succeeds");
                assert_eq!(oriented.format(), Pixel::NV12);
                let (out_w, out_h) = if rotation % 180 == 0 {
                    (width, height)
                } else {
                    (height, width)
                };
                assert_eq!(
                    (oriented.width() as usize, oriented.height() as usize),
                    (out_w, out_h)
                );
                let y_stride = oriented.stride(0);
                let uv_stride = oriented.stride(1);
                for row in 0..out_h {
                    for col in 0..out_w {
                        let (sy, sx) = sample(width, height, row, col, rotation, mirror);
                        assert_eq!(
                            oriented.data(0)[row * y_stride + col],
                            (sy * width + sx) as u8,
                            "rotation {rotation} mirror {mirror} luma at {row},{col}"
                        );
                    }
                }
                for row in 0..out_h / 2 {
                    for col in 0..out_w / 2 {
                        let (sy, sx) = sample(width / 2, height / 2, row, col, rotation, mirror);
                        let pair = (sy * (width / 2) + sx) as u8;
                        let index = row * uv_stride + col * 2;
                        assert_eq!(
                            &oriented.data(1)[index..index + 2],
                            &[pair, pair.wrapping_add(100)],
                            "rotation {rotation} mirror {mirror} UV pair at {row},{col}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn convert_to_buffer_scales_directly_to_nv12_yuyv_and_rgba() {
        let source = nv12_picture(16, 12, 100, 90, 200);
        let mut scalers = Scalers::new();
        let mut out = Vec::new();

        assert_eq!(
            scalers
                .convert_to_buffer(&source, Pixel::NV12, &mut out)
                .unwrap(),
            (16, 12)
        );
        assert_eq!(out.len(), 16 * 12 * 3 / 2);
        assert!(out[..16 * 12].iter().all(|&y| y == 100));
        assert!(
            out[16 * 12..]
                .as_chunks::<2>()
                .0
                .iter()
                .all(|uv| uv == &[90, 200])
        );
        let capacity = out.capacity();

        scalers
            .convert_to_size(&source, Pixel::NV12, 8, 6, &mut out)
            .expect("NV12 downscale succeeds");
        assert_eq!(out.len(), 8 * 6 * 3 / 2);
        assert!(out[..8 * 6].iter().all(|&y| y == 100));
        assert!(
            out[8 * 6..]
                .as_chunks::<2>()
                .0
                .iter()
                .all(|uv| uv == &[90, 200])
        );
        assert_eq!(out.capacity(), capacity, "reuses existing buffer capacity");

        let (w, h) = scalers
            .convert_to_buffer(&source, Pixel::YUYV422, &mut out)
            .unwrap();
        assert_eq!((w, h), (16, 12));
        assert_eq!(out.len(), 16 * 12 * 2);
        assert!(
            out.as_chunks::<4>()
                .0
                .iter()
                .all(|c| c == &[100, 90, 100, 200])
        );

        let (w, h) = scalers
            .convert_to_buffer(&source, Pixel::RGBA, &mut out)
            .unwrap();
        assert_eq!((w, h), (16, 12));
        assert_eq!(out.len(), 16 * 12 * 4);
        assert_eq!(scalers.contexts.len(), 4);
        assert!(scalers.convert(&source, Pixel::YUV420P, &mut out).is_err());
    }
}
