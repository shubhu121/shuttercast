//! GPU preview in Slint's own OpenGL context (docs/V2_PLAN.md §2).
//!
//! `BorrowedOpenGLTextureBuilder` wraps one of 3 rotating `GL_TEXTURE_2D`
//! `GL_RGBA` textures created during `Window::set_rendering_notifier`
//! (`BeforeRendering`, `NativeOpenGL`). The decoder thread produces packed NV12
//! (Y + interleaved UV) at downscaled preview size; the UI converts NV12→RGBA
//! with cached swscale into a reusable buffer and uploads it with
//! `glTexSubImage2D` into the next texture id. Rotating 3 ids makes every frame
//! a distinct `Image` value for Slint while reusing texture storage.
//! Software renderers and non-OpenGL `GraphicsAPI`s fall back to
//! `SharedPixelBuffer`.

use std::cell::RefCell;
use std::ffi::{CStr, c_int, c_uint, c_void};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ffmpeg::{color, frame::Video as VideoFrame, util::format::Pixel as PixelFormat};
use shuttercast_codec::Scalers;
use slint::{
    BorrowedOpenGLTextureBuilder, BorrowedOpenGLTextureOrigin, ComponentHandle, GraphicsAPI, Image,
    RenderingState, Rgba8Pixel, SetRenderingNotifierError, SharedPixelBuffer,
};

use crate::AppWindow;
use crate::pipeline::{ColorMatrix, ColorRange, PreviewFrame, PreviewSlot, nv12_size};

const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_TEXTURE_BINDING_2D: c_uint = 0x8069;
const GL_UNPACK_ALIGNMENT: c_uint = 0x0CF5;
const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
const GL_TEXTURE_WRAP_S: c_uint = 0x2802;
const GL_TEXTURE_WRAP_T: c_uint = 0x2803;
const GL_LINEAR: c_int = 0x2601;
const GL_CLAMP_TO_EDGE: c_int = 0x812F;
const GL_RGBA: c_uint = 0x1908;
const GL_UNSIGNED_BYTE: c_uint = 0x1401;
const GL_RENDERER: c_uint = 0x1F01;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewBackend {
    Gpu,
    Cpu,
}

/// Pure selection rule shared by the runtime and unit tests.
pub fn backend_for(
    registration: Result<(), SetRenderingNotifierError>,
    native_opengl: bool,
) -> PreviewBackend {
    match registration {
        Ok(()) if native_opengl => PreviewBackend::Gpu,
        _ => PreviewBackend::Cpu,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UploadKind {
    Allocate,
    Resize,
    Reuse,
}

fn upload_plan(current: Option<(u32, u32)>, next: (u32, u32)) -> UploadKind {
    match current {
        None => UploadKind::Allocate,
        Some(dims) if dims == next => UploadKind::Reuse,
        Some(_) => UploadKind::Resize,
    }
}

/// Cached swscale context and reusable scratch frame/buffer for NV12→RGBA.
#[derive(Default)]
struct CpuConverter {
    scalers: Scalers,
    video: Option<VideoFrame>,
    rgba: Vec<u8>,
}

thread_local! {
    static CPU_CONVERTER: RefCell<CpuConverter> = RefCell::new(CpuConverter::default());
}

/// Converts packed NV12 into reusable packed RGBA, preserving colorimetry.
///
/// Returns `None` for invalid geometry/input length.
fn nv12_to_rgba(frame: &PreviewFrame) -> Option<usize> {
    CPU_CONVERTER.with(|cell| {
        let mut cpu = cell.borrow_mut();
        let CpuConverter {
            scalers,
            video: scratch,
            rgba,
        } = &mut *cpu;
        let (width, height) = (frame.width, frame.height);
        let expected = nv12_size(width, height);
        if width == 0
            || height == 0
            || width % 2 != 0
            || height % 2 != 0
            || frame.data.len() != expected
        {
            return None;
        }
        let reusable = scratch.as_ref().is_some_and(|v| {
            v.format() == PixelFormat::NV12 && v.width() == width && v.height() == height
        });
        if !reusable {
            *scratch = Some(VideoFrame::new(PixelFormat::NV12, width, height));
        }
        let video = scratch.as_mut()?;
        video.set_color_space(match frame.color_matrix {
            ColorMatrix::Bt601 => color::Space::SMPTE170M,
            ColorMatrix::Bt709 => color::Space::BT709,
        });
        video.set_color_range(match frame.color_range {
            ColorRange::Limited => color::Range::MPEG,
            ColorRange::Full => color::Range::JPEG,
        });
        let y_size = width as usize * height as usize;
        let y_stride = video.stride(0);
        let uv_stride = video.stride(1);
        if y_stride == width as usize && uv_stride == width as usize {
            video.data_mut(0)[..y_size].copy_from_slice(&frame.data[..y_size]);
            video.data_mut(1)[..expected - y_size].copy_from_slice(&frame.data[y_size..]);
        } else {
            for row in 0..height as usize {
                let dst = row * y_stride;
                video.data_mut(0)[dst..dst + width as usize]
                    .copy_from_slice(&frame.data[row * width as usize..(row + 1) * width as usize]);
            }
            for row in 0..height as usize / 2 {
                let dst = row * uv_stride;
                let src = y_size + row * width as usize;
                video.data_mut(1)[dst..dst + width as usize]
                    .copy_from_slice(&frame.data[src..src + width as usize]);
            }
        }
        scalers
            .convert_to_buffer(video, PixelFormat::RGBA, rgba)
            .ok()?;
        Some(rgba.len())
    })
}

/// CPU fallback: packed NV12 bytes -> RGBA -> `slint::Image` via
/// `SharedPixelBuffer`.
pub fn cpu_frame_to_image(frame: &PreviewFrame) -> Image {
    let Some(len) = nv12_to_rgba(frame) else {
        return Image::default();
    };
    CPU_CONVERTER.with(|cell| {
        let rgba = &cell.borrow().rgba;
        let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &rgba[..len],
            frame.width,
            frame.height,
        );
        Image::from_rgba8(buffer)
    })
}

struct GlFunctions {
    gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
    delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    tex_image_2d: unsafe extern "C" fn(
        c_uint,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_uint,
        c_uint,
        *const c_void,
    ),
    tex_sub_image_2d: unsafe extern "C" fn(
        c_uint,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_uint,
        c_uint,
        *const c_void,
    ),
    tex_parameter_i32: unsafe extern "C" fn(c_uint, c_uint, c_int),
    pixel_store_i32: unsafe extern "C" fn(c_uint, c_int),
    get_integerv: unsafe extern "C" fn(c_uint, *mut c_int),
    get_string: unsafe extern "C" fn(c_uint) -> *const c_void,
}

impl GlFunctions {
    /// Loads GL symbols from the `GraphicsAPI::NativeOpenGL` resolver.
    fn load(get_proc_address: &dyn Fn(&CStr) -> *const c_void) -> Option<Self> {
        fn symbol<T>(get_proc_address: &dyn Fn(&CStr) -> *const c_void, name: &CStr) -> Option<T> {
            let ptr = get_proc_address(name);
            (!ptr.is_null()).then(|| unsafe { std::mem::transmute_copy::<*const c_void, T>(&ptr) })
        }
        Some(Self {
            gen_textures: symbol(get_proc_address, c"glGenTextures")?,
            delete_textures: symbol(get_proc_address, c"glDeleteTextures")?,
            bind_texture: symbol(get_proc_address, c"glBindTexture")?,
            tex_image_2d: symbol(get_proc_address, c"glTexImage2D")?,
            tex_sub_image_2d: symbol(get_proc_address, c"glTexSubImage2D")?,
            tex_parameter_i32: symbol(get_proc_address, c"glTexParameteri")?,
            pixel_store_i32: symbol(get_proc_address, c"glPixelStorei")?,
            get_integerv: symbol(get_proc_address, c"glGetIntegerv")?,
            get_string: symbol(get_proc_address, c"glGetString")?,
        })
    }

    fn renderer(&self) -> String {
        let pointer = unsafe { (self.get_string)(GL_RENDERER) };
        if pointer.is_null() {
            return "unknown OpenGL renderer".into();
        }
        unsafe { CStr::from_ptr(pointer.cast()) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Number of rotating GL textures. Slint compares `Image` values for equality;
/// reusing one texture id for every frame makes `set_frame` a no-op and the
/// compositor only repaints on unrelated property changes. Rotating 3 ids makes
/// every frame a distinct image while still reusing texture storage.
const GPU_TEXTURES: usize = 3;

struct GpuPreview {
    gl: GlFunctions,
    textures: [Option<(c_uint, u32, u32)>; GPU_TEXTURES],
    next: usize,
}

impl GpuPreview {
    fn upload(&mut self, frame: &PreviewFrame) -> Option<Image> {
        let len = nv12_to_rgba(frame)?;
        let (width, height) = (frame.width, frame.height);
        let expected = width as usize * height as usize * 4;
        if len != expected {
            return None;
        }
        let gl = &self.gl;
        let slot = self.next % GPU_TEXTURES;
        self.next = self.next.wrapping_add(1);
        let mut previous_binding: c_int = 0;
        let mut previous_unpack = 4;
        unsafe {
            (gl.get_integerv)(GL_TEXTURE_BINDING_2D, &mut previous_binding);
            (gl.get_integerv)(GL_UNPACK_ALIGNMENT, &mut previous_unpack);
            (gl.pixel_store_i32)(GL_UNPACK_ALIGNMENT, 1);

            let id = match self.textures[slot] {
                None => {
                    let mut id = 0;
                    (gl.gen_textures)(1, &mut id);
                    (gl.bind_texture)(GL_TEXTURE_2D, id);
                    (gl.tex_parameter_i32)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                    (gl.tex_parameter_i32)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                    (gl.tex_parameter_i32)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                    (gl.tex_parameter_i32)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                    id
                }
                Some((id, _, _)) => {
                    (gl.bind_texture)(GL_TEXTURE_2D, id);
                    id
                }
            };
            let current = self.textures[slot].map(|(_, w, h)| (w, h));
            let data = CPU_CONVERTER.with(|cell| cell.borrow().rgba.as_ptr().cast());
            match upload_plan(current, (width, height)) {
                UploadKind::Allocate | UploadKind::Resize => (gl.tex_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGBA as c_int,
                    width as c_int,
                    height as c_int,
                    0,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    data,
                ),
                UploadKind::Reuse => (gl.tex_sub_image_2d)(
                    GL_TEXTURE_2D,
                    0,
                    0,
                    0,
                    width as c_int,
                    height as c_int,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    data,
                ),
            }
            self.textures[slot] = Some((id, width, height));

            (gl.pixel_store_i32)(GL_UNPACK_ALIGNMENT, previous_unpack);
            (gl.bind_texture)(GL_TEXTURE_2D, previous_binding as c_uint);

            Some(
                BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(
                    NonZeroU32::new(id)?,
                    (width, height).into(),
                )
                .origin(BorrowedOpenGLTextureOrigin::TopLeft)
                .build(),
            )
        }
    }

    /// Called on `RenderingTeardown` while Slint's GL context is still current.
    fn teardown(&mut self) {
        for slot in &mut self.textures {
            if let Some((id, _, _)) = slot.take() {
                unsafe { (self.gl.delete_textures)(1, &id) };
            }
        }
        self.next = 0;
    }
}

fn resolution_label(last: &mut Option<(u32, u32)>, dims: (u32, u32)) -> Option<String> {
    (*last != Some(dims)).then(|| {
        *last = Some(dims);
        format!("{}×{}", dims.0, dims.1)
    })
}

/// Updates the Resolution stat tile only when the oriented stream dimensions
/// actually change, avoiding a per-frame `String` allocation and UI property set.
pub(crate) fn update_resolution(
    ui: &AppWindow,
    last: &mut Option<(u32, u32)>,
    frame: &PreviewFrame,
) {
    if let Some(label) = resolution_label(last, (frame.stream_width, frame.stream_height)) {
        ui.set_resolution(label.into());
    }
}

/// Installs the rendering notifier on the Slint window. One queued preview
/// frame is consumed per `BeforeRendering` on both the borrowed-texture GPU
/// path and the `SharedPixelBuffer` CPU path, so the redraw requested by the
/// pipeline is the sole preview cadence (no UI heartbeat timers). `redraw` is
/// called after a frame is consumed so bursts in the playout queue drain at the
/// slot's paced cadence; it becomes a no-op once `take()` returns `None`.
pub fn install_preview_notifier(
    ui: &AppWindow,
    preview: PreviewSlot,
    gpu_active: Arc<AtomicBool>,
    notifier_active: Arc<AtomicBool>,
    redraw: Arc<dyn Fn() + Send + Sync>,
) {
    let weak = ui.as_weak();
    let mut gpu: Option<GpuPreview> = None;
    let mut last_resolution: Option<(u32, u32)> = None;
    let result = ui.window().set_rendering_notifier(move |state, api| {
        if backend_for(Ok(()), matches!(api, GraphicsAPI::NativeOpenGL { .. }))
            != PreviewBackend::Gpu
        {
            return;
        }
        let GraphicsAPI::NativeOpenGL { get_proc_address } = api else {
            return;
        };
        match state {
            RenderingState::RenderingSetup => match GlFunctions::load(get_proc_address) {
                Some(gl) => {
                    let renderer = gl.renderer();
                    let software = {
                        let lower = renderer.to_ascii_lowercase();
                        lower.contains("llvmpipe")
                            || lower.contains("softpipe")
                            || lower.contains("swrast")
                            || lower.contains("software")
                    };
                    if software {
                        tracing::warn!(%renderer, "preview OpenGL renderer is software");
                    } else {
                        tracing::info!(%renderer, "GPU preview renderer ready");
                    }
                    gpu = Some(GpuPreview {
                        gl,
                        textures: [None; GPU_TEXTURES],
                        next: 0,
                    });
                    // Claim preview ownership immediately so frame_tick's CPU
                    // fallback cannot race BeforeRendering for queued frames.
                    gpu_active.store(true, Ordering::Relaxed);
                }
                None => {
                    tracing::warn!("cannot load OpenGL functions, using CPU fallback");
                    gpu = None;
                    gpu_active.store(false, Ordering::Relaxed);
                }
            },
            RenderingState::BeforeRendering => {
                let Some(frame) = preview.take() else {
                    return;
                };
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let image = match gpu.as_mut() {
                    Some(gl) => match gl.upload(&frame) {
                        Some(image) => Some(image),
                        None => {
                            tracing::warn!("GPU preview upload failed, using CPU fallback");
                            Some(cpu_frame_to_image(&frame))
                        }
                    },
                    None => Some(cpu_frame_to_image(&frame)),
                };
                if let Some(image) = image {
                    ui.set_frame(image);
                    update_resolution(&ui, &mut last_resolution, &frame);
                    redraw();
                }
            }
            RenderingState::RenderingTeardown => {
                if let Some(gl) = gpu.as_mut() {
                    gl.teardown();
                }
                gpu = None;
                gpu_active.store(false, Ordering::Relaxed);
            }
            _ => {}
        }
    });
    notifier_active.store(result.is_ok(), Ordering::Relaxed);
    match result {
        Ok(()) => tracing::debug!("GPU preview notifier installed"),
        Err(err) => tracing::info!(%err, "preview notifier unavailable, using CPU fallback"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::PreviewSlot;

    #[test]
    fn gpu_preview_falls_back_without_native_opengl_or_notifier() {
        assert_eq!(
            backend_for(Ok(()), true),
            PreviewBackend::Gpu,
            "OpenGL notifier selects the borrowed texture path"
        );
        assert_eq!(
            backend_for(Err(SetRenderingNotifierError::Unsupported), true),
            PreviewBackend::Cpu,
            "software renderer rejects the notifier"
        );
        assert_eq!(
            backend_for(Err(SetRenderingNotifierError::AlreadySet), true),
            PreviewBackend::Cpu
        );
        assert_eq!(
            backend_for(Ok(()), false),
            PreviewBackend::Cpu,
            "non-OpenGL graphics API must use SharedPixelBuffer"
        );
    }

    #[test]
    fn texture_upload_reuses_dimensions_and_reallocates_on_resize() {
        assert_eq!(upload_plan(None, (640, 360)), UploadKind::Allocate);
        assert_eq!(upload_plan(Some((640, 360)), (640, 360)), UploadKind::Reuse);
        assert_eq!(
            upload_plan(Some((640, 360)), (1280, 720)),
            UploadKind::Resize
        );
    }

    #[test]
    fn resolution_label_only_emits_on_dimension_changes() {
        let mut last = None;
        assert_eq!(
            resolution_label(&mut last, (1920, 1080)),
            Some("1920×1080".into())
        );
        assert_eq!(resolution_label(&mut last, (1920, 1080)), None);
        assert_eq!(
            resolution_label(&mut last, (1280, 720)),
            Some("1280×720".into())
        );
        assert_eq!(resolution_label(&mut last, (1280, 720)), None);
    }

    #[test]
    fn cpu_fallback_converts_nv12_to_rgba_via_scalers() {
        let slot = PreviewSlot::default();
        let mut data = vec![0u8; nv12_size(4, 2)];
        data[..8].fill(128);
        data[8..].fill(128);
        let frame = slot.frame_with_color(
            data,
            4,
            2,
            1280,
            720,
            ColorMatrix::Bt709,
            ColorRange::Limited,
        );
        let image = cpu_frame_to_image(&frame);
        assert_eq!((image.size().width, image.size().height), (4, 2));
        let rgb = CPU_CONVERTER.with(|cell| cell.borrow().rgba.clone());
        assert_eq!(rgb.len(), 4 * 2 * 4);
        assert!(
            rgb.as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| (110..=146).contains(&pixel[0]))
        );
    }
}
