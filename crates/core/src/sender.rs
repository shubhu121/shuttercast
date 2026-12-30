use std::collections::{HashSet, VecDeque};
use std::io::{self, IoSlice};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU8, AtomicU16, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use rustls::ServerConfig;
use tokio::io::{AsyncWrite, AsyncWriteExt, WriteHalf};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot, watch};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::MEDIA_PORT_USB;
use crate::PROTOCOL_VERSION;
use crate::clock::monotonic_us;
use crate::control::{
    self, AudioInputs, AudioState, CameraState, ErrorMessage, Feedback, Hello, Message,
    PairRequest, PairResult, Ping, Pong, RECORD_MEDIA, RecordReader, SenderStats, SetAudioGain,
    SetAudioInput, SetAudioMute, SetCamera, SetMirror, SetRotation, SetTorch, SetZoom, StartStream,
    StreamReady, StreamStopped,
};
use crate::crypto::{self, DOMAIN_ECHO, DOMAIN_MEDIA, DOMAIN_PROBE, MediaKey};
use crate::discovery::Advertiser;
use crate::error::{Error, Result};
use crate::packet::{
    FLAG_CONFIG, FLAG_DISCONT, FLAG_ECHO, FLAG_KEY, FLAG_MIRROR, FRAME_ID_MASK, Fragmenter,
    HEADER_LEN, Header, Kind, MAX_MEDIA_SEQ, MAX_UDP_PAYLOAD, MAX_USB_PAYLOAD, PROBE_SEQ_BIT,
    Packet, with_rotation,
};
use crate::rate::RateController;
use crate::session::{
    AudioCapability, AudioConfig, CameraInfo, Transport, VideoCapability, VideoConfig,
};
use crate::tls::{self, Identity};

const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_QUEUED_FRAMES: usize = 8;
/// Bounded audio queue (8 x 20 ms Opus = 160 ms) independent of video.
const MAX_QUEUED_AUDIO_FRAMES: usize = 8;
const MIN_BITRATE_KBPS: u32 = 300;
const MAX_BITRATE_KBPS: u32 = 100_000;
/// Max v2 wire packet: `13 + 1200 + 16 = 1229` bytes, prefixed by `u16_be` on USB bulk.
const MAX_USB_FRAME_LEN: usize = HEADER_LEN + MAX_USB_PAYLOAD + crypto::TAG_LEN;
/// Sealed USB fragments gathered into a single `write_vectored` call. A 720p
/// forced IDR is ~70-90 fragments, so one frame becomes 1-2 writes instead of
/// 90 syscalls over `adb forward`.
const USB_WRITE_BATCH: usize = 96;

/// Test-only ceiling override, keyed by USB media port: `(port as u64) << 32 | ceiling`.
/// Production always uses `MAX_MEDIA_SEQ`.
#[doc(hidden)]
pub static TEST_USB_SEQ_CEILING: AtomicU64 = AtomicU64::new(0);

/// Test-only clock-epoch shift (µs) applied to the phone's `monotonic_us`
/// readings (probe echoes, Ping/Pong, and `capture_us`), simulating a sender
/// process whose monotonic epoch differs from the receiver's. Production
/// always leaves this at 0.
#[doc(hidden)]
pub static TEST_CLOCK_EPOCH_OFFSET_US: AtomicI64 = AtomicI64::new(0);

fn phone_clock_us() -> u64 {
    monotonic_us().wrapping_add_signed(TEST_CLOCK_EPOCH_OFFSET_US.load(Ordering::Relaxed))
}

pub trait ClientApproval: Send + Sync {
    fn is_approved(&self, client_id: &str) -> bool;
    fn approve(&self, client_id: &str);
}

#[derive(Clone, Default)]
pub struct MemoryClientApproval(Arc<Mutex<HashSet<String>>>);

impl ClientApproval for MemoryClientApproval {
    fn is_approved(&self, client_id: &str) -> bool {
        self.0.lock().unwrap().contains(client_id)
    }

    fn approve(&self, client_id: &str) {
        self.0.lock().unwrap().insert(client_id.to_string());
    }
}

#[derive(Clone)]
pub enum ApprovalPolicy {
    Auto,
    Ask(Arc<dyn Fn(&PairRequest) -> bool + Send + Sync>),
}

pub struct SenderConfig {
    pub device_id: String,
    pub device_name: String,
    pub model: String,
    pub os: String,
    pub app_version: String,
    pub bind: SocketAddr,
    pub identity: Identity,
    pub approval: ApprovalPolicy,
    pub clients: Arc<dyn ClientApproval>,
    pub cameras: Vec<CameraInfo>,
    pub video: Vec<VideoCapability>,
    pub audio: Vec<AudioCapability>,
    pub advertise: bool,
    pub advertise_address: Option<IpAddr>,
    /// Maximum simultaneous control connections accepted.
    pub max_connections: usize,
    /// Rotating pairing-code interval in seconds; 0 keeps the legacy static
    /// fingerprint-derived code and does not require `PairRequest.code`.
    pub pairing_code_rotation_secs: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SenderEvent {
    ClientConnected {
        client_id: String,
        client_name: String,
    },
    ClientDisconnected,
    StreamStarted(VideoConfig, Option<AudioConfig>),
    StreamStopped,
    KeyframeRequested,
    BitrateChanged(u32),
    SetCamera(String),
    SetTorch(bool),
    SetZoom(f32),
    SetMirror(bool),
    SetRotation(u8),
    SetAudioMute(bool),
    SetAudioGain(f32),
    SetAudioInput(String),
}

struct MediaFrame {
    kind: Kind,
    /// 15-bit serial frame identifier.
    id: u16,
    /// 90 kHz 16-bit timestamp.
    ts16: u16,
    flags: u8,
    data: Vec<u8>,
}

struct MediaQueues {
    video: VecDeque<MediaFrame>,
    audio: VecDeque<MediaFrame>,
}

struct MediaChannel {
    session_id: u32,
    audio_enabled: bool,
    queues: Mutex<MediaQueues>,
    notify: Notify,
}

impl MediaChannel {
    fn new(session_id: u32, audio_enabled: bool) -> Self {
        Self {
            session_id,
            audio_enabled,
            queues: Mutex::new(MediaQueues {
                video: VecDeque::with_capacity(MAX_QUEUED_FRAMES),
                audio: VecDeque::with_capacity(MAX_QUEUED_AUDIO_FRAMES),
            }),
            notify: Notify::new(),
        }
    }

    fn push_video(&self, frame: MediaFrame) -> bool {
        let mut queues = self.queues.lock().unwrap();
        let dropped = queues.video.len() >= MAX_QUEUED_FRAMES;
        if dropped {
            queues.video.pop_front();
        }
        queues.video.push_back(frame);
        drop(queues);
        self.notify.notify_one();
        dropped
    }

    fn push_audio(&self, frame: MediaFrame) -> bool {
        let mut queues = self.queues.lock().unwrap();
        let dropped = queues.audio.len() >= MAX_QUEUED_AUDIO_FRAMES;
        if dropped {
            queues.audio.pop_front();
        }
        queues.audio.push_back(frame);
        drop(queues);
        self.notify.notify_one();
        dropped
    }

    async fn next(&self) -> MediaFrame {
        loop {
            let notified = self.notify.notified();
            if let Some(frame) = {
                let mut queues = self.queues.lock().unwrap();
                queues
                    .audio
                    .pop_front()
                    .or_else(|| queues.video.pop_front())
            } {
                return frame;
            }
            notified.await;
        }
    }
}

#[derive(Default)]
struct Counters {
    frames: AtomicU64,
    bytes: AtomicU64,
}

struct Shared {
    config: SenderConfig,
    tls_config: Arc<ServerConfig>,
    fingerprint: [u8; 32],
    events: mpsc::UnboundedSender<SenderEvent>,
    media: Mutex<Option<Arc<MediaChannel>>>,
    codec_config: Mutex<Option<Vec<u8>>>,
    frame_counter: AtomicU16,
    audio_frame_counter: AtomicU16,
    audio_state: Mutex<AudioState>,
    drop_counter: AtomicU64,
    pending_discont: AtomicBool,
    capture_us: AtomicU64,
    media_port: AtomicU16,
    owner: watch::Sender<u64>,
    generation: AtomicU64,
    connections: AtomicUsize,
    outbound: Mutex<Option<(u64, mpsc::UnboundedSender<Message>)>>,
}

impl Shared {
    fn emit(&self, event: SenderEvent) {
        let _ = self.events.send(event);
    }

    fn record_drop(&self) {
        self.drop_counter.fetch_add(1, Ordering::Relaxed);
        self.pending_discont.store(true, Ordering::Relaxed);
    }

    fn record_audio_drop(&self) {
        self.drop_counter.fetch_add(1, Ordering::Relaxed);
    }

    fn record_frame_failure(&self, kind: Kind) {
        if kind == Kind::Audio {
            self.record_audio_drop();
        } else {
            self.record_drop();
            self.emit(SenderEvent::KeyframeRequested);
        }
    }

    fn update_audio_state(&self, update: impl FnOnce(&mut AudioState)) -> AudioState {
        let mut state = self.audio_state.lock().unwrap();
        update(&mut state);
        *state
    }

    fn send_to_receiver(&self, message: Message) -> bool {
        let Some((_, outbound)) = self.outbound.lock().unwrap().clone() else {
            return false;
        };
        outbound.send(message).is_ok()
    }

    fn hello(&self) -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            device_id: self.config.device_id.clone(),
            device_name: self.config.device_name.clone(),
            model: self.config.model.clone(),
            os: self.config.os.clone(),
            app: self.config.app_version.clone(),
            cameras: self.config.cameras.clone(),
            video: self.config.video.clone(),
            audio: self.config.audio.clone(),
        }
    }

    fn end_session(&self) {
        let previous = self.media.lock().unwrap().take();
        if previous.is_some() {
            self.media_port.store(0, Ordering::Relaxed);
            self.emit(SenderEvent::StreamStopped);
        }
    }

    fn end_session_for(&self, session_id: u32) {
        let mut media = self.media.lock().unwrap();
        if media
            .as_ref()
            .is_some_and(|channel| channel.session_id == session_id)
        {
            *media = None;
            self.media_port.store(0, Ordering::Relaxed);
            drop(media);
            self.emit(SenderEvent::StreamStopped);
        }
    }
}

/// Ensures every media-loop exit (including errors and panics) ends the session.
struct EndSessionOnDrop(Arc<Shared>, u32);

impl Drop for EndSessionOnDrop {
    fn drop(&mut self) {
        self.0.end_session_for(self.1);
    }
}

/// Both TLS-exporter keys are retained: `s2r` seals media/echoes-free media,
/// `r2s` seals probes and echoes. `epoch` increments on every `StartStream`.
struct MediaKeys {
    s2r: Arc<MediaKey>,
    r2s: Arc<MediaKey>,
    epoch: AtomicU8,
}

type Writer = Arc<AsyncMutex<WriteHalf<TlsStream<TcpStream>>>>;

struct Session {
    session_id: u32,
    cancel: Option<oneshot::Sender<()>>,
    rate: RateController,
}

impl Session {
    fn stop(self, shared: &Shared) {
        shared.end_session_for(self.session_id);
        drop(self);
    }

    fn on_feedback(&mut self, feedback: &Feedback, shared: &Shared) {
        if let Some(target) = self.rate.on_feedback(feedback) {
            shared.emit(SenderEvent::BitrateChanged(target));
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }
}

struct ConnectionGuard {
    shared: Arc<Shared>,
    generation: u64,
    session: Option<u32>,
    connected: bool,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let Some(session_id) = self.session {
            self.shared.end_session_for(session_id);
        }
        let mut outbound = self.shared.outbound.lock().unwrap();
        if outbound
            .as_ref()
            .is_some_and(|(generation, _)| *generation == self.generation)
        {
            *outbound = None;
        }
        drop(outbound);
        if self.connected {
            self.shared.emit(SenderEvent::ClientDisconnected);
        }
    }
}

struct ConnectionSlot(Arc<Shared>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct Sender {
    shared: Arc<Shared>,
    events: Option<mpsc::UnboundedReceiver<SenderEvent>>,
    local_addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Sender {
    pub async fn start(config: SenderConfig) -> Result<Self> {
        let listener = TcpListener::bind(config.bind).await?;
        let local_addr = listener.local_addr()?;
        let tls_config = tls::server_config(&config.identity)?;
        let fingerprint = config.identity.fingerprint()?;
        let advertiser = match (config.advertise, config.advertise_address) {
            (true, Some(address)) => {
                let codecs: Vec<String> = config
                    .video
                    .iter()
                    .map(|capability| capability.codec.as_str().to_string())
                    .collect();
                Some(Advertiser::start(
                    &config.device_id,
                    &config.device_name,
                    &codecs,
                    address,
                    local_addr.port(),
                )?)
            }
            (true, None) => {
                tracing::warn!("mDNS advertisement needs an address, discovery is disabled");
                None
            }
            (false, _) => None,
        };
        let (events, events_rx) = mpsc::unbounded_channel();
        let (owner, _) = watch::channel(0u64);
        let shared = Arc::new(Shared {
            config,
            tls_config,
            fingerprint,
            events,
            media: Mutex::new(None),
            codec_config: Mutex::new(None),
            frame_counter: AtomicU16::new(0),
            audio_frame_counter: AtomicU16::new(0),
            audio_state: Mutex::new(AudioState {
                muted: false,
                gain: 1.0,
            }),
            drop_counter: AtomicU64::new(0),
            pending_discont: AtomicBool::new(false),
            capture_us: AtomicU64::new(0),
            media_port: AtomicU16::new(0),
            owner,
            generation: AtomicU64::new(0),
            connections: AtomicUsize::new(0),
            outbound: Mutex::new(None),
        });
        let (shutdown, shutdown_rx) = oneshot::channel();
        tokio::spawn(accept_loop(
            shared.clone(),
            listener,
            advertiser,
            shutdown_rx,
        ));
        Ok(Self {
            shared,
            events: Some(events_rx),
            local_addr,
            shutdown: Some(shutdown),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.shared.fingerprint
    }

    pub fn pairing_code(&self) -> String {
        if self.shared.config.pairing_code_rotation_secs == 0 {
            crypto::pairing_code(&self.shared.fingerprint)
        } else {
            self.shared
                .config
                .identity
                .current_pairing_code(self.shared.config.pairing_code_rotation_secs)
                .unwrap_or_default()
        }
    }

    /// Media listening port of the active UDP / USB bulk stream (`0` when idle).
    #[doc(hidden)]
    pub fn media_port(&self) -> u16 {
        self.shared.media_port.load(Ordering::Relaxed)
    }

    pub fn take_events(&mut self) -> Option<mpsc::UnboundedReceiver<SenderEvent>> {
        self.events.take()
    }

    pub fn is_streaming(&self) -> bool {
        self.shared.media.lock().unwrap().is_some()
    }

    pub fn set_codec_config(&self, config: Vec<u8>) {
        *self.shared.codec_config.lock().unwrap() = Some(config);
    }

    /// Push the authoritative camera/torch/mirror/zoom state to the connected
    /// receiver so both UIs stay in sync after local or remote changes.
    pub fn send_camera_state(&self, state: CameraState) -> bool {
        self.shared.send_to_receiver(Message::CameraState(state))
    }

    /// Push the current mute/gain state to the connected receiver.
    pub fn send_audio_state(&self, state: AudioState) -> bool {
        self.shared.send_to_receiver(Message::AudioState(state))
    }

    /// Push the available microphone sources and current selection to the
    /// connected receiver.
    pub fn send_audio_inputs(&self, state: AudioInputs) -> bool {
        self.shared.send_to_receiver(Message::AudioInputs(state))
    }

    pub fn push_video(
        &self,
        data: &[u8],
        timestamp_us: u64,
        keyframe: bool,
        rotation: u16,
        mirror: bool,
    ) -> Result<()> {
        let channel = self
            .shared
            .media
            .lock()
            .unwrap()
            .clone()
            .ok_or(Error::NotStreaming)?;
        let id = self.shared.frame_counter.fetch_add(1, Ordering::Relaxed) & FRAME_ID_MASK;
        let ts16 = (timestamp_us.saturating_mul(90) / 1000) as u16;
        let mut flags = with_rotation(0, (rotation / 90) as u8 & 0b11);
        if mirror {
            flags |= FLAG_MIRROR;
        }
        let config = if keyframe {
            flags |= FLAG_KEY;
            if self.shared.pending_discont.swap(false, Ordering::Relaxed) {
                flags |= FLAG_DISCONT;
            }
            self.shared.codec_config.lock().unwrap().clone()
        } else {
            None
        };
        let config_len = config.as_ref().map_or(0, Vec::len);
        if config_len > 0 {
            flags |= FLAG_CONFIG;
        }
        // Single owned copy into the queued frame; fragment/seal scratch buffers
        // are reused by the media loop.
        let mut bytes = Vec::with_capacity(config_len + data.len());
        if let Some(config) = config {
            bytes.extend_from_slice(&config);
        }
        bytes.extend_from_slice(data);
        self.shared.capture_us.store(
            timestamp_us.wrapping_add_signed(TEST_CLOCK_EPOCH_OFFSET_US.load(Ordering::Relaxed)),
            Ordering::Relaxed,
        );
        let dropped = channel.push_video(MediaFrame {
            kind: Kind::Video,
            id,
            ts16,
            flags,
            data: bytes,
        });
        if dropped {
            self.shared.record_drop();
            self.shared.emit(SenderEvent::KeyframeRequested);
        }
        Ok(())
    }

    /// Queue one Opus packet (normally a single 20 ms frame) for the active
    /// audio-enabled stream. Audio is fragmented/sealed like video but uses
    /// its own bounded queue and frame-id sequence.
    pub fn push_audio(&self, data: &[u8], timestamp_us: u64) -> Result<()> {
        let channel = self
            .shared
            .media
            .lock()
            .unwrap()
            .clone()
            .ok_or(Error::NotStreaming)?;
        if !channel.audio_enabled {
            return Err(Error::Protocol(
                "audio was not negotiated for this stream".into(),
            ));
        }
        let id = self
            .shared
            .audio_frame_counter
            .fetch_add(1, Ordering::Relaxed)
            & FRAME_ID_MASK;
        let ts16 = (timestamp_us.saturating_mul(90) / 1000) as u16;
        // Every Opus packet is independently decodable, so mark it KEY; the
        // shared depacketizer can then resume immediately after packet loss.
        let dropped = channel.push_audio(MediaFrame {
            kind: Kind::Audio,
            id,
            ts16,
            flags: FLAG_KEY,
            data: data.to_vec(),
        });
        if dropped {
            self.shared.record_audio_drop();
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn accept_loop(
    shared: Arc<Shared>,
    listener: TcpListener,
    advertiser: Option<Advertiser>,
    mut shutdown: oneshot::Receiver<()>,
) {
    let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!(%err, "cannot accept a connection");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                };
                if shared.connections.fetch_add(1, Ordering::SeqCst)
                    >= shared.config.max_connections.max(1)
                {
                    shared.connections.fetch_sub(1, Ordering::SeqCst);
                    drop(stream);
                    continue;
                }
                let generation = shared.generation.fetch_add(1, Ordering::Relaxed) + 1;
                let shared = shared.clone();
                tasks.retain(|task| !task.is_finished());
                tasks.push(tokio::spawn(async move {
                    let _slot = ConnectionSlot(shared.clone());
                    if let Err(err) = serve(shared, stream, peer, generation).await {
                        tracing::warn!(%peer, %err, "the session ended with an error");
                    }
                }));
            }
        }
    }
    for task in tasks {
        task.abort();
    }
    shared.end_session();
    if let Some(advertiser) = advertiser {
        advertiser.stop();
    }
}

async fn send(writer: &Writer, message: &Message) -> Result<()> {
    let mut writer = writer.lock().await;
    control::write_message(&mut *writer, message).await
}

async fn serve(
    shared: Arc<Shared>,
    stream: TcpStream,
    peer: SocketAddr,
    generation: u64,
) -> Result<()> {
    stream.set_nodelay(true)?;
    let acceptor = TlsAcceptor::from(shared.tls_config.clone());
    let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream))
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|err| Error::Tls(err.to_string()))?;
    let secret = tls
        .get_ref()
        .1
        .export_keying_material([0u8; 32], crypto::EXPORTER_LABEL, None)
        .map_err(|err| Error::Tls(err.to_string()))?;
    let (key_s2r, key_r2s) = crypto::derive_keys(&secret)?;
    let keys = Arc::new(MediaKeys {
        s2r: Arc::new(key_s2r),
        r2s: Arc::new(key_r2s),
        epoch: AtomicU8::new(0),
    });

    let (mut reader, writer) = tokio::io::split(tls);
    let writer: Writer = Arc::new(AsyncMutex::new(writer));
    let mut records = RecordReader::new();
    let mut guard = ConnectionGuard {
        shared: shared.clone(),
        generation,
        session: None,
        connected: false,
    };
    let mut owner = shared.owner.subscribe();
    let mut session: Option<Session> = None;

    send(&writer, &Message::Hello(shared.hello())).await?;
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel();
    *shared.outbound.lock().unwrap() = Some((generation, outbound_tx));

    loop {
        let message = tokio::select! {
            Some(outbound) = outbound_rx.recv() => {
                send(&writer, &outbound).await?;
                continue;
            }
            changed = owner.changed() => {
                if changed.is_err() || (guard.session.is_some() && *owner.borrow() != generation) {
                    break;
                }
                continue;
            }
            read = tokio::time::timeout(IDLE_TIMEOUT, records.read_message(&mut reader)) => {
                match read {
                    Ok(Ok(message)) => message,
                    Ok(Err(Error::Closed)) => break,
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        tracing::info!(%peer, "the receiver went idle, closing the session");
                        break;
                    }
                }
            }
        };
        let flow = handle(
            &shared,
            &writer,
            &keys,
            peer,
            generation,
            message,
            &mut session,
            &mut guard,
        )
        .await;
        match flow {
            Ok(std::ops::ControlFlow::Continue(())) => {}
            Ok(std::ops::ControlFlow::Break(())) => break,
            Err(err) => return Err(err),
        }
    }
    drop(session);
    drop(guard);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle(
    shared: &Arc<Shared>,
    writer: &Writer,
    keys: &Arc<MediaKeys>,
    peer: SocketAddr,
    generation: u64,
    message: Message,
    session: &mut Option<Session>,
    guard: &mut ConnectionGuard,
) -> Result<std::ops::ControlFlow<()>> {
    let needs_pairing = !matches!(
        message,
        Message::PairRequest(_) | Message::Ping(_) | Message::Goodbye
    );
    if needs_pairing && !guard.connected {
        let error = ErrorMessage {
            code: "not_paired".into(),
            message: "send pair_request and wait for approval before starting a stream".into(),
        };
        send(writer, &Message::Error(error)).await?;
        return Err(Error::PairingRejected("the client is not paired".into()));
    }
    match message {
        Message::PairRequest(request) => {
            if request.protocol != PROTOCOL_VERSION {
                let error = ErrorMessage {
                    code: "unsupported_version".into(),
                    message: format!("this sender speaks protocol version {PROTOCOL_VERSION}"),
                };
                send(writer, &Message::Error(error)).await?;
                return Err(Error::UnsupportedVersion {
                    got: request.protocol,
                    expected: PROTOCOL_VERSION,
                });
            }
            let already_paired = shared.config.clients.is_approved(&request.client_id);
            let code_ok = if already_paired || shared.config.pairing_code_rotation_secs == 0 {
                true
            } else {
                request.code.as_deref().is_some_and(|code| {
                    crypto::verify_pairing_code(
                        shared.config.identity.key_pem.as_bytes(),
                        code,
                        shared.config.pairing_code_rotation_secs,
                        crypto::now_unix_secs(),
                    )
                })
            };
            let approved = already_paired
                || (code_ok
                    && match &shared.config.approval {
                        ApprovalPolicy::Auto => {
                            shared.config.clients.approve(&request.client_id);
                            true
                        }
                        ApprovalPolicy::Ask(ask) => {
                            let accepted = ask(&request);
                            if accepted {
                                shared.config.clients.approve(&request.client_id);
                            }
                            accepted
                        }
                    });
            let reason = (!approved).then(|| {
                if !code_ok {
                    "invalid or expired pairing code".to_string()
                } else {
                    "declined on the phone".to_string()
                }
            });
            send(
                writer,
                &Message::PairResult(PairResult { approved, reason }),
            )
            .await?;
            if !approved {
                return Err(Error::PairingRejected("the phone declined".into()));
            }
            guard.connected = true;
            shared.emit(SenderEvent::ClientConnected {
                client_id: request.client_id,
                client_name: request.client_name,
            });
        }
        Message::StartStream(start) => {
            if let Some(audio) = &start.audio
                && let Err(error) = validate_audio_config(&shared.config.audio, audio)
            {
                send(writer, &Message::Error(error)).await?;
                return Ok(std::ops::ControlFlow::Continue(()));
            }
            if let Some(previous) = session.take() {
                previous.stop(shared);
            }
            let _ = shared.owner.send(generation);
            let started = start_session(shared, writer, keys, peer, start).await?;
            guard.session = Some(started.session_id);
            *session = Some(started);
        }
        Message::StopStream => {
            if let Some(previous) = session.take() {
                previous.stop(shared);
            }
            guard.session = None;
            let stopped = StreamStopped {
                reason: "stopped by the receiver".into(),
            };
            send(writer, &Message::StreamStopped(stopped)).await?;
        }
        Message::KeyframeRequest => {
            shared.pending_discont.store(true, Ordering::Relaxed);
            shared.emit(SenderEvent::KeyframeRequested);
        }
        Message::Feedback(feedback) => {
            if let Some(session) = session {
                session.on_feedback(&feedback, shared);
            }
        }
        Message::Ping(Ping { t1 }) => {
            let t2 = phone_clock_us();
            let pong = Pong {
                t1,
                t2,
                t3: phone_clock_us(),
            };
            send(writer, &Message::Pong(pong)).await?;
        }
        Message::SetCamera(SetCamera { camera_id }) => {
            shared.emit(SenderEvent::SetCamera(camera_id))
        }
        Message::SetTorch(SetTorch { on }) => shared.emit(SenderEvent::SetTorch(on)),
        Message::SetZoom(SetZoom { factor }) => shared.emit(SenderEvent::SetZoom(factor)),
        Message::SetMirror(SetMirror { on }) => shared.emit(SenderEvent::SetMirror(on)),
        Message::SetRotation(SetRotation { quarter_turns }) => {
            shared.emit(SenderEvent::SetRotation(quarter_turns))
        }
        Message::SetAudioMute(SetAudioMute { muted }) => {
            let state = shared.update_audio_state(|state| state.muted = muted);
            shared.emit(SenderEvent::SetAudioMute(muted));
            shared.send_to_receiver(Message::AudioState(state));
        }
        Message::SetAudioInput(SetAudioInput { input_id }) => {
            shared.emit(SenderEvent::SetAudioInput(input_id))
        }
        Message::SetAudioGain(SetAudioGain { gain }) => {
            if !gain.is_finite() || gain < 0.0 {
                send(
                    writer,
                    &Message::Error(ErrorMessage {
                        code: "invalid_audio_gain".into(),
                        message: "audio gain must be a finite non-negative value".into(),
                    }),
                )
                .await?;
            } else {
                let state = shared.update_audio_state(|state| state.gain = gain);
                shared.emit(SenderEvent::SetAudioGain(gain));
                shared.send_to_receiver(Message::AudioState(state));
            }
        }
        Message::Goodbye => return Ok(std::ops::ControlFlow::Break(())),
        other => tracing::debug!(?other, "ignoring an unexpected control message"),
    }
    Ok(std::ops::ControlFlow::Continue(()))
}

fn validate_audio_config(
    capabilities: &[AudioCapability],
    config: &AudioConfig,
) -> std::result::Result<(), ErrorMessage> {
    if capabilities.is_empty() {
        return Err(ErrorMessage {
            code: "audio_unsupported".into(),
            message: "this sender has no audio capture capability".into(),
        });
    }
    if !matches!(config.sample_rate, 16_000 | 24_000 | 48_000)
        || !(1..=2).contains(&config.channels)
        || !(1..=1024).contains(&config.bitrate_kbps)
    {
        return Err(ErrorMessage {
            code: "invalid_audio_config".into(),
            message: format!(
                "unsupported audio parameters: {} Hz, {} channel(s), {} kbps",
                config.sample_rate, config.channels, config.bitrate_kbps
            ),
        });
    }
    let advertised = capabilities.iter().any(|capability| {
        capability.codec == config.codec
            && capability.sample_rate == config.sample_rate
            && capability.channels == config.channels
    });
    if !advertised {
        return Err(ErrorMessage {
            code: "invalid_audio_config".into(),
            message: format!(
                "phone did not advertise {:?} {} Hz {} channel(s)",
                config.codec, config.sample_rate, config.channels
            ),
        });
    }
    Ok(())
}

async fn start_session(
    shared: &Arc<Shared>,
    writer: &Writer,
    keys: &Arc<MediaKeys>,
    peer: SocketAddr,
    start: StartStream,
) -> Result<Session> {
    let epoch = keys.epoch.fetch_add(1, Ordering::Relaxed);
    let mut bytes = [0u8; 4];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Tls("the system random number generator failed".into()))?;
    // The v2 header carries a 14-bit session id; keep the in-memory id identical.
    let session_id = u32::from_be_bytes(bytes) & 0x3FFF;
    let channel = Arc::new(MediaChannel::new(session_id, start.audio.is_some()));
    *shared.media.lock().unwrap() = Some(channel.clone());
    shared.frame_counter.store(0, Ordering::Relaxed);
    shared.audio_frame_counter.store(0, Ordering::Relaxed);
    shared.pending_discont.store(false, Ordering::Relaxed);
    shared.capture_us.store(0, Ordering::Relaxed);
    let counters = Arc::new(Counters::default());
    let (cancel, cancelled) = oneshot::channel();

    let ready = match start.transport {
        Transport::Udp => {
            let bind: SocketAddr = if peer.is_ipv4() {
                "0.0.0.0:0".parse().unwrap()
            } else {
                "[::]:0".parse().unwrap()
            };
            let socket = UdpSocket::bind(bind).await?;
            let media_port = socket.local_addr()?.port();
            shared.media_port.store(media_port, Ordering::Relaxed);
            let destination = SocketAddr::new(peer.ip(), start.media_port);
            let task = tokio::spawn(run_udp_media(
                shared.clone(),
                socket,
                channel,
                keys.clone(),
                epoch,
                destination,
                counters,
                writer.clone(),
                cancelled,
            ));
            supervise(shared, session_id, task);
            StreamReady {
                session_id,
                media_port,
                encrypted: true,
            }
        }
        Transport::Usb => {
            let port = if start.media_port == 0 {
                MEDIA_PORT_USB
            } else {
                start.media_port
            };
            let listener = TcpListener::bind(("0.0.0.0", port)).await?;
            let media_port = listener.local_addr()?.port();
            shared.media_port.store(media_port, Ordering::Relaxed);
            let task = tokio::spawn(run_usb_media(
                shared.clone(),
                listener,
                channel,
                keys.clone(),
                epoch,
                counters,
                writer.clone(),
                cancelled,
            ));
            supervise(shared, session_id, task);
            StreamReady {
                session_id,
                media_port,
                encrypted: true,
            }
        }
        #[allow(deprecated)]
        Transport::Tcp => {
            let task = tokio::spawn(run_tcp_media(
                shared.clone(),
                channel,
                keys.clone(),
                epoch,
                counters,
                writer.clone(),
                cancelled,
            ));
            supervise(shared, session_id, task);
            StreamReady {
                session_id,
                media_port: 0,
                encrypted: true,
            }
        }
    };
    send(writer, &Message::StreamReady(ready)).await?;
    shared.emit(SenderEvent::StreamStarted(
        start.video.clone(),
        start.audio.clone(),
    ));
    let ceiling = start
        .video
        .bitrate_kbps
        .clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS);
    let floor = start
        .video
        .quality
        .bitrate_floor(ceiling)
        .clamp(MIN_BITRATE_KBPS, ceiling);
    Ok(Session {
        session_id,
        cancel: Some(cancel),
        rate: RateController::new(floor, ceiling),
    })
}

fn supervise(shared: &Arc<Shared>, session_id: u32, task: tokio::task::JoinHandle<()>) {
    let shared = shared.clone();
    tokio::spawn(async move {
        if task.await.is_err() {
            tracing::error!(session_id, "the media task panicked");
        }
        shared.end_session_for(session_id);
    });
}

fn usb_seq_ceiling(port: u16) -> u32 {
    let raw = TEST_USB_SEQ_CEILING.load(Ordering::Relaxed);
    if (raw >> 32) as u16 == port {
        (raw & u64::from(u32::MAX)) as u32
    } else {
        MAX_MEDIA_SEQ
    }
}

fn seq_exhausted(fragmenter: &Fragmenter, ceiling: u32) -> bool {
    fragmenter.exhausted() || fragmenter.seq() >= ceiling
}

/// Reusable batch of framed USB bulk packets: each slot holds
/// `[u16_be length | 13-byte header | sealed payload]` so it can be emitted as
/// a single `IoSlice` in a batched `write_vectored` call.
struct UsbBatch {
    slots: Vec<Vec<u8>>,
    count: usize,
}

impl UsbBatch {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            count: 0,
        }
    }

    fn push(&mut self, len: u16, header: &[u8; HEADER_LEN], payload: &[u8]) {
        if self.slots.len() <= self.count {
            self.slots.push(Vec::with_capacity(MAX_USB_FRAME_LEN));
        }
        let slot = &mut self.slots[self.count];
        slot.clear();
        slot.extend_from_slice(&len.to_be_bytes());
        slot.extend_from_slice(header);
        slot.extend_from_slice(payload);
        self.count += 1;
    }

    fn is_empty(&self) -> bool {
        self.count == 0
    }

    async fn flush<W>(&mut self, writer: &mut W) -> io::Result<()>
    where
        W: AsyncWrite + Unpin,
    {
        let mut slices: Vec<IoSlice<'_>> = self.slots[..self.count]
            .iter()
            .map(|slot| IoSlice::new(slot))
            .collect();
        while !slices.iter().all(|slice| slice.is_empty()) {
            let written = writer.write_vectored(&slices).await?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "usb bulk media write stalled",
                ));
            }
            let mut remaining = written;
            for slice in &mut slices {
                let consumed = remaining.min(slice.len());
                IoSlice::advance(slice, consumed);
                remaining -= consumed;
                if remaining == 0 {
                    break;
                }
            }
        }
        self.count = 0;
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_udp_media(
    shared: Arc<Shared>,
    socket: UdpSocket,
    channel: Arc<MediaChannel>,
    keys: Arc<MediaKeys>,
    epoch: u8,
    initial_destination: SocketAddr,
    counters: Arc<Counters>,
    writer: Writer,
    mut cancelled: oneshot::Receiver<()>,
) {
    let _end = EndSessionOnDrop(shared.clone(), channel.session_id);
    let mut destination = initial_destination;
    let mut fragmenter = Fragmenter::new(channel.session_id, MAX_UDP_PAYLOAD);
    let mut packets: Vec<Packet> = Vec::new();
    let mut buf = vec![0u8; MAX_USB_FRAME_LEN + 64];
    let mut datagram = Vec::with_capacity(MAX_USB_FRAME_LEN);
    let mut last_probe_seq = 0u32;
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    loop {
        tokio::select! {
            _ = &mut cancelled => break,
            frame = channel.next() => {
                if fragmenter.exhausted() {
                    tracing::warn!("the media sequence space is exhausted, ending the session");
                    break;
                }
                if let Err(err) = fragmenter.split_into(
                    frame.kind, frame.id, frame.ts16, frame.flags, &frame.data, &mut packets,
                ) {
                    tracing::warn!(%err, "cannot fragment a frame");
                    shared.record_frame_failure(frame.kind);
                    if fragmenter.exhausted() {
                        break;
                    }
                    continue;
                }
                let mut failed = false;
                for packet in &mut packets {
                    let header = packet.header.encode();
                    if keys.s2r.seal(&header, &mut packet.payload, DOMAIN_MEDIA, epoch).is_err() {
                        failed = true;
                        break;
                    }
                    datagram.clear();
                    datagram.extend_from_slice(&header);
                    datagram.extend_from_slice(&packet.payload);
                    if let Err(err) = socket.send_to(&datagram, destination).await {
                        tracing::warn!(%err, "cannot send a media packet");
                        failed = true;
                        break;
                    }
                }
                if failed {
                    shared.record_frame_failure(frame.kind);
                } else {
                    count_frame(&counters, &frame);
                }
                if fragmenter.exhausted() {
                    tracing::warn!("the media sequence space is exhausted, ending the session");
                    break;
                }
            }
            received = socket.recv_from(&mut buf) => {
                let Ok((len, source)) = received else { continue };
                if source.ip() != initial_destination.ip() || len < HEADER_LEN + 8 {
                    continue;
                }
                let Ok(raw13) = <[u8; HEADER_LEN]>::try_from(&buf[..HEADER_LEN]) else {
                    continue;
                };
                let Ok(header) = Header::decode(&raw13) else { continue };
                if header.kind != Kind::Probe
                    || header.is_echo()
                    || header.session_id != channel.session_id
                    || header.seq < PROBE_SEQ_BIT
                    || header.seq <= last_probe_seq
                {
                    continue;
                }
                let mut payload = buf[HEADER_LEN..len].to_vec();
                if payload.len() != 8 + crypto::TAG_LEN
                    || keys
                        .r2s
                        .open(&raw13, &mut payload, DOMAIN_PROBE, epoch)
                        .is_err()
                    || payload.len() != 8
                {
                    continue;
                }
                last_probe_seq = header.seq;
                destination = source;
                let echo = Header {
                    kind: Kind::Probe,
                    session_id: header.session_id,
                    seq: header.seq,
                    frame_id: 0,
                    ts16: 0,
                    flags: FLAG_ECHO,
                    frag_index: 0,
                };
                let echo_header = echo.encode();
                let mut echo_payload = Vec::with_capacity(16);
                echo_payload.extend_from_slice(&payload);
                echo_payload.extend_from_slice(&phone_clock_us().to_be_bytes());
                if keys
                    .r2s
                    .seal(&echo_header, &mut echo_payload, DOMAIN_ECHO, epoch)
                    .is_ok()
                {
                    datagram.clear();
                    datagram.extend_from_slice(&echo_header);
                    datagram.extend_from_slice(&echo_payload);
                    let _ = socket.send_to(&datagram, source).await;
                }
            }
            _ = ticker.tick() => {
                let stats = take_stats(&counters, &shared);
                let _ = send(&writer, &Message::Stats(stats)).await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_usb_media(
    shared: Arc<Shared>,
    listener: TcpListener,
    channel: Arc<MediaChannel>,
    keys: Arc<MediaKeys>,
    epoch: u8,
    counters: Arc<Counters>,
    control_writer: Writer,
    mut cancelled: oneshot::Receiver<()>,
) {
    let _end = EndSessionOnDrop(shared.clone(), channel.session_id);
    let ceiling = usb_seq_ceiling(listener.local_addr().map(|addr| addr.port()).unwrap_or(0));
    let mut usb_stream = tokio::select! {
        _ = &mut cancelled => return,
        accepted = listener.accept() => match accepted {
            Ok((stream, _peer)) => stream,
            Err(err) => {
                tracing::warn!(%err, "cannot accept a usb bulk media connection");
                return;
            }
        }
    };
    let _ = usb_stream.set_nodelay(true);
    let mut fragmenter = Fragmenter::new(channel.session_id, MAX_USB_PAYLOAD);
    let mut packets: Vec<Packet> = Vec::new();
    let mut batch = UsbBatch::new();
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    loop {
        tokio::select! {
            _ = &mut cancelled => break,
            frame = channel.next() => {
                if seq_exhausted(&fragmenter, ceiling) {
                    tracing::warn!("the media sequence space is exhausted, ending the session");
                    break;
                }
                if let Err(err) = fragmenter.split_into(
                    frame.kind, frame.id, frame.ts16, frame.flags, &frame.data, &mut packets,
                ) {
                    tracing::warn!(%err, "cannot fragment a frame");
                    shared.record_frame_failure(frame.kind);
                    if seq_exhausted(&fragmenter, ceiling) {
                        break;
                    }
                    continue;
                }
                let mut failed = false;
                for packet in &mut packets {
                    let header = packet.header.encode();
                    if keys.s2r.seal(&header, &mut packet.payload, DOMAIN_MEDIA, epoch).is_err() {
                        failed = true;
                        break;
                    }
                    let len = HEADER_LEN + packet.payload.len();
                    if len > MAX_USB_FRAME_LEN || len > u16::MAX as usize {
                        failed = true;
                        break;
                    }
                    batch.push(len as u16, &header, &packet.payload);
                    if batch.count >= USB_WRITE_BATCH
                        && batch.flush(&mut usb_stream).await.is_err()
                    {
                        failed = true;
                        break;
                    }
                }
                if !failed
                    && !batch.is_empty()
                    && batch.flush(&mut usb_stream).await.is_err()
                {
                    failed = true;
                }
                if failed {
                    tracing::warn!("usb bulk media write failed, ending the session");
                    shared.record_frame_failure(frame.kind);
                    break;
                }
                count_frame(&counters, &frame);
                if seq_exhausted(&fragmenter, ceiling) {
                    tracing::warn!("the media sequence space is exhausted, ending the session");
                    break;
                }
            }
            _ = ticker.tick() => {
                let stats = take_stats(&counters, &shared);
                let _ = send(&control_writer, &Message::Stats(stats)).await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_tcp_media(
    shared: Arc<Shared>,
    channel: Arc<MediaChannel>,
    keys: Arc<MediaKeys>,
    epoch: u8,
    counters: Arc<Counters>,
    writer: Writer,
    mut cancelled: oneshot::Receiver<()>,
) {
    let _end = EndSessionOnDrop(shared.clone(), channel.session_id);
    let mut fragmenter = Fragmenter::new(channel.session_id, MAX_USB_PAYLOAD);
    let mut packets: Vec<Packet> = Vec::new();
    let mut body = Vec::with_capacity(MAX_USB_FRAME_LEN);
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    loop {
        tokio::select! {
            _ = &mut cancelled => break,
            frame = channel.next() => {
                if fragmenter.exhausted() {
                    tracing::warn!("the media sequence space is exhausted, ending the session");
                    break;
                }
                if let Err(err) = fragmenter.split_into(
                    frame.kind, frame.id, frame.ts16, frame.flags, &frame.data, &mut packets,
                ) {
                    tracing::warn!(%err, "cannot fragment a frame");
                    shared.record_frame_failure(frame.kind);
                    if fragmenter.exhausted() {
                        break;
                    }
                    continue;
                }
                let mut failed = false;
                for packet in &mut packets {
                    let header = packet.header.encode();
                    if keys.s2r.seal(&header, &mut packet.payload, DOMAIN_MEDIA, epoch).is_err() {
                        failed = true;
                        break;
                    }
                    body.clear();
                    body.extend_from_slice(&header);
                    body.extend_from_slice(&packet.payload);
                    let mut writer = writer.lock().await;
                    if let Err(err) = control::write_record(&mut *writer, RECORD_MEDIA, &body).await {
                        tracing::warn!(%err, "cannot write a media record");
                        failed = true;
                        break;
                    }
                }
                if failed {
                    shared.record_frame_failure(frame.kind);
                    break;
                }
                count_frame(&counters, &frame);
                if fragmenter.exhausted() {
                    tracing::warn!("the media sequence space is exhausted, ending the session");
                    break;
                }
            }
            _ = ticker.tick() => {
                let stats = take_stats(&counters, &shared);
                let _ = send(&writer, &Message::Stats(stats)).await;
            }
        }
    }
}

fn count_frame(counters: &Counters, frame: &MediaFrame) {
    if frame.kind == Kind::Video {
        counters.frames.fetch_add(1, Ordering::Relaxed);
        counters
            .bytes
            .fetch_add(frame.data.len() as u64, Ordering::Relaxed);
    }
}

fn take_stats(counters: &Counters, shared: &Shared) -> SenderStats {
    let frames = counters.frames.swap(0, Ordering::Relaxed);
    let bytes = counters.bytes.swap(0, Ordering::Relaxed);
    let capture = shared.capture_us.load(Ordering::Relaxed);
    SenderStats {
        fps: frames as u32,
        bitrate_kbps: (bytes * 8 / 1000) as u32,
        dropped_frames: shared.drop_counter.load(Ordering::Relaxed),
        capture_us: (capture != 0).then_some(capture),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media_frame(kind: Kind, id: u16) -> MediaFrame {
        MediaFrame {
            kind,
            id,
            ts16: id,
            flags: if kind == Kind::Audio { FLAG_KEY } else { 0 },
            data: vec![id as u8],
        }
    }

    #[tokio::test]
    async fn audio_queue_is_bounded_independently_from_video() {
        let channel = MediaChannel::new(7, true);
        for id in 0..10 {
            let dropped = channel.push_audio(media_frame(Kind::Audio, id));
            assert_eq!(dropped, id >= MAX_QUEUED_AUDIO_FRAMES as u16);
        }
        assert!(!channel.push_video(media_frame(Kind::Video, 99)));

        for id in 2..10 {
            let frame = channel.next().await;
            assert_eq!(frame.kind, Kind::Audio);
            assert_eq!(frame.id, id);
        }
        // The video frame survived the audio queue overflow untouched.
        let video = channel.next().await;
        assert_eq!(video.kind, Kind::Video);
        assert_eq!(video.id, 99);
        assert!(channel.audio_enabled);
        assert!(!MediaChannel::new(8, false).audio_enabled);
    }
}
