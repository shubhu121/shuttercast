use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Notify, mpsc, watch};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::PROTOCOL_VERSION;
use crate::clock::monotonic_us;
use crate::control::{
    self, AudioInputs, AudioState, CameraState, Feedback, Hello, Message, PairRequest, Ping, Pong,
    RECORD_CONTROL, RECORD_MEDIA, RecordReader, SenderStats, SetAudioGain, SetAudioInput,
    SetAudioMute, SetCamera, SetMirror, SetRotation, SetTorch, SetZoom, StartStream,
};
use crate::crypto::{self, DOMAIN_ECHO, DOMAIN_MEDIA, DOMAIN_PROBE, MediaKey};
use crate::error::{Error, Result};
use crate::packet::{
    Depacketizer, FRAME_ID_MASK, Frame, HEADER_LEN, Header, Kind, MAX_MEDIA_SEQ, MAX_USB_PAYLOAD,
    PROBE_SEQ_BIT,
};
use crate::session::Transport;
use crate::tls;

/// Headroom for 84 KB IDR bursts (70-90 fragments each) before downstream
/// frame draining backpressures the depacketizer. The 30 ms UDP reassembly
/// budget is unchanged; overflow still resets and requests a keyframe.
const FRAME_QUEUE: usize = 24;
/// Bounded audio queue: 8 x 20 ms Opus frames = 160 ms. Overflow drops the
/// oldest packet instead of blocking or backpressuring video.
const AUDIO_QUEUE: usize = 8;
/// UDP keeps the frozen 30 ms reassembly budget from the v2 specification.
const ASSEMBLE_TIMEOUT_UDP: Duration = Duration::from_millis(30);
/// USB bulk over `adb forward` serialises ~70-90 x 1231 B fragments for each
/// forced IDR; the UDP budget expires those frames before their marker arrives.
/// The USB budget adapts to observed RTT and frame assembly time within these
/// bounds; both the 10 ms poll task and the bulk read loop share it.
const ASSEMBLE_TIMEOUT_USB_MIN: Duration = Duration::from_millis(150);
const ASSEMBLE_TIMEOUT_USB_MAX: Duration = Duration::from_millis(400);
const ASSEMBLE_TIMEOUT_USB_INITIAL: Duration = Duration::from_millis(200);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_millis(500);
const FEEDBACK_INTERVAL: Duration = Duration::from_millis(500);
const PROBE_EVERY_TICKS: u32 = 2;
const PUBLISH_INTERVAL: Duration = Duration::from_millis(250);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(200);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(130);
/// Reject probe/Pong samples and capture-derived latencies beyond 10 s as
/// stale or from a different clock epoch / session.
const MAX_RTT_US: u64 = 10_000_000;
const MAX_LATENCY_US: i64 = 10_000_000;
/// Max v2 wire packet: `13 + 1200 + 16 = 1229` bytes.
const MAX_WIRE_PACKET: usize = HEADER_LEN + MAX_USB_PAYLOAD + crypto::TAG_LEN;

pub trait TrustStore: Send + Sync {
    fn pinned_fingerprint(&self, device_id: &str) -> Option<[u8; 32]>;
    fn pin(&self, device_id: &str, fingerprint: [u8; 32]);

    fn pin_with_name(&self, device_id: &str, _name: &str, fingerprint: [u8; 32]) {
        self.pin(device_id, fingerprint);
    }
}

#[derive(Clone, Default)]
pub struct MemoryTrustStore(Arc<Mutex<HashMap<String, [u8; 32]>>>);

impl TrustStore for MemoryTrustStore {
    fn pinned_fingerprint(&self, device_id: &str) -> Option<[u8; 32]> {
        self.0.lock().unwrap().get(device_id).copied()
    }

    fn pin(&self, device_id: &str, fingerprint: [u8; 32]) {
        self.0
            .lock()
            .unwrap()
            .insert(device_id.to_string(), fingerprint);
    }
}

pub struct ReceiverConfig {
    pub client_id: String,
    pub client_name: String,
    pub trust: Arc<dyn TrustStore>,
}

pub struct ConnectOptions {
    pub addr: SocketAddr,
    pub transport: Transport,
    /// Required for `Transport::Usb`: the TCP endpoint carrying `u16_be`-prefixed
    /// sealed media packets (typically `127.0.0.1:MEDIA_PORT_USB` via adb forward).
    pub media_addr: Option<SocketAddr>,
    pub video: crate::session::VideoConfig,
    pub audio: Option<crate::session::AudioConfig>,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairingDecision {
    Accept,
    AcceptWithCode(String),
    Reject,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ReceiverEvent {
    StreamStarted { session_id: u32, encrypted: bool },
    StreamStopped(String),
    CameraState(CameraState),
    AudioState(AudioState),
    AudioInputs(AudioInputs),
    SenderStats(SenderStats),
    Error { code: String, message: String },
    Disconnected(String),
}

#[derive(Clone, Copy, Default)]
struct SeqCounters {
    last_seq: Option<u32>,
    received: u64,
    lost: u64,
    late: u64,
}

impl SeqCounters {
    fn account(&mut self, seq: u32) {
        self.received += 1;
        match self.last_seq {
            None => self.last_seq = Some(seq),
            Some(last) => {
                let delta = seq.wrapping_sub(last) & MAX_MEDIA_SEQ;
                if delta == 0 || delta >= MAX_MEDIA_SEQ / 2 {
                    self.late += 1;
                } else {
                    if delta > 1 {
                        self.lost += u64::from(delta - 1);
                    }
                    self.last_seq = Some(seq);
                }
            }
        }
    }
}

struct AudioQueueInner {
    frames: VecDeque<Frame>,
    closed: bool,
}

struct AudioQueue {
    inner: Arc<Mutex<AudioQueueInner>>,
    notify: Arc<Notify>,
    capacity: usize,
    dropped: AtomicU64,
}

/// Consumer half of the bounded audio queue. Unlike `mpsc`, overflow on the
/// producer side discards the oldest queued frame, keeping latency bounded.
pub struct AudioReceiver {
    inner: Arc<Mutex<AudioQueueInner>>,
    notify: Arc<Notify>,
}

impl AudioQueue {
    fn new(capacity: usize) -> (Self, AudioReceiver) {
        let inner = Arc::new(Mutex::new(AudioQueueInner {
            frames: VecDeque::with_capacity(capacity),
            closed: false,
        }));
        let notify = Arc::new(Notify::new());
        (
            Self {
                inner: inner.clone(),
                notify: notify.clone(),
                capacity,
                dropped: AtomicU64::new(0),
            },
            AudioReceiver { inner, notify },
        )
    }

    fn push(&self, frame: Frame) {
        let mut inner = self.inner.lock().unwrap();
        if inner.frames.len() >= self.capacity {
            inner.frames.pop_front();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        inner.frames.push_back(frame);
        drop(inner);
        self.notify.notify_one();
    }

    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn close(&self) {
        self.inner.lock().unwrap().closed = true;
        self.notify.notify_one();
    }
}

impl AudioReceiver {
    pub async fn recv(&mut self) -> Option<Frame> {
        loop {
            let notified = self.notify.notified();
            {
                let mut inner = self.inner.lock().unwrap();
                if let Some(frame) = inner.frames.pop_front() {
                    return Some(frame);
                }
                if inner.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    pub fn try_recv(&mut self) -> Option<Frame> {
        self.inner.lock().unwrap().frames.pop_front()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReceiverStats {
    pub packets_received: u64,
    pub packets_lost: u64,
    pub packets_late: u64,
    pub frames_delivered: u64,
    pub frames_dropped: u64,
    pub keyframes_requested: u64,
    pub rtt_us: u32,
    pub jitter_us: u32,
    pub decode_us: u32,
    pub latency_us: u32,
    pub bitrate_kbps: u32,
    pub fps: u32,
}

#[derive(Clone)]
pub struct DecodeTimeReporter(Arc<Mutex<ReceiverStats>>);

impl DecodeTimeReporter {
    pub fn report(&self, decode_us: u32) {
        self.0.lock().unwrap().decode_us = decode_us;
    }
}

#[derive(Clone)]
pub struct Commands(mpsc::UnboundedSender<Message>);

impl Commands {
    pub fn send(&self, message: Message) -> Result<()> {
        self.0.send(message).map_err(|_| Error::Closed)
    }
}

/// Both exporter keys plus the per-TLS-connection `StartStream` epoch.
struct Keys {
    s2r: Arc<MediaKey>,
    r2s: Arc<MediaKey>,
    epoch: Arc<AtomicU8>,
}

pub struct Receiver {
    commands: mpsc::UnboundedSender<Message>,
    frames: Option<mpsc::Receiver<Frame>>,
    audio: Option<AudioReceiver>,
    events: Option<mpsc::UnboundedReceiver<ReceiverEvent>>,
    stats: Arc<Mutex<ReceiverStats>>,
    seq_stats: Arc<Mutex<SeqCounters>>,
    depacketizer: Arc<Mutex<Depacketizer>>,
    audio_depacketizer: Arc<Mutex<Depacketizer>>,
    audio_queue: Arc<AudioQueue>,
    hello: Hello,
    /// Local UDP port (UDP transport) or peer USB bulk port (USB transport).
    media_port: u16,
    closed: watch::Sender<bool>,
}

impl Receiver {
    pub async fn connect<F>(
        config: ReceiverConfig,
        options: ConnectOptions,
        confirm: F,
    ) -> Result<Self>
    where
        F: FnOnce(&Hello, &str) -> PairingDecision,
    {
        if options.transport == Transport::Usb && options.media_addr.is_none() {
            return Err(Error::Protocol(
                "media_addr is required for Transport::Usb".into(),
            ));
        }
        let (client_config, seen) = tls::client_config()?;
        let tcp = tokio::time::timeout(options.timeout, TcpStream::connect(options.addr))
            .await
            .map_err(|_| Error::Timeout)??;
        tcp.set_nodelay(true)?;
        let connector = TlsConnector::from(client_config);
        let tls =
            tokio::time::timeout(options.timeout, connector.connect(tls::server_name()?, tcp))
                .await
                .map_err(|_| Error::Timeout)?
                .map_err(|err| Error::Tls(err.to_string()))?;
        let secret = tls
            .get_ref()
            .1
            .export_keying_material([0u8; 32], crypto::EXPORTER_LABEL, None)
            .map_err(|err| Error::Tls(err.to_string()))?;
        let (key_s2r, key_r2s) = crypto::derive_keys(&secret)?;
        let keys = Arc::new(Keys {
            s2r: Arc::new(key_s2r),
            r2s: Arc::new(key_r2s),
            epoch: Arc::new(AtomicU8::new(0)),
        });

        let (mut reader, mut writer) = tokio::io::split(tls);
        let mut records = RecordReader::new();
        let timeout = options.timeout;

        let hello = match read_message(&mut records, &mut reader, timeout).await? {
            Message::Hello(hello) => hello,
            Message::Error(err) => {
                return Err(Error::Protocol(format!("{}: {}", err.code, err.message)));
            }
            other => return Err(Error::Protocol(format!("expected hello, got {other:?}"))),
        };
        if hello.protocol != PROTOCOL_VERSION {
            return Err(Error::UnsupportedVersion {
                got: hello.protocol,
                expected: PROTOCOL_VERSION,
            });
        }

        let fingerprint = seen
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| Error::Tls("the sender did not present a certificate".into()))?;
        let mut pin_after_approval = false;
        let pair_code = match config.trust.pinned_fingerprint(&hello.device_id) {
            Some(pinned) if pinned != fingerprint => return Err(Error::Untrusted),
            Some(_) => None,
            None => {
                let decision = confirm(&hello, "");
                let code = match decision {
                    PairingDecision::Accept => None,
                    PairingDecision::AcceptWithCode(code) => Some(code),
                    PairingDecision::Reject => {
                        return Err(Error::PairingRejected(
                            "the code was not confirmed on the computer".into(),
                        ));
                    }
                };
                // Only pin after the phone accepts the rotating code. Pinning
                // before a rejected pair_request would make the next attempt
                // skip the code prompt while the phone still requires it.
                pin_after_approval = true;
                code
            }
        };

        let request = PairRequest {
            client_id: config.client_id.clone(),
            client_name: config.client_name.clone(),
            protocol: PROTOCOL_VERSION,
            code: pair_code,
        };
        control::write_message(&mut writer, &Message::PairRequest(request)).await?;
        let mut initial_audio_inputs: Option<AudioInputs> = None;
        loop {
            match read_message(&mut records, &mut reader, APPROVAL_TIMEOUT).await? {
                Message::PairResult(result) if result.approved => {
                    if pin_after_approval {
                        config.trust.pin_with_name(
                            &hello.device_id,
                            &hello.device_name,
                            fingerprint,
                        );
                    }
                    break;
                }
                Message::PairResult(result) => {
                    return Err(Error::PairingRejected(
                        result
                            .reason
                            .unwrap_or_else(|| "declined by the phone".into()),
                    ));
                }
                Message::AudioInputs(inputs) => initial_audio_inputs = Some(inputs),
                Message::Error(err) => {
                    return Err(Error::Protocol(format!("{}: {}", err.code, err.message)));
                }
                other => {
                    return Err(Error::Protocol(format!(
                        "expected pair_result, got {other:?}"
                    )));
                }
            }
        }

        let udp = match options.transport {
            Transport::Udp => {
                let bind = if options.addr.is_ipv4() {
                    "0.0.0.0:0"
                } else {
                    "[::]:0"
                };
                Some(Arc::new(UdpSocket::bind(bind).await?))
            }
            Transport::Usb => None,
            #[allow(deprecated)]
            Transport::Tcp => None,
        };
        let media_port = match &udp {
            Some(socket) => socket.local_addr()?.port(),
            None => options.media_addr.map_or(0, |addr| addr.port()),
        };
        let start = StartStream {
            video: options.video,
            audio: options.audio,
            transport: options.transport,
            media_port,
        };
        control::write_message(&mut writer, &Message::StartStream(start)).await?;
        let ready = loop {
            match read_message(&mut records, &mut reader, timeout).await? {
                Message::StreamReady(ready) => break ready,
                Message::AudioInputs(inputs) => initial_audio_inputs = Some(inputs),
                Message::Error(err) => {
                    return Err(Error::Protocol(format!("{}: {}", err.code, err.message)));
                }
                other => {
                    return Err(Error::Protocol(format!(
                        "expected stream_ready, got {other:?}"
                    )));
                }
            }
        };
        if !ready.encrypted {
            return Err(Error::Protocol(
                "protocol v2 requires authenticated media".into(),
            ));
        }

        let (commands, commands_rx) = mpsc::unbounded_channel();
        let (frames_tx, frames_rx) = mpsc::channel(FRAME_QUEUE);
        let (audio_queue, audio_rx) = AudioQueue::new(AUDIO_QUEUE);
        let audio_queue = Arc::new(audio_queue);
        let (events, events_rx) = mpsc::unbounded_channel();
        let (closed, _closed_rx) = watch::channel(false);
        let stats = Arc::new(Mutex::new(ReceiverStats::default()));
        // Fresh `(capture_us, desktop arrival monotonic_us)` from the sender's
        // `SenderStats`; shared because UDP's `run_control` has no pipeline.
        let capture_sample: Arc<Mutex<Option<(u64, u64)>>> = Arc::new(Mutex::new(None));
        let last_probe_t1 = Arc::new(AtomicU64::new(0));
        let last_ping_t1 = Arc::new(AtomicU64::new(0));
        let destination = match options.transport {
            Transport::Udp => Some(SocketAddr::new(options.addr.ip(), ready.media_port)),
            Transport::Usb => options.media_addr,
            #[allow(deprecated)]
            Transport::Tcp => None,
        };

        let _ = events.send(ReceiverEvent::StreamStarted {
            session_id: ready.session_id,
            encrypted: ready.encrypted,
        });
        if let Some(inputs) = initial_audio_inputs {
            let _ = events.send(ReceiverEvent::AudioInputs(inputs));
        }

        tokio::spawn(run_writer(
            writer,
            commands_rx,
            closed.subscribe(),
            closed.clone(),
        ));
        tokio::spawn(run_feedback(
            commands.clone(),
            stats.clone(),
            udp.clone(),
            destination,
            ready.session_id,
            keys.clone(),
            last_probe_t1.clone(),
            last_ping_t1.clone(),
            closed.subscribe(),
        ));
        #[allow(deprecated)]
        let assemble_timeout = match options.transport {
            Transport::Udp => ASSEMBLE_TIMEOUT_UDP,
            Transport::Usb | Transport::Tcp => ASSEMBLE_TIMEOUT_USB_INITIAL,
        };
        let seq_stats = Arc::new(Mutex::new(SeqCounters::default()));
        let depacketizer = Arc::new(Mutex::new(Depacketizer::with_max_payload(
            assemble_timeout,
            MAX_USB_PAYLOAD,
        )));
        let audio_depacketizer = Arc::new(Mutex::new(Depacketizer::with_max_payload(
            assemble_timeout,
            MAX_USB_PAYLOAD,
        )));
        let pipeline = Arc::new(Mutex::new(Pipeline::new(
            ready.session_id,
            keys.clone(),
            seq_stats.clone(),
            depacketizer.clone(),
            audio_depacketizer.clone(),
            frames_tx,
            audio_queue.clone(),
            commands.clone(),
            stats.clone(),
            capture_sample.clone(),
            last_probe_t1.clone(),
            last_ping_t1.clone(),
            assemble_timeout,
        )));
        let control_pipeline = match options.transport {
            Transport::Udp => {
                let socket = udp.expect("udp socket is bound for Udp transport");
                tokio::spawn(run_udp(
                    socket,
                    pipeline,
                    options.addr.ip(),
                    closed.subscribe(),
                ));
                None
            }
            Transport::Usb => {
                let media_addr = options.media_addr.expect("checked above");
                tokio::spawn(run_usb_bulk(
                    media_addr,
                    timeout,
                    assemble_timeout,
                    pipeline.clone(),
                    events.clone(),
                    closed.clone(),
                    closed.subscribe(),
                ));
                Some(pipeline)
            }
            #[allow(deprecated)]
            Transport::Tcp => Some(pipeline),
        };
        tokio::spawn(run_control(
            reader,
            records,
            control_pipeline,
            events,
            capture_sample,
            last_probe_t1,
            last_ping_t1,
            keys,
            closed.clone(),
            closed.subscribe(),
        ));

        Ok(Self {
            commands,
            frames: Some(frames_rx),
            audio: Some(audio_rx),
            events: Some(events_rx),
            stats,
            seq_stats,
            depacketizer,
            audio_depacketizer,
            audio_queue,
            hello,
            media_port,
            closed,
        })
    }

    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// Local UDP port or connected USB bulk port of the active stream (`0` for legacy TCP).
    #[doc(hidden)]
    pub fn media_port(&self) -> u16 {
        self.media_port
    }

    pub fn take_frames(&mut self) -> Option<mpsc::Receiver<Frame>> {
        self.frames.take()
    }

    /// Take the bounded audio frame queue (8 frames, oldest dropped on
    /// overflow), routed independently from video.
    pub fn take_audio(&mut self) -> Option<AudioReceiver> {
        self.audio.take()
    }

    pub fn take_events(&mut self) -> Option<mpsc::UnboundedReceiver<ReceiverEvent>> {
        self.events.take()
    }

    pub fn send(&self, message: Message) -> Result<()> {
        self.commands.send(message).map_err(|_| Error::Closed)
    }

    pub fn request_keyframe(&self) -> Result<()> {
        self.send(Message::KeyframeRequest)
    }

    pub fn set_camera(&self, camera_id: impl Into<String>) -> Result<()> {
        self.send(Message::SetCamera(SetCamera {
            camera_id: camera_id.into(),
        }))
    }

    pub fn set_torch(&self, on: bool) -> Result<()> {
        self.send(Message::SetTorch(SetTorch { on }))
    }

    pub fn set_zoom(&self, factor: f32) -> Result<()> {
        self.send(Message::SetZoom(SetZoom { factor }))
    }

    pub fn set_mirror(&self, on: bool) -> Result<()> {
        self.send(Message::SetMirror(SetMirror { on }))
    }

    pub fn set_rotation(&self, quarter_turns: u8) -> Result<()> {
        self.send(Message::SetRotation(SetRotation { quarter_turns }))
    }

    pub fn set_audio_mute(&self, muted: bool) -> Result<()> {
        self.send(Message::SetAudioMute(SetAudioMute { muted }))
    }

    pub fn set_audio_gain(&self, gain: f32) -> Result<()> {
        self.send(Message::SetAudioGain(SetAudioGain { gain }))
    }

    /// Select a microphone source on the phone (`""` = system default / auto).
    pub fn set_audio_input(&self, input_id: impl Into<String>) -> Result<()> {
        self.send(Message::SetAudioInput(SetAudioInput {
            input_id: input_id.into(),
        }))
    }

    pub fn stats(&self) -> ReceiverStats {
        let rx = self.depacketizer.lock().unwrap().stats();
        let arx = self.audio_depacketizer.lock().unwrap().stats();
        let seq = *self.seq_stats.lock().unwrap();
        let mut stats = self.stats.lock().unwrap().clone();
        stats.packets_received = seq.received;
        stats.packets_lost = seq.lost;
        stats.packets_late = seq.late;
        stats.frames_delivered = rx.frames_delivered + arx.frames_delivered;
        stats.frames_dropped = rx.frames_dropped + arx.frames_dropped + self.audio_queue.dropped();
        stats
    }

    pub fn report_decode_time(&self, decode_us: u32) {
        self.stats.lock().unwrap().decode_us = decode_us;
    }

    pub fn decode_time_reporter(&self) -> DecodeTimeReporter {
        DecodeTimeReporter(self.stats.clone())
    }

    pub fn commands(&self) -> Commands {
        Commands(self.commands.clone())
    }

    pub fn close(&mut self) {
        self.audio_queue.close();
        let _ = self.closed.send(true);
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.close();
    }
}

async fn read_message<R>(
    records: &mut RecordReader,
    reader: &mut R,
    timeout: Duration,
) -> Result<Message>
where
    R: AsyncRead + Unpin,
{
    tokio::time::timeout(timeout, records.read_message(reader))
        .await
        .map_err(|_| Error::Timeout)?
}

struct Pipeline {
    session_id: u32,
    keys: Arc<Keys>,
    seq_stats: Arc<Mutex<SeqCounters>>,
    depacketizer: Arc<Mutex<Depacketizer>>,
    audio_depacketizer: Arc<Mutex<Depacketizer>>,
    frames: mpsc::Sender<Frame>,
    audio_frames: Arc<AudioQueue>,
    commands: mpsc::UnboundedSender<Message>,
    stats: Arc<Mutex<ReceiverStats>>,
    capture_sample: Arc<Mutex<Option<(u64, u64)>>>,
    last_probe_t1: Arc<AtomicU64>,
    last_ping_t1: Arc<AtomicU64>,
    /// Reusable ciphertext scratch for the legacy TLS record media path
    /// (`RecordReader::read` exposes only an immutable slice).
    media_scratch: Vec<u8>,
    probe_scratch: Vec<u8>,
    last_keyframe_request: Option<Instant>,
    last_arrival: Option<(u16, Instant)>,
    last_pts90: Option<u64>,
    jitter_us: f64,
    clock_offset_us: Option<i64>,
    best_rtt_us: Option<u64>,
    last_capture_us: Option<u64>,
    /// Receiver `monotonic_us()` when `last_capture_us` arrived from a
    /// `SenderStats` message. Latency is computed against this arrival time,
    /// never against a later `monotonic_us()`: `capture_us` is the sender's
    /// last frame timestamp before the 1 Hz stats tick, so recomputing on the
    /// 250 ms publish ticker inflated it by up to one full stats interval.
    last_capture_arrived_us: Option<u64>,
    clock_samples: u32,
    latency_us: u32,
    bytes_in_window: u64,
    audio_bytes_in_window: u64,
    frames_in_window: u64,
    window_start: Instant,
    last_publish: Instant,
    /// USB/bulk reassembly adapts to RTT and observed frame assembly duration;
    /// UDP stays at the fixed 30 ms budget.
    adaptive_timeout: bool,
    assemble_timeout: Duration,
    assembly_start: Option<(u16, Instant)>,
    smoothed_assembly_us: f64,
}

impl Pipeline {
    #[allow(clippy::too_many_arguments)]
    fn new(
        session_id: u32,
        keys: Arc<Keys>,
        seq_stats: Arc<Mutex<SeqCounters>>,
        depacketizer: Arc<Mutex<Depacketizer>>,
        audio_depacketizer: Arc<Mutex<Depacketizer>>,
        frames: mpsc::Sender<Frame>,
        audio_frames: Arc<AudioQueue>,
        commands: mpsc::UnboundedSender<Message>,
        stats: Arc<Mutex<ReceiverStats>>,
        capture_sample: Arc<Mutex<Option<(u64, u64)>>>,
        last_probe_t1: Arc<AtomicU64>,
        last_ping_t1: Arc<AtomicU64>,
        assemble_timeout: Duration,
    ) -> Self {
        let now = Instant::now();
        Self {
            session_id,
            keys,
            seq_stats,
            depacketizer,
            audio_depacketizer,
            frames,
            audio_frames,
            commands,
            stats,
            capture_sample,
            last_probe_t1,
            last_ping_t1,
            media_scratch: Vec::with_capacity(MAX_USB_PAYLOAD + crypto::TAG_LEN),
            probe_scratch: Vec::with_capacity(16),
            last_keyframe_request: None,
            last_arrival: None,
            last_pts90: None,
            jitter_us: 0.0,
            clock_offset_us: None,
            best_rtt_us: None,
            last_capture_us: None,
            last_capture_arrived_us: None,
            clock_samples: 0,
            latency_us: 0,
            bytes_in_window: 0,
            audio_bytes_in_window: 0,
            frames_in_window: 0,
            window_start: now,
            last_publish: now,
            adaptive_timeout: assemble_timeout > ASSEMBLE_TIMEOUT_UDP,
            assemble_timeout,
            assembly_start: None,
            smoothed_assembly_us: 0.0,
        }
    }

    /// Decrypts `datagram[HEADER_LEN..]` in place in the caller's receive buffer.
    fn handle_datagram(&mut self, datagram: &mut [u8], now: Instant) {
        if datagram.len() < HEADER_LEN {
            return;
        }
        let Ok(raw13) = <[u8; HEADER_LEN]>::try_from(&datagram[..HEADER_LEN]) else {
            return;
        };
        let Ok(header) = Header::decode(&raw13) else {
            return;
        };
        if header.session_id != self.session_id {
            return;
        }
        match header.kind {
            Kind::Probe => self.handle_probe(&header, &datagram[HEADER_LEN..]),
            Kind::Video | Kind::Audio => {
                let epoch = self.keys.epoch.load(Ordering::Relaxed);
                let Ok(plain_len) = self.keys.s2r.open_in_place_slice(
                    &raw13,
                    &mut datagram[HEADER_LEN..],
                    DOMAIN_MEDIA,
                    epoch,
                ) else {
                    return;
                };
                let payload = &datagram[HEADER_LEN..HEADER_LEN + plain_len];
                match header.kind {
                    Kind::Video => self.handle_video(&header, payload, now),
                    Kind::Audio => self.handle_audio(&header, payload, now),
                    _ => {}
                }
            }
        }
    }

    /// Legacy sealed `RECORD_MEDIA` over TLS control (deprecated `Transport::Tcp`).
    fn handle_record(&mut self, bytes: &[u8], now: Instant) {
        if bytes.len() < HEADER_LEN || bytes.len() > MAX_WIRE_PACKET {
            return;
        }
        let Ok(raw13) = <[u8; HEADER_LEN]>::try_from(&bytes[..HEADER_LEN]) else {
            return;
        };
        let Ok(header) = Header::decode(&raw13) else {
            return;
        };
        if header.session_id != self.session_id || !matches!(header.kind, Kind::Video | Kind::Audio)
        {
            return;
        }
        let epoch = self.keys.epoch.load(Ordering::Relaxed);
        // Temporarily move the reusable scratch out so `handle_video(&mut self)`
        // can borrow its decrypted prefix without a conflicting `self` borrow.
        let mut scratch = std::mem::take(&mut self.media_scratch);
        scratch.clear();
        scratch.extend_from_slice(&bytes[HEADER_LEN..]);
        let Ok(plain_len) =
            self.keys
                .s2r
                .open_in_place_slice(&raw13, &mut scratch, DOMAIN_MEDIA, epoch)
        else {
            self.media_scratch = scratch;
            return;
        };
        match header.kind {
            Kind::Video => self.handle_video(&header, &scratch[..plain_len], now),
            Kind::Audio => self.handle_audio(&header, &scratch[..plain_len], now),
            _ => {}
        }
        self.media_scratch = scratch;
    }

    fn account_media_seq(&self, seq: u32) {
        self.seq_stats.lock().unwrap().account(seq);
    }

    fn handle_video(&mut self, header: &Header, payload: &[u8], now: Instant) {
        self.account_media_seq(header.seq);
        self.bytes_in_window += payload.len() as u64;
        if let Some((last_ts16, last_arrival)) = self.last_arrival {
            let transit = now.saturating_duration_since(last_arrival).as_micros() as f64;
            let delta_us = f64::from(header.ts16.wrapping_sub(last_ts16)) * 1000.0 / 90.0;
            self.jitter_us += ((transit - delta_us).abs() - self.jitter_us) / 16.0;
        }
        self.last_arrival = Some((header.ts16, now));

        let frame_id = header.frame_id & FRAME_ID_MASK;
        if self.assembly_start.is_none_or(|(id, _)| id != frame_id) {
            self.assembly_start = Some((frame_id, now));
        }

        // One lock covers push, channel try_send (non-blocking), buffer
        // recycling, reset and waiting_for_key. `update_assemble_timeout` and
        // `request_keyframe` take `&mut self`, so they run after the guard drops.
        let (delivered, rejected, waiting_for_key) = {
            let mut depacketizer = self.depacketizer.lock().unwrap();
            let mut frame = depacketizer.push_reassembled(header, payload, now);
            let delivered = frame.is_some();
            let mut rejected = false;
            if let Some(frame) = &mut frame {
                if let Some((_, start)) = self.assembly_start.take() {
                    let span = now.saturating_duration_since(start).as_micros() as f64;
                    // Slow decay keeps the budget large enough for periodic large
                    // IDRs without shrinking after a burst of small P-frames.
                    self.smoothed_assembly_us = span.max(self.smoothed_assembly_us * 0.97);
                }
                let pts = frame.pts90(self.last_pts90);
                self.last_pts90 = Some(pts);
                // Re-encode extended PTS so downstream `Frame::pts90(previous)` recovers `pts`.
                frame.ts16 = (pts & 0xFFFF) as u16;
                self.frames_in_window += 1;
            }
            if let Some(frame) = frame
                && let Err(err) = self.frames.try_send(frame)
            {
                rejected = true;
                depacketizer.recycle_assembly(err.into_inner().data);
            }
            if rejected {
                depacketizer.reset();
            }
            (delivered, rejected, depacketizer.waiting_for_key())
        };
        if delivered {
            self.update_assemble_timeout();
        }
        if rejected || waiting_for_key {
            self.request_keyframe();
        }
        self.poll_capture();
        self.publish(now);
    }

    fn handle_audio(&mut self, header: &Header, payload: &[u8], now: Instant) {
        self.account_media_seq(header.seq);
        self.audio_bytes_in_window += payload.len() as u64;
        let mut depacketizer = self.audio_depacketizer.lock().unwrap();
        if let Some(frame) = depacketizer.push_reassembled(header, payload, now) {
            self.audio_frames.push(frame);
        }
        drop(depacketizer);
        self.publish(now);
    }

    fn handle_probe(&mut self, header: &Header, payload: &[u8]) {
        if !header.is_echo()
            || header.session_id != self.session_id
            || payload.len() != 16 + crypto::TAG_LEN
            || header.seq < PROBE_SEQ_BIT
        {
            return;
        }
        let expected_t1 = self.last_probe_t1.load(Ordering::Relaxed);
        if expected_t1 == 0 {
            return;
        }
        let epoch = self.keys.epoch.load(Ordering::Relaxed);
        self.probe_scratch.clear();
        self.probe_scratch.extend_from_slice(payload);
        if self
            .keys
            .r2s
            .open(
                &header.encode(),
                &mut self.probe_scratch,
                DOMAIN_ECHO,
                epoch,
            )
            .is_err()
            || self.probe_scratch.len() != 16
        {
            return;
        }
        let sent = u64::from_be_bytes(self.probe_scratch[..8].try_into().unwrap());
        let server = u64::from_be_bytes(self.probe_scratch[8..].try_into().unwrap());
        if sent != expected_t1 {
            return;
        }
        let now = monotonic_us();
        if now.saturating_sub(sent) > MAX_RTT_US {
            return;
        }
        self.measure_clock(sent, server, now);
    }

    fn handle_pong(&mut self, pong: &Pong) {
        let expected_t1 = self.last_ping_t1.load(Ordering::Relaxed);
        let phone_processing = pong.t3.wrapping_sub(pong.t2);
        if expected_t1 == 0 || pong.t1 != expected_t1 || phone_processing > MAX_RTT_US {
            return;
        }
        let now = monotonic_us();
        let rtt = now.saturating_sub(pong.t1).saturating_sub(phone_processing);
        if rtt > MAX_RTT_US {
            return;
        }
        // Recover desktop arrival time excluding phone-side echo processing, so
        // the midpoint used by `measure_clock` is t1 + rtt/2 on the desktop clock.
        self.measure_clock(pong.t1, pong.t2, pong.t1.saturating_add(rtt));
    }

    /// NTP-style midpoint offset between the sender (phone) and receiver
    /// (desktop) monotonic clocks: `offset_us = phone_clock - desktop_clock`
    /// at `sent + rtt/2`. With `sent = t1`, `server = t2`, `received = t3`:
    /// `offset_us = t2 - (t1 + (t3 - t1)/2)`.
    fn measure_clock(&mut self, sent: u64, server: u64, received: u64) {
        let rtt = received.saturating_sub(sent);
        self.stats.lock().unwrap().rtt_us = rtt.min(u32::MAX as u64) as u32;
        self.update_assemble_timeout();
        self.clock_samples = self.clock_samples.wrapping_add(1);
        if self.clock_samples.is_multiple_of(64) {
            self.best_rtt_us = None;
        }
        if self.best_rtt_us.is_none_or(|best| rtt < best) {
            self.best_rtt_us = Some(rtt);
            // Wrapping i64 arithmetic handles negative offsets and u64 wrap.
            let offset = (server as i64)
                .wrapping_sub(sent as i64)
                .wrapping_sub((rtt / 2) as i64);
            self.clock_offset_us = Some(offset);
        }
        self.update_latency();
    }

    fn poll_capture(&mut self) {
        let sample = self.capture_sample.lock().unwrap().take();
        if let Some((capture, arrived_us)) = sample {
            self.capture_arrived(capture, arrived_us);
        }
    }

    /// A sender's `capture_us` arrives on the 1 Hz `SenderStats` tick and is
    /// the timestamp of the most recent frame before that tick. Record the
    /// receiver monotonic time of arrival and compute the one-way latency
    /// against that arrival time, not against a later clock reading.
    fn capture_arrived(&mut self, capture: u64, arrived_us: u64) {
        if capture == 0 {
            return;
        }
        self.last_capture_us = Some(capture);
        self.last_capture_arrived_us = Some(arrived_us);
        self.update_latency();
        tracing::debug!(
            capture,
            arrived_us,
            clock_offset_us = ?self.clock_offset_us,
            best_rtt_us = ?self.best_rtt_us,
            latency_us = self.latency_us,
            "capture sample arrived"
        );
    }

    fn update_latency(&mut self) {
        // `offset_us = phone_clock - desktop_clock`, so a frame captured at
        // phone time `capture` corresponds to desktop time `capture - offset`,
        // giving `latency = arrived_us - (capture - offset)`
        // `= arrived_us + offset - capture`. Using `arrived_us` (the receiver
        // monotonic clock when `SenderStats` was decoded) makes this result
        // independent of when `publish` or `measure_clock` next runs; using a
        // fresh `monotonic_us()` against the 1 Hz `capture_us` ramped latency
        // up to ~850-950 ms between stats ticks.
        // Wait for clock calibration and reject stale or wrapped samples.
        let mut sample = None;
        let mono = monotonic_us();
        if let (Some(capture), Some(offset), Some(arrived_us)) = (
            self.last_capture_us,
            self.clock_offset_us,
            self.last_capture_arrived_us,
        ) && capture != 0
            && (0..=1_500_000_i64).contains(&(mono.wrapping_sub(arrived_us) as i64))
        {
            let latency = (arrived_us as i64)
                .wrapping_add(offset)
                .wrapping_sub(capture as i64);
            if (0..=MAX_LATENCY_US).contains(&latency) {
                sample = Some(latency as u32);
            }
        }
        self.latency_us = sample.unwrap_or_else(|| {
            self.best_rtt_us
                .unwrap_or(0)
                .div_ceil(2)
                .min(u32::MAX as u64) as u32
        });
        self.stats.lock().unwrap().latency_us = self.latency_us;
    }

    /// Discard clock/capture samples from the previous stream session.
    fn reset_clock(&mut self) {
        self.clock_offset_us = None;
        self.best_rtt_us = None;
        self.last_capture_us = None;
        self.last_capture_arrived_us = None;
        self.clock_samples = 0;
        self.latency_us = 0;
    }

    /// USB bulk timeout adapts to `max(8 * RTT, 1.5 * slowest recent frame
    /// assembly)`, clamped to `[150 ms, 400 ms]`. UDP is never adjusted.
    fn update_assemble_timeout(&mut self) {
        if !self.adaptive_timeout {
            return;
        }
        let rtt_budget = self.best_rtt_us.unwrap_or(0).saturating_mul(8);
        let span_budget = (self.smoothed_assembly_us * 1.5) as u64;
        let timeout = Duration::from_micros(rtt_budget.max(span_budget))
            .clamp(ASSEMBLE_TIMEOUT_USB_MIN, ASSEMBLE_TIMEOUT_USB_MAX);
        if timeout != self.assemble_timeout {
            self.assemble_timeout = timeout;
            self.depacketizer.lock().unwrap().set_timeout(timeout);
            self.audio_depacketizer.lock().unwrap().set_timeout(timeout);
        }
    }

    fn request_keyframe(&mut self) {
        let now = Instant::now();
        if self
            .last_keyframe_request
            .is_some_and(|last| now.duration_since(last) < KEYFRAME_REQUEST_INTERVAL)
        {
            return;
        }
        self.last_keyframe_request = Some(now);
        let _ = self.commands.send(Message::KeyframeRequest);
        self.stats.lock().unwrap().keyframes_requested += 1;
    }

    fn poll(&mut self, now: Instant) {
        let video_timed_out = self.depacketizer.lock().unwrap().poll(now);
        self.audio_depacketizer.lock().unwrap().poll(now);
        if video_timed_out {
            self.request_keyframe();
        }
        self.poll_capture();
        self.publish(now);
    }

    fn publish(&mut self, now: Instant) {
        if now.duration_since(self.last_publish) < PUBLISH_INTERVAL {
            return;
        }
        self.last_publish = now;
        let elapsed = now
            .duration_since(self.window_start)
            .as_secs_f64()
            .max(1e-3);
        let rx = self.depacketizer.lock().unwrap().stats();
        let arx = self.audio_depacketizer.lock().unwrap().stats();
        let seq = *self.seq_stats.lock().unwrap();
        let mut stats = self.stats.lock().unwrap();
        stats.packets_received = seq.received;
        stats.packets_lost = seq.lost;
        stats.packets_late = seq.late;
        stats.frames_delivered = rx.frames_delivered + arx.frames_delivered;
        stats.frames_dropped = rx.frames_dropped + arx.frames_dropped + self.audio_frames.dropped();
        stats.jitter_us = self.jitter_us.max(0.0) as u32;
        let bytes = self.bytes_in_window + self.audio_bytes_in_window;
        stats.bitrate_kbps = (bytes as f64 * 8.0 / 1000.0 / elapsed) as u32;
        stats.fps = (self.frames_in_window as f64 / elapsed) as u32;
        drop(stats);
        self.update_latency();
        self.bytes_in_window = 0;
        self.audio_bytes_in_window = 0;
        self.frames_in_window = 0;
        self.window_start = now;
    }
}

async fn run_writer(
    mut writer: WriteHalf<TlsStream<TcpStream>>,
    mut commands: mpsc::UnboundedReceiver<Message>,
    mut closed: watch::Receiver<bool>,
    closed_tx: watch::Sender<bool>,
) {
    loop {
        tokio::select! {
            _ = closed.changed() => break,
            message = commands.recv() => {
                let Some(message) = message else { break };
                if let Err(err) = control::write_message(&mut writer, &message).await {
                    tracing::debug!(%err, "cannot write a control message");
                    break;
                }
            }
        }
    }
    // G01: clean close via Goodbye, bounded to 200 ms, without the commands channel.
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
        let _ = control::write_message(&mut writer, &Message::Goodbye).await;
        let _ = writer.shutdown().await;
    })
    .await;
    let _ = closed_tx.send(true);
}

async fn run_udp(
    socket: Arc<UdpSocket>,
    pipeline: Arc<Mutex<Pipeline>>,
    expected_source: IpAddr,
    mut closed: watch::Receiver<bool>,
) {
    let mut buf = vec![0u8; MAX_WIRE_PACKET];
    let mut ticker = tokio::time::interval(POLL_INTERVAL);
    loop {
        tokio::select! {
            _ = closed.changed() => break,
            received = socket.recv_from(&mut buf) => {
                let Ok((len, source)) = received else { continue };
                if source.ip() == expected_source {
                    pipeline
                        .lock()
                        .unwrap()
                        .handle_datagram(&mut buf[..len], Instant::now());
                }
            }
            _ = ticker.tick() => pipeline.lock().unwrap().poll(Instant::now()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_usb_bulk(
    media_addr: SocketAddr,
    timeout: Duration,
    assemble_timeout: Duration,
    pipeline: Arc<Mutex<Pipeline>>,
    events: mpsc::UnboundedSender<ReceiverEvent>,
    closed_tx: watch::Sender<bool>,
    mut closed: watch::Receiver<bool>,
) {
    let mut stream = match tokio::time::timeout(timeout, TcpStream::connect(media_addr)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => {
            tracing::debug!(%err, "cannot connect to the usb bulk media port");
            let _ = events.send(ReceiverEvent::Disconnected(
                "the usb bulk media ended".into(),
            ));
            let _ = closed_tx.send(true);
            return;
        }
        Err(_) => {
            let _ = events.send(ReceiverEvent::Disconnected(
                "the usb bulk media timed out".into(),
            ));
            let _ = closed_tx.send(true);
            return;
        }
    };
    let _ = stream.set_nodelay(true);
    // Both the 10 ms poll task and this bulk read loop share `pipeline` and
    // therefore the same `Depacketizer` and `assemble_timeout`.
    tracing::debug!(?assemble_timeout, "usb bulk media connected");
    // G24: separate 10 ms poll task so `read_exact` is never cancelled mid-frame.
    {
        let poll_pipeline = pipeline.clone();
        let mut poll_closed = closed.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(POLL_INTERVAL);
            loop {
                tokio::select! {
                    _ = poll_closed.changed() => break,
                    _ = ticker.tick() => poll_pipeline.lock().unwrap().poll(Instant::now()),
                }
            }
        });
    }
    let mut len_buf = [0u8; 2];
    let mut buf = vec![0u8; MAX_WIRE_PACKET].into_boxed_slice();
    loop {
        tokio::select! {
            _ = closed.changed() => break,
            result = async {
                stream.read_exact(&mut len_buf).await?;
                let len = u16::from_be_bytes(len_buf) as usize;
                if len == 0 || len > buf.len() {
                    return Err(std::io::Error::new(ErrorKind::InvalidData, "invalid usb media length"));
                }
                stream.read_exact(&mut buf[..len]).await?;
                Ok::<usize, std::io::Error>(len)
            } => {
                match result {
                    Ok(len) => pipeline
                        .lock()
                        .unwrap()
                        .handle_datagram(&mut buf[..len], Instant::now()),
                    Err(err) => {
                        tracing::debug!(%err, "usb bulk media ended");
                        let _ = events.send(ReceiverEvent::Disconnected(
                            "the usb bulk media ended".into(),
                        ));
                        let _ = closed_tx.send(true);
                        break;
                    }
                }
            }
        }
    }
    let _ = closed_tx.send(true);
}

#[allow(clippy::too_many_arguments)]
async fn run_feedback(
    commands: mpsc::UnboundedSender<Message>,
    stats: Arc<Mutex<ReceiverStats>>,
    udp: Option<Arc<UdpSocket>>,
    destination: Option<SocketAddr>,
    session_id: u32,
    keys: Arc<Keys>,
    last_probe_t1: Arc<AtomicU64>,
    last_ping_t1: Arc<AtomicU64>,
    mut closed: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + FEEDBACK_INTERVAL,
        FEEDBACK_INTERVAL,
    );
    let mut ticks = 0u32;
    let mut probe_n = 0u32;
    let mut baseline = (0u64, 0u64);
    loop {
        tokio::select! {
            _ = closed.changed() => break,
            _ = ticker.tick() => {
                ticks += 1;
                let snapshot = stats.lock().unwrap().clone();
                let received = snapshot.packets_received - baseline.0;
                let lost = snapshot.packets_lost - baseline.1;
                baseline = (snapshot.packets_received, snapshot.packets_lost);
                let total = received + lost;
                let loss_permille = (lost * 1000).checked_div(total).unwrap_or(0) as u32;
                let _ = commands.send(Message::Feedback(Feedback {
                    rtt_us: snapshot.rtt_us,
                    loss_permille,
                    jitter_us: snapshot.jitter_us,
                    decode_us: snapshot.decode_us,
                    received_kbps: snapshot.bitrate_kbps,
                }));
                if !ticks.is_multiple_of(PROBE_EVERY_TICKS) {
                    continue;
                }
                match (&udp, destination) {
                    (Some(socket), Some(destination)) => {
                        probe_n = (probe_n + 1) & 0x7FFF_FFFF;
                        let header = Header {
                            kind: Kind::Probe,
                            session_id,
                            seq: PROBE_SEQ_BIT | probe_n,
                            frame_id: 0,
                            ts16: 0,
                            flags: 0,
                            frag_index: 0,
                        };
                        let raw = header.encode();
                        let epoch = keys.epoch.load(Ordering::Relaxed);
                        let t1 = monotonic_us();
                        let mut payload = t1.to_be_bytes().to_vec();
                        if keys
                            .r2s
                            .seal(&raw, &mut payload, DOMAIN_PROBE, epoch)
                            .is_ok()
                        {
                            last_probe_t1.store(t1, Ordering::Relaxed);
                            let mut datagram = Vec::with_capacity(HEADER_LEN + payload.len());
                            datagram.extend_from_slice(&raw);
                            datagram.extend_from_slice(&payload);
                            let _ = socket.send_to(&datagram, destination).await;
                        }
                    }
                    _ => {
                        let t1 = monotonic_us();
                        last_ping_t1.store(t1, Ordering::Relaxed);
                        let _ = commands.send(Message::Ping(Ping { t1 }));
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_control(
    mut reader: ReadHalf<TlsStream<TcpStream>>,
    mut records: RecordReader,
    pipeline: Option<Arc<Mutex<Pipeline>>>,
    events: mpsc::UnboundedSender<ReceiverEvent>,
    capture_sample: Arc<Mutex<Option<(u64, u64)>>>,
    last_probe_t1: Arc<AtomicU64>,
    last_ping_t1: Arc<AtomicU64>,
    keys: Arc<Keys>,
    closed_tx: watch::Sender<bool>,
    mut closed: watch::Receiver<bool>,
) {
    // G24: 10 ms depacketizer poll branch for USB/legacy-TCP media. Runs in its
    // own task so control record reads are never cancelled mid-record.
    if let Some(pipeline) = &pipeline {
        let poll_pipeline = pipeline.clone();
        let mut poll_closed = closed.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(POLL_INTERVAL);
            loop {
                tokio::select! {
                    _ = poll_closed.changed() => break,
                    _ = ticker.tick() => poll_pipeline.lock().unwrap().poll(Instant::now()),
                }
            }
        });
    }
    let reason = loop {
        tokio::select! {
            _ = closed.changed() => return,
            record = records.read(&mut reader) => {
                let (record_type, body) = match record {
                    Ok(record) => record,
                    Err(Error::Closed) => break "the phone closed the connection".to_string(),
                    Err(err) => break err.to_string(),
                };
                match record_type {
                    RECORD_CONTROL => match control::decode(body) {
                        Ok(Message::Pong(pong)) => {
                            if let Some(pipeline) = &pipeline {
                                pipeline.lock().unwrap().handle_pong(&pong);
                            }
                        }
                        Ok(Message::CameraState(state)) => {
                            let _ = events.send(ReceiverEvent::CameraState(state));
                        }
                        Ok(Message::AudioState(state)) => {
                            let _ = events.send(ReceiverEvent::AudioState(state));
                        }
                        Ok(Message::AudioInputs(inputs)) => {
                            let _ = events.send(ReceiverEvent::AudioInputs(inputs));
                        }
                        Ok(Message::Stats(stats)) => {
                            if let Some(capture) = stats.capture_us {
                                *capture_sample.lock().unwrap() = Some((capture, monotonic_us()));
                            }
                            let _ = events.send(ReceiverEvent::SenderStats(stats));
                        }
                        Ok(Message::StreamReady(ready)) => {
                            keys.epoch.fetch_add(1, Ordering::Relaxed);
                            *capture_sample.lock().unwrap() = None;
                            last_probe_t1.store(0, Ordering::Relaxed);
                            last_ping_t1.store(0, Ordering::Relaxed);
                            if let Some(pipeline) = &pipeline {
                                let mut pipeline = pipeline.lock().unwrap();
                                pipeline.session_id = ready.session_id;
                                pipeline.reset_clock();
                            }
                        }
                        Ok(Message::StreamStopped(stopped)) => {
                            let _ = events.send(ReceiverEvent::StreamStopped(stopped.reason));
                        }
                        Ok(Message::Error(err)) => {
                            let _ = events.send(ReceiverEvent::Error { code: err.code, message: err.message });
                        }
                        Ok(other) => tracing::debug!(?other, "ignoring an unexpected control message"),
                        Err(err) => tracing::debug!(%err, "ignoring an undecodable control message"),
                    },
                    RECORD_MEDIA => {
                        if let Some(pipeline) = &pipeline {
                            pipeline.lock().unwrap().handle_record(body, Instant::now());
                        }
                    }
                    other => tracing::debug!(other, "ignoring an unknown record type"),
                }
            }
        }
    };
    let _ = events.send(ReceiverEvent::Disconnected(reason));
    let _ = closed_tx.send(true);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio_frame(id: u16) -> Frame {
        Frame {
            id,
            ts16: id,
            flags: crate::packet::FLAG_KEY,
            data: vec![id as u8],
        }
    }

    #[tokio::test]
    async fn audio_queue_overflow_drops_oldest_and_close_wakes_consumer() {
        let (queue, mut receiver) = AudioQueue::new(4);
        for id in 0..6 {
            queue.push(audio_frame(id));
        }
        assert_eq!(queue.dropped(), 2);
        assert_eq!(receiver.len(), 4);
        for expected in 2..6 {
            let frame = receiver.recv().await.unwrap();
            assert_eq!(frame.id, expected);
        }
        assert!(receiver.try_recv().is_none());

        let notify = receiver.notify.clone();
        let waiter = tokio::spawn(async move {
            let frame = receiver.recv().await;
            (frame, notify)
        });
        tokio::task::yield_now().await;
        queue.close();
        let (frame, _) = waiter.await.unwrap();
        assert!(frame.is_none());
    }
}
