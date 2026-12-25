use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ffmpeg::color;
use shuttercast_codec::{
    Codec, Converter, Decoder, PixelFormat, Scalers, VideoFrame, h264_access_units,
};
use shuttercast_core::Frame;
use shuttercast_core::control::Message;
use shuttercast_core::receiver::{Commands, DecodeTimeReporter};
use shuttercast_vcam::{Device, Format, PixelFormat as VcamPixelFormat, VirtualCamera};

/// Maximum preview texture dimensions; the decoded stream is never capped.
/// NV12 at 640×360 is ~0.35 MB/frame (vs ~2 MB/frame for 960×540 RGBA).
pub const PREVIEW_MAX_WIDTH: u32 = 640;
pub const PREVIEW_MAX_HEIGHT: u32 = 360;

/// Byte length of packed NV12 (`Y` plane followed by interleaved `UV`).
/// Requires even dimensions (YUV420P-safe).
pub fn nv12_size(width: u32, height: u32) -> usize {
    debug_assert!(width.is_multiple_of(2) && height.is_multiple_of(2));
    width as usize * height as usize * 3 / 2
}

/// Effective display/sink playout rate: `min(video.fps, cap)`, with `cap == 0`
/// meaning uncapped. HFR capture still decodes every frame to keep references.
pub fn effective_playout_fps(fps: u32, cap: u32) -> u32 {
    if cap == 0 {
        fps.max(1)
    } else {
        fps.min(cap).max(1)
    }
}

/// YUV matrix coefficients used by both the GPU shader and CPU fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

/// YUV luma/chroma range used by both the GPU shader and CPU fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorRange {
    Limited,
    Full,
}

/// Matches `shuttercast_codec`'s matrix selection for undecoded/unspecified streams.
pub fn color_of(picture: &VideoFrame) -> (ColorMatrix, ColorRange) {
    let matrix = match picture.color_space() {
        color::Space::BT709 => ColorMatrix::Bt709,
        color::Space::BT470BG | color::Space::SMPTE170M => ColorMatrix::Bt601,
        _ => {
            if picture.width() >= 1280 || picture.height() > 576 {
                ColorMatrix::Bt709
            } else {
                ColorMatrix::Bt601
            }
        }
    };
    let range = if picture.color_range() == color::Range::JPEG {
        ColorRange::Full
    } else {
        ColorRange::Limited
    };
    (matrix, range)
}

/// Fits `(width, height)` inside `(max_width, max_height)` without upscaling,
/// preserving aspect ratio and rounding down to even dimensions (YUV420P-safe).
pub fn preview_size(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_width == 0 || max_height == 0 {
        return (0, 0);
    }
    let scale = (f64::from(max_width) / f64::from(width))
        .min(f64::from(max_height) / f64::from(height))
        .min(1.0);
    let scaled_width = (f64::from(width) * scale).round() as u32;
    let scaled_height = (f64::from(height) * scale).round() as u32;
    (scaled_width.max(2) & !1, scaled_height.max(2) & !1)
}

/// Recycles contiguous pixel buffers (NV12 preview, YUYV / NV12 sink frames)
/// by exact byte size so steady-state streaming allocates no per-frame `Vec`.
#[derive(Default)]
struct BufferPool {
    buffers: HashMap<usize, Vec<Vec<u8>>>,
}

impl BufferPool {
    fn take(&mut self, size: usize) -> Vec<u8> {
        if size == 0 {
            return Vec::new();
        }
        self.buffers
            .get_mut(&size)
            .and_then(|bucket| bucket.pop())
            .unwrap_or_else(|| Vec::with_capacity(size))
    }

    fn recycle(&mut self, size: usize, mut data: Vec<u8>) {
        if size == 0 || data.capacity() < size || data.capacity() > size.saturating_mul(2) {
            return;
        }
        data.clear();
        let bucket = self.buffers.entry(size).or_default();
        if bucket.len() < POOL_MAX_PER_SIZE {
            bucket.push(data);
        }
    }
}

type PoolHandle = Arc<Mutex<BufferPool>>;

pub struct PreviewFrame {
    /// Packed NV12 pixels at preview (`width` × `height`) resolution: a `Y`
    /// plane of `width * height` bytes followed by an interleaved `UV` plane
    /// of `width * height / 2` bytes. Dimensions are always even.
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Oriented decoded stream dimensions for the Resolution stat tile.
    pub stream_width: u32,
    pub stream_height: u32,
    /// YUV matrix/range of the source so the GPU shader and CPU fallback
    /// decode the same NV12 bytes with matching colors.
    pub color_matrix: ColorMatrix,
    pub color_range: ColorRange,
    /// Pool that owns `data`'s allocation, returned when the UI drops the frame.
    pool: Option<(PoolHandle, usize)>,
}

impl Drop for PreviewFrame {
    fn drop(&mut self) {
        if let Some((pool, size)) = self.pool.take() {
            let data = std::mem::take(&mut self.data);
            pool.lock().unwrap().recycle(size, data);
        }
    }
}

impl PreviewFrame {
    /// The stream resolution shown in the UI, never the downscaled preview size.
    #[allow(dead_code)]
    pub fn stream_resolution(&self) -> String {
        format!("{}×{}", self.stream_width, self.stream_height)
    }
}

/// Depth of the preview playout queue. Bursts (HFR, USB bulk batching,
/// `write_vectored` batches) are held and drained one frame per render instead
/// of being collapsed into a single latest-only frame.
pub const PREVIEW_QUEUE: usize = 8;
/// Frames buffered before the very first render: the one-time "tiny delay,
/// then burst" playout cushion. Absorbs adb/USB arrival jitter.
pub const PREVIEW_MIN_BUFFERED: usize = 3;
/// Hard cap on that one-time delay when frames arrive slowly.
pub const PREVIEW_START_TIMEOUT: Duration = Duration::from_millis(150);
/// Steady playout cadence (~30 fps). Draining at a fixed interval instead of
/// on every 16 ms tick turns bursty arrivals into even frame spacing.
pub const PREVIEW_INTERVAL: Duration = Duration::from_millis(33);
/// Maximum recycled buffers kept per byte size (queue depth plus in-flight frames).
const POOL_MAX_PER_SIZE: usize = PREVIEW_QUEUE + 4;

struct PreviewQueue {
    frames: VecDeque<PreviewFrame>,
    /// Cumulative frames evicted on overflow, for diagnostics.
    dropped_oldest: u64,
    /// When the first frame of the current stream arrived.
    first_frame_at: Option<Instant>,
    /// True once the initial playout delay has been paid; later pops never wait.
    primed: bool,
    min_buffered: usize,
    start_timeout: Duration,
    min_interval: Duration,
    last_take: Option<Instant>,
}

#[derive(Clone)]
pub struct PreviewSlot {
    queue: Arc<Mutex<PreviewQueue>>,
    pool: PoolHandle,
}

impl Default for PreviewSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewSlot {
    pub fn new() -> Self {
        Self::with_playout_paced(
            PREVIEW_MIN_BUFFERED,
            PREVIEW_START_TIMEOUT,
            PREVIEW_INTERVAL,
        )
    }

    #[cfg(test)]
    fn with_playout(min_buffered: usize, start_timeout: Duration) -> Self {
        Self::with_playout_paced(min_buffered, start_timeout, Duration::ZERO)
    }

    fn with_playout_paced(
        min_buffered: usize,
        start_timeout: Duration,
        min_interval: Duration,
    ) -> Self {
        Self {
            queue: Arc::new(Mutex::new(PreviewQueue {
                frames: VecDeque::with_capacity(PREVIEW_QUEUE),
                dropped_oldest: 0,
                first_frame_at: None,
                primed: false,
                min_buffered,
                start_timeout,
                min_interval,
                last_take: None,
            })),
            pool: Arc::new(Mutex::new(BufferPool::default())),
        }
    }

    /// Takes a reusable pixel buffer of at least `size` bytes from the pool.
    /// Frames built from it return the allocation here on `Drop`.
    pub fn take_buffer(&self, size: usize) -> Vec<u8> {
        self.pool.lock().unwrap().take(size)
    }

    /// Returns an unused buffer to the pool (e.g. after a conversion error).
    pub fn return_buffer(&self, size: usize, data: Vec<u8>) {
        self.pool.lock().unwrap().recycle(size, data);
    }

    /// Wraps a pooled NV12 buffer in a `PreviewFrame` that recycles it on `Drop`.
    #[allow(dead_code)]
    pub fn frame(
        &self,
        data: Vec<u8>,
        width: u32,
        height: u32,
        stream_width: u32,
        stream_height: u32,
    ) -> PreviewFrame {
        self.frame_with_color(
            data,
            width,
            height,
            stream_width,
            stream_height,
            ColorMatrix::Bt709,
            ColorRange::Limited,
        )
    }

    /// Wraps a pooled NV12 buffer with the source's colorimetry metadata.
    #[allow(clippy::too_many_arguments)]
    pub fn frame_with_color(
        &self,
        data: Vec<u8>,
        width: u32,
        height: u32,
        stream_width: u32,
        stream_height: u32,
        color_matrix: ColorMatrix,
        color_range: ColorRange,
    ) -> PreviewFrame {
        let size = data.len();
        PreviewFrame {
            data,
            width,
            height,
            stream_width,
            stream_height,
            color_matrix,
            color_range,
            pool: Some((self.pool.clone(), size)),
        }
    }

    /// Enqueues a decoded preview frame; on overflow the oldest frame is dropped
    /// so the playout delay stays bounded even if the UI cannot keep up.
    pub fn set(&self, frame: PreviewFrame) {
        let mut queue = self.queue.lock().unwrap();
        if queue.first_frame_at.is_none() {
            queue.first_frame_at = Some(Instant::now());
        }
        let evicted = if queue.frames.len() >= PREVIEW_QUEUE {
            let evicted = queue.frames.pop_front();
            queue.dropped_oldest += 1;
            tracing::debug!(
                dropped_oldest = queue.dropped_oldest,
                buffered = queue.frames.len(),
                "preview playout overflow, dropped oldest frame"
            );
            evicted
        } else {
            None
        };
        queue.frames.push_back(frame);
        drop(queue);
        // Drop outside the queue lock so the evicted frame can recycle its pool buffer.
        drop(evicted);
    }

    /// Pops the oldest frame, one frame per render (FIFO, not latest-only).
    /// The first pop is held until `min_buffered` frames are queued or
    /// `start_timeout` elapses; after priming this never waits on the network.
    pub fn take(&self) -> Option<PreviewFrame> {
        let mut queue = self.queue.lock().unwrap();
        let now = Instant::now();
        if !queue.primed {
            let ready = queue.frames.len() >= queue.min_buffered
                || queue
                    .first_frame_at
                    .is_some_and(|at| now.duration_since(at) >= queue.start_timeout);
            if !ready {
                return None;
            }
            queue.primed = true;
            tracing::debug!(buffered = queue.frames.len(), "preview playout primed");
        }
        // Allow a small early slack so a 16 ms UI timer can sustain 60 fps
        // (and a 30/15 fps cadence does not alias down to half rate).
        const SLACK: Duration = Duration::from_millis(4);
        if !queue.min_interval.is_zero()
            && queue
                .last_take
                .is_some_and(|at| now.duration_since(at) + SLACK < queue.min_interval)
        {
            return None;
        }
        let frame = queue.frames.pop_front()?;
        queue.last_take = Some(now);
        Some(frame)
    }

    /// True while the queue has room for another converted preview frame.
    pub fn wants_frame(&self) -> bool {
        self.queue.lock().unwrap().frames.len() < PREVIEW_QUEUE
    }

    /// True when the playout cadence and queue depth allow converting another
    /// decoded frame. The decoder uses this to skip NV12 preview conversion on
    /// HFR frames the capped display cannot consume (e.g. every other frame of
    /// a 120 Hz stream at the default 60 fps cap), keeping at most one frame
    /// queued ahead of the cadence.
    pub fn accepts_frame(&self) -> bool {
        let queue = self.queue.lock().unwrap();
        let buffered = queue.frames.len();
        if buffered >= PREVIEW_QUEUE {
            return false;
        }
        const SLACK: Duration = Duration::from_millis(4);
        !(queue.min_interval > Duration::ZERO
            && buffered >= 1
            && queue
                .last_take
                .is_some_and(|at| Instant::now().duration_since(at) + SLACK < queue.min_interval))
    }

    /// Sets the steady playout cadence (one frame per `1/fps` seconds).
    /// A 60 fps cap on a 120 Hz HFR stream drains at 16 ms per frame while the
    /// queue absorbs excess decoded frames.
    pub fn set_target_fps(&self, fps: u32) {
        let interval = Duration::from_micros(1_000_000 / u64::from(fps.max(1)));
        let mut queue = self.queue.lock().unwrap();
        queue.min_interval = interval;
        queue.last_take = None;
    }

    /// Drops stale frames and re-arms the one-time playout delay for a new stream.
    pub fn reset(&self) {
        let mut queue = self.queue.lock().unwrap();
        let stale = std::mem::take(&mut queue.frames);
        queue.first_frame_at = None;
        queue.primed = false;
        queue.last_take = None;
        drop(queue);
        // Recycle stale buffers outside the queue lock.
        drop(stale);
        tracing::debug!("preview playout reset");
    }
}

#[cfg(test)]
impl PreviewSlot {
    pub fn buffered(&self) -> usize {
        self.queue.lock().unwrap().frames.len()
    }

    pub fn dropped_oldest(&self) -> u64 {
        self.queue.lock().unwrap().dropped_oldest
    }

    pub fn pooled(&self, size: usize) -> usize {
        self.pool
            .lock()
            .unwrap()
            .buffers
            .get(&size)
            .map_or(0, Vec::len)
    }
}

pub trait FrameSink: Send {
    fn write(&mut self, data: &[u8], format: Format) -> Result<(), String>;

    fn finish(&mut self) {}
}

pub struct FileSink {
    file: File,
    frames: u64,
}

impl FileSink {
    pub fn new(file: File) -> Self {
        Self { file, frames: 0 }
    }
}

impl FrameSink for FileSink {
    fn write(&mut self, data: &[u8], _format: Format) -> Result<(), String> {
        self.file.write_all(data).map_err(|err| err.to_string())?;
        self.frames += 1;
        Ok(())
    }

    fn finish(&mut self) {
        tracing::info!(frames = self.frames, "wrote frames to the file sink");
    }
}

pub struct VirtualCameraSink {
    device: Device,
    pixel: VcamPixelFormat,
    camera: Option<Box<dyn VirtualCamera>>,
    format: Option<Format>,
    dropped: Arc<AtomicU64>,
}

impl VirtualCameraSink {
    pub fn new(device: Device, pixel: VcamPixelFormat) -> Self {
        Self {
            device,
            pixel,
            camera: None,
            format: None,
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl FrameSink for VirtualCameraSink {
    fn write(&mut self, data: &[u8], format: Format) -> Result<(), String> {
        let format = match self.pixel {
            VcamPixelFormat::Nv12 => Format::nv12(format.width, format.height),
            VcamPixelFormat::Yuyv => Format::new(format.width, format.height),
        };
        if self.format != Some(format) {
            // G30: close the previous backend explicitly before replacing it.
            if let Some(mut camera) = self.camera.take() {
                camera.close().map_err(|err| err.to_string())?;
            }
            self.camera =
                Some(shuttercast_vcam::open(&self.device, format).map_err(|err| err.to_string())?);
            self.format = Some(format);
        }
        let camera = self
            .camera
            .as_mut()
            .ok_or_else(|| "the virtual camera is not open".to_string())?;
        match camera.write(data) {
            Ok(true) => Ok(()),
            Ok(false) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(err) => Err(err.to_string()),
        }
    }

    fn finish(&mut self) {
        if let Some(mut camera) = self.camera.take()
            && let Err(err) = camera.close()
        {
            tracing::warn!(%err, "cannot close the virtual camera");
        }
        let dropped = self.dropped.load(Ordering::Relaxed);
        if dropped > 0 {
            tracing::info!(dropped, "the virtual camera consumer did not keep up");
        }
    }
}

/// Resolves the pixel format all sinks must be fed. A `--sink-file` always
/// writes YUYV, so a mixed file + virtual-camera run negotiates YUYV for both.
fn negotiate_pixel(
    preferred: VcamPixelFormat,
    file: Option<&std::path::Path>,
    supports_nv12: bool,
) -> VcamPixelFormat {
    if file.is_some() || preferred == VcamPixelFormat::Yuyv || !supports_nv12 {
        VcamPixelFormat::Yuyv
    } else {
        VcamPixelFormat::Nv12
    }
}

/// Opens the configured sinks and returns the pixel format every sink must be fed.
pub fn sinks(
    choice: &str,
    file: Option<&std::path::Path>,
    preferred: VcamPixelFormat,
) -> (Vec<Box<dyn FrameSink>>, String, VcamPixelFormat) {
    let mut sinks: Vec<Box<dyn FrameSink>> = Vec::new();
    let mut label = "not found".to_string();
    let mut negotiated = negotiate_pixel(preferred, file, true);
    if choice != "none"
        && let Ok(devices) = shuttercast_vcam::devices()
    {
        let device = if choice == "auto" {
            devices.into_iter().next()
        } else {
            devices.into_iter().find(|device| device.id == choice)
        };
        if let Some(device) = device {
            label = device.name.clone();
            negotiated = negotiate_pixel(preferred, file, device.supports(VcamPixelFormat::Nv12));
            sinks.push(Box::new(VirtualCameraSink::new(device, negotiated)));
        }
    }
    if let Some(path) = file {
        match File::create(path) {
            Ok(file) => sinks.push(Box::new(FileSink::new(file))),
            Err(err) => tracing::error!(%err, path = %path.display(), "cannot open the frame file"),
        }
    }
    (sinks, label, negotiated)
}

pub struct PipelineHandle {
    thread: Option<JoinHandle<()>>,
}

impl PipelineHandle {
    pub fn join(mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub struct PipelineInput {
    pub frames: tokio::sync::mpsc::Receiver<Frame>,
    pub codec: Codec,
    pub sinks: Vec<Box<dyn FrameSink>>,
    pub preview: Option<PreviewSlot>,
    /// Gate NV12 preview conversion; false for headless runs and while the
    /// user hides the video preview.
    pub preview_enabled: Arc<AtomicBool>,
    pub mirror: Arc<AtomicBool>,
    pub rotation: Arc<AtomicU8>,
    /// Negotiated output pixel format for all sinks (from `sinks()`).
    pub vcam_format: VcamPixelFormat,
    /// Called after a new preview frame is queued so the UI redraws on demand
    /// instead of polling on a constant timer.
    pub redraw: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Set by the decoder thread once it knows whether hardware decode opened
    /// successfully, surfaced in the UI diagnostics.
    pub hardware_decode: Arc<AtomicBool>,
    /// Requested display/playout fps. HFR capture decodes every frame (to keep
    /// H.264 references intact) but sinks/output are throttled to this rate.
    pub target_fps: u32,
    /// Optional cap on display/sink playout (0 = uncapped). The effective rate
    /// is `min(target_fps, playout_fps_cap)` when cap > 0; every H.264 frame is
    /// still decoded to preserve reference frames.
    pub playout_fps_cap: u32,
    pub decode_time: DecodeTimeReporter,
    pub commands: Commands,
}

pub fn spawn(input: PipelineInput) -> PipelineHandle {
    let thread = thread::Builder::new()
        .name("shuttercast-decoder".into())
        .spawn(move || run(input))
        .expect("the decoder thread can be created");
    PipelineHandle {
        thread: Some(thread),
    }
}

fn run(input: PipelineInput) {
    let PipelineInput {
        mut frames,
        codec,
        mut sinks,
        preview,
        preview_enabled,
        mirror,
        rotation,
        vcam_format,
        redraw,
        hardware_decode,
        target_fps,
        playout_fps_cap,
        decode_time,
        commands,
    } = input;
    let mut decoder = match Decoder::new_hwaccel(codec) {
        Ok(decoder) => decoder,
        Err(err) => {
            tracing::error!(%err, "cannot create the decoder");
            return;
        }
    };
    hardware_decode.store(decoder.is_hardware_accelerated(), Ordering::Relaxed);
    if let Some(backend) = decoder.hardware_backend() {
        tracing::info!(backend, "video decoder: hardware acceleration");
    } else {
        tracing::info!("video decoder: software decoding");
    }
    let mut converter = Converter::new();
    let mut scalers = Scalers::new();
    // Reusable contiguous sink frame (NV12 or YUYV422, matching `vcam_format`).
    let mut sink_buffer = Vec::new();
    let mut pictures: Vec<VideoFrame> = Vec::new();
    let mut last_pts90: Option<u64> = None;
    // HFR streams decode > effective playout fps to keep H.264 references
    // intact; throttle expensive full-res sink conversion/output to the same
    // capped rate as the display (`app.rs::establish` sets the preview cadence).
    let playout_fps = effective_playout_fps(target_fps, playout_fps_cap);
    let sink_interval = (playout_fps < target_fps || target_fps > 30)
        .then(|| Duration::from_micros(1_000_000 / u64::from(playout_fps)));
    let mut last_sink = None::<Instant>;
    while let Some(frame) = frames.blocking_recv() {
        let started = Instant::now();
        // G03: FLAG_DISCONT marks a decoder discontinuity; reset() is non-terminal.
        if frame.is_discont()
            && let Err(err) = decoder.reset()
        {
            tracing::warn!(%err, "cannot reset the decoder after a discontinuity");
            let _ = commands.send(Message::KeyframeRequest);
            continue;
        }
        // G31: one `Frame` may hold multiple H.264 access units (Android MediaCodec
        // buffers), so split via `h264_access_units` and push each unit with the
        // same wrap-extended 90 kHz PTS converted to microseconds.
        let pts90 = frame.pts90(last_pts90);
        last_pts90 = Some(pts90);
        let pts_us = (pts90 * 1000 / 90) as i64;
        // Avoid the fallback Vec allocation when a frame has no H.264 start codes.
        let single = [frame.data.as_slice()];
        let access_units;
        let units: &[&[u8]] = if codec == Codec::H264 {
            access_units = h264_access_units(&frame.data);
            if access_units.is_empty() {
                &single
            } else {
                &access_units
            }
        } else {
            &single
        };
        pictures.clear();
        let mut failed = false;
        for unit in units {
            match decoder.push_hw(unit, pts_us) {
                Ok(decoded) => pictures.extend(decoded),
                Err(err) => {
                    tracing::warn!(%err, "cannot decode a frame, asking for a keyframe");
                    let _ = commands.send(Message::KeyframeRequest);
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            continue;
        }
        let mirrored = frame.is_mirror() ^ mirror.load(Ordering::Relaxed);
        let quarter_turns =
            (frame.rotation() / 90 + u16::from(rotation.load(Ordering::Relaxed))) % 4;
        for picture in pictures.drain(..) {
            // Preview frames are produced only when the capped playout cadence
            // can consume them; decoding above still happens on every frame to
            // preserve H.264 references, but skipped frames never leave GPU
            // memory (no `av_hwframe_transfer_data` readback).
            let want_preview = preview_enabled.load(Ordering::Relaxed)
                && preview.as_ref().is_none_or(|slot| slot.accepts_frame());
            let want_sink = !sinks.is_empty()
                && sink_interval.is_none_or(|interval| {
                    last_sink.is_none_or(|at: Instant| at.elapsed() >= interval.mul_f64(0.75))
                });
            if !want_preview && !want_sink {
                continue;
            }
            let picture = match decoder.transfer(picture) {
                Ok(picture) => picture,
                Err(err) => {
                    tracing::warn!(%err, "cannot transfer a hardware frame");
                    let _ = commands.send(Message::KeyframeRequest);
                    continue;
                }
            };
            // Preview-only or sink-paused frame: skip full-resolution YUV
            // rotation/transpose and convert directly to downscaled NV12.
            if !want_sink {
                if let Some(slot) = preview.as_ref() {
                    preview_only_picture(
                        &mut scalers,
                        &picture,
                        quarter_turns,
                        mirrored,
                        slot,
                        redraw.as_ref(),
                    );
                }
                continue;
            }
            last_sink = Some(Instant::now());
            let oriented =
                match converter.orient(&picture, quarter_turns * 90, mirrored, &mut scalers) {
                    Ok(oriented) => oriented,
                    Err(err) => {
                        tracing::warn!(%err, "cannot orient a frame");
                        continue;
                    }
                };
            handle_picture(
                &mut scalers,
                oriented,
                &mut sinks,
                &mut sink_buffer,
                vcam_format,
                want_preview,
                &preview,
                redraw.as_ref(),
            );
        }
        decode_time.report(started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32);
    }
    for sink in &mut sinks {
        sink.finish();
    }
    tracing::info!("the decoder thread finished");
}

/// Copies packed NV12 planes from a `VideoFrame` whose dimensions already
/// match the preview, honouring plane strides (VA-API hwframe transfers can
/// carry row padding).
fn copy_nv12_planes(picture: &VideoFrame, out: &mut [u8]) {
    let w = picture.width() as usize;
    let h = picture.height() as usize;
    let y_size = w * h;
    let uv_w = w; // interleaved UV pairs: w/2 pairs × 2 bytes
    let uv_h = h / 2;
    let y_stride = picture.stride(0);
    let uv_stride = picture.stride(1);
    let y_src = picture.data(0);
    let uv_src = picture.data(1);
    if y_stride == w && uv_stride == uv_w {
        out[..y_size].copy_from_slice(&y_src[..y_size]);
        out[y_size..].copy_from_slice(&uv_src[..uv_w * uv_h]);
    } else {
        for row in 0..h {
            out[row * w..(row + 1) * w].copy_from_slice(&y_src[row * y_stride..row * y_stride + w]);
        }
        for row in 0..uv_h {
            let start = y_size + row * uv_w;
            out[start..start + uv_w]
                .copy_from_slice(&uv_src[row * uv_stride..row * uv_stride + uv_w]);
        }
    }
}

/// Produces packed NV12 bytes at `(width, height)` in `out`. When the source
/// is already NV12 at that exact size, copy the two planes directly with no
/// swscale work; otherwise use a cached swscale context for one-pass scaling.
fn preview_nv12(
    scalers: &mut Scalers,
    source: &VideoFrame,
    width: u32,
    height: u32,
    out: &mut Vec<u8>,
) -> bool {
    let size = nv12_size(width, height);
    if source.format() == PixelFormat::NV12 && source.width() == width && source.height() == height
    {
        out.clear();
        out.resize(size, 0);
        copy_nv12_planes(source, out);
        return true;
    }
    scalers
        .convert_to_size(source, PixelFormat::NV12, width, height, out)
        .is_ok()
}

/// Preview-only fast path: converts straight to downscaled NV12 in a pooled
/// buffer, skipping the small-image orientation pass when the transform is
/// identity. When a transform is needed, the scratch NV12 buffer is reused
/// across frames and only the final rotated NV12 is written to the pooled frame.
fn preview_only_picture(
    scalers: &mut Scalers,
    picture: &VideoFrame,
    quarter_turns: u16,
    mirrored: bool,
    slot: &PreviewSlot,
    redraw: Option<&Arc<dyn Fn() + Send + Sync>>,
) {
    let quarter_turns = quarter_turns % 4;
    let raw_w = picture.width();
    let raw_h = picture.height();
    let odd = quarter_turns % 2 == 1;
    let (stream_w, stream_h) = if odd { (raw_h, raw_w) } else { (raw_w, raw_h) };
    let (pw, ph) = preview_size(stream_w, stream_h, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT);
    let (pre_w, pre_h) = if odd { (ph, pw) } else { (pw, ph) };
    let size = nv12_size(pw, ph);
    let mut data = slot.take_buffer(size);
    if quarter_turns == 0 && !mirrored {
        // Identity orientation: produce NV12 straight into the pooled frame.
        if !preview_nv12(scalers, picture, pw, ph, &mut data) {
            tracing::warn!("cannot scale a frame to preview NV12");
            slot.return_buffer(size, data);
            return;
        }
    } else {
        let scratch_size = nv12_size(pre_w, pre_h);
        let mut nv12 = slot.take_buffer(scratch_size);
        if !preview_nv12(scalers, picture, pre_w, pre_h, &mut nv12) {
            tracing::warn!("cannot scale a frame to preview NV12");
            slot.return_buffer(scratch_size, nv12);
            slot.return_buffer(size, data);
            return;
        }
        orient_nv12(&nv12, pre_w, pre_h, quarter_turns, mirrored, &mut data);
        slot.return_buffer(scratch_size, nv12);
    }
    let (color_matrix, color_range) = color_of(picture);
    publish_preview(
        slot,
        redraw,
        slot.frame_with_color(data, pw, ph, stream_w, stream_h, color_matrix, color_range),
    );
}

/// Rotates and mirrors one planar sample type (u8 luma, `[u8; 2]` UV pair,
/// `[u8; 4]` RGBA pixel) over a packed image. Matches `Converter::orient`:
/// horizontal mirror first, then clockwise quarter turns.
fn orient_plane<T: Copy>(
    source: &[T],
    source_width: usize,
    source_height: usize,
    quarter_turns: u16,
    mirror: bool,
    out: &mut [T],
) {
    let sw = source_width;
    let sh = source_height;
    let quarter_turns = quarter_turns % 4;
    let odd = quarter_turns % 2 == 1;
    let dw = if odd { sh } else { sw };
    for y in 0..sh {
        for x in 0..sw {
            let xs = if mirror { sw - 1 - x } else { x };
            let ys = y;
            let (dx, dy) = match quarter_turns {
                0 => (xs, ys),
                1 => (sh - 1 - ys, xs),
                2 => (sw - 1 - xs, sh - 1 - ys),
                _ => (ys, sw - 1 - xs),
            };
            out[dy * dw + dx] = source[y * sw + x];
        }
    }
}

/// Rotates and mirrors packed NV12 (Y plane + interleaved UV pairs) at small
/// preview size, keeping UV pairs intact.
fn orient_nv12(
    source: &[u8],
    source_width: u32,
    source_height: u32,
    quarter_turns: u16,
    mirror: bool,
    out: &mut Vec<u8>,
) {
    let sw = source_width as usize;
    let sh = source_height as usize;
    let quarter_turns = quarter_turns % 4;
    let odd = quarter_turns % 2 == 1;
    let (dw, dh) = if odd { (sh, sw) } else { (sw, sh) };
    out.clear();
    out.resize(nv12_size(dw as u32, dh as u32), 0);
    let y_size = sw * sh;
    orient_plane(
        &source[..y_size],
        sw,
        sh,
        quarter_turns,
        mirror,
        &mut out[..dw * dh],
    );
    let dst_y_size = dw * dh;
    orient_plane(
        source[y_size..].as_chunks::<2>().0,
        sw / 2,
        sh / 2,
        quarter_turns,
        mirror,
        out[dst_y_size..].as_chunks_mut::<2>().0,
    );
}

/// Reference RGBA orientation used by unit tests to cross-check `orient_nv12`.
#[cfg(test)]
fn orient_rgba(
    source: &[u8],
    source_width: u32,
    source_height: u32,
    quarter_turns: u16,
    mirror: bool,
    out: &mut Vec<u8>,
) {
    let sw = source_width as usize;
    let sh = source_height as usize;
    let quarter_turns = quarter_turns % 4;
    let odd = quarter_turns % 2 == 1;
    let (dw, dh) = if odd { (sh, sw) } else { (sw, sh) };
    out.clear();
    out.resize(dw * dh * 4, 0);
    orient_plane(
        source.as_chunks::<4>().0,
        sw,
        sh,
        quarter_turns,
        mirror,
        out.as_chunks_mut::<4>().0,
    );
}

/// Publishes a new preview frame and notifies the UI to schedule a redraw.
fn publish_preview(
    slot: &PreviewSlot,
    redraw: Option<&Arc<dyn Fn() + Send + Sync>>,
    frame: PreviewFrame,
) {
    slot.set(frame);
    if let Some(redraw) = redraw {
        redraw();
    }
}

/// Writes sink frames in the negotiated pixel format and, when a UI consumes
/// the preview, converts the oriented frame to downscaled NV12 in one pass.
#[allow(clippy::too_many_arguments)]
fn handle_picture(
    scalers: &mut Scalers,
    oriented: &VideoFrame,
    sinks: &mut [Box<dyn FrameSink>],
    sink_buffer: &mut Vec<u8>,
    vcam_format: VcamPixelFormat,
    preview_enabled: bool,
    preview: &Option<PreviewSlot>,
    redraw: Option<&Arc<dyn Fn() + Send + Sync>>,
) {
    let width = oriented.width();
    let height = oriented.height();
    if !sinks.is_empty() {
        let (pixel, format) = match vcam_format {
            VcamPixelFormat::Nv12 => (PixelFormat::NV12, Format::nv12(width, height)),
            VcamPixelFormat::Yuyv => (PixelFormat::YUYV422, Format::new(width, height)),
        };
        match scalers.convert_to_buffer(oriented, pixel, sink_buffer) {
            Ok(_) => {
                for sink in sinks {
                    if let Err(err) = sink.write(sink_buffer, format) {
                        tracing::warn!(%err, "cannot write a frame to a sink");
                    }
                }
            }
            Err(err) => tracing::warn!(%err, "cannot convert a frame to the sink format"),
        }
    }
    if !preview_enabled {
        return;
    }
    let Some(slot) = preview else {
        return;
    };
    if !slot.wants_frame() {
        return;
    }
    let (preview_width, preview_height) =
        preview_size(width, height, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT);
    let size = nv12_size(preview_width, preview_height);
    let mut data = slot.take_buffer(size);
    if preview_nv12(scalers, oriented, preview_width, preview_height, &mut data) {
        let (color_matrix, color_range) = color_of(oriented);
        publish_preview(
            slot,
            redraw,
            slot.frame_with_color(
                data,
                preview_width,
                preview_height,
                width,
                height,
                color_matrix,
                color_range,
            ),
        );
    } else {
        tracing::warn!("cannot scale a frame to preview NV12");
        slot.return_buffer(size, data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orient_rgba_rotates_and_mirrors_like_the_yuv_converter() {
        let source: Vec<u8> = [1u8, 2, 3, 4]
            .iter()
            .flat_map(|&id| [id, 0, 0, 255])
            .collect();
        let first = |out: &[u8]| -> Vec<u8> {
            out.as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| pixel[0])
                .collect()
        };
        let mut out = Vec::new();
        orient_rgba(&source, 2, 2, 0, false, &mut out);
        assert_eq!(first(&out), vec![1, 2, 3, 4]);
        orient_rgba(&source, 2, 2, 1, false, &mut out);
        assert_eq!(first(&out), vec![3, 1, 4, 2], "90° clockwise");
        orient_rgba(&source, 2, 2, 2, false, &mut out);
        assert_eq!(first(&out), vec![4, 3, 2, 1], "180°");
        orient_rgba(&source, 2, 2, 3, false, &mut out);
        assert_eq!(first(&out), vec![2, 4, 1, 3], "270° clockwise");
        orient_rgba(&source, 2, 2, 1, true, &mut out);
        assert_eq!(first(&out), vec![4, 2, 3, 1], "mirror then 90°");
    }

    #[test]
    fn preview_size_caps_dimensions_with_aspect_ratio_and_even_dims() {
        assert_eq!(
            preview_size(1920, 1080, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (640, 360)
        );
        assert_eq!(
            preview_size(1280, 720, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (640, 360)
        );
        // Portrait/rotated 1080×1920: capped by height, aspect preserved, even width.
        let (width, height) = preview_size(1080, 1920, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT);
        assert_eq!((width, height), (202, 360));
        assert_eq!(width % 2, 0);
        assert_eq!(height % 2, 0);

        // Odd source dimensions still produce YUV420P-safe even preview dimensions.
        for (src_width, src_height) in [(1921, 1081), (1001, 1001), (641, 361), (961, 541)] {
            let (width, height) =
                preview_size(src_width, src_height, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT);
            assert_eq!(width % 2, 0);
            assert_eq!(height % 2, 0);
            assert!(width <= PREVIEW_MAX_WIDTH);
            assert!(height <= PREVIEW_MAX_HEIGHT);
            assert!(width <= src_width && height <= src_height);
            let src_ratio = f64::from(src_width) / f64::from(src_height);
            let preview_ratio = f64::from(width) / f64::from(height);
            assert!(
                (src_ratio - preview_ratio).abs() < 0.01,
                "aspect ratio drift for {src_width}×{src_height} -> {width}×{height}"
            );
        }
    }

    #[test]
    fn preview_size_never_upscales_small_frames() {
        assert_eq!(
            preview_size(640, 360, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (640, 360)
        );
        assert_eq!(
            preview_size(320, 240, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (320, 240)
        );
        assert_eq!(
            preview_size(641, 361, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (638, 360)
        );
        assert_eq!(
            preview_size(0, 0, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT),
            (0, 0)
        );
    }

    #[test]
    fn preview_frame_keeps_stream_resolution_separate_from_preview_size() {
        let (width, height) = preview_size(1920, 1080, PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT);
        let frame = PreviewFrame {
            data: vec![0; nv12_size(width, height)],
            width,
            height,
            stream_width: 1920,
            stream_height: 1080,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            pool: None,
        };
        assert_eq!((frame.width, frame.height), (640, 360));
        assert_eq!(frame.stream_resolution(), "1920×1080");
        assert_eq!(frame.data.len(), 345_600);
        assert_eq!(
            frame.data.len(),
            640 * 360 * 3 / 2,
            "preview is packed NV12 (Y + interleaved UV)"
        );
        assert_eq!(
            frame.data.len(),
            960 * 540 * 4 / 6,
            "NV12 at 640×360 is 6× smaller than 960×540 RGBA"
        );
    }

    #[derive(Clone, Default)]
    struct CountingSink {
        frames: Arc<AtomicU64>,
        bytes: Arc<AtomicU64>,
        pixel: Arc<Mutex<Option<VcamPixelFormat>>>,
    }

    impl FrameSink for CountingSink {
        fn write(&mut self, data: &[u8], format: Format) -> Result<(), String> {
            self.frames.fetch_add(1, Ordering::Relaxed);
            self.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
            *self.pixel.lock().unwrap() = Some(format.pixel);
            Ok(())
        }
    }

    fn uniform_yuv420p(width: u32, height: u32) -> VideoFrame {
        let mut frame = VideoFrame::new(PixelFormat::YUV420P, width, height);
        frame.data_mut(0).fill(128);
        frame.data_mut(1).fill(128);
        frame.data_mut(2).fill(128);
        frame
    }

    #[test]
    fn preview_disabled_skips_rgba_conversion_and_still_feeds_sinks() {
        let source = uniform_yuv420p(1920, 1080);
        let mut scalers = Scalers::new();
        let mut sink_buffer = Vec::new();
        let slot = PreviewSlot::default();
        let counter = CountingSink::default();
        let mut sinks: Vec<Box<dyn FrameSink>> = vec![Box::new(counter.clone())];
        for _ in 0..2 {
            handle_picture(
                &mut scalers,
                &source,
                &mut sinks,
                &mut sink_buffer,
                VcamPixelFormat::Yuyv,
                false,
                &Some(slot.clone()),
                None,
            );
        }
        assert_eq!(slot.buffered(), 0, "headless never queues preview frames");
        assert!(slot.take().is_none());
        assert_eq!(counter.frames.load(Ordering::Relaxed), 2);
        assert_eq!(counter.bytes.load(Ordering::Relaxed), 2 * 1920 * 1080 * 2);
    }

    #[test]
    fn preview_enabled_downscales_in_one_pass_and_reuses_scaler() {
        let source = uniform_yuv420p(1920, 1080);
        let mut scalers = Scalers::new();
        let mut sink_buffer = Vec::new();
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        let mut sinks: Vec<Box<dyn FrameSink>> = Vec::new();
        let redraws = Arc::new(AtomicU64::new(0));
        let redraw: Arc<dyn Fn() + Send + Sync> = {
            let redraws = redraws.clone();
            Arc::new(move || {
                redraws.fetch_add(1, Ordering::Relaxed);
            })
        };
        // Two frames fill the playout cushion; drain them FIFO.
        for _ in 0..2 {
            handle_picture(
                &mut scalers,
                &source,
                &mut sinks,
                &mut sink_buffer,
                VcamPixelFormat::Nv12,
                true,
                &Some(slot.clone()),
                Some(&redraw),
            );
        }
        assert_eq!(redraws.load(Ordering::Relaxed), 2);
        assert_eq!(slot.buffered(), 2);
        for _ in 0..2 {
            let frame = slot.take().expect("preview published");
            assert_eq!((frame.width, frame.height), (640, 360));
            assert_eq!((frame.stream_width, frame.stream_height), (1920, 1080));
            assert_eq!(frame.data.len(), nv12_size(640, 360));
            assert!(
                frame.data.iter().all(|byte| (110..=146).contains(byte)),
                "both Y and UV planes stay near neutral 128"
            );
        }
        assert!(slot.take().is_none());
        assert!(sink_buffer.is_empty());
        assert_eq!(
            slot.pooled(nv12_size(640, 360)),
            2,
            "dropped frames recycle buffers"
        );
    }

    /// Small tagged frame whose first byte identifies the frame in FIFO checks.
    fn tagged_frame(id: u8) -> PreviewFrame {
        PreviewFrame {
            data: vec![id, 128, 128],
            width: 1,
            height: 1,
            stream_width: 1280,
            stream_height: 720,
            color_matrix: ColorMatrix::Bt709,
            color_range: ColorRange::Limited,
            pool: None,
        }
    }

    #[test]
    fn playout_burst_drains_in_fifo_order_one_frame_per_render() {
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        for id in 1..=4 {
            slot.set(tagged_frame(id));
        }
        assert_eq!(slot.buffered(), 4);
        assert_eq!(slot.dropped_oldest(), 0);
        for id in 1..=4 {
            assert_eq!(slot.take().expect("queued").data[0], id);
            assert_eq!(slot.buffered(), 4 - id as usize);
        }
        assert!(
            slot.take().is_none(),
            "an empty queue never blocks a render"
        );
    }

    #[test]
    fn playout_overflow_drops_oldest_and_keeps_newest_frames() {
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        let total = PREVIEW_QUEUE as u8 + 2;
        for id in 1..=total {
            slot.set(tagged_frame(id));
        }
        assert_eq!(slot.buffered(), PREVIEW_QUEUE);
        assert_eq!(slot.dropped_oldest(), 2);
        for id in 3..=total {
            assert_eq!(slot.take().expect("queued").data[0], id);
        }
        assert!(slot.take().is_none());
    }

    #[test]
    fn playout_pacing_spaces_frames_by_the_configured_interval() {
        let slot =
            PreviewSlot::with_playout_paced(2, Duration::from_secs(60), Duration::from_millis(30));
        slot.set(tagged_frame(1));
        slot.set(tagged_frame(2));
        assert_eq!(slot.take().expect("primed").data[0], 1);
        assert!(slot.take().is_none(), "second frame waits for the cadence");
        std::thread::sleep(Duration::from_millis(35));
        assert_eq!(slot.take().expect("paced").data[0], 2);
    }

    #[test]
    fn playout_gate_waits_for_min_buffered_then_never_waits_again() {
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        slot.set(tagged_frame(1));
        assert!(slot.take().is_none(), "one buffered frame is not enough");
        assert_eq!(slot.buffered(), 1);
        slot.set(tagged_frame(2));
        assert_eq!(slot.take().expect("primed").data[0], 1);
        assert_eq!(slot.take().expect("queued").data[0], 2);
        assert!(slot.take().is_none());
        // After priming, a single new frame is available immediately.
        slot.set(tagged_frame(3));
        assert_eq!(slot.take().expect("no second gate").data[0], 3);
    }

    #[test]
    fn playout_timeout_primes_when_frames_arrive_slowly() {
        let slot = PreviewSlot::with_playout(4, Duration::from_millis(5));
        slot.set(tagged_frame(7));
        assert!(slot.take().is_none(), "timeout has not elapsed");
        std::thread::sleep(Duration::from_millis(15));
        assert_eq!(slot.take().expect("timeout primed").data[0], 7);
        slot.set(tagged_frame(8));
        assert_eq!(slot.take().expect("no per-frame delay").data[0], 8);
    }

    #[test]
    fn playout_reset_clears_stale_frames_and_rearms_the_gate() {
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        slot.set(tagged_frame(1));
        slot.set(tagged_frame(2));
        assert_eq!(slot.take().expect("primed").data[0], 1);
        slot.reset();
        assert_eq!(slot.buffered(), 0);
        slot.set(tagged_frame(9));
        assert!(slot.take().is_none(), "the one-time delay is armed again");
        slot.set(tagged_frame(10));
        assert_eq!(slot.take().expect("reprimed").data[0], 9);
        assert_eq!(slot.take().expect("queued").data[0], 10);
    }

    #[test]
    fn nv12_negotiation_respects_preference_file_and_device_support() {
        let file = std::path::Path::new("frame.yuv");
        assert_eq!(
            negotiate_pixel(VcamPixelFormat::Nv12, None, true),
            VcamPixelFormat::Nv12,
            "NV12 is native when the device advertises it"
        );
        assert_eq!(
            negotiate_pixel(VcamPixelFormat::Yuyv, None, true),
            VcamPixelFormat::Yuyv,
            "explicit YUYV preference wins"
        );
        assert_eq!(
            negotiate_pixel(VcamPixelFormat::Nv12, None, false),
            VcamPixelFormat::Yuyv,
            "devices without NV12 fall back to YUYV"
        );
        assert_eq!(
            negotiate_pixel(VcamPixelFormat::Nv12, Some(file), true),
            VcamPixelFormat::Yuyv,
            "--sink-file writes YUYV so all sinks share one conversion"
        );
        let (output, _, format) = super::sinks("none", None, VcamPixelFormat::Nv12);
        assert!(output.is_empty());
        assert_eq!(format, VcamPixelFormat::Nv12);
        let (output, _, format) = super::sinks("none", None, VcamPixelFormat::Yuyv);
        assert!(output.is_empty());
        assert_eq!(format, VcamPixelFormat::Yuyv);
    }

    #[test]
    fn nv12_sink_writes_semi_planar_buffer_and_yuyv_writes_packed_buffer() {
        let source = uniform_yuv420p(1280, 720);
        let mut scalers = Scalers::new();
        let mut sink_buffer = Vec::new();
        let slot = PreviewSlot::default();
        let counter = CountingSink::default();
        let mut sinks: Vec<Box<dyn FrameSink>> = vec![Box::new(counter.clone())];
        handle_picture(
            &mut scalers,
            &source,
            &mut sinks,
            &mut sink_buffer,
            VcamPixelFormat::Nv12,
            false,
            &Some(slot.clone()),
            None,
        );
        assert_eq!(counter.bytes.load(Ordering::Relaxed), 1280 * 720 * 3 / 2);
        assert_eq!(
            *counter.pixel.lock().unwrap(),
            Some(VcamPixelFormat::Nv12),
            "the sink receives the NV12 format"
        );
        let nv12_capacity = sink_buffer.capacity();
        handle_picture(
            &mut scalers,
            &source,
            &mut sinks,
            &mut sink_buffer,
            VcamPixelFormat::Yuyv,
            false,
            &Some(slot.clone()),
            None,
        );
        assert_eq!(
            counter.bytes.load(Ordering::Relaxed),
            1280 * 720 * 3 / 2 + 1280 * 720 * 2
        );
        assert_eq!(*counter.pixel.lock().unwrap(), Some(VcamPixelFormat::Yuyv));
        assert!(
            sink_buffer.capacity() >= nv12_capacity,
            "the same sink buffer allocation is reused across formats"
        );
    }

    #[test]
    fn preview_buffers_are_recycled_on_drop_and_overflow() {
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        let size = 16;
        let mut data = slot.take_buffer(size);
        data.resize(size, 0);
        let ptr = data.as_ptr();
        let frame = slot.frame(data, 2, 2, 1280, 720);
        drop(frame);
        assert_eq!(slot.pooled(size), 1);
        let mut recycled = slot.take_buffer(size);
        recycled.resize(size, 0);
        assert_eq!(
            recycled.as_ptr(),
            ptr,
            "the same allocation is handed out again"
        );
        assert_eq!(slot.pooled(size), 0);
        drop(recycled);

        let mut pointers = Vec::new();
        for id in 1..=(PREVIEW_QUEUE as u8 + 2) {
            let mut data = slot.take_buffer(size);
            data.resize(size, 0);
            pointers.push(data.as_ptr());
            data[0] = id;
            slot.set(slot.frame(data, 1, 1, 1280, 720));
        }
        assert_eq!(slot.dropped_oldest(), 2);
        assert_eq!(slot.buffered(), PREVIEW_QUEUE);
        assert_eq!(slot.pooled(size), 1, "evicted frames return their buffers");
        // Draining and re-filling reuses the exact allocations without new Vecs.
        for _ in 0..PREVIEW_QUEUE {
            drop(slot.take().expect("queued"));
        }
        assert_eq!(slot.pooled(size), PREVIEW_QUEUE + 1);
        let reused: Vec<_> = (0..PREVIEW_QUEUE)
            .map(|_| {
                let buf = slot.take_buffer(size);
                buf.as_ptr()
            })
            .collect();
        assert!(
            reused.iter().all(|ptr| pointers.contains(ptr)),
            "refilling takes only previously allocated buffers from the pool"
        );
    }

    #[test]
    fn identity_preview_skips_orientation_and_notifies_redraw() {
        let source = uniform_yuv420p(640, 360);
        let slot = PreviewSlot::with_playout(1, Duration::from_secs(60));
        let redraws = Arc::new(AtomicU64::new(0));
        let redraw: Arc<dyn Fn() + Send + Sync> = {
            let redraws = redraws.clone();
            Arc::new(move || {
                redraws.fetch_add(1, Ordering::Relaxed);
            })
        };
        preview_only_picture(&mut Scalers::new(), &source, 0, false, &slot, Some(&redraw));
        assert_eq!(redraws.load(Ordering::Relaxed), 1);
        let frame = slot.take().expect("identity preview primed and published");
        assert_eq!((frame.width, frame.height), (640, 360));
        assert_eq!((frame.stream_width, frame.stream_height), (640, 360));
        let size = nv12_size(640, 360);
        assert_eq!(frame.data.len(), size);
        assert!(frame.data.iter().all(|byte| (110..=146).contains(byte)));
        let ptr = frame.data.as_ptr();
        drop(frame);
        assert_eq!(slot.pooled(size), 1);
        let recycled = slot.take_buffer(size);
        assert_eq!(recycled.as_ptr(), ptr);

        // A rotated preview exercises the non-identity NV12 path and still redraws.
        preview_only_picture(&mut Scalers::new(), &source, 1, false, &slot, Some(&redraw));
        assert_eq!(redraws.load(Ordering::Relaxed), 2);
        let rotated = slot.take().expect("rotated preview published");
        assert_eq!((rotated.width, rotated.height), (202, 360));
        assert_eq!((rotated.stream_width, rotated.stream_height), (360, 640));
        assert_eq!(rotated.data.len(), nv12_size(202, 360));
    }

    fn uniform_nv12(width: u32, height: u32, y: u8, u: u8, v: u8) -> VideoFrame {
        let mut frame = VideoFrame::new(PixelFormat::NV12, width, height);
        frame.data_mut(0).fill(y);
        for pair in frame.data_mut(1).as_chunks_mut::<2>().0 {
            *pair = [u, v];
        }
        frame.set_color_space(color::Space::BT709);
        frame.set_color_range(color::Range::MPEG);
        frame
    }

    #[test]
    fn preview_nv12_copies_planes_directly_when_size_and_format_match() {
        let source = uniform_nv12(640, 360, 91, 77, 199);
        let slot = PreviewSlot::with_playout(1, Duration::from_secs(60));
        preview_only_picture(&mut Scalers::new(), &source, 0, false, &slot, None);
        let frame = slot.take().expect("preview published");
        assert_eq!((frame.width, frame.height), (640, 360));
        assert_eq!(frame.data.len(), nv12_size(640, 360));
        assert_eq!(frame.color_matrix, ColorMatrix::Bt709);
        assert_eq!(frame.color_range, ColorRange::Limited);
        let y_size = 640 * 360;
        assert!(frame.data[..y_size].iter().all(|&b| b == 91));
        assert!(
            frame.data[y_size..]
                .as_chunks::<2>()
                .0
                .iter()
                .all(|uv| uv == &[77, 199])
        );
    }

    #[test]
    fn orient_nv12_rotates_and_mirrors_y_and_uv_pairs_like_the_rgba_reference() {
        // 4×4 NV12: 16 Y bytes followed by 2×2 = 4 interleaved UV pairs.
        let mut source = vec![0u8; nv12_size(4, 4)];
        source[..16].copy_from_slice(&(1..=16).collect::<Vec<u8>>());
        for (index, pair) in source[16..].as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let id = index as u8 + 1;
            *pair = [id, id.wrapping_add(100)];
        }
        let mut out = Vec::new();
        for (turns, mirror, expected_y, expected_uv) in [
            (0, false, (1..=16).collect::<Vec<u8>>(), vec![1, 2, 3, 4]),
            (
                1,
                false,
                vec![13, 9, 5, 1, 14, 10, 6, 2, 15, 11, 7, 3, 16, 12, 8, 4],
                vec![3, 1, 4, 2],
            ),
            (2, false, (1..=16).rev().collect(), vec![4, 3, 2, 1]),
            (
                3,
                false,
                vec![4, 8, 12, 16, 3, 7, 11, 15, 2, 6, 10, 14, 1, 5, 9, 13],
                vec![2, 4, 1, 3],
            ),
            (
                1,
                true,
                vec![16, 12, 8, 4, 15, 11, 7, 3, 14, 10, 6, 2, 13, 9, 5, 1],
                vec![4, 2, 3, 1],
            ),
        ] {
            orient_nv12(&source, 4, 4, turns, mirror, &mut out);
            assert_eq!(out.len(), nv12_size(4, 4));
            assert_eq!(
                &out[..16],
                expected_y.as_slice(),
                "turns {turns} mirror {mirror}"
            );
            let uv: Vec<u8> = out[16..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    assert_eq!(pair[1], pair[0].wrapping_add(100), "UV pairs stay intact");
                    pair[0]
                })
                .collect();
            assert_eq!(uv, expected_uv, "turns {turns} mirror {mirror} UV");
        }
    }

    #[test]
    fn effective_playout_fps_caps_hfr_and_zero_is_uncapped() {
        assert_eq!(effective_playout_fps(120, 60), 60);
        assert_eq!(effective_playout_fps(30, 60), 30);
        assert_eq!(effective_playout_fps(30, 15), 15);
        assert_eq!(effective_playout_fps(120, 0), 120);
        assert_eq!(effective_playout_fps(0, 0), 1);
        assert_eq!(effective_playout_fps(0, 60), 1);
    }

    #[test]
    fn accepts_frame_paces_hfr_preview_conversion_to_the_playout_cap() {
        let slot = PreviewSlot::with_playout(2, Duration::from_secs(60));
        slot.set_target_fps(60);
        assert!(
            slot.accepts_frame(),
            "empty queue always allows the first conversion"
        );
        slot.set(tagged_frame(1));
        assert!(slot.accepts_frame(), "one frame ahead is allowed");
        slot.set(tagged_frame(2));
        assert_eq!(slot.take().expect("primed").data[0], 1);
        assert!(
            !slot.accepts_frame(),
            "a 120 Hz decoder skips conversion until the 60 Hz cadence elapses"
        );
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            slot.accepts_frame(),
            "next cadence allows another conversion"
        );
    }

    #[test]
    fn preview_buffers_recycle_across_identity_and_rotated_nv12_frames() {
        let source = uniform_nv12(640, 360, 100, 90, 200);
        let slot = PreviewSlot::with_playout(1, Duration::from_secs(60));
        let mut scalers = Scalers::new();
        let mut seen = Vec::new();
        for turns in [0, 1, 0, 1] {
            let before = slot.pooled(nv12_size(640, 360))
                + slot.pooled(nv12_size(202, 360))
                + slot.pooled(nv12_size(360, 202));
            preview_only_picture(&mut scalers, &source, turns, false, &slot, None);
            let frame = slot.take().expect("preview published");
            let size = frame.data.len();
            let ptr = frame.data.as_ptr();
            seen.push(ptr);
            drop(frame);
            assert!(slot.pooled(size) >= 1, "frame buffer returned to the pool");
            let recycled = slot.take_buffer(size);
            assert_eq!(
                recycled.as_ptr(),
                ptr,
                "same allocation is handed out again"
            );
            assert!(slot.pooled(size) <= POOL_MAX_PER_SIZE);
            let after = slot.pooled(nv12_size(640, 360))
                + slot.pooled(nv12_size(202, 360))
                + slot.pooled(nv12_size(360, 202));
            assert!(
                after <= before + 2,
                "rotation scratch and frame data recycle without unbounded growth"
            );
        }
        let distinct: std::collections::HashSet<_> = seen.iter().copied().collect();
        assert!(
            distinct.len() <= 3,
            "identity + rotated previews recycle at most three pooled buffers"
        );
    }
}
