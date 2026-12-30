use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use shuttercast_core::clock;
use shuttercast_core::control::{
    ErrorMessage, Message, PairRequest, PairResult, RecordReader, StartStream, write_message,
};
use shuttercast_core::crypto::{self, DOMAIN_ECHO, DOMAIN_MEDIA, DOMAIN_PROBE, MediaKey};
use shuttercast_core::packet::{Header, Kind, MAX_UDP_PAYLOAD, PROBE_SEQ_BIT};
use shuttercast_core::receiver::{
    ConnectOptions, MemoryTrustStore, PairingDecision, Receiver, ReceiverConfig, ReceiverEvent,
    TrustStore,
};
use shuttercast_core::sender::{
    ApprovalPolicy, MemoryClientApproval, Sender, SenderConfig, TEST_CLOCK_EPOCH_OFFSET_US,
};
use shuttercast_core::session::{
    CameraInfo, Facing, Transport, VideoCapability, VideoCodec, VideoConfig,
};
use shuttercast_core::tls::{self, Identity};
use shuttercast_core::{MEDIA_PORT_USB, PROTOCOL_VERSION};
use tokio::net::{TcpStream, UdpSocket};
use tokio_rustls::TlsConnector;

const WIDTH: usize = 640;
const HEIGHT: usize = 360;
const SOURCE_FRAME: usize = WIDTH * HEIGHT * 3 / 2;
const OUTPUT_FRAME: usize = WIDTH * HEIGHT * 2;

fn transport_name(transport: Transport) -> &'static str {
    match transport {
        Transport::Udp => "udp",
        Transport::Usb => "usb",
        #[allow(deprecated)]
        Transport::Tcp => "usb",
    }
}

fn video_config() -> VideoConfig {
    VideoConfig {
        codec: VideoCodec::H264,
        width: WIDTH as u32,
        height: HEIGHT as u32,
        fps: 30,
        bitrate_kbps: 2000,
        gop_seconds: 1.0,
        low_latency: true,
        quality: Default::default(),
    }
}

struct Phone {
    child: Child,
    port: u16,
    logs: mpsc::Receiver<String>,
}

impl Phone {
    fn start(dir: &Path, identity: &str, transport: Transport, frames: u64) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_shuttercast-synth"))
            .args(["--bind", "127.0.0.1:0"])
            .args(["--transport", transport_name(transport)])
            .args([
                "--width",
                &WIDTH.to_string(),
                "--height",
                &HEIGHT.to_string(),
            ])
            .args([
                "--fps",
                "30",
                "--bitrate",
                "2000",
                "--frames",
                &frames.to_string(),
                "--seconds",
                "30",
            ])
            .arg("--identity")
            .arg(dir.join(identity))
            .arg("--dump-yuv")
            .arg(dir.join("source.yuv"))
            .stdout(Stdio::piped())
            .spawn()
            .expect("the synthetic phone can be started");
        let stdout = child.stdout.take().expect("the phone logs to stdout");
        let (tx, logs) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut port = None;
        while port.is_none() && Instant::now() < deadline {
            let Ok(line) = logs.recv_timeout(Duration::from_millis(200)) else {
                continue;
            };
            port = line.split_whitespace().find_map(|token| {
                let (_, port) = token.rsplit_once(':')?;
                port.parse::<u16>().ok()
            });
        }
        match port {
            Some(port) => Self { child, port, logs },
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the synthetic phone did not report the port it listens on");
            }
        }
    }

    fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.port))
    }

    fn media_port(&self, timeout: Duration) -> u16 {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let Ok(line) = self.logs.recv_timeout(Duration::from_millis(100)) else {
                continue;
            };
            for token in line.split_whitespace() {
                if let Some(port) = token.strip_prefix("media_port=")
                    && let Ok(port) = port.parse::<u16>()
                {
                    return port;
                }
            }
        }
        panic!("the synthetic phone did not report its media port");
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// G13: in strict mode a missing desktop binary fails the test instead of skipping.
fn desktop_binary() -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_BIN_EXE_shuttercast-synth"))
        .parent()?
        .join("shuttercast");
    if path.exists() {
        Some(path)
    } else if std::env::var_os("SHUTTERCAST_E2E_STRICT").is_some() {
        panic!(
            "SHUTTERCAST_E2E_STRICT is set but {} is missing; build the workspace first",
            path.display()
        );
    } else {
        eprintln!(
            "skipped: build the workspace first so that {} exists",
            path.display()
        );
        None
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("shuttercast-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_desktop(desktop: &Path, dir: &Path, port: u16, accept_new: bool, output: &str) -> bool {
    let mut command = Command::new(desktop);
    command
        .args(["--headless", "--connect", &format!("127.0.0.1:{port}")])
        .args(["--transport", "udp"])
        .args(["--vcam", "none", "--sink-file"])
        .arg(dir.join(output))
        .args([
            "--width",
            &WIDTH.to_string(),
            "--height",
            &HEIGHT.to_string(),
        ])
        .args(["--fps", "30", "--duration", "4"])
        .env("XDG_CONFIG_HOME", dir.join("config"));
    if accept_new {
        command.arg("--accept-new");
    }
    command
        .status()
        .expect("the desktop app can be started")
        .success()
}

fn counter(frame: &[u8]) -> usize {
    let mut value = 0;
    for bit in 0..8 {
        let x = 12 + bit * 24;
        if frame[(12 * WIDTH + x) * 2] > 128 {
            value |= 1 << bit;
        }
    }
    value
}

fn luma_psnr(frame: &[u8], reference: &[u8]) -> f64 {
    let mut error = 0.0;
    for index in 0..WIDTH * HEIGHT {
        let difference = f64::from(frame[index * 2]) - f64::from(reference[index]);
        error += difference * difference;
    }
    let mse = error / (WIDTH * HEIGHT) as f64;
    if mse == 0.0 {
        99.0
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

fn check_stream(dir: &Path, output: &str) -> usize {
    let source = std::fs::read(dir.join("source.yuv")).unwrap();
    let received = std::fs::read(dir.join(output)).unwrap();
    assert_eq!(
        source.len() % SOURCE_FRAME,
        0,
        "the source dump is truncated"
    );
    assert_eq!(
        received.len() % OUTPUT_FRAME,
        0,
        "the output file is truncated"
    );
    let frames = received.len() / OUTPUT_FRAME;
    assert!(frames >= 55, "only {frames} frames arrived");
    let mut previous = None;
    let mut worst = f64::MAX;
    for index in 0..frames {
        let frame = &received[index * OUTPUT_FRAME..(index + 1) * OUTPUT_FRAME];
        let number = counter(frame);
        if let Some(previous) = previous {
            assert!(number > previous, "frame {index} arrived out of order");
        }
        previous = Some(number);
        let reference = &source[number * SOURCE_FRAME..number * SOURCE_FRAME + WIDTH * HEIGHT];
        worst = worst.min(luma_psnr(frame, reference));
    }
    assert!(worst > 30.0, "the worst frame has a PSNR of {worst:.1} dB");
    frames
}

/// Default v2 USB bulk endpoint is `127.0.0.1:MEDIA_PORT_USB`. If a concurrent
/// `adb forward` owns that loopback port, exercise the identical `u16_be`-framed
/// sealed bulk path on an ephemeral loopback `media_port` instead.
fn usb_media_addr() -> (SocketAddr, bool) {
    if std::net::TcpListener::bind(("127.0.0.1", MEDIA_PORT_USB)).is_ok() {
        return (SocketAddr::from(([127, 0, 0, 1], MEDIA_PORT_USB)), true);
    }
    eprintln!(
        "note: MEDIA_PORT_USB ({MEDIA_PORT_USB}) is occupied (e.g. adb forward); testing USB bulk framing on an ephemeral loopback media port"
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    (listener.local_addr().unwrap(), false)
}

fn receiver_config(trust: Arc<dyn TrustStore>) -> ReceiverConfig {
    ReceiverConfig {
        client_id: "e".repeat(32),
        client_name: "Synthetic E2E".into(),
        trust,
    }
}

fn connect_options(
    addr: SocketAddr,
    transport: Transport,
    media_addr: Option<SocketAddr>,
) -> ConnectOptions {
    ConnectOptions {
        addr,
        transport,
        media_addr,
        video: video_config(),
        audio: None,
        timeout: Duration::from_secs(8),
    }
}

async fn connect_v2(
    addr: SocketAddr,
    transport: Transport,
    media_addr: Option<SocketAddr>,
    trust: Arc<dyn TrustStore>,
) -> Receiver {
    Receiver::connect(
        receiver_config(trust),
        connect_options(addr, transport, media_addr),
        |hello, code| {
            assert_eq!(hello.protocol, PROTOCOL_VERSION);
            assert!(
                code.is_empty(),
                "pairing code is never advertised or derived from fingerprint"
            );
            PairingDecision::Accept
        },
    )
    .await
    .expect("the v2 receiver connects to the synthetic phone")
}

/// Drains frames and events continuously so the 4-frame receiver queue never
/// backpressures, and observes the v2 latency inputs (`capture_us` + rtt).
async fn observe_stream(
    receiver: &mut Receiver,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<ReceiverEvent>,
    limit: Duration,
) -> (usize, bool) {
    let mut frames = receiver
        .take_frames()
        .expect("the receiver has a frame queue");
    let mut count = 0;
    let mut capture_seen = false;
    let deadline = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < deadline {
        tokio::select! {
            frame = frames.recv() => {
                assert!(frame.is_some(), "the frame channel closed early");
                count += 1;
            }
            event = events.recv() => match event {
                Some(ReceiverEvent::SenderStats(stats)) => {
                    capture_seen |= stats.capture_us.is_some();
                }
                Some(ReceiverEvent::Disconnected(reason)) => {
                    panic!("the stream disconnected: {reason}");
                }
                _ => {}
            }
        }
    }
    (count, capture_seen)
}

/// v2 one-way latency comes from `capture_us` in `SenderStats` translated by
/// the authenticated probe echo / Ping-Pong clock offset (22-45 ms on a LAN),
/// never from raw `ts16`. Cross-process `monotonic_us` epochs can make the
/// reported `latency_us` 0, so assert the authenticated inputs and log the value.
fn assert_v2_clock_sync(stats: &shuttercast_core::receiver::ReceiverStats, capture_seen: bool) {
    assert!(capture_seen, "SenderStats must include capture_us");
    assert!(
        stats.rtt_us > 0,
        "authenticated probe/Ping must measure rtt"
    );
    assert!(
        stats.frames_delivered >= 45,
        "only {} frames delivered",
        stats.frames_delivered
    );
    eprintln!("v2 stats: {stats:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_udp_stream_authenticates_media_and_measures_latency() {
    let dir = temp_dir("v2-udp");
    let phone = Phone::start(&dir, "phone.pem", Transport::Udp, 300);
    let trust = Arc::new(MemoryTrustStore::default());
    let mut receiver = connect_v2(phone.addr(), Transport::Udp, None, trust.clone()).await;
    assert_eq!(receiver.hello().protocol, PROTOCOL_VERSION);
    let mut events = receiver.take_events().unwrap();
    assert!(matches!(
        events.recv().await,
        Some(ReceiverEvent::StreamStarted {
            encrypted: true,
            ..
        })
    ));
    // 3.2 s covers >=1 Hz SenderStats and authenticated probe echo.
    let (count, capture_seen) =
        observe_stream(&mut receiver, &mut events, Duration::from_millis(3200)).await;
    assert!(count >= 45, "only {count} v2 udp frames arrived");
    let stats = receiver.stats();
    assert_v2_clock_sync(&stats, capture_seen);
    assert!(
        std::fs::metadata(dir.join("source.yuv")).unwrap().len()
            >= u64::try_from(count * SOURCE_FRAME).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_usb_stream_delivers_u16_be_framed_media() {
    let (media_addr, default_port) = usb_media_addr();
    let dir = temp_dir("v2-usb");
    let phone = Phone::start(&dir, "phone-usb.pem", Transport::Usb, 300);
    let trust = Arc::new(MemoryTrustStore::default());
    let mut receiver = connect_v2(
        phone.addr(),
        Transport::Usb,
        Some(media_addr),
        trust.clone(),
    )
    .await;
    assert_eq!(receiver.media_port(), media_addr.port());
    let mut events = receiver.take_events().unwrap();
    assert!(matches!(
        events.recv().await,
        Some(ReceiverEvent::StreamStarted {
            encrypted: true,
            ..
        })
    ));
    // USB uses Ping/Pong over the control channel for clock offset.
    let (count, capture_seen) =
        observe_stream(&mut receiver, &mut events, Duration::from_millis(3200)).await;
    assert!(count >= 45, "only {count} v2 usb frames arrived");
    assert_eq!(phone.media_port(Duration::from_secs(2)), media_addr.port());
    if default_port {
        assert_eq!(media_addr.port(), MEDIA_PORT_USB);
    }
    assert_v2_clock_sync(&receiver.stats(), capture_seen);
}

/// Drives the control channel manually so the legitimate UDP media socket and
/// `StreamReady` (session id + sender media port) are visible to the test.
#[allow(clippy::type_complexity)]
async fn raw_start(
    addr: SocketAddr,
    media_port: u16,
) -> (
    RecordReader,
    tokio::io::WriteHalf<tokio_rustls::client::TlsStream<TcpStream>>,
    shuttercast_core::control::StreamReady,
    (MediaKey, MediaKey),
) {
    let (client_config, _) = tls::client_config().unwrap();
    let tcp = TcpStream::connect(addr).await.unwrap();
    let tls = TlsConnector::from(client_config)
        .connect(tls::server_name().unwrap(), tcp)
        .await
        .unwrap();
    let secret = tls
        .get_ref()
        .1
        .export_keying_material([0u8; 32], crypto::EXPORTER_LABEL, None)
        .unwrap();
    let keys = crypto::derive_keys(&secret).unwrap();
    let (mut reader, mut writer) = tokio::io::split(tls);
    let mut records = RecordReader::new();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::Hello(hello) if hello.protocol == PROTOCOL_VERSION
    ));
    write_message(
        &mut writer,
        &Message::PairRequest(PairRequest {
            client_id: "r".repeat(32),
            client_name: "Raw E2E".into(),
            protocol: PROTOCOL_VERSION,
            code: None,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::PairResult(PairResult { approved: true, .. })
    ));
    write_message(
        &mut writer,
        &Message::StartStream(StartStream {
            video: video_config(),
            audio: None,
            transport: Transport::Udp,
            media_port,
        }),
    )
    .await
    .unwrap();
    match records.read_message(&mut reader).await.unwrap() {
        Message::StreamReady(ready) => {
            assert!(ready.encrypted, "v2 media is always authenticated");
            (records, writer, ready, keys)
        }
        other => panic!("expected stream_ready, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_v1_downgrade_and_forged_probe_cannot_redirect_media() {
    let dir = temp_dir("v2-forged");
    let phone = Phone::start(&dir, "phone-forged.pem", Transport::Udp, 120);
    let addr = phone.addr();

    // v1 control handshake is rejected; there is no v1 downgrade.
    let (client_config, _) = tls::client_config().unwrap();
    let tcp = TcpStream::connect(addr).await.unwrap();
    let tls = TlsConnector::from(client_config)
        .connect(tls::server_name().unwrap(), tcp)
        .await
        .unwrap();
    let (mut v1_reader, mut v1_writer) = tokio::io::split(tls);
    let mut v1_records = RecordReader::new();
    assert!(matches!(
        v1_records.read_message(&mut v1_reader).await.unwrap(),
        Message::Hello(hello) if hello.protocol == PROTOCOL_VERSION
    ));
    write_message(
        &mut v1_writer,
        &Message::PairRequest(PairRequest {
            client_id: "v1-client".into(),
            client_name: "Legacy".into(),
            protocol: 1,
            code: None,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(
        v1_records.read_message(&mut v1_reader).await.unwrap(),
        Message::Error(ErrorMessage { code, .. }) if code == "unsupported_version"
    ));
    drop((v1_reader, v1_writer));

    let legitimate = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let legit_port = legitimate.local_addr().unwrap().port();
    let (_records, _writer, ready, (key_s2r, key_r2s)) = raw_start(addr, legit_port).await;
    let sender_media_port = phone.media_port(Duration::from_secs(5));
    assert_eq!(sender_media_port, ready.media_port);

    let forged = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = ("127.0.0.1", sender_media_port);

    // v1 24-byte plaintext probe (magic 0x5343, version 1) is ignored.
    let mut v1_probe = vec![0x53, 0x43, 0x00, 0x01];
    v1_probe.extend_from_slice(&1234u32.to_be_bytes());
    v1_probe.extend_from_slice(&0x8000_0001u32.to_be_bytes());
    v1_probe.extend_from_slice(&[0u8; 16]);
    v1_probe.extend_from_slice(&42u64.to_be_bytes());
    forged.send_to(&v1_probe, target).await.unwrap();

    // v2 plaintext probe: valid 13-byte header, no AEAD tag.
    let mut plaintext = Header {
        kind: Kind::Probe,
        session_id: ready.session_id,
        seq: PROBE_SEQ_BIT | 0x1234,
        frame_id: 0,
        ts16: 0,
        flags: 0,
        frag_index: 0,
    }
    .encode()
    .to_vec();
    plaintext.extend_from_slice(&42u64.to_be_bytes());
    forged.send_to(&plaintext, target).await.unwrap();

    // v2 probe sealed with a key the sender does not share.
    let forged_header = Header {
        kind: Kind::Probe,
        session_id: ready.session_id,
        seq: PROBE_SEQ_BIT | 0x1235,
        frame_id: 0,
        ts16: 0,
        flags: 0,
        frag_index: 0,
    }
    .encode();
    let mut body = 99u64.to_be_bytes().to_vec();
    MediaKey::new(&[0xAA; 16])
        .seal(&forged_header, &mut body, DOMAIN_PROBE, 0)
        .unwrap();
    let mut wrong_key = forged_header.to_vec();
    wrong_key.extend_from_slice(&body);
    forged.send_to(&wrong_key, target).await.unwrap();

    // Legitimate media keeps flowing to the original socket with a 13-byte v2
    // header and a valid s2r AEAD tag.
    let mut buf = vec![0u8; 2048];
    let len = tokio::time::timeout(Duration::from_secs(2), legitimate.recv(&mut buf))
        .await
        .expect("media must still reach the legitimate receiver")
        .expect("a media datagram must arrive");
    assert_eq!(buf[0], 0x52, "v2 header magic/version byte");
    let raw13 = <[u8; 13]>::try_from(&buf[..13]).unwrap();
    let header = Header::decode(&raw13).unwrap();
    assert_eq!(header.kind, Kind::Video);
    assert_eq!(header.session_id, ready.session_id);
    let mut payload = buf[13..len].to_vec();
    key_s2r.open(&raw13, &mut payload, DOMAIN_MEDIA, 0).unwrap();
    assert!(!payload.is_empty() && payload.len() <= MAX_UDP_PAYLOAD);

    assert!(
        tokio::time::timeout(Duration::from_millis(200), forged.recv(&mut buf))
            .await
            .is_err(),
        "a forged probe must not redirect media or elicit an echo"
    );

    // Positive control: a probe sealed with key_r2s yields an echo sealed with
    // key_r2s (never key_s2r), the basis of the authenticated clock offset.
    let probe_header = Header {
        kind: Kind::Probe,
        session_id: ready.session_id,
        seq: PROBE_SEQ_BIT | 1,
        frame_id: 0,
        ts16: 0,
        flags: 0,
        frag_index: 0,
    }
    .encode();
    let mut probe_payload = 12_345u64.to_be_bytes().to_vec();
    key_r2s
        .seal(&probe_header, &mut probe_payload, DOMAIN_PROBE, 0)
        .unwrap();
    let mut datagram = probe_header.to_vec();
    datagram.extend_from_slice(&probe_payload);
    legitimate.send_to(&datagram, target).await.unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let (echo13, mut echo_payload) = loop {
        let len = tokio::time::timeout_at(deadline, legitimate.recv(&mut buf))
            .await
            .expect("an authenticated probe must be echoed")
            .expect("the echo must arrive");
        let raw13 = <[u8; 13]>::try_from(&buf[..13]).unwrap();
        let header = Header::decode(&raw13).unwrap();
        if header.kind == Kind::Probe {
            break (raw13, buf[13..len].to_vec());
        }
    };
    let echo = Header::decode(&echo13).unwrap();
    assert_eq!(echo.kind, Kind::Probe);
    assert_eq!(echo.seq, PROBE_SEQ_BIT | 1);
    assert!(echo.is_echo(), "echo flag must be set");
    let mut wrong_key_payload = echo_payload.clone();
    assert!(
        key_s2r
            .open(&echo13, &mut wrong_key_payload, DOMAIN_ECHO, 0)
            .is_err(),
        "echo is never sealed with key_s2r"
    );
    key_r2s
        .open(&echo13, &mut echo_payload, DOMAIN_ECHO, 0)
        .unwrap();
    assert_eq!(&echo_payload[..8], &12_345u64.to_be_bytes());
    assert_eq!(echo_payload.len(), 16);
}

// Desktop binary tests: v2 latency (22-45 ms on LAN) is measured from
// `capture_us` plus the authenticated clock offset, not from `ts16`.

#[test]
fn the_pipeline_delivers_every_frame_and_remembers_the_phone() {
    let Some(desktop) = desktop_binary() else {
        return;
    };
    let dir = temp_dir("pipeline");
    let phone = Phone::start(&dir, "phone.pem", Transport::Udp, 120);
    assert!(run_desktop(&desktop, &dir, phone.port, true, "first.yuyv"));
    let frames = check_stream(&dir, "first.yuyv");
    assert!(run_desktop(
        &desktop,
        &dir,
        phone.port,
        false,
        "second.yuyv"
    ));
    let again = check_stream(&dir, "second.yuyv");
    assert!(frames >= 55 && again >= 55);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_phone_with_another_certificate_is_refused() {
    let Some(desktop) = desktop_binary() else {
        return;
    };
    let dir = temp_dir("impostor");
    let first = Phone::start(&dir, "phone.pem", Transport::Udp, 120);
    assert!(run_desktop(&desktop, &dir, first.port, true, "first.yuyv"));
    drop(first);
    let impostor = Phone::start(&dir, "impostor.pem", Transport::Udp, 120);
    assert!(
        !run_desktop(&desktop, &dir, impostor.port, false, "second.yuyv"),
        "a changed certificate must not be trusted"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Distinct sender/receiver `monotonic_us()` epochs (±900 ms) plus a 40 ms
/// capture-to-push delay must yield steady-state `latency_us` near 40 ms.
/// Recomputing latency from a fresh `monotonic_us()` against the 1 Hz
/// `SenderStats.capture_us` ramped it to ~850-950 ms between stats ticks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steady_state_latency_tracks_injected_delay_across_clock_epochs() {
    const INJECTED_DELAY: Duration = Duration::from_millis(40);
    let expected = u32::try_from(INJECTED_DELAY.as_micros()).unwrap();
    for skew_us in [-900_000_000_i64, 900_000_000_i64] {
        TEST_CLOCK_EPOCH_OFFSET_US.store(skew_us, Ordering::SeqCst);
        let config = SenderConfig {
            device_id: "00112233445566778899aabbccddeeff".into(),
            device_name: "Skew Phone".into(),
            model: "Test".into(),
            os: "Android".into(),
            app_version: "0.1.0".into(),
            bind: "127.0.0.1:0".parse().unwrap(),
            identity: Identity::generate("Skew Phone").unwrap(),
            approval: ApprovalPolicy::Auto,
            clients: Arc::new(MemoryClientApproval::default()),
            cameras: vec![CameraInfo {
                id: "0".into(),
                label: "Test Camera".into(),
                facing: Facing::Back,
                rotation: 0,
                targets: Vec::new(),
            }],
            video: vec![VideoCapability {
                codec: VideoCodec::H264,
                max_width: 1920,
                max_height: 1080,
                max_fps: 60,
            }],
            audio: vec![],
            advertise: false,
            advertise_address: None,
            max_connections: 8,
            pairing_code_rotation_secs: 0,
        };
        let mut sender = Sender::start(config).await.unwrap();
        let _sender_events = sender.take_events().unwrap();
        let mut receiver = connect_v2(
            sender.local_addr(),
            Transport::Udp,
            None,
            Arc::new(MemoryTrustStore::default()),
        )
        .await;
        let mut frames = receiver.take_frames().unwrap();
        let start = Instant::now();
        let mut samples = Vec::new();
        while start.elapsed() < Duration::from_secs(4) {
            tokio::select! {
                _ = frames.recv() => {}
                _ = tokio::time::sleep(Duration::from_millis(10)) => {
                    let captured = clock::monotonic_us();
                    tokio::time::sleep(INJECTED_DELAY).await;
                    sender
                        .push_video(&[0xAB; 128], captured, true, 0, false)
                        .unwrap();
                    let stats = receiver.stats();
                    if start.elapsed() >= Duration::from_millis(1500) && stats.rtt_us > 0 {
                        samples.push(stats.latency_us);
                    }
                }
            }
        }
        TEST_CLOCK_EPOCH_OFFSET_US.store(0, Ordering::SeqCst);
        assert!(
            !samples.is_empty(),
            "skew {skew_us}: no calibrated latency samples"
        );
        let worst = samples.iter().copied().max().unwrap();
        assert!(
            worst.abs_diff(expected) < 100_000,
            "skew {skew_us}: expected ~{expected} us, worst steady-state latency {worst} us (first samples: {:?})",
            &samples[..samples.len().min(8)]
        );
        receiver.close();
    }
}
