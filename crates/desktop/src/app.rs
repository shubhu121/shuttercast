use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use shuttercast_codec::Codec;
use shuttercast_core::control::{AudioInputInfo, AudioInputs, CameraState};
use shuttercast_core::discovery::{Browser, DiscoveredDevice};
use shuttercast_core::receiver::{
    ConnectOptions, PairingDecision, Receiver, ReceiverConfig, ReceiverEvent, ReceiverStats,
};
use shuttercast_core::session::{
    AudioCodec, CameraInfo, Facing, QualityProfile, Transport, VideoCodec, VideoTarget,
};
use slint::{ComponentHandle, Model as _, ModelRc, SharedString, VecModel};

use crate::audio::{self, AudioHandle};
use crate::config::{BITRATES, Config, Store};
use crate::gpu_preview;
use crate::pipeline::{self, PipelineHandle, PreviewSlot};
use crate::usb;
use crate::{AppWindow, DeviceItem, Options, PairedItem};

const HISTORY: usize = 60;
const LOG_LINES: usize = 24;
const PAIRING_TIMEOUT: Duration = Duration::from_secs(8);
const AUDIO_BITRATES: [u32; 6] = [16, 24, 32, 48, 64, 96];

struct Session {
    receiver: Receiver,
    pipeline: PipelineHandle,
    audio: Option<AudioHandle>,
    address: String,
    cameras: Vec<String>,
    camera_targets: Vec<Vec<VideoTarget>>,
    usb_serial: Option<String>,
}

fn target_label(target: &VideoTarget) -> String {
    if target.sensor_fps != target.fps && target.sensor_fps > target.fps {
        format!(
            "{}×{} @ {} fps · sensor {} Hz",
            target.width, target.height, target.fps, target.sensor_fps
        )
    } else if target.max_bitrate_kbps > 0 {
        format!(
            "{}×{} @ {} fps · max {} Mbps",
            target.width,
            target.height,
            target.fps,
            target.max_bitrate_kbps / 1000
        )
    } else {
        format!("{}×{} @ {} fps", target.width, target.height, target.fps)
    }
}

fn target_options(targets: &[VideoTarget]) -> Vec<SharedString> {
    targets
        .iter()
        .map(|target| SharedString::from(target_label(target)))
        .collect()
}

fn sorted_unique_desc(mut values: Vec<u32>) -> Vec<u32> {
    values.sort_unstable_by(|a, b| b.cmp(a));
    values.dedup();
    values
}

fn height_options(targets: &[VideoTarget]) -> Vec<u32> {
    sorted_unique_desc(targets.iter().map(|t| t.height).collect())
}

fn width_options_for_height(targets: &[VideoTarget], height: u32) -> Vec<u32> {
    sorted_unique_desc(
        targets
            .iter()
            .filter(|t| t.height == height)
            .map(|t| t.width)
            .collect(),
    )
}

fn fps_options_for_size(targets: &[VideoTarget], height: u32, width: u32) -> Vec<u32> {
    let mut values: Vec<u32> = targets
        .iter()
        .filter(|t| t.height == height && t.width == width)
        .map(|t| t.fps)
        .collect();
    values.sort_unstable();
    values.dedup();
    values
}

fn strings(values: Vec<u32>, suffix: &str) -> Vec<SharedString> {
    values
        .into_iter()
        .map(|value| SharedString::from(format!("{value}{suffix}")))
        .collect()
}

/// Publish combined target labels plus synced height/width/FPS option lists.
fn apply_target_ui(ui: &AppWindow, targets: &[VideoTarget], selected: usize) {
    if targets.is_empty() {
        ui.set_target_options(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
        ui.set_selected_target(0);
        ui.set_height_options(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
        ui.set_selected_height(0);
        ui.set_width_options(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
        ui.set_selected_width(0);
        ui.set_fps_options(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
        ui.set_selected_fps(0);
        return;
    }
    let selected = selected.min(targets.len() - 1);
    let target = targets[selected];
    let heights = height_options(targets);
    let widths = width_options_for_height(targets, target.height);
    let fpss = fps_options_for_size(targets, target.height, target.width);
    let height_idx = heights.iter().position(|h| *h == target.height).unwrap_or(0);
    let width_idx = widths.iter().position(|w| *w == target.width).unwrap_or(0);
    let fps_idx = fpss.iter().position(|f| *f == target.fps).unwrap_or(0);
    ui.set_target_options(ModelRc::new(VecModel::from(target_options(targets))));
    ui.set_selected_target(selected as i32);
    ui.set_height_options(ModelRc::new(VecModel::from(strings(heights, "p"))));
    ui.set_selected_height(height_idx as i32);
    ui.set_width_options(ModelRc::new(VecModel::from(strings(widths, "p"))));
    ui.set_selected_width(width_idx as i32);
    ui.set_fps_options(ModelRc::new(VecModel::from(strings(fpss, " FPS"))));
    ui.set_selected_fps(fps_idx as i32);
}

fn choose_target_index(targets: &[VideoTarget], height: u32, width: u32, fps: u32) -> Option<usize> {
    let same_height: Vec<usize> = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| t.height == height)
        .map(|(i, _)| i)
        .collect();
    if same_height.is_empty() {
        return None;
    }
    let width_candidates: Vec<usize> = same_height
        .iter()
        .copied()
        .filter(|i| targets[*i].width == width)
        .collect();
    let pool = if width_candidates.is_empty() {
        same_height
    } else {
        width_candidates
    };
    pool.into_iter().min_by_key(|i| (targets[*i].fps.abs_diff(fps), std::cmp::Reverse(targets[*i].fps)))
}

fn string_model(values: Vec<String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        values
            .into_iter()
            .map(SharedString::from)
            .collect::<Vec<_>>(),
    ))
}

fn bool_model(values: Vec<bool>) -> ModelRc<bool> {
    ModelRc::new(VecModel::from(values))
}

fn audio_bitrate_labels() -> Vec<SharedString> {
    AUDIO_BITRATES
        .iter()
        .map(|kbps| SharedString::from(format!("{kbps} kbps")))
        .collect()
}

fn audio_bitrate_index(kbps: u32) -> usize {
    AUDIO_BITRATES
        .iter()
        .position(|value| *value == kbps)
        .unwrap_or(2)
}

fn audio_monitor_modes() -> Vec<(&'static str, &'static str)> {
    let mut modes = vec![("null", "Null (discard)"), ("file", "WAV file")];
    if cfg!(target_os = "linux") {
        modes.push(("virtual", "Virtual microphone"));
    }
    if cfg!(feature = "audio-monitor") {
        modes.push(("device", "Audio device"));
    }
    modes
}

fn audio_monitor_labels() -> Vec<SharedString> {
    audio_monitor_modes()
        .into_iter()
        .map(|(_, label)| SharedString::from(label))
        .collect()
}

fn audio_monitor_index(mode: &str) -> usize {
    audio_monitor_modes()
        .iter()
        .position(|(value, _)| *value == mode)
        .unwrap_or(0)
}

fn audio_input_options(inputs: &[AudioInputInfo]) -> Vec<SharedString> {
    let mut options = vec![SharedString::from("System default (auto)")];
    options.extend(
        inputs
            .iter()
            .map(|input| SharedString::from(input.name.as_str())),
    );
    options
}

fn audio_input_index(inputs: &[AudioInputInfo], selected: &str) -> i32 {
    if selected.is_empty() {
        return 0;
    }
    inputs
        .iter()
        .position(|input| input.id == selected)
        .map_or(0, |index| (index + 1) as i32)
}

fn extra_sensor_labels(cameras: &[CameraInfo], facing: Facing, limit: usize) -> Vec<SharedString> {
    let mut seen_main = false;
    let mut labels = Vec::new();
    for camera in cameras.iter().filter(|camera| camera.facing == facing) {
        if !seen_main {
            seen_main = true;
            continue;
        }
        if labels.len() < limit {
            labels.push(SharedString::from(camera.label.as_str()));
        }
    }
    labels
}

fn bitrate_labels() -> Vec<SharedString> {
    BITRATES
        .iter()
        .map(|kbps| {
            if kbps % 1000 == 0 {
                SharedString::from(format!("{} Mbps", kbps / 1000))
            } else {
                SharedString::from(format!("{:.1} Mbps", f64::from(*kbps) / 1000.0))
            }
        })
        .collect()
}

fn device_detail(device: &DeviceItem) -> String {
    if device.kind == "usb" {
        "USB · adb tunnel".to_string()
    } else {
        format!("Wi-Fi · {}", device.address)
    }
}

fn resolve_target_index(targets: &[VideoTarget], width: u32, height: u32, fps: u32) -> usize {
    if let Some(index) = targets
        .iter()
        .position(|t| (t.width, t.height, t.fps) == (width, height, fps))
    {
        return index;
    }
    if let Some(index) = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| (t.width, t.height) == (width, height))
        .min_by_key(|(_, t)| t.fps.abs_diff(fps))
        .map(|(index, _)| index)
    {
        return index;
    }
    if let Some(index) = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| t.fps == fps)
        .min_by_key(|(_, t)| {
            (i64::from(t.width) * i64::from(t.height) - i64::from(width) * i64::from(height)).abs()
        })
        .map(|(index, _)| index)
    {
        return index;
    }
    0
}

/// G37: clears the `connecting` CAS guard on every exit path, including panics.
struct ConnectingGuard(Arc<AtomicBool>);

impl Drop for ConnectingGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct App {
    ui: slint::Weak<AppWindow>,
    handle: tokio::runtime::Handle,
    store: Store,
    config: Mutex<Config>,
    targets: Mutex<Vec<VideoTarget>>,
    session: Mutex<Option<Session>>,
    pairing: Mutex<Option<std::sync::mpsc::Sender<PairingDecision>>>,
    preview: PreviewSlot,
    redraw: Arc<dyn Fn() + Send + Sync>,
    preview_enabled: Arc<AtomicBool>,
    ui_updating: Arc<AtomicBool>,
    gpu_active: Arc<AtomicBool>,
    hardware_decode: Arc<AtomicBool>,
    connecting: Arc<AtomicBool>,
    mirror: Arc<AtomicBool>,
    rotation: Arc<AtomicU8>,
    accept_new: bool,
    pair_code: Option<String>,
    auto_connect: AtomicBool,
    auto_scan: AtomicBool,
    auto_connect_tried: AtomicBool,
    last_address: Mutex<String>,
    connected_id: Mutex<String>,
    pair_code_override: Mutex<Option<String>>,
    usb_identities: Mutex<HashMap<String, String>>,
    active_usb_serial: Mutex<Option<String>>,
    browser: Mutex<Option<Browser>>,
    devices: Mutex<Vec<DeviceItem>>,
    history: Mutex<VecDeque<f32>>,
    events: Mutex<VecDeque<String>>,
    forget: Mutex<Option<String>>,
    last_zoom: Mutex<Instant>,
    camera_index: std::sync::atomic::AtomicUsize,
    audio_inputs: Mutex<AudioInputs>,
    equalizer: audio::EqualizerHandle,
}

fn sample_spectrum_band(bands: &[f32], u: f32) -> f32 {
    let n = bands.len();
    if n == 0 {
        return 0.0;
    }
    let pos = u.clamp(0.0, 1.0) * (n - 1) as f32;
    let center = pos.floor() as isize;
    let lo = (center - 5).max(0) as usize;
    let hi = ((center + 6).min(n as isize - 1)) as usize;
    let mut sum = 0.0f32;
    let mut weights = 0.0f32;
    for (index, value) in bands.iter().enumerate().take(hi + 1).skip(lo) {
        let dist = index as f32 - pos;
        let weight = (-(dist * dist) / (2.0 * 2.2 * 2.2)).exp();
        sum += value * weight;
        weights += weight;
    }
    if weights > 0.0 {
        (sum / weights).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Smooth filled spectrum region (white top curve + green area fill) matching
/// the real live microphone bands.
fn visualizer_area_path(bands: &[f32]) -> String {
    const POINTS: usize = 37;
    const X0: f32 = 36.0;
    const X1: f32 = 541.0;
    const BOTTOM: f32 = 214.0;
    const QUIET_Y: f32 = 208.0;
    let mut xs = [0.0f32; POINTS];
    let mut ys = [0.0f32; POINTS];
    for j in 0..POINTS {
        let u = j as f32 / (POINTS - 1) as f32;
        let level = sample_spectrum_band(bands, u);
        xs[j] = X0 + (X1 - X0) * u;
        ys[j] = (QUIET_Y - 176.0 * level.powf(0.72)).clamp(26.0, QUIET_Y);
    }
    let mut path = String::with_capacity(POINTS * 80);
    let _ = write!(path, "M {:.1} {:.1}", xs[0], ys[0]);
    for i in 0..POINTS - 1 {
        let p0 = ys[i.saturating_sub(1)];
        let p1 = ys[i];
        let p2 = ys[i + 1];
        let p3 = ys[(i + 2).min(POINTS - 1)];
        let c1 = p1 + (p2 - p0) / 6.0;
        let c2 = p2 - (p3 - p1) / 6.0;
        let dx = xs[i + 1] - xs[i];
        let _ = write!(
            path,
            " C {:.1} {:.1} {:.1} {:.1} {:.1} {:.1}",
            xs[i] + dx / 3.0,
            c1,
            xs[i + 1] - dx / 3.0,
            c2,
            xs[i + 1],
            p2
        );
    }
    let _ = write!(path, " L {:.1} {:.1} L {:.1} {:.1} Z", X1, BOTTOM, X0, BOTTOM);
    path
}

fn format_details(stats: &ReceiverStats, hardware_decode: bool, gpu_active: bool) -> String {
    let decoder_label = if hardware_decode {
        format!(
            "{} hardware",
            shuttercast_codec::hardware_acceleration_name()
        )
    } else {
        "software fallback".to_string()
    };
    let preview_label = if gpu_active { "OpenGL GPU" } else { "CPU" };
    format!(
        "Round trip {:.1} ms · jitter {:.1} ms · {} frames dropped · {} keyframes requested · decode {:.1} ms · decoder: {} · preview: {}",
        f64::from(stats.rtt_us) / 1000.0,
        f64::from(stats.jitter_us) / 1000.0,
        stats.frames_dropped,
        stats.keyframes_requested,
        f64::from(stats.decode_us) / 1000.0,
        decoder_label,
        preview_label
    )
}

/// Atomic flag that lets multiple decoder notifications coalesce into one
/// event-loop redraw request.
#[derive(Default)]
struct CoalesceFlag(AtomicBool);

impl CoalesceFlag {
    /// Returns true only for the first caller until `clear` is invoked.
    fn claim(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }

    fn clear(&self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Coalesces frame notifications from the decoder thread into a single Slint
/// redraw request. `invoke_from_event_loop` posts to the UI thread without
/// blocking the pipeline; `Weak` avoids keeping the window alive after exit.
struct RedrawState {
    ui: slint::Weak<AppWindow>,
    pending: CoalesceFlag,
    notifier_active: Arc<AtomicBool>,
    preview: PreviewSlot,
    last_resolution: Mutex<Option<(u32, u32)>>,
}

impl RedrawState {
    fn request(self: &Arc<Self>) {
        if !self.pending.claim() {
            return;
        }
        let state = self.clone();
        if slint::invoke_from_event_loop(move || state.deliver()).is_err() {
            self.pending.clear();
        }
    }

    fn deliver(self: &Arc<Self>) {
        self.pending.clear();
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if self.notifier_active.load(Ordering::Relaxed) {
            // The rendering notifier consumes one queued frame in BeforeRendering.
            ui.window().request_redraw();
            return;
        }
        // CPU fallback when no rendering notifier could be installed: upload
        // one frame per event-loop delivery and re-arm while frames remain.
        let Some(frame) = self.preview.take() else {
            return;
        };
        gpu_preview::update_resolution(&ui, &mut self.last_resolution.lock().unwrap(), &frame);
        ui.set_frame(gpu_preview::cpu_frame_to_image(&frame));
        self.request();
    }

    fn callback(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let state = self.clone();
        Arc::new(move || state.request())
    }
}

/// G09: bounded pairing wait; any timeout or cancelled dialog rejects.
fn wait_for_pairing(
    rx: &std::sync::mpsc::Receiver<PairingDecision>,
    timeout: Duration,
) -> PairingDecision {
    tokio::task::block_in_place(|| rx.recv_timeout(timeout).unwrap_or(PairingDecision::Reject))
}

pub fn codec_of(codec: VideoCodec) -> Codec {
    match codec {
        VideoCodec::H264 => Codec::H264,
        VideoCodec::Hevc => Codec::Hevc,
        VideoCodec::Vp9 => Codec::Vp9,
        VideoCodec::Av1 => Codec::Av1,
    }
}

pub fn run(options: &Options, config: &Config) -> Result<()> {
    let store = Store::open();
    let config = config.clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let ui = AppWindow::new()?;
    let preview = PreviewSlot::default();
    let notifier_active = Arc::new(AtomicBool::new(false));
    let redraw_state = Arc::new(RedrawState {
        ui: ui.as_weak(),
        pending: CoalesceFlag::default(),
        notifier_active: notifier_active.clone(),
        preview: preview.clone(),
        last_resolution: Mutex::new(None),
    });
    let redraw = redraw_state.callback();
    let app = Arc::new(App {
        ui: ui.as_weak(),
        handle: runtime.handle().clone(),
        store,
        config: Mutex::new(config.clone()),
        targets: Mutex::new(Vec::new()),
        session: Mutex::new(None),
        pairing: Mutex::new(None),
        preview,
        redraw: redraw.clone(),
        preview_enabled: Arc::new(AtomicBool::new(true)),
        ui_updating: Arc::new(AtomicBool::new(false)),
        gpu_active: Arc::new(AtomicBool::new(false)),
        hardware_decode: Arc::new(AtomicBool::new(false)),
        connecting: Arc::new(AtomicBool::new(false)),
        mirror: Arc::new(AtomicBool::new(config.mirror)),
        rotation: Arc::new(AtomicU8::new(0)),
        accept_new: options.accept_new,
        pair_code: options.pair_code.clone(),
        auto_connect: AtomicBool::new(config.auto_connect),
        auto_scan: AtomicBool::new(config.auto_scan),
        auto_connect_tried: AtomicBool::new(false),
        last_address: Mutex::new(config.last_address.clone()),
        connected_id: Mutex::new(String::new()),
        pair_code_override: Mutex::new(None),
        usb_identities: Mutex::new(HashMap::new()),
        active_usb_serial: Mutex::new(None),
        browser: Mutex::new(if config.auto_scan {
            Browser::start().ok()
        } else {
            None
        }),
        devices: Mutex::new(Vec::new()),
        history: Mutex::new(VecDeque::new()),
        events: Mutex::new(VecDeque::new()),
        forget: Mutex::new(None),
        last_zoom: Mutex::new(Instant::now() - Duration::from_secs(1)),
        camera_index: std::sync::atomic::AtomicUsize::new(0),
        audio_inputs: Mutex::new(AudioInputs {
            inputs: Vec::new(),
            selected: String::new(),
        }),
        equalizer: Arc::new(Mutex::new(audio::EqualizerConfig::default())),
    });

    let idle_area = visualizer_area_path(&vec![0.0; audio::SPECTRUM_BANDS]);
    ui.set_visualizer_area(idle_area.into());

    gpu_preview::install_preview_notifier(
        &ui,
        app.preview.clone(),
        app.gpu_active.clone(),
        notifier_active,
        redraw,
    );

    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.set_settings_visible(true);
    ui.set_quality_options(ModelRc::new(VecModel::from(
        QualityProfile::ALL
            .iter()
            .map(|q| SharedString::from(q.label()))
            .collect::<Vec<_>>(),
    )));
    ui.set_selected_quality(
        QualityProfile::ALL
            .iter()
            .position(|q| *q == config.quality)
            .unwrap_or(2) as i32,
    );
    ui.set_bitrate_options(ModelRc::new(VecModel::from(bitrate_labels())));
    ui.set_selected_bitrate(config.bitrate_index());
    ui.set_audio_enabled(config.audio);
    ui.set_audio_available(false);
    ui.set_audio_muted(false);
    ui.set_audio_bitrate_options(ModelRc::new(VecModel::from(audio_bitrate_labels())));
    ui.set_selected_audio_bitrate(audio_bitrate_index(config.audio_bitrate_kbps) as i32);
    ui.set_audio_monitor_options(ModelRc::new(VecModel::from(audio_monitor_labels())));
    ui.set_selected_audio_monitor(audio_monitor_index(&config.audio_monitor) as i32);
    ui.set_audio_file(config.audio_file.clone().into());
    ui.set_audio_input_options(ModelRc::new(VecModel::from(audio_input_options(&[]))));
    ui.set_selected_audio_input(0);
    ui.set_mirror(config.mirror);
    ui.set_auto_connect(config.auto_connect);
    ui.set_auto_scan(config.auto_scan);
    ui.set_can_reconnect(!config.last_address.is_empty());
    let vcam_format = config.vcam_pixel_format();
    let (_, label, _) = pipeline::sinks(&config.vcam, None, vcam_format);
    ui.set_vcam_name(label.into());
    ui.set_selected_vcam_format(i32::from(
        vcam_format == shuttercast_vcam::PixelFormat::Yuyv,
    ));
    if let Some(hint) = shuttercast_vcam::hint() {
        ui.set_hint(hint.into());
    }
    app.refresh_paired();
    app.log(format!("Shuttercast {} started", env!("CARGO_PKG_VERSION")));

    ui.on_connect_requested({
        let app = app.clone();
        move |address| app.connect(address.to_string())
    });
    ui.on_connect_with_code_requested({
        let app = app.clone();
        move |address, code| {
            let code = code.to_string();
            *app.pair_code_override.lock().unwrap() = if code.is_empty() {
                None
            } else {
                Some(code)
            };
            app.connect(address.to_string());
        }
    });
    ui.on_disconnect_requested({
        let app = app.clone();
        move || {
            app.teardown();
            app.status("Disconnected");
            app.log("Stopped the stream");
        }
    });
    ui.on_reconnect_requested({
        let app = app.clone();
        move || {
            let address = app.last_address.lock().unwrap().clone();
            if !address.is_empty() {
                app.connect(address);
            }
        }
    });
    ui.on_pairing_accepted({
        let app = app.clone();
        move |code| app.decide(PairingDecision::AcceptWithCode(code.to_string()))
    });
    ui.on_pairing_rejected({
        let app = app.clone();
        move || app.decide(PairingDecision::Reject)
    });
    ui.on_stats_tick({
        let app = app.clone();
        move || app.stats_tick()
    });
    ui.on_vcam_format_changed({
        let app = app.clone();
        move |index| app.vcam_format_changed(index)
    });
    ui.on_settings_changed({
        let app = app.clone();
        move || app.settings_changed()
    });
    ui.on_height_changed({
        let app = app.clone();
        move |index| app.quality_dimension_changed(0, index)
    });
    ui.on_width_changed({
        let app = app.clone();
        move |index| app.quality_dimension_changed(1, index)
    });
    ui.on_fps_changed({
        let app = app.clone();
        move |index| app.quality_dimension_changed(2, index)
    });
    ui.on_refresh_requested({
        let app = app.clone();
        move || {
            let app = app.clone();
            let handle = app.handle.clone();
            handle.spawn(async move { app.refresh_devices_with(true).await });
        }
    });
    ui.on_camera_changed({
        let app = app.clone();
        move |index| app.camera_changed(index)
    });
    ui.on_torch_changed({
        let app = app.clone();
        move |on| app.torch_changed(on)
    });
    ui.on_mirror_changed({
        let app = app.clone();
        move |on| app.mirror_changed(on)
    });
    ui.on_rotate_requested({
        let app = app.clone();
        move || app.rotate()
    });
    ui.on_zoom_changed({
        let app = app.clone();
        move |value| app.zoom_changed(value)
    });
    ui.on_fullscreen_toggled({
        let app = app.clone();
        move |on| app.set(move |ui| ui.set_fullscreen(on))
    });
    ui.on_toggle_video_requested({
        let app = app.clone();
        move || app.toggle_video()
    });
    ui.on_forget_requested({
        let app = app.clone();
        move |id| app.forget_requested(id.to_string())
    });
    ui.on_forget_confirmed({
        let app = app.clone();
        move || app.forget_confirmed()
    });
    ui.on_forget_cancelled({
        let app = app.clone();
        move || app.set(|ui| ui.set_forget_visible(false))
    });
    ui.on_auto_connect_changed({
        let app = app.clone();
        move |on| app.auto_connect_changed(on)
    });
    ui.on_auto_scan_changed({
        let app = app.clone();
        move |on| app.auto_scan_changed(on)
    });
    ui.on_audio_mute_changed({
        let app = app.clone();
        move |muted| app.audio_mute_changed(muted)
    });
    ui.on_audio_input_changed({
        let app = app.clone();
        move |index| app.audio_input_changed(index)
    });
    ui.on_audio_spectrum_tick({
        let app = app.clone();
        move || app.audio_spectrum_tick()
    });
    ui.on_equalizer_changed({
        let app = app.clone();
        move || app.equalizer_changed()
    });
    ui.on_settings_requested({
        let app = app.clone();
        move || app.set(|ui| ui.set_settings_visible(true))
    });
    ui.on_settings_closed({
        let app = app.clone();
        move || app.set(|ui| ui.set_settings_visible(false))
    });
    ui.on_copy_diagnostics({
        let app = app.clone();
        move || app.copy_diagnostics()
    });
    ui.on_about_requested({
        let app = app.clone();
        move || app.set(|ui| ui.set_about_visible(true))
    });
    ui.on_about_closed({
        let app = app.clone();
        move || app.set(|ui| ui.set_about_visible(false))
    });

    runtime.spawn({
        let app = app.clone();
        async move {
            let mut idle_ticks = 0u32;
            let mut first_scan = true;
            loop {
                let active =
                    app.session.lock().unwrap().is_some() || app.connecting.load(Ordering::Relaxed);
                if active {
                    // Pause discovery (and adb) while a stream or connection is active.
                    idle_ticks = 0;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                app.refresh_devices_with(first_scan).await;
                first_scan = false;
                idle_ticks = idle_ticks.saturating_add(1);
                let delay = if idle_ticks > 4 {
                    Duration::from_secs(10)
                } else {
                    Duration::from_secs(5)
                };
                tokio::time::sleep(delay).await;
            }
        }
    });

    if let Some(seconds) = options.duration {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(seconds));
            let _ = slint::quit_event_loop();
        });
    }
    if let Some(address) = &options.connect {
        app.connect(address.clone());
    } else if let Some(serial) = &options.usb {
        let serial = serial.clone();
        let app = app.clone();
        runtime.spawn(async move {
            let devices = tokio::task::spawn_blocking(usb::list)
                .await
                .unwrap_or_default();
            let device = match &serial {
                Some(serial) => devices.iter().find(|device| device.serial == *serial),
                None => devices.first(),
            };
            match device {
                Some(device) => app.connect(device.identity()),
                None => app.status(
                    "No phone found over USB. Check the cable and that adb sees the device.",
                ),
            }
        });
    }

    ui.run()?;
    app.teardown();
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(())
}

/// Short one-shot mDNS discovery for Refresh/startup when continuous auto-scan
/// is disabled. Collects resolved services for up to 1.5 s and stops the daemon.
fn scan_wifi_once() -> Vec<DiscoveredDevice> {
    let Ok(mut browser) = Browser::start() else {
        return Vec::new();
    };
    let deadline = Instant::now() + Duration::from_millis(1500);
    let mut found = HashMap::new();
    while Instant::now() < deadline {
        for device in browser.poll() {
            found.insert(device.id.clone(), device);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    browser.stop();
    found.into_values().collect()
}

impl App {
    fn set(&self, apply: impl FnOnce(&AppWindow) + Send + 'static) {
        let weak = self.ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                apply(&ui);
            }
        });
    }

    fn status(&self, text: impl Into<SharedString>) {
        let text = text.into();
        self.set(move |ui| ui.set_status(text));
    }

    fn log(&self, message: impl Into<String>) {
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() % 86_400)
            .unwrap_or_default();
        let line = format!(
            "{:02}:{:02}:{:02}  {}",
            seconds / 3600,
            seconds % 3600 / 60,
            seconds % 60,
            message.into()
        );
        let mut events = self.events.lock().unwrap();
        events.push_back(line);
        while events.len() > LOG_LINES {
            events.pop_front();
        }
        let lines: Vec<SharedString> = events.iter().map(SharedString::from).collect();
        drop(events);
        self.set(move |ui| ui.set_events(ModelRc::new(VecModel::from(lines))));
    }

    fn refresh_paired(&self) {
        let paired = self.store.trust.paired();
        let devices = self.devices.lock().unwrap().clone();
        let connected_id = self.connected_id.lock().unwrap().clone();
        let items: Vec<PairedItem> = paired
            .iter()
            .map(|device| PairedItem {
                id: device.id.clone().into(),
                name: device.name.clone().into(),
            })
            .collect();

        let mut known_names = Vec::new();
        let mut known_ids = Vec::new();
        let mut known_details = Vec::new();
        let mut known_addresses = Vec::new();
        let mut known_kinds = Vec::new();
        let mut known_available = Vec::new();
        for device in &paired {
            if device.id == connected_id {
                continue;
            }
            known_names.push(device.name.clone());
            known_ids.push(device.id.clone());
            if let Some(found) = devices.iter().find(|item| item.name == device.name) {
                known_details.push(device_detail(found));
                known_addresses.push(found.address.to_string());
                known_kinds.push(found.kind.to_string());
                known_available.push(true);
            } else {
                known_details.push("Paired · not currently visible".into());
                known_addresses.push(String::new());
                known_kinds.push("wifi".into());
                known_available.push(false);
            }
        }

        let paired_names: Vec<&str> = paired.iter().map(|device| device.name.as_str()).collect();
        let mut scan_names = Vec::new();
        let mut scan_details = Vec::new();
        let mut scan_addresses = Vec::new();
        let mut scan_kinds = Vec::new();
        for device in &devices {
            if paired_names
                .iter()
                .any(|name| device.name.as_str() == *name)
            {
                continue;
            }
            scan_names.push(device.name.to_string());
            scan_details.push(device_detail(device));
            scan_addresses.push(device.address.to_string());
            scan_kinds.push(device.kind.to_string());
        }

        self.set(move |ui| {
            ui.set_paired(ModelRc::new(VecModel::from(items)));
            ui.set_known_names(string_model(known_names));
            ui.set_known_ids(string_model(known_ids));
            ui.set_known_details(string_model(known_details));
            ui.set_known_addresses(string_model(known_addresses));
            ui.set_known_kinds(string_model(known_kinds));
            ui.set_known_available(bool_model(known_available));
            ui.set_scan_names(string_model(scan_names));
            ui.set_scan_details(string_model(scan_details));
            ui.set_scan_addresses(string_model(scan_addresses));
            ui.set_scan_kinds(string_model(scan_kinds));
        });
    }

    async fn refresh_devices(self: &Arc<Self>) {
        self.refresh_devices_with(false).await;
    }

    /// `scan_once` performs a single short mDNS browse even when continuous
    /// auto-scan is disabled (startup / Refresh), so Wi-Fi phones also appear
    /// without turning on background scanning.
    async fn refresh_devices_with(self: &Arc<Self>, scan_once: bool) {
        if self.session.lock().unwrap().is_some() || self.connecting.load(Ordering::Relaxed) {
            return;
        }
        let wifi = if self.auto_scan.load(Ordering::Relaxed) {
            self.browser
                .lock()
                .unwrap()
                .as_mut()
                .map(Browser::poll)
                .unwrap_or_default()
        } else if scan_once {
            tokio::task::spawn_blocking(scan_wifi_once)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let usb = tokio::task::spawn_blocking(usb::list)
            .await
            .unwrap_or_default();
        // Auto-scan may have been switched off while adb was listing devices.
        let wifi = if self.auto_scan.load(Ordering::Relaxed) || scan_once {
            wifi
        } else {
            Vec::new()
        };
        let mut items: Vec<DeviceItem> = wifi
            .into_iter()
            .filter_map(|device| {
                let address = device
                    .addresses
                    .iter()
                    .find(|address| address.is_ipv4())
                    .or(device.addresses.first())?;
                Some(DeviceItem {
                    name: device.name.into(),
                    address: address.to_string().into(),
                    kind: "wifi".into(),
                })
            })
            .collect();
        let mut identities: Vec<String> = Vec::new();
        for device in &usb {
            identities.push(device.identity());
            self.usb_identities
                .lock()
                .unwrap()
                .insert(device.address.clone(), device.identity());
        }
        items.extend(usb.into_iter().map(|device| DeviceItem {
            name: device.model.into(),
            address: device.address.into(),
            kind: "usb".into(),
        }));
        // When continuous auto-scan is off, keep Wi-Fi results found by the
        // startup/manual one-shot scan instead of clearing them on the next
        // routine USB-only refresh.
        if !self.auto_scan.load(Ordering::Relaxed) && !scan_once {
            let existing: Vec<DeviceItem> = self
                .devices
                .lock()
                .unwrap()
                .iter()
                .filter(|device| device.kind == "wifi")
                .cloned()
                .collect();
            items.splice(0..0, existing);
        }
        {
            let mut current = self.devices.lock().unwrap();
            if *current == items {
                return;
            }
            tracing::debug!(
                devices = ?items
                    .iter()
                    .map(|item| (item.name.to_string(), item.address.to_string(), item.kind.to_string()))
                    .collect::<Vec<_>>(),
                "phone list updated"
            );
            *current = items.clone();
        }
        self.set(move |ui| ui.set_devices(ModelRc::new(VecModel::from(items))));
        self.refresh_paired();

        let idle = self.session.lock().unwrap().is_none();
        if idle
            && self.auto_connect.load(Ordering::Relaxed)
            && !self.auto_connect_tried.swap(true, Ordering::Relaxed)
        {
            let last = self.last_address.lock().unwrap().clone();
            let already_paired = self
                .config
                .lock()
                .unwrap()
                .paired_targets
                .iter()
                .any(|target| target == &last);
            if !last.is_empty() && already_paired && identities.contains(&last) {
                self.connect(last);
            }
        }
    }

    /// `target` is either `HOST:PORT` or a stable `usb:<serial>` identity (G36/G37).
    fn connect(self: &Arc<Self>, target: String) {
        if self
            .connecting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        if self.session.lock().unwrap().is_some() {
            self.connecting.store(false, Ordering::Release);
            self.pair_code_override.lock().unwrap().take();
            return;
        }
        if usb::serial_from_identity(&target).is_none() && target.parse::<SocketAddr>().is_err() {
            self.connecting.store(false, Ordering::Release);
            self.pair_code_override.lock().unwrap().take();
            self.status("That address is not valid. Use host:port, for example 192.168.1.20:4747.");
            return;
        }
        let target_ui = SharedString::from(target.as_str());
        self.set(move |ui| {
            ui.set_connecting(true);
            ui.set_connecting_target(target_ui);
            ui.set_signal_bars(0);
            ui.set_status("Connecting…".into());
        });
        self.log(format!("Connecting to {target}"));
        let guard = ConnectingGuard(self.connecting.clone());
        let app = self.clone();
        self.handle.spawn(async move {
            if let Err(err) = app.establish_target(target).await {
                tracing::warn!(%err, "cannot start the stream");
                app.pair_code_override.lock().unwrap().take();
                app.status(format!("{err}"));
                app.log(format!("Connection failed: {err}"));
            }
            app.connecting.store(false, Ordering::Relaxed);
            app.set(|ui| {
                ui.set_connecting(false);
                ui.set_connecting_target("".into());
                ui.set_pairing_visible(false);
            });
            drop(guard);
        });
    }

    async fn establish_target(self: &Arc<Self>, target: String) -> Result<()> {
        let identity = if usb::serial_from_identity(&target).is_some() {
            target.clone()
        } else {
            self.usb_identities
                .lock()
                .unwrap()
                .get(&target)
                .cloned()
                .unwrap_or_else(|| target.clone())
        };
        if let Some(serial) = usb::serial_from_identity(&identity) {
            let serial = serial.to_string();
            let devices = tokio::task::spawn_blocking(usb::list)
                .await
                .unwrap_or_default();
            let device = devices
                .into_iter()
                .find(|device| device.serial == serial)
                .ok_or_else(|| anyhow!("no phone with serial {serial} is connected over USB"))?;
            let addr: SocketAddr = device.address.parse()?;
            let media_addr: SocketAddr = device.media_address.parse()?;
            return self
                .establish(
                    addr,
                    Some(media_addr),
                    Transport::Usb,
                    identity,
                    Some(serial),
                )
                .await;
        }
        let addr: SocketAddr = target.parse()?;
        let transport = self.config.lock().unwrap().transport();
        if transport == Transport::Usb {
            return Err(anyhow!(
                "--transport usb requires a USB device; select a USB phone or pass --usb"
            ));
        }
        self.establish(addr, None, transport, identity, None).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn establish(
        self: &Arc<Self>,
        addr: SocketAddr,
        media_addr: Option<SocketAddr>,
        transport: Transport,
        identity: String,
        usb_serial: Option<String>,
    ) -> Result<()> {
        let config = self.config.lock().unwrap().clone();
        let video = config.video();
        let accept_new = self.accept_new;
        let pair_code = self
            .pair_code_override
            .lock()
            .unwrap()
            .take()
            .or_else(|| self.pair_code.clone());
        let audio_config = config.audio_config();
        let audio_enabled = audio_config.is_some();
        let options = ConnectOptions {
            addr,
            transport,
            media_addr,
            video: video.clone(),
            audio: audio_config,
            timeout: PAIRING_TIMEOUT,
        };
        let receiver_config = ReceiverConfig {
            client_id: config.client_id.clone(),
            client_name: config.client_name.clone(),
            trust: self.store.trust.clone(),
        };
        let connected = Receiver::connect(receiver_config, options, move |_hello, _code| {
            if let Some(code) = pair_code {
                PairingDecision::AcceptWithCode(code)
            } else if accept_new {
                PairingDecision::Accept
            } else {
                // The old blocking pairing popup was removed; scan-list rows
                // supply the phone's 6-digit code through pair_code_override.
                PairingDecision::Reject
            }
        })
        .await;
        let mut receiver = connected?;
        let hello = receiver.hello().clone();
        *self.connected_id.lock().unwrap() = hello.device_id.clone();
        let audio_available = hello.audio.iter().any(|capability| {
            capability.codec == AudioCodec::Opus
                && capability.sample_rate == 48_000
                && capability.channels == 1
        });
        self.refresh_paired();

        let camera_targets: Vec<Vec<VideoTarget>> = hello
            .cameras
            .iter()
            .map(|camera| camera.targets.clone())
            .collect();
        let targets = camera_targets.first().cloned().unwrap_or_default();
        let target_index = resolve_target_index(&targets, video.width, video.height, video.fps);
        if let Some(target) = targets.get(target_index) {
            *self.targets.lock().unwrap() = targets.clone();
            let mut cfg = self.config.lock().unwrap();
            if (cfg.width, cfg.height, cfg.fps) != (target.width, target.height, target.fps) {
                cfg.width = target.width;
                cfg.height = target.height;
                cfg.fps = target.fps;
                let _ = self.store.save(&cfg);
            }
        } else {
            *self.targets.lock().unwrap() = targets.clone();
        }
        tracing::info!(
            cameras = hello.cameras.len(),
            targets = targets.len(),
            list = ?targets
                .iter()
                .map(|t| format!(
                    "{}x{}@{} (sensor {}) max {}kbps",
                    t.width, t.height, t.fps, t.sensor_fps, t.max_bitrate_kbps
                ))
                .collect::<Vec<_>>(),
            "device feasible video targets"
        );
        let ui_targets = targets.clone();
        let frames = receiver
            .take_frames()
            .expect("the receiver has a frame queue");
        let mut events = receiver
            .take_events()
            .expect("the receiver has an event queue");
        let audio = if audio_enabled {
            receiver.take_audio().map(|audio| {
                let (sink, label) =
                    audio::open_configured_sink(&config.audio_monitor, &config.audio_file);
                tracing::info!(sink = %label, "audio output");
                audio::spawn(audio::AudioInput {
                    audio,
                    sink,
                    equalizer: Some(self.equalizer.clone()),
                })
            })
        } else {
            None
        };
        let (sinks, label, vcam_format) =
            pipeline::sinks(&config.vcam, None, config.vcam_pixel_format());
        // A fresh stream starts with an empty queue and a fresh one-time delay.
        // Display and sink playout share the capped rate; H.264 decoding stays
        // at the full HFR capture rate to preserve reference frames.
        let playout_fps_cap = config.playout_fps_cap();
        let capped = pipeline::effective_playout_fps(video.fps, playout_fps_cap);
        self.preview.reset();
        self.preview.set_target_fps(capped);
        self.hardware_decode.store(false, Ordering::Relaxed);
        let pipeline = pipeline::spawn(pipeline::PipelineInput {
            frames,
            codec: codec_of(config.video().codec),
            sinks,
            preview: Some(self.preview.clone()),
            preview_enabled: self.preview_enabled.clone(),
            mirror: self.mirror.clone(),
            rotation: self.rotation.clone(),
            hardware_decode: self.hardware_decode.clone(),
            target_fps: video.fps,
            playout_fps_cap,
            vcam_format,
            decode_time: receiver.decode_time_reporter(),
            commands: receiver.commands(),
            redraw: Some(self.redraw.clone()),
        });

        let names: Vec<SharedString> = hello
            .cameras
            .iter()
            .map(|camera| SharedString::from(camera.label.as_str()))
            .collect();
        let camera_facings: Vec<SharedString> = hello
            .cameras
            .iter()
            .map(|camera| {
                SharedString::from(match camera.facing {
                    Facing::Front => "front",
                    Facing::Back => "back",
                    Facing::External => "external",
                })
            })
            .collect();
        let back_sensor_labels = extra_sensor_labels(&hello.cameras, Facing::Back, 4);
        let front_sensor_labels = extra_sensor_labels(&hello.cameras, Facing::Front, 2);
        let has_front_camera = hello
            .cameras
            .iter()
            .any(|camera| camera.facing == Facing::Front);
        let name = SharedString::from(hello.device_name.as_str());
        let connected_id = SharedString::from(hello.device_id.as_str());
        let connected_address = SharedString::from(identity.as_str());
        let transport = SharedString::from(match transport {
            Transport::Udp => "Wi-Fi",
            Transport::Usb => "USB",
            #[allow(deprecated)]
            Transport::Tcp => "USB",
        });
        let summary = format!(
            "{}×{} at {} fps, {} kbps · {}",
            video.width,
            video.height,
            video.fps,
            video.bitrate_kbps,
            video.quality.label()
        );
        self.camera_index.store(0, Ordering::Relaxed);
        let updating = self.ui_updating.clone();
        self.set(move |ui| {
            updating.store(true, Ordering::SeqCst);
            ui.set_streaming(true);
            ui.set_settings_visible(false);
            ui.set_connecting(false);
            ui.set_connecting_target("".into());
            ui.set_signal_bars(4);
            ui.set_pairing_visible(false);
            ui.set_can_reconnect(true);
            ui.set_device_name(name);
            ui.set_connected_id(connected_id);
            ui.set_connected_address(connected_address);
            ui.set_transport_label(transport);
            ui.set_audio_available(audio_available);
            ui.set_audio_muted(false);
            ui.set_status("Streaming".into());
            ui.set_camera_names(ModelRc::new(VecModel::from(names)));
            ui.set_camera_facings(ModelRc::new(VecModel::from(camera_facings)));
            ui.set_back_sensor_labels(ModelRc::new(VecModel::from(back_sensor_labels)));
            ui.set_front_sensor_labels(ModelRc::new(VecModel::from(front_sensor_labels)));
            ui.set_has_front_camera(has_front_camera);
            ui.set_selected_camera(0);
            apply_target_ui(&ui, &ui_targets, target_index);
            let quality_index = QualityProfile::ALL
                .iter()
                .position(|q| *q == video.quality)
                .unwrap_or(2) as i32;
            ui.set_selected_quality(quality_index);
            ui.set_torch(false);
            ui.set_zoom(1.0);
            ui.set_vcam_name(label.into());
            updating.store(false, Ordering::SeqCst);
        });
        self.log(format!("Streaming from {} ({summary})", hello.device_name));

        {
            let mut last = self.last_address.lock().unwrap();
            let identity_changed = *last != identity;
            if identity_changed {
                *last = identity.clone();
            }
            let mut config = self.config.lock().unwrap();
            let newly_paired = !config.paired_targets.iter().any(|t| t == &identity);
            if identity_changed || newly_paired {
                config.last_address = last.clone();
                if newly_paired {
                    config.paired_targets.push(identity.clone());
                }
                let _ = self.store.save(&config);
            }
        }
        *self.active_usb_serial.lock().unwrap() = usb_serial.clone();

        let cameras = hello
            .cameras
            .iter()
            .map(|camera| camera.id.clone())
            .collect();
        *self.session.lock().unwrap() = Some(Session {
            receiver,
            pipeline,
            audio,
            address: identity,
            cameras,
            camera_targets,
            usb_serial,
        });
        self.history.lock().unwrap().clear();

        let app = self.clone();
        self.handle.spawn(async move {
            while let Some(event) = events.recv().await {
                match event {
                    ReceiverEvent::Disconnected(reason) => {
                        app.status(format!("Disconnected: {reason}"));
                        app.log(format!("Disconnected: {reason}"));
                        break;
                    }
                    ReceiverEvent::StreamStopped(reason) => {
                        app.status(format!("Stream stopped: {reason}"));
                        app.log(format!("Stream stopped: {reason}"));
                    }
                    ReceiverEvent::Error { code, message } => {
                        app.status(format!("{code}: {message}"));
                        app.log(format!("The phone reported {code}: {message}"));
                    }
                    ReceiverEvent::CameraState(state) => app.apply_camera_state(state),
                    ReceiverEvent::AudioState(state) => {
                        app.set(move |ui| ui.set_audio_muted(state.muted));
                    }
                    ReceiverEvent::AudioInputs(state) => app.apply_audio_inputs(state),
                    ReceiverEvent::SenderStats(_) | ReceiverEvent::StreamStarted { .. } => {}
                }
            }
            app.teardown();
        });
        Ok(())
    }

    fn teardown(&self) {
        let session = self.session.lock().unwrap().take();
        if let Some(mut session) = session {
            let stats = session.receiver.stats();
            tracing::info!(
                frames = stats.frames_delivered,
                dropped = stats.frames_dropped,
                lost_packets = stats.packets_lost,
                "the session ended"
            );
            session.receiver.close();
            session.pipeline.join();
            if let Some(audio) = session.audio {
                audio.join();
            }
            if let Some(serial) = &session.usb_serial {
                usb::remove_forwards(serial);
            }
        }
        // No stale preview frames from the previous session; re-arm the gate.
        self.preview.reset();
        *self.active_usb_serial.lock().unwrap() = None;
        // G07: allow auto-connect to retry after a disconnect/failed stream.
        self.auto_connect_tried.store(false, Ordering::Relaxed);
        self.camera_index.store(0, Ordering::Relaxed);
        *self.connected_id.lock().unwrap() = String::new();
        *self.audio_inputs.lock().unwrap() = AudioInputs {
            inputs: Vec::new(),
            selected: String::new(),
        };
        let audio_input_options = audio_input_options(&[]);
        let idle_area = visualizer_area_path(&vec![0.0; audio::SPECTRUM_BANDS]);
        self.set(move |ui| {
            ui.set_streaming(false);
            ui.set_fullscreen(false);
            ui.set_connecting_target("".into());
            ui.set_signal_bars(0);
            ui.set_connected_id("".into());
            ui.set_connected_address("".into());
            ui.set_audio_available(false);
            ui.set_audio_muted(false);
            ui.set_audio_input_options(ModelRc::new(VecModel::from(audio_input_options)));
            ui.set_selected_audio_input(0);
            ui.set_camera_names(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            ui.set_camera_facings(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            ui.set_back_sensor_labels(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            ui.set_front_sensor_labels(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
            ui.set_has_front_camera(false);
            ui.set_visualizer_area(idle_area.into());
        });
        self.refresh_paired();
    }

    fn decide(&self, decision: PairingDecision) {
        if let Some(sender) = self.pairing.lock().unwrap().take() {
            let _ = sender.send(decision);
        }
        self.set(|ui| ui.set_pairing_visible(false));
    }

    fn toggle_video(&self) {
        let visible = !self.preview_enabled.load(Ordering::Relaxed);
        self.preview_enabled.store(visible, Ordering::Relaxed);
        if visible {
            // Re-prime the one-time playout cushion after showing again.
            self.preview.reset();
        }
        self.set(move |ui| ui.set_video_visible(visible));
    }

    fn stats_tick(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let session = self.session.lock().unwrap();
        let Some(session) = session.as_ref() else {
            return;
        };
        let stats = session.receiver.stats();
        let latency = f64::from(stats.latency_us) / 1000.0;
        ui.set_latency(format!("{latency:.0} ms").into());
        ui.set_fps(format!("{}", stats.fps).into());
        ui.set_bitrate(format!("{:.1} Mbps", f64::from(stats.bitrate_kbps) / 1000.0).into());
        let total = stats.packets_received + stats.packets_lost;
        let loss = if total == 0 {
            0.0
        } else {
            stats.packets_lost as f64 * 100.0 / total as f64
        };
        ui.set_loss(format!("{loss:.1} %").into());
        let bars = if loss > 15.0 || latency > 600.0 {
            1
        } else if loss > 5.0 || latency > 350.0 {
            2
        } else if loss > 1.5 || latency > 180.0 {
            3
        } else {
            4
        };
        ui.set_signal_bars(bars);
        let details = format_details(
            &stats,
            self.hardware_decode.load(Ordering::Relaxed),
            self.gpu_active.load(Ordering::Relaxed),
        );
        ui.set_details(details.into());

        let mut history = self.history.lock().unwrap();
        history.push_back(latency as f32);
        if history.len() > HISTORY {
            history.pop_front();
        }
        // Rebuilding the Slint ModelRc is only needed while the details overlay
        // is actually visible.
        if ui.get_show_details() {
            let samples: Vec<f32> = history.iter().copied().collect();
            drop(history);
            ui.set_latency_history(ModelRc::new(VecModel::from(samples)));
        }
    }

    fn vcam_format_changed(self: &Arc<Self>, index: i32) {
        let format = if index == 1 { "yuyv" } else { "nv12" };
        {
            let mut config = self.config.lock().unwrap();
            if config.vcam_format == format {
                return;
            }
            config.vcam_format = format.into();
            let _ = self.store.save(&config);
        }
        let selected = i32::from(format == "yuyv");
        self.set(move |ui| ui.set_selected_vcam_format(selected));
        let address = self
            .session
            .lock()
            .unwrap()
            .as_ref()
            .map(|session| session.address.clone());
        if let Some(address) = address {
            self.log(format!(
                "Restarting the stream with {format} virtual camera format"
            ));
            self.teardown();
            self.connect(address);
        }
    }

    fn settings_changed(self: &Arc<Self>) {
        if self.ui_updating.load(Ordering::SeqCst) {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let audio_enabled = ui.get_audio_enabled();
        let selected_audio_bitrate = ui.get_selected_audio_bitrate().max(0) as usize;
        let selected_audio_monitor = ui.get_selected_audio_monitor().max(0) as usize;
        let audio_file = ui.get_audio_file().to_string();
        let mut config = self.config.lock().unwrap();
        let targets = self.targets.lock().unwrap().clone();
        let target = targets
            .get(ui.get_selected_target().max(0) as usize)
            .copied()
            .unwrap_or(VideoTarget {
                width: config.width,
                height: config.height,
                fps: config.fps,
                sensor_fps: config.fps,
                max_bitrate_kbps: 0,
            });
        let quality = QualityProfile::ALL
            .get(ui.get_selected_quality().max(0) as usize)
            .copied()
            .unwrap_or_default();
        let bitrate = BITRATES
            .get(ui.get_selected_bitrate().max(0) as usize)
            .copied()
            .unwrap_or(4000);
        let audio_bitrate = AUDIO_BITRATES
            .get(selected_audio_bitrate)
            .copied()
            .unwrap_or(config.audio_bitrate_kbps);
        let monitor_modes = audio_monitor_modes();
        let audio_monitor = monitor_modes
            .get(selected_audio_monitor)
            .map(|(mode, _)| (*mode).to_string())
            .unwrap_or_else(|| config.audio_monitor.clone());
        let monitor_changed = config.audio_monitor != audio_monitor;
        let (width, height, fps) = (target.width, target.height, target.fps);
        let stream_changed = (
            config.width,
            config.height,
            config.fps,
            config.bitrate_kbps,
            config.quality,
        ) != (width, height, fps, bitrate, quality);
        let audio_changed = (
            config.audio,
            config.audio_bitrate_kbps,
            config.audio_monitor.as_str(),
            config.audio_file.as_str(),
        ) != (
            audio_enabled,
            audio_bitrate,
            audio_monitor.as_str(),
            audio_file.as_str(),
        );
        config.width = width;
        config.height = height;
        config.fps = fps;
        config.bitrate_kbps = bitrate;
        config.quality = quality;
        config.audio = audio_enabled;
        config.audio_bitrate_kbps = audio_bitrate;
        config.audio_monitor = audio_monitor;
        if monitor_changed {
            config.audio_monitor_explicit = true;
        }
        config.audio_file = audio_file;
        let _ = self.store.save(&config);
        drop(config);
        if stream_changed || audio_changed {
            let address = self
                .session
                .lock()
                .unwrap()
                .as_ref()
                .map(|session| session.address.clone());
            if let Some(address) = address {
                if stream_changed {
                    self.log(format!(
                        "Restarting the stream at {width}×{height}, {fps} fps, {} quality",
                        quality.label()
                    ));
                } else {
                    self.log("Restarting the stream with updated audio settings");
                }
                self.teardown();
                self.connect(address);
            }
        }
    }

    fn quality_dimension_changed(self: &Arc<Self>, kind: u8, index: i32) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let targets = self.targets.lock().unwrap().clone();
        if targets.is_empty() {
            return;
        }
        let old = targets
            .get(ui.get_selected_target().max(0) as usize)
            .copied()
            .unwrap_or(targets[0]);
        let heights = height_options(&targets);
        let height = if kind == 0 {
            heights
                .get(index.max(0) as usize)
                .copied()
                .unwrap_or(old.height)
        } else {
            old.height
        };
        let widths = width_options_for_height(&targets, height);
        let width = if kind == 1 {
            widths
                .get(index.max(0) as usize)
                .copied()
                .unwrap_or(old.width)
        } else {
            widths
                .iter()
                .copied()
                .min_by_key(|w| w.abs_diff(old.width))
                .unwrap_or(old.width)
        };
        let fpss = fps_options_for_size(&targets, height, width);
        let fps = if kind == 2 {
            fpss.get(index.max(0) as usize).copied().unwrap_or(old.fps)
        } else {
            old.fps
        };
        if let Some(selected) = choose_target_index(&targets, height, width, fps) {
            apply_target_ui(&ui, &targets, selected);
            drop(ui);
            self.settings_changed();
        }
    }

    fn audio_mute_changed(&self, muted: bool) {
        let sent = {
            let session = self.session.lock().unwrap();
            session
                .as_ref()
                .is_some_and(|session| session.receiver.set_audio_mute(muted).is_ok())
        };
        if sent {
            self.set(move |ui| ui.set_audio_muted(muted));
            self.log(format!("Audio {}", if muted { "muted" } else { "unmuted" }));
        } else {
            self.set(move |ui| ui.set_audio_muted(!muted));
        }
    }

    fn apply_audio_inputs(&self, state: AudioInputs) {
        tracing::info!(
            inputs = ?state
                .inputs
                .iter()
                .map(|input| format!("{}:{} ({})", input.id, input.name, input.kind))
                .collect::<Vec<_>>(),
            selected = %state.selected,
            "phone microphone sources"
        );
        let options = audio_input_options(&state.inputs);
        let selected = audio_input_index(&state.inputs, &state.selected) as i32;
        *self.audio_inputs.lock().unwrap() = state;
        self.set(move |ui| {
            ui.set_audio_input_options(ModelRc::new(VecModel::from(options)));
            ui.set_selected_audio_input(selected);
        });
    }

    fn audio_input_changed(&self, index: i32) {
        let state = self.audio_inputs.lock().unwrap().clone();
        let previous = audio_input_index(&state.inputs, &state.selected) as i32;
        let (input_id, label) = if index <= 0 {
            (String::new(), "System default (auto)".to_string())
        } else if let Some(input) = state.inputs.get((index - 1) as usize) {
            (input.id.clone(), input.name.clone())
        } else {
            self.set(move |ui| ui.set_selected_audio_input(previous));
            return;
        };
        let sent = {
            let session = self.session.lock().unwrap();
            session
                .as_ref()
                .is_some_and(|session| session.receiver.set_audio_input(input_id.clone()).is_ok())
        };
        if sent {
            self.audio_inputs.lock().unwrap().selected = input_id;
            self.set(move |ui| ui.set_selected_audio_input(index));
            self.log(format!("Microphone source: {label}"));
        } else {
            self.log("Cannot change the microphone source while disconnected");
            let options = audio_input_options(&state.inputs);
            self.set(move |ui| {
                ui.set_audio_input_options(ModelRc::new(VecModel::from(options)));
                ui.set_selected_audio_input(previous);
            });
        }
    }

    fn equalizer_changed(&self) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let count = ui.get_eq_count().clamp(0, audio::EQ_MAX_NODES as i32) as usize;
        let xs: Vec<f32> = ui.get_eq_x().iter().collect();
        let ys: Vec<f32> = ui.get_eq_y().iter().collect();
        let spreads: Vec<f32> = ui.get_eq_spread().iter().collect();
        let clips: Vec<bool> = ui.get_eq_clip().iter().collect();
        let nodes = (0..count)
            .filter_map(|index| {
                Some(audio::EqNodeUi {
                    x: *xs.get(index)?,
                    y: *ys.get(index)?,
                    spread: spreads.get(index).copied().unwrap_or(35.0),
                    shelf: clips.get(index).copied().unwrap_or(false),
                })
            })
            .collect();
        *self.equalizer.lock().unwrap() = audio::EqualizerConfig { nodes };
    }

    fn audio_spectrum_tick(&self) {
        let bands = {
            let session = self.session.lock().unwrap();
            session
                .as_ref()
                .and_then(|session| session.audio.as_ref())
                .map(AudioHandle::spectrum)
                .unwrap_or_else(|| vec![0.0; audio::SPECTRUM_BANDS])
        };
        let area = visualizer_area_path(&bands);
        self.set(move |ui| {
            ui.set_visualizer_area(area.into());
        });
    }

    fn camera_changed(&self, index: i32) {
        let index = index.max(0);
        let targets = {
            let session = self.session.lock().unwrap();
            if let Some(session) = session.as_ref()
                && let Some(id) = session.cameras.get(index as usize)
            {
                let _ = session.receiver.set_camera(id.clone());
                self.log(format!("Switched to camera {id}"));
                session
                    .camera_targets
                    .get(index as usize)
                    .cloned()
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        };
        *self.targets.lock().unwrap() = targets.clone();
        let config = self.config.lock().unwrap().clone();
        let selected = if targets.is_empty() {
            0
        } else {
            resolve_target_index(&targets, config.width, config.height, config.fps)
        };
        self.camera_index.store(index as usize, Ordering::Relaxed);
        if let Some(ui) = self.ui.upgrade() {
            self.ui_updating.store(true, Ordering::SeqCst);
            ui.set_selected_camera(index);
            apply_target_ui(&ui, &targets, selected);
            self.ui_updating.store(false, Ordering::SeqCst);
        }
    }

    fn apply_camera_state(&self, state: CameraState) {
        let changed = {
            let session = self.session.lock().unwrap();
            session.as_ref().and_then(|session| {
                let index = session
                    .cameras
                    .iter()
                    .position(|id| id == &state.camera_id)?;
                let previous = self.camera_index.swap(index, Ordering::Relaxed);
                (previous != index).then(|| {
                    (
                        index,
                        session
                            .camera_targets
                            .get(index)
                            .cloned()
                            .unwrap_or_default(),
                    )
                })
            })
        };
        let torch = state.torch;
        if let Some((index, targets)) = changed {
            *self.targets.lock().unwrap() = targets.clone();
            let config = self.config.lock().unwrap().clone();
            let selected = if targets.is_empty() {
                0
            } else {
                resolve_target_index(&targets, config.width, config.height, config.fps)
            };
            let updating = self.ui_updating.clone();
            self.set(move |ui| {
                updating.store(true, Ordering::SeqCst);
                ui.set_selected_camera(index as i32);
                apply_target_ui(&ui, &targets, selected);
                ui.set_torch(torch);
                updating.store(false, Ordering::SeqCst);
            });
        } else {
            self.set(move |ui| ui.set_torch(torch));
        }
    }

    fn torch_changed(&self, on: bool) {
        let sent = {
            let session = self.session.lock().unwrap();
            session
                .as_ref()
                .is_some_and(|session| session.receiver.set_torch(on).is_ok())
        };
        if sent {
            self.set(move |ui| ui.set_torch(on));
        }
    }

    fn mirror_changed(&self, on: bool) {
        self.mirror.store(on, Ordering::Relaxed);
        let mut config = self.config.lock().unwrap();
        config.mirror = on;
        let _ = self.store.save(&config);
        self.set(move |ui| ui.set_mirror(on));
    }

    fn rotate(&self) {
        let next = (self.rotation.load(Ordering::Relaxed) + 1) % 4;
        self.rotation.store(next, Ordering::Relaxed);
        self.set(move |ui| ui.set_rotation(i32::from(next)));
        self.log(format!("Rotated the picture by {}°", u16::from(next) * 90));
    }

    fn zoom_changed(&self, value: f32) {
        let mut last = self.last_zoom.lock().unwrap();
        if last.elapsed() < Duration::from_millis(100) {
            return;
        }
        *last = Instant::now();
        drop(last);
        let session = self.session.lock().unwrap();
        if let Some(session) = session.as_ref() {
            let _ = session.receiver.set_zoom(value);
        }
    }

    fn forget_requested(&self, id: String) {
        let name = self
            .store
            .trust
            .paired()
            .into_iter()
            .find(|device| device.id == id)
            .map(|device| device.name)
            .unwrap_or_else(|| id.clone());
        *self.forget.lock().unwrap() = Some(id);
        self.set(move |ui| {
            ui.set_forget_name(name.into());
            ui.set_forget_visible(true);
        });
    }

    fn forget_confirmed(&self) {
        if let Some(id) = self.forget.lock().unwrap().take() {
            self.store.trust.forget(&id);
            self.log(format!("Forgot the phone {id}"));
        }
        self.set(|ui| ui.set_forget_visible(false));
        self.refresh_paired();
    }

    fn auto_connect_changed(&self, on: bool) {
        self.auto_connect.store(on, Ordering::Relaxed);
        let mut config = self.config.lock().unwrap();
        config.auto_connect = on;
        let _ = self.store.save(&config);
    }

    fn clear_wifi_devices(&self) {
        let items = {
            let mut current = self.devices.lock().unwrap();
            let before = current.len();
            current.retain(|device| device.kind != "wifi");
            if current.len() == before {
                return;
            }
            current.clone()
        };
        self.set(move |ui| ui.set_devices(ModelRc::new(VecModel::from(items))));
        self.refresh_paired();
    }

    fn auto_scan_changed(self: &Arc<Self>, on: bool) {
        self.auto_scan.store(on, Ordering::Relaxed);
        {
            let mut config = self.config.lock().unwrap();
            config.auto_scan = on;
            let _ = self.store.save(&config);
        }
        if on {
            let mut browser = self.browser.lock().unwrap();
            if browser.is_none() {
                *browser = Browser::start().ok();
            }
        } else {
            let old = self.browser.lock().unwrap().take();
            if let Some(browser) = old {
                browser.stop();
            }
            self.clear_wifi_devices();
        }
        self.set(move |ui| ui.set_auto_scan(on));
        let app = self.clone();
        self.handle
            .spawn(async move { app.refresh_devices().await });
    }

    fn copy_diagnostics(&self) {
        let details = {
            let session = self.session.lock().unwrap();
            session
                .as_ref()
                .map(|session| {
                    format_details(
                        &session.receiver.stats(),
                        self.hardware_decode.load(Ordering::Relaxed),
                        self.gpu_active.load(Ordering::Relaxed),
                    )
                })
                .unwrap_or_else(|| "No active stream".to_string())
        };
        let config = self.config.lock().unwrap().clone();
        let video = config.video();
        let (device_name, transport_label, vcam_name) = self
            .ui
            .upgrade()
            .map(|ui| {
                (
                    ui.get_device_name().to_string(),
                    ui.get_transport_label().to_string(),
                    ui.get_vcam_name().to_string(),
                )
            })
            .unwrap_or_default();
        let mut text = format!(
            "Shuttercast {}\nDevice: {} via {}\nStream: {}×{} at {} fps, H.264, {} kbps\n{}\nVirtual camera: {} ({})\n",
            env!("CARGO_PKG_VERSION"),
            device_name,
            transport_label,
            video.width,
            video.height,
            video.fps,
            video.bitrate_kbps,
            details,
            vcam_name,
            config.vcam_format
        );
        text.push_str("Recent events:\n");
        for line in self.events.lock().unwrap().iter() {
            text.push_str(line);
            text.push('\n');
        }
        match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
            Ok(()) => self.log("Diagnostics copied to the clipboard"),
            Err(err) => self.log(format!("Cannot copy diagnostics: {err}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visualizer_area_is_a_closed_region_driven_by_spectrum() {
        let silence = [0.0f32; audio::SPECTRUM_BANDS];
        let mut tone = [0.0f32; audio::SPECTRUM_BANDS];
        for (index, level) in tone.iter_mut().enumerate() {
            let low = (-((index as f32 - 8.0) / 8.0).powi(2)).exp();
            let mid = 0.7 * (-((index as f32 - 22.0) / 6.0).powi(2)).exp();
            *level = (0.15 + 0.75 * low + 0.4 * mid).min(1.0);
        }
        let quiet = visualizer_area_path(&silence);
        let live = visualizer_area_path(&tone);
        for path in [&quiet, &live] {
            assert!(path.starts_with("M "));
            assert!(path.ends_with(" Z"));
            assert!(path.matches(" C ").count() >= 30);
        }
        assert_ne!(quiet, live, "real spectrum must reshape the filled area");
        assert!(quiet.starts_with("M 36.0 208.0"));
        assert!(
            !live.starts_with("M 36.0 208.0"),
            "loud bands should lift the curve above the quiet baseline"
        );
    }

    #[test]
    fn redraw_notifications_coalesce_until_delivered() {
        let flag = CoalesceFlag::default();
        assert!(flag.claim(), "first notification schedules a redraw");
        assert!(!flag.claim(), "notifications before delivery coalesce");
        assert!(!flag.claim());
        flag.clear();
        assert!(flag.claim(), "delivery re-arms coalescing");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pairing_wait_is_bounded_and_returns_decision() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(PairingDecision::Accept).unwrap();
        assert_eq!(
            wait_for_pairing(&rx, Duration::from_secs(1)),
            PairingDecision::Accept
        );

        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(PairingDecision::AcceptWithCode("123456".into()))
            .unwrap();
        assert_eq!(
            wait_for_pairing(&rx, Duration::from_secs(1)),
            PairingDecision::AcceptWithCode("123456".into())
        );

        let (tx, rx) = std::sync::mpsc::channel::<PairingDecision>();
        drop(tx);
        assert_eq!(
            wait_for_pairing(&rx, Duration::from_secs(1)),
            PairingDecision::Reject
        );

        let (_tx, rx) = std::sync::mpsc::channel::<PairingDecision>();
        let started = Instant::now();
        assert_eq!(
            wait_for_pairing(&rx, Duration::from_millis(30)),
            PairingDecision::Reject
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
