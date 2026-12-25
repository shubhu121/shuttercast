use std::collections::VecDeque;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender as Reply};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use shuttercast_core::DEFAULT_PORT;
use shuttercast_core::clock::monotonic_us;
use shuttercast_core::control::{CameraState, PairRequest};
use shuttercast_core::sender::{ApprovalPolicy, ClientApproval, Sender, SenderConfig, SenderEvent};
use shuttercast_core::session::{
    CameraInfo, QualityProfile, VideoCapability, VideoCodec, VideoConfig,
};
use shuttercast_core::tls::Identity;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::bridge;
use crate::log_to_logcat;
use crate::{AppWindow, ClientItem};

const DECISION_TIMEOUT: Duration = Duration::from_secs(120);
const NAME_LIMIT: usize = 64;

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

struct Pending {
    id: u64,
    client_name: String,
    reply: Reply<bool>,
}

#[derive(Default)]
struct Prompts {
    next_id: AtomicU64,
    queue: Mutex<VecDeque<Pending>>,
}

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
    camera_state: Mutex<CameraState>,
    identity: Mutex<Option<Identity>>,
    clients: Arc<FileClients>,
    prompts: Prompts,
    client_name: Mutex<String>,
    sent_frames: AtomicU64,
    sent_bytes: AtomicU64,
    stream_generation: AtomicU64,
}

static PHONE: OnceLock<Arc<Phone>> = OnceLock::new();
/// Camera info can arrive from `MainActivity.onCreate` before `Native.start`
/// initialises `PHONE` (G08). Keep the first snapshot until `phone()` runs.
static INITIAL_CAMERAS: Mutex<Vec<CameraInfo>> = Mutex::new(Vec::new());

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
            Arc::new(Phone {
                identity: Mutex::new(Some(identity_at(&config.files_dir))),
                clients: Arc::new(FileClients::load(config.files_dir.join("clients.txt"))),
                advertise_address: Mutex::new(config.address),
                config,
                runtime,
                sender: Mutex::new(None),
                lifecycle: tokio::sync::Mutex::new(()),
                ui: Mutex::new(None),
                settings: Mutex::new(Settings {
                    cameras: initial_cameras,
                    camera: 0,
                }),
                stream: Mutex::new(None),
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
                stream_generation: AtomicU64::new(0),
            })
        })
        .clone()
}

pub fn start(config: StartConfig) {
    let phone = phone(config);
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

/// Bridge errors from Kotlin (G10). Core v2 `Sender` has no public
/// `report_error`; surface to the phone UI and logcat (adb-visible).
pub fn report_error(code: &str, message: &str) {
    tracing::error!(code, %message, "the Android camera service reported an error");
    log_to_logcat(
        tracing::Level::ERROR,
        &format!("report_error: {code}: {message}"),
    );
    if let Some(phone) = PHONE.get() {
        let status = format!("{message} ({code})");
        phone.update(move |ui| ui.set_status(status.into()));
    }
}

pub fn report_permission_result(granted: bool) {
    if granted {
        if let Some(phone) = PHONE.get() {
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
    if let Some(phone) = PHONE.get() {
        *phone.ui.lock().unwrap() = Some(ui.as_weak());
        let address = phone.advertise_address.lock().unwrap().to_string();
        let running = phone.sender.lock().unwrap().is_some();
        let stream = phone.stream.lock().unwrap().clone();
        let streaming = stream.is_some();
        let stats = stream.as_ref().map(summary).unwrap_or_default();
        let client_name = phone.client_name.lock().unwrap().clone();
        let (names, selected) = {
            let settings = phone.settings.lock().unwrap();
            (
                settings
                    .cameras
                    .iter()
                    .map(|camera| SharedString::from(camera.label.as_str()))
                    .collect::<Vec<_>>(),
                settings.camera as i32,
            )
        };
        phone.update(move |ui| {
            ui.set_address(address.into());
            ui.set_port(i32::from(DEFAULT_PORT));
            ui.set_running(running);
            ui.set_streaming(streaming);
            ui.set_client_name(client_name.into());
            ui.set_stats(stats.into());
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
        phone.refresh_clients();
        phone.show_prompt();
        let phone = phone.clone();
        ui.on_toggle_requested(move || {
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
        });
        let phone = PHONE.get().expect("the phone is initialised").clone();
        ui.on_settings_changed(move || phone.settings_changed());
        let phone = PHONE.get().expect("the phone is initialised").clone();
        ui.on_torch_changed(move |on| phone.torch_changed(on));
        let phone = PHONE.get().expect("the phone is initialised").clone();
        ui.on_forget_requested(move |id| phone.forget(id.as_str()));
        let phone = PHONE.get().expect("the phone is initialised").clone();
        ui.on_prompt_accepted(move || phone.resolve_prompt(true));
        let phone = PHONE.get().expect("the phone is initialised").clone();
        ui.on_prompt_rejected(move || phone.resolve_prompt(false));
    }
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

    fn show_prompt(&self) {
        let name = self.prompts.next();
        let code = self
            .sender
            .lock()
            .unwrap()
            .as_ref()
            .map(|sender| sender.pairing_code())
            .unwrap_or_default();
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
        let phone = self.clone();
        let ask = move |request: &PairRequest| {
            let (id, decision) = phone.prompts.ask(&request.client_name);
            phone.show_prompt();
            let accepted = tokio::task::block_in_place(|| decide(decision, DECISION_TIMEOUT));
            phone.prompts.drop_expired(id);
            phone.show_prompt();
            accepted
        };
        let config = SenderConfig {
            device_id: identity.fingerprint().map(hex).unwrap_or_default(),
            device_name: self.config.device_name.clone(),
            model: self.config.model.clone(),
            os: self.config.os.clone(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            bind: SocketAddr::new(IpAddr::from([0, 0, 0, 0]), DEFAULT_PORT),
            identity,
            approval: ApprovalPolicy::Ask(Arc::new(ask)),
            clients: self.clients.clone(),
            cameras: self.settings.lock().unwrap().cameras.clone(),
            video: vec![VideoCapability {
                codec: VideoCodec::H264,
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
            }],
            audio: vec![],
            advertise: true,
            // G39: never advertise 0.0.0.0 when Wi-Fi is off; USB still works.
            advertise_address: {
                let address = *self.advertise_address.lock().unwrap();
                (!address.is_unspecified()).then_some(address)
            },
        };
        let mut sender = Sender::start(config).await?;
        let events = sender.take_events().expect("the sender has an event queue");
        *self.sender.lock().unwrap() = Some(sender);
        self.update(|ui| {
            ui.set_running(true);
            ui.set_status("Waiting for a computer to connect".into());
        });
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
                }
                SenderEvent::ClientDisconnected => {
                    self.update(|ui| {
                        ui.set_streaming(false);
                        ui.set_torch(false);
                        ui.set_live_stats("".into());
                        ui.set_status("The computer disconnected".into());
                    });
                }
                SenderEvent::StreamStarted(video, _) => {
                    log_to_logcat(
                        tracing::Level::INFO,
                        &format!(
                            "StreamStarted: {}x{}@{} {}kbps quality={} codec={:?}",
                            video.width,
                            video.height,
                            video.fps,
                            video.bitrate_kbps,
                            video.quality.as_str(),
                            video.codec
                        ),
                    );
                    let stats = summary(&video);
                    *self.stream.lock().unwrap() = Some(video);
                    self.sent_frames.store(0, Ordering::Relaxed);
                    self.sent_bytes.store(0, Ordering::Relaxed);
                    let generation = self.stream_generation.fetch_add(1, Ordering::Relaxed) + 1;
                    let camera = self.camera().map(|camera| camera.id).unwrap_or_default();
                    self.update(move |ui| {
                        ui.set_streaming(true);
                        ui.set_status("Streaming".into());
                        ui.set_stats(stats.into());
                        ui.set_live_stats("Starting the camera…".into());
                    });
                    let (width, height, fps, bitrate, quality) = self.stream_parameters();
                    bridge::start_camera(width, height, fps, bitrate, &camera, quality);
                    self.camera_state.lock().unwrap().camera_id = camera;
                    self.broadcast_state();
                    self.spawn_live_stats(generation);
                }
                SenderEvent::StreamStopped => {
                    *self.stream.lock().unwrap() = None;
                    bridge::stop_camera();
                    self.update(|ui| {
                        ui.set_streaming(false);
                        ui.set_torch(false);
                        ui.set_status("Waiting for a computer to connect".into());
                        ui.set_stats("".into());
                        ui.set_live_stats("".into());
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
                phone.update(move |ui| ui.set_live_stats(text.into()));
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
            bridge::stop_camera();
            bridge::start_camera(width, height, fps, bitrate, &camera, quality);
        }
    }

    /// G43: drop `ui.lock()` before `Weak::upgrade`, read the selection without
    /// holding locks across JNI, and dispatch the camera restart onto the Tokio
    /// runtime instead of calling `Commands` synchronously on the UI thread.
    fn settings_changed(self: &Arc<Self>) {
        let weak = { self.ui.lock().unwrap().clone() };
        let Some(ui) = weak.and_then(|weak| weak.upgrade()) else {
            return;
        };
        let selected = ui.get_selected_camera().max(0) as usize;
        drop(ui);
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
        self.prompts.clear();
        let handle = self.runtime.handle().clone();
        handle.spawn(async move {
            bridge::stop_camera();
        });
        self.update(|ui| {
            ui.set_running(false);
            ui.set_streaming(false);
            ui.set_torch(false);
            ui.set_stats("".into());
            ui.set_live_stats("".into());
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
}
