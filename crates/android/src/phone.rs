use std::collections::VecDeque;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender as Reply};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use shuttercast_core::DEFAULT_PORT;
use shuttercast_core::clock::monotonic_us;
use shuttercast_core::control::{AudioInputInfo, AudioInputs, AudioState, CameraState};
use shuttercast_core::crypto::DEFAULT_PAIRING_CODE_ROTATION_SECS;
use shuttercast_core::sender::{ApprovalPolicy, ClientApproval, Sender, SenderConfig, SenderEvent};
use shuttercast_core::session::{
    AudioCapability, AudioCodec, AudioConfig, CameraInfo, QualityProfile, VideoCapability,
    VideoCodec, VideoConfig,
};
use shuttercast_core::tls::Identity;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::bridge;
use crate::log_to_logcat;
use crate::{AppWindow, ClientItem};

#[cfg(test)]
const DECISION_TIMEOUT: Duration = Duration::from_secs(120);
const NAME_LIMIT: usize = 64;
const MAX_CONNECTIONS_OPTIONS: [usize; 4] = [1, 2, 4, 8];
const DEFAULT_MAX_CONNECTIONS: usize = 4;

fn max_connections_index(max_connections: usize) -> i32 {
    MAX_CONNECTIONS_OPTIONS
        .iter()
        .position(|&count| count == max_connections)
        .unwrap_or(2) as i32
}

fn max_connections_for_index(index: i32) -> usize {
    usize::try_from(index)
        .ok()
        .and_then(|index| MAX_CONNECTIONS_OPTIONS.get(index).copied())
        .unwrap_or(DEFAULT_MAX_CONNECTIONS)
}

pub struct StartConfig {
    pub files_dir: PathBuf,
    pub address: IpAddr,
    pub device_name: String,
    pub model: String,
    pub os: String,
}

struct Settings {
    cameras: Vec<CameraInfo>,
    camera: usize,
    max_connections: usize,
    advertise: bool,
}

struct FileClients {
    path: PathBuf,
    entries: Mutex<Vec<(String, String)>>,
}

impl FileClients {
    fn load(path: PathBuf) -> Self {
        let entries = fs::read_to_string(&path)
            .unwrap_or_default()
            .lines()
            .filter_map(parse_client)
            .collect();
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    fn list(&self) -> Vec<(String, String)> {
        let mut entries = self.entries.lock().unwrap().clone();
        entries.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        entries
    }

    fn remember(&self, id: &str, name: &str) {
        if !valid_id(id) {
            return;
        }
        let name = clean_name(name);
        let mut entries = self.entries.lock().unwrap();
        match entries.iter_mut().find(|entry| entry.0 == id) {
            Some(entry) => {
                if entry.1 == name {
                    return;
                }
                entry.1 = name;
            }
            None => entries.push((id.to_string(), name)),
        }
        self.save(&entries);
    }

    fn forget(&self, id: &str) {
        let mut entries = self.entries.lock().unwrap();
        let before = entries.len();
        entries.retain(|entry| entry.0 != id);
        if entries.len() != before {
            self.save(&entries);
        }
    }

    fn save(&self, entries: &[(String, String)]) {
        let text = entries
            .iter()
            .map(|(id, name)| format!("{id}\t{name}"))
            .collect::<Vec<_>>()
            .join("\n");
        if let Err(err) = fs::write(&self.path, text) {
            tracing::warn!(%err, path = %self.path.display(), "cannot save the list of computers");
        }
    }
}

impl ClientApproval for FileClients {
    fn is_approved(&self, client_id: &str) -> bool {
        valid_id(client_id)
            && self
                .entries
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry.0 == client_id)
    }

    fn approve(&self, client_id: &str) {
        self.remember(client_id, client_id);
    }
}

fn parse_client(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    let (id, name) = line.split_once('\t').unwrap_or((line, line));
    if !valid_id(id) {
        return None;
    }
    Some((id.to_string(), clean_name(name)))
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn clean_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .take(NAME_LIMIT)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "Computer".to_string()
    } else {
        cleaned.to_string()
    }
}

#[allow(dead_code)]
struct Pending {
    id: u64,
    client_name: String,
    reply: Reply<bool>,
}

#[allow(dead_code)]
#[derive(Default)]
struct Prompts {
    next_id: AtomicU64,
    queue: Mutex<VecDeque<Pending>>,
}

#[allow(dead_code)]
impl Prompts {
    fn ask(&self, client_name: &str) -> (u64, Receiver<bool>) {
        let (reply, decision) = std::sync::mpsc::channel();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.queue.lock().unwrap().push_back(Pending {
            id,
            client_name: clean_name(client_name),
            reply,
        });
        (id, decision)
    }

    fn drop_expired(&self, id: u64) {
        self.queue
            .lock()
            .unwrap()
            .retain(|pending| pending.id != id);
    }

    fn next(&self) -> Option<String> {
        self.queue
            .lock()
            .unwrap()
            .front()
            .map(|pending| pending.client_name.clone())
    }

    fn resolve(&self, accepted: bool) -> bool {
        let Some(pending) = self.queue.lock().unwrap().pop_front() else {
            return false;
        };
        let _ = pending.reply.send(accepted);
        true
    }

    fn clear(&self) {
        self.queue.lock().unwrap().clear();
    }
}

#[cfg(test)]
fn decide(decision: Receiver<bool>, timeout: Duration) -> bool {
    matches!(decision.recv_timeout(timeout), Ok(true))
}

struct Phone {
    config: StartConfig,
    /// The LAN IP currently advertised over mDNS; refreshed on network changes.
    advertise_address: Mutex<IpAddr>,
    runtime: tokio::runtime::Runtime,
    sender: Mutex<Option<Sender>>,
    lifecycle: tokio::sync::Mutex<()>,
    ui: Mutex<Option<slint::Weak<AppWindow>>>,
    settings: Mutex<Settings>,
    stream: Mutex<Option<VideoConfig>>,
    audio_stream: Mutex<Option<AudioConfig>>,
    audio_state: Mutex<AudioState>,
    audio_inputs: Mutex<Vec<AudioInputInfo>>,
    selected_audio_input: Mutex<String>,
    camera_state: Mutex<CameraState>,
    identity: Mutex<Option<Identity>>,
    pairing_code: Mutex<String>,
    clients: Arc<FileClients>,
    prompts: Prompts,
    client_name: Mutex<String>,
    sent_frames: AtomicU64,
    sent_bytes: AtomicU64,
    sent_audio_frames: AtomicU64,
    sent_audio_bytes: AtomicU64,
    stream_generation: AtomicU64,
    audio_capture_active: AtomicBool,
    audio_error: Mutex<Option<(String, String)>>,
    last_error: Mutex<Option<(String, String)>>,
}

static PHONE: OnceLock<Arc<Phone>> = OnceLock::new();
/// Set by MainActivity before `Native.start`: whether this phone has a
/// 48 kHz mono Opus encoder and a microphone to advertise in `Hello.audio`.
static AUDIO_CAPABLE: AtomicBool = AtomicBool::new(false);
/// Whether RECORD_AUDIO is currently granted. Effective audio advertisement is
/// `AUDIO_CAPABLE && AUDIO_PERMISSION`; the UI shows both independently so a
/// missing permission is never mistaken for missing hardware.
static AUDIO_PERMISSION: AtomicBool = AtomicBool::new(false);
/// UI weak ref staged by `run_ui` if the Slint thread starts before
/// `Native.start` initialises `PHONE` (otherwise the first frame would stay on
/// its default "Starting…" status with no callbacks wired).
static PENDING_UI: Mutex<Option<slint::Weak<AppWindow>>> = Mutex::new(None);
/// Camera info can arrive from `MainActivity.onCreate` before `Native.start`
/// initialises `PHONE` (G08). Keep the first snapshot until `phone()` runs.
static INITIAL_CAMERAS: Mutex<Vec<CameraInfo>> = Mutex::new(Vec::new());
/// Microphone input list enumerated from Android AudioManager before
/// `Native.start` initialises `PHONE`.
static INITIAL_AUDIO_INPUTS: Mutex<Vec<AudioInputInfo>> = Mutex::new(Vec::new());

fn identity_at(dir: &std::path::Path) -> Identity {
    let path = dir.join("identity.pem");
    let key_path = dir.join("identity.key");
    if let (Ok(certificate), Ok(key)) = (fs::read_to_string(&path), fs::read_to_string(&key_path))
        && let Ok(identity) = Identity::from_pem(&certificate, &key)
    {
        return identity;
    }
    let identity = Identity::generate("Shuttercast").expect("a certificate can be generated");
    let _ = fs::write(&path, &identity.certificate_pem);
    let _ = fs::write(&key_path, &identity.key_pem);
    identity
}

fn phone(config: StartConfig) -> Arc<Phone> {
    PHONE
        .get_or_init(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("the tokio runtime can be created");
            let initial_cameras = std::mem::take(&mut *INITIAL_CAMERAS.lock().unwrap());
            let initial_audio_inputs = std::mem::take(&mut *INITIAL_AUDIO_INPUTS.lock().unwrap());
            Arc::new(Phone {
                identity: Mutex::new(Some(identity_at(&config.files_dir))),
                clients: Arc::new(FileClients::load(config.files_dir.join("clients.txt"))),
                advertise_address: Mutex::new(config.address),
                config,
                runtime,
                sender: Mutex::new(None),
                lifecycle: tokio::sync::Mutex::new(()),
                ui: Mutex::new(PENDING_UI.lock().unwrap().take()),
                settings: Mutex::new(Settings {
                    cameras: initial_cameras,
                    camera: 0,
                    max_connections: DEFAULT_MAX_CONNECTIONS,
                    advertise: true,
                }),
                pairing_code: Mutex::new("------".to_string()),
                stream: Mutex::new(None),
                audio_stream: Mutex::new(None),
                audio_state: Mutex::new(AudioState {
                    muted: false,
                    gain: 1.0,
                }),
                audio_inputs: Mutex::new(initial_audio_inputs),
                selected_audio_input: Mutex::new(String::new()),
                camera_state: Mutex::new(CameraState {
                    camera_id: String::new(),
                    rotation: 0,
                    mirror: false,
                    torch: false,
                    zoom: 1.0,
                }),
                prompts: Prompts::default(),
                client_name: Mutex::new(String::new()),
                sent_frames: AtomicU64::new(0),
                sent_bytes: AtomicU64::new(0),
                sent_audio_frames: AtomicU64::new(0),
                sent_audio_bytes: AtomicU64::new(0),
                stream_generation: AtomicU64::new(0),
                audio_capture_active: AtomicBool::new(false),
                audio_error: Mutex::new(None),
                last_error: Mutex::new(None),
            })
        })
        .clone()
}

pub fn start(config: StartConfig) {
    let phone = phone(config);
    phone.publish_ui();
    let handle = phone.runtime.handle().clone();
    handle.spawn(async move {
        if let Err(err) = phone.serve().await {
            tracing::error!(%err, "the sender stopped with an error");
            let message = format!("{err}");
            phone.update(move |ui| {
                ui.set_running(false);
                ui.set_streaming(false);
                ui.set_status(message.into());
            });
        }
    });
}

/// Update the camera list, keeping `Hello.cameras` refreshable (G08).
/// Before `start()`, the list is staged in `INITIAL_CAMERAS`; afterwards a
/// changed list restarts `Sender` so subsequent handshakes advertise it.
pub fn set_cameras(cameras: Vec<CameraInfo>) {
    let Some(phone) = PHONE.get() else {
        *INITIAL_CAMERAS.lock().unwrap() = cameras;
        return;
    };
    {
        let mut settings = phone.settings.lock().unwrap();
        if settings.cameras == cameras {
            return;
        }
        settings.cameras = cameras;
        if settings.camera >= settings.cameras.len() {
            settings.camera = 0;
        }
    }
    let (names, selected): (Vec<SharedString>, i32) = {
        let settings = phone.settings.lock().unwrap();
        (
            settings
                .cameras
                .iter()
                .map(|camera| SharedString::from(camera.label.as_str()))
                .collect(),
            settings.camera as i32,
        )
    };
    let count = names.len();
    log_to_logcat(
        tracing::Level::INFO,
        &format!("set_cameras: {count} cameras: {}", names.join(", ")),
    );
    phone.update(move |ui| {
        ui.set_camera_names(ModelRc::new(VecModel::from(names)));
        ui.set_selected_camera(selected);
    });
    if count == 0 {
        report_error("no_cameras", "No camera was found on this phone");
    } else if phone.sender.lock().unwrap().is_some() {
        let handle = phone.runtime.handle().clone();
        let phone = phone.clone();
        handle.spawn(async move {
            phone.restart_sender().await;
        });
    }
}

/// Refresh the LAN IP advertised over mDNS when the phone's network changes.
/// `SenderConfig::bind` stays `0.0.0.0:DEFAULT_PORT`; only the advertised
/// address (and the UI display) change.
pub fn set_address(address: IpAddr) {
    let Some(phone) = PHONE.get() else {
        return;
    };
    {
        let mut advertised = phone.advertise_address.lock().unwrap();
        if *advertised == address {
            return;
        }
        *advertised = address;
    }
    let text = address.to_string();
    log_to_logcat(
        tracing::Level::INFO,
        &format!("set_address: advertising {text}"),
    );
    phone.update(move |ui| {
        ui.set_address(text.into());
        ui.set_port(i32::from(DEFAULT_PORT));
    });
    if phone.sender.lock().unwrap().is_some() {
        let handle = phone.runtime.handle().clone();
        let phone = phone.clone();
        handle.spawn(async move {
            phone.restart_sender().await;
        });
    }
}

const AUDIO_TONE_OFF: i32 = 0;
const AUDIO_TONE_OK: i32 = 1;
const AUDIO_TONE_WARN: i32 = 2;
const AUDIO_TONE_ERROR: i32 = 3;

fn effective_audio_capability(supported: bool, permission_granted: bool) -> bool {
    supported && permission_granted
}

fn valid_audio_gain(gain: f32) -> bool {
    gain.is_finite() && gain >= 0.0
}

fn audio_ui_status(
    capable: bool,
    permission_granted: bool,
    streaming: bool,
    audio_active: bool,
    muted: bool,
    capture_active: bool,
    has_error: bool,
) -> (&'static str, i32) {
    if !capable {
        return ("Microphone unavailable on this phone", AUDIO_TONE_WARN);
    }
    if !permission_granted {
        return ("Microphone permission not granted", AUDIO_TONE_WARN);
    }
    if streaming {
        if !audio_active {
            return ("Microphone off (audio not requested)", AUDIO_TONE_OFF);
        }
        if has_error {
            return ("Microphone unavailable", AUDIO_TONE_ERROR);
        }
        if muted {
            return ("Microphone muted", AUDIO_TONE_WARN);
        }
        if capture_active {
            return ("Microphone active", AUDIO_TONE_OK);
        }
        return ("Microphone starting…", AUDIO_TONE_WARN);
    }
    ("Microphone ready", AUDIO_TONE_OK)
}

fn format_audio_stats(
    audio_active: bool,
    muted: bool,
    capture_active: bool,
    has_error: bool,
    audio_kbps: u64,
    frames: u64,
) -> String {
    if !audio_active {
        return String::new();
    }
    if has_error {
        return format!("Microphone error · {frames} Opus frames sent");
    }
    if muted {
        return format!("Microphone muted · {frames} Opus frames sent");
    }
    if !capture_active {
        return format!("Microphone not running · {frames} Opus frames sent");
    }
    format!("Audio Opus {audio_kbps} kbps · {frames} frames sent")
}

fn initial_audio_stats(audio: &AudioConfig, muted: bool) -> String {
    format!(
        "Audio Opus · {} kHz mono · {} kbps · {}",
        audio.sample_rate / 1000,
        audio.bitrate_kbps,
        if muted { "muted" } else { "starting…" }
    )
}

#[derive(Clone)]
struct AudioUiSnapshot {
    capable: bool,
    permission_granted: bool,
    active: bool,
    muted: bool,
    capture_active: bool,
    error: String,
    status: &'static str,
    tone: i32,
}

fn apply_audio_ui(ui: &AppWindow, snapshot: &AudioUiSnapshot) {
    ui.set_audio_capable(snapshot.capable);
    ui.set_audio_permission_granted(snapshot.permission_granted);
    ui.set_audio_active(snapshot.active);
    ui.set_audio_muted(snapshot.muted);
    ui.set_audio_capture_active(snapshot.capture_active);
    ui.set_audio_error(snapshot.error.as_str().into());
    ui.set_audio_status(snapshot.status.into());
    ui.set_audio_status_tone(snapshot.tone);
}

/// Record whether MainActivity found a microphone and an `audio/opus`
/// MediaCodec encoder supporting 48 kHz mono. Effective advertisement also
/// requires RECORD_AUDIO permission (see `set_audio_permission`).
pub fn set_audio_capability(supported: bool) {
    let previous = AUDIO_CAPABLE.swap(supported, Ordering::Relaxed);
    log_to_logcat(
        tracing::Level::INFO,
        &format!("set_audio_capability: {supported}"),
    );
    let Some(phone) = PHONE.get() else {
        return;
    };
    phone.update_audio_ui();
    if previous == supported {
        return;
    }
    let permission = AUDIO_PERMISSION.load(Ordering::Relaxed);
    if effective_audio_capability(previous, permission)
        != effective_audio_capability(supported, permission)
    {
        phone.restart_sender_if_idle();
    }
}

/// Keep RECORD_AUDIO permission in sync with runtime grants/revocations.
pub fn set_audio_permission(granted: bool) {
    let previous = AUDIO_PERMISSION.swap(granted, Ordering::Relaxed);
    log_to_logcat(
        tracing::Level::INFO,
        &format!("set_audio_permission: {granted}"),
    );
    let Some(phone) = PHONE.get() else {
        return;
    };
    let capable = AUDIO_CAPABLE.load(Ordering::Relaxed);
    if granted {
        phone.clear_error_with_code("audio_permission_denied");
        if previous != granted && capable && phone.streaming_audio_without_capture() {
            report_error(
                "audio_restart_required",
                "Microphone permission granted; restart the stream to enable audio",
            );
        } else {
            phone.update_audio_ui();
        }
    } else {
        let already_denied = phone
            .audio_error
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(code, _)| code == "audio_permission_denied");
        if capable && !already_denied {
            report_error(
                "audio_permission_denied",
                "Microphone permission denied; grant RECORD_AUDIO in Android Settings to stream audio",
            );
        } else {
            phone.update_audio_ui();
        }
    }
    if effective_audio_capability(capable, previous) != effective_audio_capability(capable, granted)
    {
        phone.restart_sender_if_idle();
    }
}

/// Actual AudioRecord/MediaCodec capture state from AudioCapture.
pub fn report_audio_capture_state(active: bool) {
    let Some(phone) = PHONE.get() else {
        return;
    };
    phone.audio_capture_active.store(active, Ordering::Relaxed);
    if active {
        phone.audio_error.lock().unwrap().take();
    }
    phone.update_audio_ui();
}

fn valid_audio_input_id(inputs: &[AudioInputInfo], input_id: &str) -> bool {
    input_id.is_empty() || inputs.iter().any(|input| input.id == input_id)
}

/// Update the available microphone source list enumerated by Android
/// `AudioManager.getDevices(GET_DEVICES_INPUTS)`. The list is advertised to
/// the desktop after pairing and whenever a headset/USB device is plugged in.
pub fn set_audio_inputs(inputs: Vec<AudioInputInfo>) {
    let summary = inputs
        .iter()
        .map(|input| format!("{}:{}", input.id, input.name))
        .collect::<Vec<_>>()
        .join(", ");
    log_to_logcat(
        tracing::Level::INFO,
        &format!("set_audio_inputs: {} inputs: {summary}", inputs.len()),
    );
    let Some(phone) = PHONE.get() else {
        *INITIAL_AUDIO_INPUTS.lock().unwrap() = inputs;
        return;
    };
    {
        let mut stored = phone.audio_inputs.lock().unwrap();
        if *stored == inputs {
            return;
        }
        *stored = inputs;
    }
    let selected = phone.selected_audio_input.lock().unwrap().clone();
    let reset_selection = {
        let inputs = phone.audio_inputs.lock().unwrap();
        !selected.is_empty() && !valid_audio_input_id(&inputs, &selected)
    };
    if reset_selection {
        *phone.selected_audio_input.lock().unwrap() = String::new();
        bridge::set_audio_input("");
    }
    phone.broadcast_audio_inputs();
}

pub fn set_codec_config(data: Vec<u8>) {
    log_to_logcat(
        tracing::Level::INFO,
        &format!("set_codec_config: {} bytes", data.len()),
    );
    if let Some(phone) = PHONE.get()
        && let Some(sender) = phone.sender.lock().unwrap().as_ref()
    {
        sender.set_codec_config(data);
    }
}

/// `timestamp_us` from MediaCodec is on the camera clock; `Sender::push_video`
/// uses `capture_us` for latency stats, which must share `clock::monotonic_us()`
/// with the receiver clock offset. Use that clock for the capture timestamp.
pub fn push_video(data: &[u8], keyframe: bool, rotation: u16, mirror: bool) {
    if let Some(phone) = PHONE.get()
        && let Some(sender) = phone.sender.lock().unwrap().as_ref()
    {
        match sender.push_video(data, monotonic_us(), keyframe, rotation, mirror) {
            Ok(()) => {
                phone.sent_frames.fetch_add(1, Ordering::Relaxed);
                phone
                    .sent_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            Err(err) => tracing::debug!(%err, "a frame was not queued"),
        }
    }
}

/// One 20 ms Opus packet handed over from `AudioCapture` via JNI.
pub fn push_audio(data: &[u8]) {
    let Some(phone) = PHONE.get() else {
        return;
    };
    let muted = phone.audio_state.lock().unwrap().muted;
    if muted {
        return;
    }
    if let Some(sender) = phone.sender.lock().unwrap().as_ref() {
        match sender.push_audio(data, monotonic_us()) {
            Ok(()) => {
                phone.sent_audio_frames.fetch_add(1, Ordering::Relaxed);
                phone
                    .sent_audio_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            Err(err) => tracing::debug!(%err, "an audio frame was not queued"),
        }
    }
}

/// Bridge errors from Kotlin (G10). Core v2 `Sender` has no public
/// `report_error`; surface to the phone UI and logcat (adb-visible).
pub fn report_error(code: &str, message: &str) {
    tracing::error!(code, %message, "the Android camera service reported an error");
    log_to_logcat(
        tracing::Level::ERROR,
        &format!("report_error: {code}: {message}"),
    );
    if let Some(phone) = PHONE.get() {
        phone.apply_reported_error(code, message);
    }
}

pub fn report_permission_result(granted: bool) {
    if granted {
        if let Some(phone) = PHONE.get() {
            phone.clear_error_with_code("camera_permission_denied");
            phone.update(|ui| ui.set_status("Camera permission granted".into()));
        }
    } else {
        report_error(
            "camera_permission_denied",
            "Camera permission denied; grant CAMERA to stream",
        );
    }
}

pub fn run_ui() {
    let ui = AppWindow::new().expect("the window can be created");
    *PENDING_UI.lock().unwrap() = Some(ui.as_weak());
    if let Some(phone) = PHONE.get() {
        *phone.ui.lock().unwrap() = Some(ui.as_weak());
        phone.publish_ui();
    }
    // Wire callbacks unconditionally. `PHONE` may be initialised just after
    // the Slint thread starts; look it up at callback time instead of skipping
    // registration (which left the UI stuck on "Starting…").
    ui.on_toggle_requested(move || {
        if let Some(phone) = PHONE.get() {
            if phone.sender.lock().unwrap().is_some() {
                phone.shutdown();
            } else {
                start(StartConfig {
                    files_dir: phone.config.files_dir.clone(),
                    address: phone.config.address,
                    device_name: phone.config.device_name.clone(),
                    model: phone.config.model.clone(),
                    os: phone.config.os.clone(),
                });
            }
        }
    });
    ui.on_camera_changed(move |index| {
        if let Some(phone) = PHONE.get() {
            phone.camera_changed(index);
        }
    });
    ui.on_torch_changed(move |on| {
        if let Some(phone) = PHONE.get() {
            phone.torch_changed(on);
        }
    });
    ui.on_audio_mute_changed(move |muted| {
        if let Some(phone) = PHONE.get() {
            phone.audio_mute_changed(muted);
        }
    });
    ui.on_forget_requested(move |id| {
        if let Some(phone) = PHONE.get() {
            phone.forget(id.as_str());
        }
    });
    ui.on_prompt_accepted(move || {
        if let Some(phone) = PHONE.get() {
            phone.resolve_prompt(true);
        }
    });
    ui.on_prompt_rejected(move || {
        if let Some(phone) = PHONE.get() {
            phone.resolve_prompt(false);
        }
    });
    ui.on_code_tick(move || {
        if let Some(phone) = PHONE.get() {
            phone.refresh_pairing_code();
        }
    });
    ui.on_settings_open_requested(move || {
        if let Some(phone) = PHONE.get() {
            phone.refresh_pairing_code();
        }
    });
    ui.on_settings_closed(move || {
        if let Some(phone) = PHONE.get() {
            phone.refresh_pairing_code();
        }
    });
    ui.on_max_connections_changed(move |index| {
        if let Some(phone) = PHONE.get() {
            phone.max_connections_changed(index);
        }
    });
    ui.on_advertise_changed(move |on| {
        if let Some(phone) = PHONE.get() {
            phone.advertise_changed(on);
        }
    });
    ui.run().expect("the event loop runs");
}

fn summary(video: &VideoConfig) -> String {
    format!(
        "{}×{} · {} fps · {} kbps",
        video.width, video.height, video.fps, video.bitrate_kbps
    )
}

impl Phone {
    fn update(&self, apply: impl FnOnce(&AppWindow) + Send + 'static) {
        let weak = self.ui.lock().unwrap().clone();
        if let Some(weak) = weak {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    apply(&ui);
                }
            });
        }
    }

    fn audio_snapshot(&self) -> AudioUiSnapshot {
        let capable = AUDIO_CAPABLE.load(Ordering::Relaxed);
        let permission_granted = AUDIO_PERMISSION.load(Ordering::Relaxed);
        let active = self.audio_stream.lock().unwrap().is_some();
        let streaming = self.stream.lock().unwrap().is_some();
        let muted = self.audio_state.lock().unwrap().muted;
        let capture_active = self.audio_capture_active.load(Ordering::Relaxed);
        let error = self
            .audio_error
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, message)| message.clone())
            .unwrap_or_default();
        let (status, tone) = audio_ui_status(
            capable,
            permission_granted,
            streaming,
            active,
            muted,
            capture_active,
            !error.is_empty(),
        );
        AudioUiSnapshot {
            capable,
            permission_granted,
            active,
            muted,
            capture_active,
            error,
            status,
            tone,
        }
    }

    fn update_audio_ui(&self) {
        let snapshot = self.audio_snapshot();
        self.update(move |ui| apply_audio_ui(&ui, &snapshot));
    }

    fn error_banner_text(&self) -> String {
        self.last_error
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, message)| message.clone())
            .unwrap_or_default()
    }

    fn clear_error_with_code(&self, code: &str) {
        let cleared_last = {
            let mut last = self.last_error.lock().unwrap();
            if last.as_ref().is_some_and(|(stored, _)| stored == code) {
                *last = None;
                true
            } else {
                false
            }
        };
        let cleared_audio = {
            let mut audio = self.audio_error.lock().unwrap();
            if audio.as_ref().is_some_and(|(stored, _)| stored == code) {
                *audio = None;
                true
            } else {
                false
            }
        };
        if cleared_last || cleared_audio {
            let snapshot = self.audio_snapshot();
            let banner = self.error_banner_text();
            self.update(move |ui| {
                apply_audio_ui(&ui, &snapshot);
                ui.set_error_message(banner.into());
            });
        }
    }

    fn apply_reported_error(&self, code: &str, message: &str) {
        let is_audio = code.starts_with("audio_");
        let code = code.to_string();
        let message = message.to_string();
        if is_audio {
            self.audio_capture_active.store(false, Ordering::Relaxed);
            *self.audio_error.lock().unwrap() = Some((code.clone(), message.clone()));
        }
        *self.last_error.lock().unwrap() = Some((code.clone(), message.clone()));
        let snapshot = self.audio_snapshot();
        let audio_stats = if is_audio && snapshot.active {
            let frames = self.sent_audio_frames.load(Ordering::Relaxed);
            format_audio_stats(true, snapshot.muted, false, true, 0, frames)
        } else {
            String::new()
        };
        let status = format!("{message} ({code})");
        let banner = message;
        self.update(move |ui| {
            apply_audio_ui(&ui, &snapshot);
            ui.set_status(status.into());
            ui.set_error_message(banner.into());
            if !audio_stats.is_empty() {
                ui.set_audio_stats(audio_stats.into());
            }
        });
    }

    fn streaming_audio_without_capture(&self) -> bool {
        if self.audio_stream.lock().unwrap().is_none() {
            return false;
        }
        if self.audio_capture_active.load(Ordering::Relaxed) {
            return false;
        }
        self.audio_error.lock().unwrap().is_none()
    }

    fn publish_ui(&self) {
        let address = self.advertise_address.lock().unwrap().to_string();
        let running = self.sender.lock().unwrap().is_some();
        let stream = self.stream.lock().unwrap().clone();
        let streaming = stream.is_some();
        let stats = stream.as_ref().map(summary).unwrap_or_default();
        let audio_snapshot = self.audio_snapshot();
        let error_message = self.error_banner_text();
        let client_name = self.client_name.lock().unwrap().clone();
        let (names, selected, max_connections_index, advertise) = {
            let settings = self.settings.lock().unwrap();
            (
                settings
                    .cameras
                    .iter()
                    .map(|camera| SharedString::from(camera.label.as_str()))
                    .collect::<Vec<_>>(),
                settings.camera as i32,
                max_connections_index(settings.max_connections),
                settings.advertise,
            )
        };
        let pairing_code = match self.current_pairing_code() {
            Some(code) => {
                *self.pairing_code.lock().unwrap() = code.clone();
                code
            }
            None => self.pairing_code.lock().unwrap().clone(),
        };
        self.update(move |ui| {
            ui.set_address(address.into());
            ui.set_port(i32::from(DEFAULT_PORT));
            ui.set_running(running);
            ui.set_streaming(streaming);
            ui.set_client_name(client_name.into());
            ui.set_stats(stats.into());
            ui.set_audio_stats("".into());
            apply_audio_ui(&ui, &audio_snapshot);
            ui.set_error_message(error_message.into());
            ui.set_pairing_code(pairing_code.into());
            ui.set_max_connections_index(max_connections_index);
            ui.set_advertise(advertise);
            ui.set_settings_visible(false);
            ui.set_camera_names(ModelRc::new(VecModel::from(names)));
            ui.set_selected_camera(selected);
            ui.set_status(
                if streaming {
                    "Streaming"
                } else if running {
                    "Waiting for a computer to connect"
                } else {
                    "Press Start, then connect from your computer"
                }
                .into(),
            );
        });
        self.refresh_clients();
        self.show_prompt();
    }

    fn camera(&self) -> Option<CameraInfo> {
        let settings = self.settings.lock().unwrap();
        settings.cameras.get(settings.camera).cloned()
    }

    fn broadcast_state(&self) {
        let mut state = self.camera_state.lock().unwrap().clone();
        if state.camera_id.is_empty()
            && let Some(camera) = self.camera()
        {
            state.camera_id = camera.id;
        }
        if let Some(sender) = self.sender.lock().unwrap().as_ref() {
            sender.send_camera_state(state);
        }
    }

    fn audio_inputs_snapshot(&self) -> AudioInputs {
        AudioInputs {
            inputs: self.audio_inputs.lock().unwrap().clone(),
            selected: self.selected_audio_input.lock().unwrap().clone(),
        }
    }

    fn broadcast_audio_inputs(&self) {
        let state = self.audio_inputs_snapshot();
        if let Some(sender) = self.sender.lock().unwrap().as_ref() {
            sender.send_audio_inputs(state);
        }
    }

    fn audio_input_selected(&self, input_id: String) {
        let valid = valid_audio_input_id(&self.audio_inputs.lock().unwrap(), &input_id);
        if !valid {
            tracing::warn!(%input_id, "requested microphone source is not available");
            self.broadcast_audio_inputs();
            return;
        }
        {
            let mut selected = self.selected_audio_input.lock().unwrap();
            if *selected == input_id {
                drop(selected);
                self.broadcast_audio_inputs();
                return;
            }
            *selected = input_id.clone();
        }
        log_to_logcat(
            tracing::Level::INFO,
            &format!("audio input selected: {input_id:?}"),
        );
        bridge::set_audio_input(&input_id);
        self.broadcast_audio_inputs();
    }

    fn refresh_clients(&self) {
        let items: Vec<ClientItem> = self
            .clients
            .list()
            .into_iter()
            .map(|(id, name)| ClientItem {
                id: id.into(),
                name: name.into(),
            })
            .collect();
        self.update(move |ui| ui.set_computers(ModelRc::new(VecModel::from(items))));
    }

    fn current_pairing_code(&self) -> Option<String> {
        let identity = self.identity.lock().unwrap();
        let identity = identity.as_ref()?;
        match identity.current_pairing_code(DEFAULT_PAIRING_CODE_ROTATION_SECS) {
            Ok(code) => Some(code),
            Err(err) => {
                tracing::warn!(%err, "cannot derive the pairing code");
                None
            }
        }
    }

    fn refresh_pairing_code(&self) {
        let Some(code) = self.current_pairing_code() else {
            return;
        };
        {
            let mut cached = self.pairing_code.lock().unwrap();
            if *cached == code {
                return;
            }
            *cached = code.clone();
        }
        self.update(move |ui| ui.set_pairing_code(code.into()));
    }

    fn restart_if_running(self: &Arc<Self>) {
        if self.sender.lock().unwrap().is_some() {
            let handle = self.runtime.handle().clone();
            let phone = self.clone();
            handle.spawn(async move {
                phone.restart_sender().await;
            });
        }
    }

    fn restart_sender_if_idle(self: &Arc<Self>) {
        if self.stream.lock().unwrap().is_some() {
            return;
        }
        self.restart_if_running();
    }

    fn max_connections_changed(self: &Arc<Self>, index: i32) {
        let max_connections = max_connections_for_index(index);
        let index = max_connections_index(max_connections);
        {
            let mut settings = self.settings.lock().unwrap();
            if settings.max_connections == max_connections {
                return;
            }
            settings.max_connections = max_connections;
        }
        self.update(move |ui| ui.set_max_connections_index(index));
        self.restart_if_running();
    }

    fn advertise_changed(self: &Arc<Self>, on: bool) {
        {
            let mut settings = self.settings.lock().unwrap();
            if settings.advertise == on {
                return;
            }
            settings.advertise = on;
        }
        self.update(move |ui| ui.set_advertise(on));
        self.restart_if_running();
    }

    fn show_prompt(&self) {
        let name = self.prompts.next();
        let code = self.pairing_code.lock().unwrap().clone();
        self.update(move |ui| {
            ui.set_prompt_code(code.into());
            match name {
                Some(name) => {
                    ui.set_prompt_name(name.into());
                    ui.set_prompt_visible(true);
                }
                None => ui.set_prompt_visible(false),
            }
        });
    }

    fn resolve_prompt(&self, accepted: bool) {
        self.prompts.resolve(accepted);
        self.show_prompt();
    }

    fn forget(&self, id: &str) {
        self.clients.forget(id);
        self.refresh_clients();
    }

    fn torch_changed(&self, on: bool) {
        self.camera_state.lock().unwrap().torch = on;
        bridge::set_torch(on);
        self.update(move |ui| ui.set_torch(on));
        self.broadcast_state();
    }

    async fn serve(self: &Arc<Self>) -> shuttercast_core::Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        self.serve_locked().await
    }

    async fn serve_locked(self: &Arc<Self>) -> shuttercast_core::Result<()> {
        let identity = self
            .identity
            .lock()
            .unwrap()
            .clone()
            .expect("the identity exists");
        let (cameras, max_connections, advertise) = {
            let settings = self.settings.lock().unwrap();
            (
                settings.cameras.clone(),
                settings.max_connections,
                settings.advertise,
            )
        };
        let config = SenderConfig {
            device_id: identity.fingerprint().map(hex).unwrap_or_default(),
            device_name: self.config.device_name.clone(),
            model: self.config.model.clone(),
            os: self.config.os.clone(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            bind: SocketAddr::new(IpAddr::from([0, 0, 0, 0]), DEFAULT_PORT),
            identity,
            approval: ApprovalPolicy::Auto,
            clients: self.clients.clone(),
            cameras,
            video: vec![VideoCapability {
                codec: VideoCodec::H264,
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
            }],
            audio: if effective_audio_capability(
                AUDIO_CAPABLE.load(Ordering::Relaxed),
                AUDIO_PERMISSION.load(Ordering::Relaxed),
            ) {
                vec![AudioCapability {
                    codec: AudioCodec::Opus,
                    sample_rate: 48_000,
                    channels: 1,
                }]
            } else {
                vec![]
            },
            advertise,
            // G39: never advertise 0.0.0.0 when Wi-Fi is off; USB still works.
            advertise_address: {
                let address = *self.advertise_address.lock().unwrap();
                (!address.is_unspecified()).then_some(address)
            },
            max_connections,
            pairing_code_rotation_secs: DEFAULT_PAIRING_CODE_ROTATION_SECS,
        };
        let mut sender = Sender::start(config).await?;
        let events = sender.take_events().expect("the sender has an event queue");
        *self.sender.lock().unwrap() = Some(sender);
        *self.last_error.lock().unwrap() = None;
        self.audio_capture_active.store(false, Ordering::Relaxed);
        self.audio_error.lock().unwrap().take();
        let audio_snapshot = self.audio_snapshot();
        self.update(move |ui| {
            ui.set_running(true);
            ui.set_status("Waiting for a computer to connect".into());
            ui.set_error_message("".into());
            apply_audio_ui(&ui, &audio_snapshot);
        });
        self.refresh_pairing_code();
        let phone = self.clone();
        self.runtime.spawn(async move {
            phone.events(events).await;
        });
        Ok(())
    }

    async fn restart_sender(self: &Arc<Self>) {
        let _lifecycle = self.lifecycle.lock().await;
        let previous = self.sender.lock().unwrap().take();
        if let Some(mut sender) = previous {
            sender.stop();
            // Let the old accept_loop release the control port before rebinding.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if let Err(err) = self.serve_locked().await {
            tracing::error!(%err, "the sender could not restart after a settings change");
            let message = format!("{err}");
            self.update(move |ui| {
                ui.set_running(false);
                ui.set_status(message.into());
            });
        }
    }

    async fn events(
        self: Arc<Self>,
        mut events: tokio::sync::mpsc::UnboundedReceiver<SenderEvent>,
    ) {
        while let Some(event) = events.recv().await {
            match event {
                SenderEvent::ClientConnected {
                    client_id,
                    client_name,
                } => {
                    self.clients.remember(&client_id, &client_name);
                    *self.client_name.lock().unwrap() = client_name.clone();
                    self.refresh_clients();
                    self.update(move |ui| {
                        ui.set_client_name(client_name.into());
                        ui.set_status("Connected".into());
                    });
                    self.broadcast_audio_inputs();
                }
                SenderEvent::ClientDisconnected => {
                    *self.stream.lock().unwrap() = None;
                    *self.audio_stream.lock().unwrap() = None;
                    self.audio_capture_active.store(false, Ordering::Relaxed);
                    self.audio_error.lock().unwrap().take();
                    let audio_snapshot = self.audio_snapshot();
                    self.update(move |ui| {
                        ui.set_streaming(false);
                        ui.set_torch(false);
                        ui.set_live_stats("".into());
                        ui.set_audio_stats("".into());
                        apply_audio_ui(&ui, &audio_snapshot);
                        ui.set_status("The computer disconnected".into());
                    });
                }
                SenderEvent::StreamStarted(video, audio) => {
                    let has_audio = audio.is_some();
                    let audio_bitrate = audio.as_ref().map(|a| a.bitrate_kbps).unwrap_or(0);
                    let audio_state = *self.audio_state.lock().unwrap();
                    let initial_audio = audio
                        .as_ref()
                        .map(|config| initial_audio_stats(config, audio_state.muted))
                        .unwrap_or_default();
                    log_to_logcat(
                        tracing::Level::INFO,
                        &format!(
                            "StreamStarted: {}x{}@{} {}kbps quality={} codec={:?} audio={}kbps",
                            video.width,
                            video.height,
                            video.fps,
                            video.bitrate_kbps,
                            video.quality.as_str(),
                            video.codec,
                            audio_bitrate
                        ),
                    );
                    let stats = summary(&video);
                    *self.stream.lock().unwrap() = Some(video);
                    *self.audio_stream.lock().unwrap() = audio;
                    self.sent_frames.store(0, Ordering::Relaxed);
                    self.sent_bytes.store(0, Ordering::Relaxed);
                    self.sent_audio_frames.store(0, Ordering::Relaxed);
                    self.sent_audio_bytes.store(0, Ordering::Relaxed);
                    let generation = self.stream_generation.fetch_add(1, Ordering::Relaxed) + 1;
                    let camera = self.camera().map(|camera| camera.id).unwrap_or_default();
                    self.audio_capture_active.store(false, Ordering::Relaxed);
                    self.audio_error.lock().unwrap().take();
                    *self.last_error.lock().unwrap() = None;
                    let audio_snapshot = self.audio_snapshot();
                    self.update(move |ui| {
                        ui.set_streaming(true);
                        ui.set_status("Streaming".into());
                        ui.set_error_message("".into());
                        ui.set_stats(stats.into());
                        ui.set_live_stats("Starting the camera…".into());
                        ui.set_audio_stats(initial_audio.into());
                        apply_audio_ui(&ui, &audio_snapshot);
                    });
                    let (width, height, fps, bitrate, quality) = self.stream_parameters();
                    bridge::start_camera(
                        width,
                        height,
                        fps,
                        bitrate,
                        &camera,
                        quality,
                        audio_bitrate,
                    );
                    if has_audio {
                        bridge::set_audio_mute(audio_state.muted);
                        bridge::set_audio_gain(audio_state.gain);
                        bridge::set_audio_input(&self.selected_audio_input.lock().unwrap().clone());
                        if let Some(sender) = self.sender.lock().unwrap().as_ref() {
                            sender.send_audio_state(audio_state);
                        }
                    }
                    self.broadcast_audio_inputs();
                    self.camera_state.lock().unwrap().camera_id = camera;
                    self.broadcast_state();
                    self.spawn_live_stats(generation);
                }
                SenderEvent::StreamStopped => {
                    *self.stream.lock().unwrap() = None;
                    *self.audio_stream.lock().unwrap() = None;
                    self.audio_capture_active.store(false, Ordering::Relaxed);
                    self.audio_error.lock().unwrap().take();
                    bridge::stop_camera();
                    let audio_snapshot = self.audio_snapshot();
                    self.update(move |ui| {
                        ui.set_streaming(false);
                        ui.set_torch(false);
                        ui.set_status("Waiting for a computer to connect".into());
                        ui.set_stats("".into());
                        ui.set_live_stats("".into());
                        ui.set_audio_stats("".into());
                        apply_audio_ui(&ui, &audio_snapshot);
                    });
                }
                SenderEvent::KeyframeRequested => bridge::request_keyframe(),
                SenderEvent::BitrateChanged(kbps) => bridge::set_bitrate(kbps),
                SenderEvent::SetCamera(camera_id) => {
                    let index = {
                        let mut settings = self.settings.lock().unwrap();
                        let found = settings
                            .cameras
                            .iter()
                            .position(|camera| camera.id == camera_id);
                        if let Some(index) = found {
                            settings.camera = index;
                        }
                        found
                    };
                    if let Some(index) = index {
                        self.camera_state.lock().unwrap().camera_id = camera_id;
                        self.update(move |ui| ui.set_selected_camera(index as i32));
                        self.restart_camera();
                        self.broadcast_state();
                    }
                }
                SenderEvent::SetTorch(on) => {
                    self.camera_state.lock().unwrap().torch = on;
                    bridge::set_torch(on);
                    self.update(move |ui| ui.set_torch(on));
                    self.broadcast_state();
                }
                SenderEvent::SetZoom(factor) => {
                    self.camera_state.lock().unwrap().zoom = factor;
                    bridge::set_zoom(factor);
                    self.broadcast_state();
                }
                SenderEvent::SetMirror(on) => {
                    self.camera_state.lock().unwrap().mirror = on;
                    bridge::set_mirror(on);
                    self.broadcast_state();
                }
                SenderEvent::SetRotation(quarter_turns) => {
                    self.camera_state.lock().unwrap().rotation = u16::from(quarter_turns) * 90;
                    bridge::set_rotation(u16::from(quarter_turns) * 90);
                    self.broadcast_state();
                }
                SenderEvent::SetAudioMute(muted) => {
                    self.audio_state.lock().unwrap().muted = muted;
                    bridge::set_audio_mute(muted);
                    self.update_audio_ui();
                }
                SenderEvent::SetAudioGain(gain) => {
                    if !valid_audio_gain(gain) {
                        tracing::warn!(gain, "ignoring an invalid audio gain");
                    } else {
                        self.audio_state.lock().unwrap().gain = gain;
                        bridge::set_audio_gain(gain);
                        // Re-send the phone's authoritative state so a local mute
                        // is not overwritten by core's cached audio_state.
                        let state = *self.audio_state.lock().unwrap();
                        if let Some(sender) = self.sender.lock().unwrap().as_ref() {
                            sender.send_audio_state(state);
                        }
                    }
                }
                SenderEvent::SetAudioInput(input_id) => {
                    self.audio_input_selected(input_id);
                }
            }
        }
    }

    fn spawn_live_stats(self: &Arc<Self>, generation: u64) {
        let phone = self.clone();
        self.runtime.spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.tick().await;
            let mut last_frames = 0u64;
            let mut last_bytes = 0u64;
            let mut last_audio_bytes = 0u64;
            loop {
                ticker.tick().await;
                if phone.stream_generation.load(Ordering::Relaxed) != generation
                    || phone.stream.lock().unwrap().is_none()
                {
                    break;
                }
                let frames = phone.sent_frames.load(Ordering::Relaxed);
                let bytes = phone.sent_bytes.load(Ordering::Relaxed);
                let text = format!(
                    "{} fps · {} kbps · {} frames sent",
                    frames.saturating_sub(last_frames),
                    bytes.saturating_sub(last_bytes) * 8 / 1000,
                    frames
                );
                last_frames = frames;
                last_bytes = bytes;
                let audio_active = phone.audio_stream.lock().unwrap().is_some();
                let audio_text = if audio_active {
                    let audio_frames = phone.sent_audio_frames.load(Ordering::Relaxed);
                    let audio_bytes = phone.sent_audio_bytes.load(Ordering::Relaxed);
                    let muted = phone.audio_state.lock().unwrap().muted;
                    let capture_active = phone.audio_capture_active.load(Ordering::Relaxed);
                    let has_error = phone.audio_error.lock().unwrap().is_some();
                    let audio_kbps = audio_bytes.saturating_sub(last_audio_bytes) * 8 / 1000;
                    last_audio_bytes = audio_bytes;
                    format_audio_stats(
                        true,
                        muted,
                        capture_active,
                        has_error,
                        audio_kbps,
                        audio_frames,
                    )
                } else {
                    String::new()
                };
                phone.update(move |ui| {
                    ui.set_live_stats(text.into());
                    ui.set_audio_stats(audio_text.into());
                });
            }
        });
    }

    fn stream_parameters(&self) -> (u32, u32, u32, u32, QualityProfile) {
        let stream = self.stream.lock().unwrap();
        match stream.as_ref() {
            Some(video) => (
                video.width,
                video.height,
                video.fps,
                video.bitrate_kbps,
                video.quality,
            ),
            None => (0, 0, 0, 0, QualityProfile::default()),
        }
    }

    fn restart_camera(&self) {
        if self.stream.lock().unwrap().is_some() {
            let (width, height, fps, bitrate, quality) = self.stream_parameters();
            let camera = self.camera().map(|camera| camera.id).unwrap_or_default();
            let audio_bitrate = self
                .audio_stream
                .lock()
                .unwrap()
                .as_ref()
                .map(|a| a.bitrate_kbps)
                .unwrap_or(0);
            let audio_state = *self.audio_state.lock().unwrap();
            if audio_bitrate > 0 {
                self.audio_capture_active.store(false, Ordering::Relaxed);
                self.audio_error.lock().unwrap().take();
                self.update_audio_ui();
            }
            bridge::stop_camera();
            bridge::start_camera(width, height, fps, bitrate, &camera, quality, audio_bitrate);
            if audio_bitrate > 0 {
                bridge::set_audio_mute(audio_state.muted);
                bridge::set_audio_gain(audio_state.gain);
                bridge::set_audio_input(&self.selected_audio_input.lock().unwrap().clone());
            }
        }
    }

    fn audio_mute_changed(&self, muted: bool) {
        let state = {
            let mut current = self.audio_state.lock().unwrap();
            if current.muted == muted {
                return;
            }
            current.muted = muted;
            *current
        };
        bridge::set_audio_mute(muted);
        if let Some(sender) = self.sender.lock().unwrap().as_ref() {
            sender.send_audio_state(state);
        }
        self.update_audio_ui();
    }

    /// G43: receive the selected index directly from the dropdown callback and
    /// dispatch the camera restart onto the Tokio runtime instead of calling
    /// `Commands` synchronously on the UI thread.
    fn camera_changed(self: &Arc<Self>, index: i32) {
        let selected = index.max(0) as usize;
        let handle = self.runtime.handle().clone();
        let phone = Arc::clone(self);
        handle.spawn(async move {
            let camera_id = {
                let mut settings = phone.settings.lock().unwrap();
                if settings.camera == selected || selected >= settings.cameras.len() {
                    return;
                }
                settings.camera = selected;
                settings.cameras[selected].id.clone()
            };
            phone.camera_state.lock().unwrap().camera_id = camera_id;
            phone.update(move |ui| {
                ui.set_selected_camera(selected as i32);
            });
            phone.restart_camera();
            phone.broadcast_state();
        });
    }

    fn shutdown(&self) {
        let sender = self.sender.lock().unwrap().take();
        if let Some(mut sender) = sender {
            sender.stop();
        }
        *self.stream.lock().unwrap() = None;
        *self.audio_stream.lock().unwrap() = None;
        self.audio_capture_active.store(false, Ordering::Relaxed);
        self.audio_error.lock().unwrap().take();
        *self.last_error.lock().unwrap() = None;
        self.prompts.clear();
        let handle = self.runtime.handle().clone();
        handle.spawn(async move {
            bridge::stop_camera();
        });
        let audio_snapshot = self.audio_snapshot();
        self.update(move |ui| {
            ui.set_running(false);
            ui.set_streaming(false);
            ui.set_torch(false);
            ui.set_stats("".into());
            ui.set_live_stats("".into());
            ui.set_audio_stats("".into());
            ui.set_error_message("".into());
            apply_audio_ui(&ui, &audio_snapshot);
            ui.set_status("Stopped".into());
        });
        self.show_prompt();
    }
}

fn hex(bytes: [u8; 32]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("shuttercast-phone-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn computers_are_remembered_with_their_names() {
        let dir = temp_dir("clients");
        let path = dir.join("clients.txt");
        let clients = FileClients::load(path.clone());
        let first = "0123456789abcdef0123456789abcdef";
        let second = "fedcba9876543210fedcba9876543210";
        assert!(!clients.is_approved(first));
        clients.approve(first);
        assert!(clients.is_approved(first));
        clients.remember(first, "Workstation");
        clients.remember(second, "Laptop\tname");
        assert_eq!(
            clients.list(),
            vec![
                (second.to_string(), "Laptopname".to_string()),
                (first.to_string(), "Workstation".to_string()),
            ]
        );
        let reloaded = FileClients::load(path);
        assert_eq!(reloaded.list(), clients.list());
        reloaded.forget(first);
        assert!(!reloaded.is_approved(first));
        assert!(FileClients::load(dir.join("clients.txt")).is_approved(second));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_lists_without_names_still_load() {
        let dir = temp_dir("old");
        let path = dir.join("clients.txt");
        let id = "0123456789abcdef0123456789abcdef";
        fs::write(&path, format!("{id}\n\nnot an id\n")).unwrap();
        let clients = FileClients::load(path);
        assert!(clients.is_approved(id));
        assert_eq!(clients.list(), vec![(id.to_string(), id.to_string())]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strange_ids_are_never_stored() {
        let dir = temp_dir("strange");
        let clients = FileClients::load(dir.join("clients.txt"));
        let forged = "0123456789abcdef0123456789abcdef\tOther";
        clients.approve(forged);
        assert!(!clients.is_approved(forged));
        assert!(clients.list().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_are_bounded_and_cleaned() {
        assert_eq!(clean_name("  Desk\ttop\n"), "Desktop");
        assert_eq!(clean_name(""), "Computer");
        assert_eq!(clean_name(&"x".repeat(200)).chars().count(), NAME_LIMIT);
    }

    #[test]
    fn prompts_are_answered_in_order() {
        let prompts = Prompts::default();
        let (_, first) = prompts.ask("Laptop");
        let (_, second) = prompts.ask("Desktop");
        assert_eq!(prompts.next().as_deref(), Some("Laptop"));
        assert!(prompts.resolve(true));
        assert_eq!(prompts.next().as_deref(), Some("Desktop"));
        assert!(prompts.resolve(false));
        assert!(!prompts.resolve(true));
        assert_eq!(prompts.next(), None);
        assert!(decide(first, DECISION_TIMEOUT));
        assert!(!decide(second, DECISION_TIMEOUT));
    }

    #[test]
    fn an_unanswered_prompt_is_denied() {
        let prompts = Prompts::default();
        let (id, decision) = prompts.ask("Laptop");
        assert!(!decide(decision, Duration::from_millis(20)));
        prompts.drop_expired(id);
        assert_eq!(prompts.next(), None);
        let (_, decision) = prompts.ask("Laptop");
        prompts.clear();
        assert!(!decide(decision, DECISION_TIMEOUT));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_task_can_wait_for_the_answer() {
        let prompts = Arc::new(Prompts::default());
        let (_, decision) = prompts.ask("Laptop");
        let waiting = tokio::spawn(async move {
            tokio::task::block_in_place(|| decide(decision, DECISION_TIMEOUT))
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(prompts.resolve(true));
        assert!(waiting.await.unwrap());

        let (_, decision) = prompts.ask("Desktop");
        let waiting = tokio::spawn(async move {
            tokio::task::block_in_place(|| decide(decision, DECISION_TIMEOUT))
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        prompts.clear();
        assert!(!waiting.await.unwrap());
    }

    #[test]
    fn audio_capability_requires_hardware_and_permission() {
        assert!(!effective_audio_capability(false, false));
        assert!(!effective_audio_capability(false, true));
        assert!(!effective_audio_capability(true, false));
        assert!(effective_audio_capability(true, true));
    }

    #[test]
    fn audio_status_reflects_permission_activity_mute_and_errors() {
        assert_eq!(
            audio_ui_status(false, true, false, false, false, false, false),
            ("Microphone unavailable on this phone", AUDIO_TONE_WARN)
        );
        assert_eq!(
            audio_ui_status(true, false, true, true, false, true, false),
            ("Microphone permission not granted", AUDIO_TONE_WARN)
        );
        assert_eq!(
            audio_ui_status(true, true, false, false, false, false, false),
            ("Microphone ready", AUDIO_TONE_OK)
        );
        assert_eq!(
            audio_ui_status(true, true, true, false, false, false, false),
            ("Microphone off (audio not requested)", AUDIO_TONE_OFF)
        );
        assert_eq!(
            audio_ui_status(true, true, true, true, false, false, false),
            ("Microphone starting…", AUDIO_TONE_WARN)
        );
        assert_eq!(
            audio_ui_status(true, true, true, true, false, true, false),
            ("Microphone active", AUDIO_TONE_OK)
        );
        assert_eq!(
            audio_ui_status(true, true, true, true, true, true, false),
            ("Microphone muted", AUDIO_TONE_WARN)
        );
        assert_eq!(
            audio_ui_status(true, true, true, true, false, true, true),
            ("Microphone unavailable", AUDIO_TONE_ERROR)
        );
    }

    #[test]
    fn audio_stats_distinguish_live_muted_stopped_and_error() {
        assert_eq!(format_audio_stats(false, false, true, false, 32, 10), "");
        assert_eq!(
            format_audio_stats(true, false, true, false, 32, 50),
            "Audio Opus 32 kbps · 50 frames sent"
        );
        assert_eq!(
            format_audio_stats(true, true, true, false, 32, 50),
            "Microphone muted · 50 Opus frames sent"
        );
        assert_eq!(
            format_audio_stats(true, false, false, false, 0, 50),
            "Microphone not running · 50 Opus frames sent"
        );
        assert_eq!(
            format_audio_stats(true, false, true, true, 0, 50),
            "Microphone error · 50 Opus frames sent"
        );
    }

    #[test]
    fn initial_audio_stats_show_configured_format_and_mute() {
        let audio = AudioConfig {
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 1,
            bitrate_kbps: 32,
        };
        assert_eq!(
            initial_audio_stats(&audio, false),
            "Audio Opus · 48 kHz mono · 32 kbps · starting…"
        );
        assert_eq!(
            initial_audio_stats(&audio, true),
            "Audio Opus · 48 kHz mono · 32 kbps · muted"
        );
    }

    #[test]
    fn audio_input_ids_allow_auto_and_known_sources_only() {
        let inputs = vec![
            AudioInputInfo {
                id: "11".into(),
                name: "Phone microphone".into(),
                kind: "builtin_mic".into(),
            },
            AudioInputInfo {
                id: "12".into(),
                name: "USB audio".into(),
                kind: "usb".into(),
            },
        ];
        assert!(valid_audio_input_id(&inputs, ""));
        assert!(valid_audio_input_id(&inputs, "11"));
        assert!(valid_audio_input_id(&inputs, "12"));
        assert!(!valid_audio_input_id(&inputs, "99"));
    }

    #[test]
    fn audio_gain_must_be_finite_and_non_negative() {
        assert!(valid_audio_gain(0.0));
        assert!(valid_audio_gain(1.0));
        assert!(valid_audio_gain(2.5));
        assert!(!valid_audio_gain(-0.1));
        assert!(!valid_audio_gain(f32::NAN));
        assert!(!valid_audio_gain(f32::INFINITY));
        assert!(!valid_audio_gain(f32::NEG_INFINITY));
    }
}
