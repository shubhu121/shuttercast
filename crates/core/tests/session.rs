use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use shuttercast_core::PROTOCOL_VERSION;
use shuttercast_core::control::{
    self, AudioInputInfo, AudioInputs, AudioState, CameraState, Feedback, Hello, Message,
    PairRequest, PairResult, RecordReader, StartStream, StreamReady, write_message,
};
use shuttercast_core::crypto::{self, DOMAIN_MEDIA, MediaKey};
use shuttercast_core::packet::{
    FLAG_ECHO, FLAG_KEY, FLAG_MARKER, Header, Kind, MAX_UDP_PAYLOAD, PROBE_SEQ_BIT,
};
use shuttercast_core::receiver::{
    ConnectOptions, MemoryTrustStore, PairingDecision, Receiver, ReceiverConfig, ReceiverEvent,
    TrustStore,
};
use shuttercast_core::sender::{
    ApprovalPolicy, MemoryClientApproval, Sender, SenderConfig, SenderEvent,
    TEST_CLOCK_EPOCH_OFFSET_US, TEST_USB_SEQ_CEILING,
};
use shuttercast_core::session::{
    AudioCapability, AudioCodec, AudioConfig, Transport, VideoCapability, VideoCodec, VideoConfig,
};
use shuttercast_core::tls::{self, Identity};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream as ClientTlsStream;

const DEVICE_ID: &str = "00112233445566778899aabbccddeeff";
/// 7-byte SPS prefix: 4-byte start code (escaped NULs) + "sps".
const SPS: &[u8] = b"\0\0\0\x01sps";

fn video_config() -> VideoConfig {
    VideoConfig {
        codec: VideoCodec::H264,
        width: 640,
        height: 360,
        fps: 30,
        bitrate_kbps: 2000,
        gop_seconds: 1.0,
        low_latency: true,
        quality: Default::default(),
    }
}

async fn start_sender(identity: Identity, approval: ApprovalPolicy) -> Sender {
    start_sender_with(identity, approval, 8, 0).await
}

fn audio_capability() -> AudioCapability {
    AudioCapability {
        codec: AudioCodec::Opus,
        sample_rate: 48_000,
        channels: 1,
    }
}

fn audio_config(bitrate_kbps: u32) -> AudioConfig {
    AudioConfig {
        codec: AudioCodec::Opus,
        sample_rate: 48_000,
        channels: 1,
        bitrate_kbps,
    }
}

async fn start_sender_with(
    identity: Identity,
    approval: ApprovalPolicy,
    max_connections: usize,
    pairing_code_rotation_secs: u64,
) -> Sender {
    start_sender_with_audio(
        identity,
        approval,
        max_connections,
        pairing_code_rotation_secs,
        vec![],
    )
    .await
}

async fn start_sender_with_audio(
    identity: Identity,
    approval: ApprovalPolicy,
    max_connections: usize,
    pairing_code_rotation_secs: u64,
    audio: Vec<AudioCapability>,
) -> Sender {
    let config = SenderConfig {
        device_id: DEVICE_ID.into(),
        device_name: "Test Phone".into(),
        model: "Test".into(),
        os: "Android 16".into(),
        app_version: "0.1.0".into(),
        bind: "127.0.0.1:0".parse().unwrap(),
        identity,
        approval,
        clients: Arc::new(MemoryClientApproval::default()),
        cameras: vec![],
        video: vec![VideoCapability {
            codec: VideoCodec::H264,
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
        }],
        audio,
        advertise: false,
        advertise_address: None,
        max_connections,
        pairing_code_rotation_secs,
    };
    Sender::start(config).await.unwrap()
}

async fn start_audio_sender(identity: Identity, approval: ApprovalPolicy) -> Sender {
    start_sender_with_audio(identity, approval, 8, 0, vec![audio_capability()]).await
}

fn receiver_config(trust: Arc<dyn TrustStore>) -> ReceiverConfig {
    ReceiverConfig {
        client_id: "a".repeat(32),
        client_name: "Test Workstation".into(),
        trust,
    }
}

fn options(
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
        timeout: Duration::from_secs(5),
    }
}

/// Unique loopback port for USB bulk tests so parallel tests never contend on :4748.
fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn usb_addr() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], free_port()))
}

async fn next_event(events: &mut tokio::sync::mpsc::UnboundedReceiver<SenderEvent>) -> SenderEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("the sender should emit an event")
        .expect("the event channel should stay open")
}

async fn wait_receiver_event(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<ReceiverEvent>,
    mut predicate: impl FnMut(&ReceiverEvent) -> bool,
) -> ReceiverEvent {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("the receiver should emit an event")
            .expect("the event channel should stay open");
        if predicate(&event) {
            return event;
        }
    }
}

/// Drives the control channel manually to inspect `StreamReady` and media ports.
async fn raw_start(
    sender: &Sender,
    transport: Transport,
    media_port: u16,
) -> (
    RecordReader,
    tokio::io::WriteHalf<ClientTlsStream<TcpStream>>,
    StreamReady,
) {
    let (client_config, _) = tls::client_config().unwrap();
    let tcp = TcpStream::connect(sender.local_addr()).await.unwrap();
    let tls = TlsConnector::from(client_config)
        .connect(tls::server_name().unwrap(), tcp)
        .await
        .unwrap();
    let (mut reader, mut writer) = tokio::io::split(tls);
    let mut records = RecordReader::new();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::Hello(hello) if hello.protocol == PROTOCOL_VERSION
    ));
    write_message(
        &mut writer,
        &Message::PairRequest(PairRequest {
            client_id: "b".repeat(32),
            client_name: "Raw Client".into(),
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
            transport,
            media_port,
        }),
    )
    .await
    .unwrap();
    match records.read_message(&mut reader).await.unwrap() {
        Message::StreamReady(ready) => {
            assert!(ready.encrypted);
            (records, writer, ready)
        }
        other => panic!("expected stream_ready, got {other:?}"),
    }
}

async fn round_trip(transport: Transport) {
    let media_addr = match transport {
        Transport::Udp => None,
        Transport::Usb => Some(usb_addr()),
        #[allow(deprecated)]
        Transport::Tcp => unreachable!("legacy TCP alias deserializes as Usb in v2"),
    };
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    sender.set_codec_config(SPS.to_vec());
    let mut events = sender.take_events().unwrap();
    let trust = Arc::new(MemoryTrustStore::default());
    let mut receiver = Receiver::connect(
        receiver_config(trust.clone()),
        options(sender.local_addr(), transport, media_addr),
        |hello, code| {
            assert_eq!(hello.device_name, "Test Phone");
            assert!(
                code.is_empty(),
                "pairing code is never advertised or derived from fingerprint"
            );
            PairingDecision::Accept
        },
    )
    .await
    .unwrap();
    assert_eq!(receiver.hello().device_id, DEVICE_ID);
    assert_eq!(
        trust.pinned_fingerprint(DEVICE_ID),
        Some(sender.fingerprint())
    );
    let mut frames = receiver.take_frames().unwrap();
    let mut receiver_events = receiver.take_events().unwrap();
    assert!(matches!(
        receiver_events.recv().await,
        Some(ReceiverEvent::StreamStarted {
            encrypted: true,
            ..
        })
    ));

    let started = next_event(&mut events).await;
    assert!(matches!(started, SenderEvent::ClientConnected { .. }));
    let started = next_event(&mut events).await;
    assert!(matches!(started, SenderEvent::StreamStarted(_, None)));

    let sizes = [10usize, 1200, 5000, 70_000, 1];
    for (index, size) in sizes.iter().enumerate() {
        let data: Vec<u8> = (0..*size).map(|byte| (byte % 251) as u8).collect();
        let keyframe = index == 0;
        sender
            .push_video(&data, index as u64 * 33_333, keyframe, 90, index == 2)
            .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(5), frames.recv())
            .await
            .expect("a frame should arrive")
            .expect("the frame channel should stay open");
        assert_eq!(
            frame.data.len(),
            size + if keyframe { SPS.len() } else { 0 }
        );
        assert!(frame.data.ends_with(&data));
        assert_eq!(frame.is_key(), keyframe);
        assert_eq!(frame.has_config(), keyframe);
        assert_eq!(frame.rotation(), 90);
        assert_eq!(frame.is_mirror(), index == 2);
    }

    tokio::time::sleep(Duration::from_millis(1300)).await;
    let stats = receiver.stats();
    assert_eq!(stats.frames_delivered, sizes.len() as u64);
    assert_eq!(stats.packets_lost, 0);
    assert!(
        stats.rtt_us > 0,
        "a probe or Ping should have measured the rtt"
    );

    receiver.close();
    let stopped = next_event(&mut events).await;
    assert_eq!(stopped, SenderEvent::StreamStopped);
    let disconnected = next_event(&mut events).await;
    assert_eq!(disconnected, SenderEvent::ClientDisconnected);
    assert!(!sender.is_streaming());
}

#[tokio::test(flavor = "multi_thread")]
async fn udp_stream_round_trip() {
    round_trip(Transport::Udp).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn usb_stream_round_trip() {
    round_trip(Transport::Usb).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pinned_device_is_accepted_without_confirmation() {
    let sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let trust = Arc::new(MemoryTrustStore::default());
    let first = Receiver::connect(
        receiver_config(trust.clone()),
        options(sender.local_addr(), Transport::Usb, Some(usb_addr())),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    drop(first);
    let second = Receiver::connect(
        receiver_config(trust),
        options(sender.local_addr(), Transport::Usb, Some(usb_addr())),
        |_, _| panic!("a pinned device must not ask for confirmation again"),
    )
    .await;
    assert!(second.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_certificate_is_refused() {
    let first = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let trust = Arc::new(MemoryTrustStore::default());
    let receiver = Receiver::connect(
        receiver_config(trust.clone()),
        options(sender_addr(&first), Transport::Usb, Some(usb_addr())),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    drop(receiver);
    drop(first);

    let impostor = start_sender(
        Identity::generate("Shuttercast Impostor").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let result = Receiver::connect(
        receiver_config(trust),
        options(sender_addr(&impostor), Transport::Usb, Some(usb_addr())),
        |_, _| panic!("the certificate changed, confirmation must not be offered"),
    )
    .await;
    assert!(matches!(result, Err(shuttercast_core::Error::Untrusted)));
}

fn sender_addr(sender: &Sender) -> SocketAddr {
    sender.local_addr()
}

#[tokio::test(flavor = "multi_thread")]
async fn declining_the_code_stops_the_connection() {
    let sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let trust = Arc::new(MemoryTrustStore::default());
    let result = Receiver::connect(
        receiver_config(trust.clone()),
        options(sender.local_addr(), Transport::Usb, Some(usb_addr())),
        |_, _| PairingDecision::Reject,
    )
    .await;
    assert!(matches!(
        result,
        Err(shuttercast_core::Error::PairingRejected(_))
    ));
    assert_eq!(trust.pinned_fingerprint(DEVICE_ID), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_phone_can_decline_a_client() {
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Ask(Arc::new(|request| {
            assert_eq!(request.client_name, "Test Workstation");
            false
        })),
    )
    .await;
    let mut events = sender.take_events().unwrap();
    let result = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        options(sender.local_addr(), Transport::Usb, Some(usb_addr())),
        |_, _| PairingDecision::Accept,
    )
    .await;
    assert!(matches!(
        result,
        Err(shuttercast_core::Error::PairingRejected(_))
    ));
    assert!(events.try_recv().is_err());
    assert!(!sender.is_streaming());
}

#[tokio::test(flavor = "multi_thread")]
async fn feedback_lowers_the_encoder_bitrate() {
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let mut events = sender.take_events().unwrap();
    let receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        options(sender.local_addr(), Transport::Udp, None),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    assert!(matches!(
        next_event(&mut events).await,
        SenderEvent::ClientConnected { .. }
    ));
    assert!(matches!(
        next_event(&mut events).await,
        SenderEvent::StreamStarted(_, _)
    ));
    receiver
        .send(Message::Feedback(Feedback {
            rtt_us: 1000,
            loss_permille: 200,
            jitter_us: 0,
            decode_us: 0,
            received_kbps: 1900,
        }))
        .unwrap();
    assert_eq!(
        next_event(&mut events).await,
        SenderEvent::BitrateChanged(1700)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn backpressure_asks_the_encoder_for_a_keyframe() {
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let mut events = sender.take_events().unwrap();
    let receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        options(sender.local_addr(), Transport::Udp, None),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    assert!(matches!(
        next_event(&mut events).await,
        SenderEvent::ClientConnected { .. }
    ));
    assert!(matches!(
        next_event(&mut events).await,
        SenderEvent::StreamStarted(_, _)
    ));

    let mut requested = false;
    for index in 0..200u64 {
        sender
            .push_video(&[index as u8; 64], index * 1000, index == 0, 0, false)
            .unwrap();
        while let Ok(event) = events.try_recv() {
            if event == SenderEvent::KeyframeRequested {
                requested = true;
            }
        }
        if requested {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(requested, "the receiver should ask for a keyframe");
    assert!(receiver.stats().keyframes_requested > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_receiver_learns_about_a_closed_connection() {
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let mut receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        options(sender.local_addr(), Transport::Udp, None),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    let mut receiver_events = receiver.take_events().unwrap();
    assert!(matches!(
        receiver_events.recv().await,
        Some(ReceiverEvent::StreamStarted {
            encrypted: true,
            ..
        })
    ));
    sender.stop();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, receiver_events.recv())
            .await
            .expect("the receiver should notice the shutdown")
            .expect("an event should arrive");
        if matches!(event, ReceiverEvent::Disconnected(_)) {
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pushing_without_a_stream_is_an_error() {
    let sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    assert!(matches!(
        sender.push_video(&[1, 2, 3], 0, true, 0, false),
        Err(shuttercast_core::Error::NotStreaming)
    ));
    assert_eq!(sender.pairing_code().len(), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn camera_state_is_pushed_to_the_receiver_in_order() {
    let sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let mut receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        options(sender.local_addr(), Transport::Udp, None),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    let mut events = receiver.take_events().unwrap();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the stream should start")
            .expect("the event channel should stay open");
        if matches!(event, ReceiverEvent::StreamStarted { .. }) {
            break;
        }
    }
    let states = [
        CameraState {
            camera_id: "1".into(),
            rotation: 0,
            mirror: false,
            torch: true,
            zoom: 1.0,
        },
        CameraState {
            camera_id: "1".into(),
            rotation: 0,
            mirror: false,
            torch: false,
            zoom: 1.0,
        },
    ];
    for state in &states {
        assert!(sender.send_camera_state(state.clone()));
    }
    let mut seen = Vec::new();
    while seen.len() < states.len() {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("camera state should arrive")
            .expect("the event channel should stay open");
        if let ReceiverEvent::CameraState(state) = event {
            seen.push(state);
        }
    }
    assert_eq!(seen, states);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_skips_pairing_gets_no_stream() {
    use shuttercast_core::control::write_message;
    use shuttercast_core::tls;
    use tokio_rustls::TlsConnector;

    let sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Ask(Arc::new(|_| false)),
    )
    .await;
    let (client_config, _) = tls::client_config().unwrap();
    let tcp = tokio::net::TcpStream::connect(sender.local_addr())
        .await
        .unwrap();
    let tls = TlsConnector::from(client_config)
        .connect(tls::server_name().unwrap(), tcp)
        .await
        .unwrap();
    let (mut reader, mut writer) = tokio::io::split(tls);
    let mut records = RecordReader::new();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::Hello(_)
    ));
    let start = StartStream {
        video: video_config(),
        audio: None,
        transport: Transport::Usb,
        media_port: 0,
    };
    write_message(&mut writer, &Message::StartStream(start))
        .await
        .unwrap();
    let reply = records.read_message(&mut reader).await.unwrap();
    assert!(
        matches!(reply, Message::Error(ref error) if error.code == "not_paired"),
        "{reply:?}"
    );
    assert!(matches!(
        records.read_message(&mut reader).await,
        Err(shuttercast_core::Error::Closed)
    ));
    assert!(!sender.is_streaming());
}

async fn wait_for_disconnect(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<ReceiverEvent>,
) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Some(ReceiverEvent::Disconnected(_))) => return true,
            Ok(Some(_)) => continue,
            _ => return false,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_cannot_disturb_a_stream_but_a_paired_client_takes_over() {
    use shuttercast_core::tls;
    use tokio_rustls::TlsConnector;

    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let _sender_events = sender.take_events().unwrap();
    let trust = Arc::new(MemoryTrustStore::default());
    let mut first = Receiver::connect(
        receiver_config(trust.clone()),
        options(sender.local_addr(), Transport::Usb, Some(usb_addr())),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    let mut first_events = first.take_events().unwrap();
    assert!(matches!(
        first_events.recv().await,
        Some(ReceiverEvent::StreamStarted { .. })
    ));

    {
        let (client_config, _) = tls::client_config().unwrap();
        let tcp = tokio::net::TcpStream::connect(sender.local_addr())
            .await
            .unwrap();
        let _stranger = TlsConnector::from(client_config)
            .connect(tls::server_name().unwrap(), tcp)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(sender.is_streaming());
        while let Ok(event) = first_events.try_recv() {
            assert!(!matches!(event, ReceiverEvent::Disconnected(_)));
        }
    }

    let second = Receiver::connect(
        receiver_config(trust),
        options(sender.local_addr(), Transport::Usb, Some(usb_addr())),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    assert!(wait_for_disconnect(&mut first_events).await);
    assert!(sender.is_streaming());
    drop(second);
}

// --- v2 closure tests (G01/G02/G03/G06/G12/G23/G24/G25/G28) ---

#[tokio::test(flavor = "multi_thread")]
async fn forged_probe_cannot_redirect_media() {
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let _events = sender.take_events().unwrap();
    let media_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let media_port = media_socket.local_addr().unwrap().port();
    let (_records, _writer, ready) = raw_start(&sender, Transport::Udp, media_port).await;
    let sender_media_port = sender.media_port();
    assert_ne!(sender_media_port, 0);

    let forged = UdpSocket::bind("127.0.0.1:0").await.unwrap();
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
    forged
        .send_to(&plaintext, ("127.0.0.1", sender_media_port))
        .await
        .unwrap();

    // Authenticated-looking probe sealed with a key the sender does not share.
    let mut wrong_key = Header {
        kind: Kind::Probe,
        session_id: ready.session_id,
        seq: PROBE_SEQ_BIT | 0x1235,
        frame_id: 0,
        ts16: 0,
        flags: 0,
        frag_index: 0,
    }
    .encode()
    .to_vec();
    let mut body = 99u64.to_be_bytes().to_vec();
    MediaKey::new(&[0xAA; 16])
        .seal(
            &<[u8; 13]>::try_from(&wrong_key[..13]).unwrap(),
            &mut body,
            crypto::DOMAIN_PROBE,
            0,
        )
        .unwrap();
    wrong_key.extend_from_slice(&body);
    forged
        .send_to(&wrong_key, ("127.0.0.1", sender_media_port))
        .await
        .unwrap();

    sender
        .push_video(&[7, 7, 7, 7], 33_000, true, 0, false)
        .unwrap();
    let mut buf = vec![0u8; 2048];
    let Ok((len, _)) =
        tokio::time::timeout(Duration::from_secs(1), media_socket.recv_from(&mut buf))
            .await
            .expect("media must still flow to the legitimate receiver")
    else {
        panic!("a media datagram must arrive");
    };
    assert!(Header::decode(&buf[..13]).is_ok());
    assert_eq!(len, 13 + 4 + crypto::TAG_LEN);

    let redirected = tokio::time::timeout(Duration::from_millis(150), forged.recv(&mut buf)).await;
    assert!(
        redirected.is_err(),
        "a forged probe must not redirect media"
    );
    assert!(sender.is_streaming());
}

#[tokio::test(flavor = "multi_thread")]
async fn probe_and_echo_are_authenticated_and_update_rtt_and_clock() {
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let _events = sender.take_events().unwrap();
    let mut receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        options(sender.local_addr(), Transport::Udp, None),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    let mut receiver_events = receiver.take_events().unwrap();
    let session_id = match receiver_events.recv().await {
        Some(ReceiverEvent::StreamStarted { session_id, .. }) => session_id,
        other => panic!("expected stream_started, got {other:?}"),
    };
    sender
        .push_video(
            &[1, 2, 3, 4],
            shuttercast_core::clock::monotonic_us(),
            true,
            0,
            false,
        )
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let stats = receiver.stats();
    assert!(stats.rtt_us > 0, "authenticated echo must measure RTT");
    assert!(
        stats.latency_us > 0,
        "capture_us + clock offset must yield latency: {stats:?}"
    );
    let rtt = stats.rtt_us;

    // Forged echo (wrong key, fake t1) must not poison the clock.
    let forged = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let header = Header {
        kind: Kind::Probe,
        session_id,
        seq: PROBE_SEQ_BIT | 0x7777,
        frame_id: 0,
        ts16: 0,
        flags: FLAG_ECHO,
        frag_index: 0,
    }
    .encode();
    let mut payload = Vec::new();
    payload.extend_from_slice(&1u64.to_be_bytes());
    payload.extend_from_slice(&u64::MAX.to_be_bytes());
    MediaKey::new(&[0x55; 16])
        .seal(&header, &mut payload, crypto::DOMAIN_ECHO, 0)
        .unwrap();
    let mut datagram = header.to_vec();
    datagram.extend_from_slice(&payload);
    forged
        .send_to(&datagram, ("127.0.0.1", receiver.media_port()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(receiver.stats().rtt_us < rtt.saturating_add(500_000));
    receiver.close();
}

/// Shifts the sender's simulated monotonic epoch for the duration of a test.
struct ClockSkewGuard;

impl ClockSkewGuard {
    fn set(skew_us: i64) -> Self {
        TEST_CLOCK_EPOCH_OFFSET_US.store(skew_us, Ordering::SeqCst);
        Self
    }
}

impl Drop for ClockSkewGuard {
    fn drop(&mut self) {
        TEST_CLOCK_EPOCH_OFFSET_US.store(0, Ordering::SeqCst);
    }
}

/// The phone and desktop are separate processes with different `Instant`
/// epochs. With `offset_us = phone_clock - desktop_clock` derived from the
/// authenticated probe echo / Ping-Pong midpoint, latency is
/// `(now_desktop + offset_us) - capture_us`. Subtracting `offset_us` instead
/// produced ~2 * |offset| ≈ 536,925-627,220 ms on real hardware.
#[tokio::test(flavor = "multi_thread")]
async fn different_clock_epochs_yield_sane_latency() {
    for (transport, skew_us) in [
        (Transport::Udp, -285_000_000_i64),
        (Transport::Udp, 313_000_000_i64),
        (Transport::Usb, -300_000_000_i64),
    ] {
        let _guard = ClockSkewGuard::set(skew_us);
        let media_addr = match transport {
            Transport::Udp => None,
            Transport::Usb => Some(usb_addr()),
            #[allow(deprecated)]
            Transport::Tcp => unreachable!(),
        };
        let mut sender = start_sender(
            Identity::generate("Shuttercast Test").unwrap(),
            ApprovalPolicy::Auto,
        )
        .await;
        let _events = sender.take_events().unwrap();
        let mut receiver = Receiver::connect(
            receiver_config(Arc::new(MemoryTrustStore::default())),
            options(sender.local_addr(), transport, media_addr),
            |_, _| PairingDecision::Accept,
        )
        .await
        .unwrap();
        let mut receiver_events = receiver.take_events().unwrap();
        assert!(matches!(
            receiver_events.recv().await,
            Some(ReceiverEvent::StreamStarted { .. })
        ));

        let mut capture_from_phone = None;
        let mut best_latency = u32::MAX;
        let mut rtt = 0;
        let start = tokio::time::Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            // The test hook shifts `capture_us` into the phone's epoch, matching
            // Android's `monotonic_us()` capture timestamp on real hardware.
            sender
                .push_video(
                    &[0xAB; 128],
                    shuttercast_core::clock::monotonic_us(),
                    true,
                    0,
                    false,
                )
                .unwrap();
            while let Ok(event) = receiver_events.try_recv() {
                if let ReceiverEvent::SenderStats(sender_stats) = event
                    && let Some(capture) = sender_stats.capture_us
                {
                    capture_from_phone = Some(capture);
                }
            }
            let stats = receiver.stats();
            if stats.rtt_us > 0 {
                rtt = stats.rtt_us;
                if stats.latency_us > 0 {
                    best_latency = best_latency.min(stats.latency_us);
                }
            }
            if start.elapsed() >= Duration::from_millis(1500) && best_latency != u32::MAX {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let capture = capture_from_phone.expect("SenderStats must carry capture_us");
        let phone_now = shuttercast_core::clock::monotonic_us().wrapping_add_signed(skew_us);
        assert!(
            phone_now.wrapping_sub(capture) < 1_000_000,
            "{transport:?} skew {skew_us}: capture_us {capture} is not in the shifted phone epoch (now {phone_now}, age {})",
            phone_now.wrapping_sub(capture) as i64
        );
        assert!(rtt > 0, "{transport:?}: RTT must be measured");
        assert!(
            best_latency < 100_000,
            "{transport:?} skew {skew_us}: latency {best_latency} us has the wrong epoch sign"
        );
        receiver.close();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn udp_media_is_authenticated_with_a_13_byte_header() {
    // Capture a genuine packet: exact 13-byte header + sealed payload + 16-byte tag.
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let _events = sender.take_events().unwrap();
    let sink = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (_records, _writer, ready) =
        raw_start(&sender, Transport::Udp, sink.local_addr().unwrap().port()).await;
    sender
        .push_video(&[0x55; 10], 33_000, true, 0, false)
        .unwrap();
    let mut buf = vec![0u8; 2048];
    let Ok((len, _)) = tokio::time::timeout(Duration::from_secs(1), sink.recv_from(&mut buf))
        .await
        .unwrap()
    else {
        panic!("a media datagram must arrive");
    };
    assert_eq!(len, 13 + 10 + crypto::TAG_LEN);
    let header = Header::decode(&buf[..13]).unwrap();
    assert_eq!(header.session_id, ready.session_id);
    assert_eq!(header.kind, Kind::Video);
    assert!(header.is_key() && header.is_marker());

    // Forged plaintext and wrongly-keyed media must be rejected by a real receiver.
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    sender.set_codec_config(SPS.to_vec());
    let _events = sender.take_events().unwrap();
    let mut receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        options(sender.local_addr(), Transport::Udp, None),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    let mut receiver_events = receiver.take_events().unwrap();
    let session_id = match receiver_events.recv().await {
        Some(ReceiverEvent::StreamStarted { session_id, .. }) => session_id,
        other => panic!("expected stream_started, got {other:?}"),
    };
    let mut frames = receiver.take_frames().unwrap();
    let attacker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = ("127.0.0.1", receiver.media_port());
    let forged_header = Header {
        kind: Kind::Video,
        session_id,
        seq: 0,
        frame_id: 100,
        ts16: 0,
        flags: FLAG_KEY | FLAG_MARKER,
        frag_index: 0,
    }
    .encode();
    attacker
        .send_to(&[forged_header.as_slice(), &[0xAA; 5]].concat(), target)
        .await
        .unwrap();
    let mut sealed_body = vec![0xBB; 5];
    MediaKey::new(&[0xCC; 16])
        .seal(&forged_header, &mut sealed_body, DOMAIN_MEDIA, 0)
        .unwrap();
    attacker
        .send_to(
            &[forged_header.as_slice(), sealed_body.as_slice()].concat(),
            target,
        )
        .await
        .unwrap();

    sender
        .push_video(&[0x42; 7], 33_000, true, 0, false)
        .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame.data, [SPS, &[0x42; 7]].concat());
    assert_eq!(receiver.stats().frames_delivered, 1);
    assert_eq!(receiver.stats().packets_received, 1);
    receiver.close();
}

/// Minimal TLS server to drive a real `Receiver` through a controlled v1/v2 handshake.
async fn mock_sender_handshake(
    version: u16,
    hello_tx: tokio::sync::oneshot::Sender<()>,
) -> (
    SocketAddr,
    tokio::task::JoinHandle<()>,
    tokio::sync::oneshot::Receiver<()>,
) {
    let identity = Identity::generate("Mock Sender").unwrap();
    let tls_config = tls::server_config(&identity).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (goodbye_tx, goodbye_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let tls = TlsAcceptor::from(tls_config).accept(stream).await.unwrap();
        let (mut reader, mut writer) = tokio::io::split(tls);
        let mut records = RecordReader::new();
        control::write_message(
            &mut writer,
            &Message::Hello(Hello {
                protocol: version,
                device_id: DEVICE_ID.into(),
                device_name: "Mock".into(),
                model: "Mock".into(),
                os: "Test".into(),
                app: "0.1.0".into(),
                cameras: vec![],
                video: vec![],
                audio: vec![],
            }),
        )
        .await
        .unwrap();
        let _ = hello_tx.send(());
        if version != PROTOCOL_VERSION {
            return;
        }
        assert!(matches!(
            records.read_message(&mut reader).await.unwrap(),
            Message::PairRequest(_)
        ));
        control::write_message(
            &mut writer,
            &Message::PairResult(PairResult {
                approved: true,
                reason: None,
            }),
        )
        .await
        .unwrap();
        assert!(matches!(
            records.read_message(&mut reader).await.unwrap(),
            Message::StartStream(_)
        ));
        control::write_message(
            &mut writer,
            &Message::StreamReady(StreamReady {
                session_id: 0x1234,
                media_port: 0,
                encrypted: true,
            }),
        )
        .await
        .unwrap();
        loop {
            let message =
                tokio::time::timeout(Duration::from_secs(3), records.read_message(&mut reader))
                    .await
                    .expect("the receiver should send Goodbye on close")
                    .unwrap();
            if message == Message::Goodbye {
                break;
            }
        }
        let _ = goodbye_tx.send(());
    });
    (addr, task, goodbye_rx)
}

#[tokio::test(flavor = "multi_thread")]
async fn v1_peer_is_rejected_with_unsupported_version() {
    let (hello_tx, hello_rx) = tokio::sync::oneshot::channel();
    let (addr, task, _goodbye) = mock_sender_handshake(1, hello_tx).await;
    let result = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        options(addr, Transport::Udp, None),
        |_, _| PairingDecision::Accept,
    )
    .await;
    assert!(hello_rx.await.is_ok());
    assert!(matches!(
        result,
        Err(shuttercast_core::Error::UnsupportedVersion {
            got: 1,
            expected: 2
        })
    ));
    task.await.unwrap();

    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let _events = sender.take_events().unwrap();
    let (client_config, _) = tls::client_config().unwrap();
    let tcp = TcpStream::connect(sender.local_addr()).await.unwrap();
    let tls = TlsConnector::from(client_config)
        .connect(tls::server_name().unwrap(), tcp)
        .await
        .unwrap();
    let (mut reader, mut writer) = tokio::io::split(tls);
    let mut records = RecordReader::new();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::Hello(_)
    ));
    write_message(
        &mut writer,
        &Message::PairRequest(PairRequest {
            client_id: "c".repeat(32),
            client_name: "v1 peer".into(),
            protocol: 1,
            code: None,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::Error(err) if err.code == "unsupported_version"
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn usb_incomplete_frame_times_out_and_requests_keyframe() {
    let identity = Identity::generate("USB Mock Sender").unwrap();
    let tls_config = tls::server_config(&identity).unwrap();
    let control_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let control_addr = control_listener.local_addr().unwrap();
    let media_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let media_addr = media_listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = control_listener.accept().await.unwrap();
        let tls = TlsAcceptor::from(tls_config).accept(stream).await.unwrap();
        let secret = tls
            .get_ref()
            .1
            .export_keying_material([0u8; 32], crypto::EXPORTER_LABEL, None)
            .unwrap();
        let (key_s2r, _) = crypto::derive_keys(&secret).unwrap();
        let (mut reader, mut writer) = tokio::io::split(tls);
        let mut records = RecordReader::new();
        control::write_message(
            &mut writer,
            &Message::Hello(Hello {
                protocol: PROTOCOL_VERSION,
                device_id: DEVICE_ID.into(),
                device_name: "USB Mock".into(),
                model: "Mock".into(),
                os: "Test".into(),
                app: "0.1.0".into(),
                cameras: vec![],
                video: vec![],
                audio: vec![],
            }),
        )
        .await
        .unwrap();
        assert!(matches!(
            records.read_message(&mut reader).await.unwrap(),
            Message::PairRequest(_)
        ));
        control::write_message(
            &mut writer,
            &Message::PairResult(PairResult {
                approved: true,
                reason: None,
            }),
        )
        .await
        .unwrap();
        assert!(matches!(
            records.read_message(&mut reader).await.unwrap(),
            Message::StartStream(_)
        ));
        let session_id = 0x2ABC;
        control::write_message(
            &mut writer,
            &Message::StreamReady(StreamReady {
                session_id,
                media_port: media_addr.port(),
                encrypted: true,
            }),
        )
        .await
        .unwrap();

        let (mut usb, _) = media_listener.accept().await.unwrap();
        let header = Header {
            kind: Kind::Video,
            session_id,
            seq: 1,
            frame_id: 7,
            ts16: 100,
            // Fragment 0 only: no FLAG_MARKER, so the frame can never complete.
            flags: FLAG_KEY,
            frag_index: 0,
        }
        .encode();
        let mut payload = vec![0x11; 100];
        key_s2r
            .seal(&header, &mut payload, DOMAIN_MEDIA, 0)
            .unwrap();
        let len = (header.len() + payload.len()) as u16;
        let mut framed = Vec::new();
        framed.extend_from_slice(&len.to_be_bytes());
        framed.extend_from_slice(&header);
        framed.extend_from_slice(&payload);
        usb.write_all(&framed).await.unwrap();

        loop {
            let message =
                tokio::time::timeout(Duration::from_secs(3), records.read_message(&mut reader))
                    .await
                    .expect("the receiver must request a keyframe")
                    .unwrap();
            if matches!(message, Message::KeyframeRequest) {
                break;
            }
        }
    });

    let mut receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        options(control_addr, Transport::Usb, Some(media_addr)),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while receiver.stats().keyframes_requested == 0 {
        tokio::time::timeout_at(deadline, tokio::time::sleep(Duration::from_millis(10)))
            .await
            .expect("the incomplete USB frame must expire");
    }
    let stats = receiver.stats();
    assert!(stats.frames_dropped >= 1);
    receiver.close();
    server.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn usb_write_failure_ends_session() {
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let mut events = sender.take_events().unwrap();
    let port = free_port();
    let (_records, _writer, ready) = raw_start(&sender, Transport::Usb, port).await;
    assert_eq!(ready.media_port, port);

    let mut usb = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    sender
        .push_video(&[1, 2, 3, 4], 33_000, true, 0, false)
        .unwrap();
    let mut len_buf = [0u8; 2];
    usb.read_exact(&mut len_buf).await.unwrap();
    let len = u16::from_be_bytes(len_buf) as usize;
    assert!(len > 13 + crypto::TAG_LEN);
    let mut body = vec![0u8; len];
    usb.read_exact(&mut body).await.unwrap();

    // Closing the peer endpoint makes subsequent sender writes fail.
    usb.shutdown().await.unwrap();
    drop(usb);

    let mut ended = false;
    for index in 1..40u64 {
        while let Ok(event) = events.try_recv() {
            if event == SenderEvent::StreamStopped {
                ended = true;
            }
        }
        if ended {
            break;
        }
        if sender
            .push_video(&[index as u8; 32], index * 33_000, index == 1, 0, false)
            .is_err()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    while let Ok(event) = events.try_recv() {
        if event == SenderEvent::StreamStopped {
            ended = true;
        }
    }
    assert!(
        ended,
        "a USB media write failure must end the session (G25)"
    );
    assert!(!sender.is_streaming());
}

#[tokio::test(flavor = "multi_thread")]
async fn goodbye_is_sent_before_close() {
    // 1. Receiver::close emits Goodbye on the TLS control channel (G01).
    let (hello_tx, hello_rx) = tokio::sync::oneshot::channel();
    let (addr, mock, goodbye_rx) = mock_sender_handshake(PROTOCOL_VERSION, hello_tx).await;
    let mut receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        options(addr, Transport::Udp, None),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    assert!(hello_rx.await.is_ok());
    receiver.close();
    drop(receiver);
    mock.await.unwrap();
    goodbye_rx
        .await
        .expect("receiver must send Goodbye before close");

    // 2. Sender handles Goodbye cleanly (StreamStopped + ClientDisconnected, clean EOF).
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let mut events = sender.take_events().unwrap();
    let (client_config, _) = tls::client_config().unwrap();
    let tcp = TcpStream::connect(sender.local_addr()).await.unwrap();
    let tls = TlsConnector::from(client_config)
        .connect(tls::server_name().unwrap(), tcp)
        .await
        .unwrap();
    let (mut reader, mut writer) = tokio::io::split(tls);
    let mut records = RecordReader::new();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::Hello(_)
    ));
    write_message(
        &mut writer,
        &Message::PairRequest(PairRequest {
            client_id: "e".repeat(32),
            client_name: "Goodbye Client".into(),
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
            media_port: 0,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::StreamReady(_)
    ));
    write_message(&mut writer, &Message::Goodbye).await.unwrap();
    let mut stopped = false;
    let mut disconnected = false;
    while !(stopped && disconnected) {
        match next_event(&mut events).await {
            SenderEvent::StreamStopped => stopped = true,
            SenderEvent::ClientDisconnected => disconnected = true,
            SenderEvent::ClientConnected { .. } | SenderEvent::StreamStarted(_, _) => {}
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert!(stopped && disconnected);
    assert!(!sender.is_streaming());
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), records.read_message(&mut reader)).await,
        Ok(Err(shuttercast_core::Error::Closed))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn seq_exhaustion_ends_usb_session() {
    let port = free_port();
    TEST_USB_SEQ_CEILING.store(((port as u64) << 32) | 2, Ordering::SeqCst);
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let mut events = sender.take_events().unwrap();
    let (_records, _writer, ready) = raw_start(&sender, Transport::Usb, port).await;
    assert_eq!(ready.media_port, port);
    let _usb = TcpStream::connect(("127.0.0.1", port)).await.unwrap();

    for index in 0..4u64 {
        if sender
            .push_video(&[index as u8; 8], index * 33_000, index == 0, 0, false)
            .is_err()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut stopped = false;
    while let Ok(event) = events.try_recv() {
        if event == SenderEvent::StreamStopped {
            stopped = true;
        }
    }
    TEST_USB_SEQ_CEILING.store(0, Ordering::SeqCst);
    assert!(
        stopped,
        "sequence exhaustion must end the USB session (G28)"
    );
    assert!(!sender.is_streaming());
}

#[tokio::test(flavor = "multi_thread")]
async fn discont_flag_survives_reassembly() {
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    sender.set_codec_config(SPS.to_vec());
    let mut events = sender.take_events().unwrap();
    let mut receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        options(sender.local_addr(), Transport::Udp, None),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    let mut frames = receiver.take_frames().unwrap();
    assert!(matches!(
        next_event(&mut events).await,
        SenderEvent::ClientConnected { .. }
    ));
    assert!(matches!(
        next_event(&mut events).await,
        SenderEvent::StreamStarted(_, _)
    ));

    receiver.request_keyframe().unwrap();
    assert_eq!(
        next_event(&mut events).await,
        SenderEvent::KeyframeRequested
    );
    let big = vec![0x77; 2500]; // 3 fragments on the 1200 B UDP payload ceiling
    sender.push_video(&big, 33_000, true, 0, false).unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(2), frames.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        frame.is_discont(),
        "DISCONT must survive multi-fragment reassembly (G03)"
    );
    assert_eq!(frame.data, [SPS, big.as_slice()].concat());

    // The flag is consumed by that keyframe.
    sender.push_video(&[1; 8], 66_000, true, 0, false).unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(2), frames.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!frame.is_discont());

    // A send failure (oversized frame) also arms DISCONT for the next keyframe.
    sender
        .push_video(&vec![2u8; MAX_UDP_PAYLOAD * 257], 99_000, false, 0, false)
        .unwrap();
    assert_eq!(
        next_event(&mut events).await,
        SenderEvent::KeyframeRequested
    );
    sender.push_video(&[3; 8], 132_000, true, 0, false).unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(2), frames.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(frame.is_discont());
    receiver.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_config_is_rejected_cleanly() {
    let sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let (client_config, _) = tls::client_config().unwrap();
    let tcp = TcpStream::connect(sender.local_addr()).await.unwrap();
    let tls = TlsConnector::from(client_config)
        .connect(tls::server_name().unwrap(), tcp)
        .await
        .unwrap();
    let (mut reader, mut writer) = tokio::io::split(tls);
    let mut records = RecordReader::new();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::Hello(hello) if hello.protocol == PROTOCOL_VERSION
    ));
    write_message(
        &mut writer,
        &Message::PairRequest(PairRequest {
            client_id: "d".repeat(32),
            client_name: "Audio Test".into(),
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
            audio: Some(AudioConfig {
                codec: AudioCodec::Opus,
                sample_rate: 48_000,
                channels: 1,
                bitrate_kbps: 64,
            }),
            transport: Transport::Udp,
            media_port: 0,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::Error(err) if err.code == "audio_unsupported"
    ));
    assert!(!sender.is_streaming());
    assert!(matches!(
        sender.push_audio(&[1, 2, 3], 0),
        Err(shuttercast_core::Error::NotStreaming)
    ));
    write_message(&mut writer, &Message::Ping(control::Ping { t1: 123 }))
        .await
        .unwrap();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::Pong(_)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_stream_round_trips_and_stops_over_udp_and_usb() {
    for transport in [Transport::Udp, Transport::Usb] {
        let media_addr = match transport {
            Transport::Udp => None,
            Transport::Usb => Some(usb_addr()),
            #[allow(deprecated)]
            Transport::Tcp => unreachable!(),
        };
        let mut sender = start_audio_sender(
            Identity::generate("Shuttercast Test").unwrap(),
            ApprovalPolicy::Auto,
        )
        .await;
        sender.set_codec_config(SPS.to_vec());
        let mut sender_events = sender.take_events().unwrap();
        let mut receiver = Receiver::connect(
            receiver_config(Arc::new(MemoryTrustStore::default())),
            ConnectOptions {
                audio: Some(audio_config(32)),
                ..options(sender.local_addr(), transport, media_addr)
            },
            |hello, _| {
                assert_eq!(hello.audio, vec![audio_capability()]);
                PairingDecision::Accept
            },
        )
        .await
        .unwrap();
        assert_eq!(receiver.hello().audio, vec![audio_capability()]);
        let mut video_frames = receiver.take_frames().unwrap();
        let mut audio_frames = receiver.take_audio().unwrap();
        let mut receiver_events = receiver.take_events().unwrap();
        assert!(matches!(
            receiver_events.recv().await,
            Some(ReceiverEvent::StreamStarted {
                encrypted: true,
                ..
            })
        ));
        assert!(matches!(
            next_event(&mut sender_events).await,
            SenderEvent::ClientConnected { .. }
        ));
        let started = next_event(&mut sender_events).await;
        assert!(
            matches!(&started, SenderEvent::StreamStarted(_, Some(config)) if *config == audio_config(32)),
            "{started:?}"
        );

        // Interleaved video and audio are routed by Kind.
        sender.push_video(&[0x11; 32], 0, true, 0, false).unwrap();
        sender.push_audio(&[0x22; 1200], 20_000).unwrap();
        let video = tokio::time::timeout(Duration::from_secs(5), video_frames.recv())
            .await
            .expect("a video frame should arrive")
            .expect("the video channel should stay open");
        assert!(video.data.ends_with(&[0x11; 32]));
        assert!(video.is_key());
        let audio = tokio::time::timeout(Duration::from_secs(5), audio_frames.recv())
            .await
            .expect("an audio frame should arrive")
            .expect("the audio channel should stay open");
        assert_eq!(audio.data, vec![0x22; 1200]);
        assert!(audio.is_key());
        assert_eq!(audio.ts16, 1800);

        // Reuse fragmentation/reassembly for a larger audio payload.
        let big: Vec<u8> = (0..2500).map(|i| (i % 251) as u8).collect();
        sender.push_audio(&big, 40_000).unwrap();
        let audio = tokio::time::timeout(Duration::from_secs(5), audio_frames.recv())
            .await
            .expect("a fragmented audio frame should arrive")
            .expect("the audio channel should stay open");
        assert_eq!(audio.data, big);
        assert_eq!(
            receiver.stats().packets_lost,
            0,
            "interleaved audio/video share one media sequence"
        );

        receiver.send(Message::StopStream).unwrap();
        wait_receiver_event(&mut receiver_events, |event| {
            matches!(event, ReceiverEvent::StreamStopped(_))
        })
        .await;
        assert_eq!(
            next_event(&mut sender_events).await,
            SenderEvent::StreamStopped
        );
        assert!(matches!(
            sender.push_audio(&[1, 2, 3], 60_000),
            Err(shuttercast_core::Error::NotStreaming)
        ));
        assert!(matches!(
            sender.push_video(&[1, 2, 3], 60_000, true, 0, false),
            Err(shuttercast_core::Error::NotStreaming)
        ));
        receiver.close();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_start_accepts_advertised_config_and_rejects_mismatches() {
    let mut sender = start_audio_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let _events = sender.take_events().unwrap();
    let (client_config, _) = tls::client_config().unwrap();
    let tcp = TcpStream::connect(sender.local_addr()).await.unwrap();
    let tls = TlsConnector::from(client_config)
        .connect(tls::server_name().unwrap(), tcp)
        .await
        .unwrap();
    let (mut reader, mut writer) = tokio::io::split(tls);
    let mut records = RecordReader::new();
    match records.read_message(&mut reader).await.unwrap() {
        Message::Hello(hello) => assert_eq!(hello.audio, vec![audio_capability()]),
        other => panic!("expected hello, got {other:?}"),
    }
    write_message(
        &mut writer,
        &Message::PairRequest(PairRequest {
            client_id: "f".repeat(32),
            client_name: "Audio Config Test".into(),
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

    for invalid in [
        AudioConfig {
            sample_rate: 44_100,
            ..audio_config(32)
        },
        AudioConfig {
            channels: 2,
            ..audio_config(32)
        },
        audio_config(0),
    ] {
        write_message(
            &mut writer,
            &Message::StartStream(StartStream {
                video: video_config(),
                audio: Some(invalid),
                transport: Transport::Udp,
                media_port: 0,
            }),
        )
        .await
        .unwrap();
        assert!(matches!(
            records.read_message(&mut reader).await.unwrap(),
            Message::Error(err) if err.code == "invalid_audio_config"
        ));
        assert!(!sender.is_streaming());
    }

    write_message(
        &mut writer,
        &Message::StartStream(StartStream {
            video: video_config(),
            audio: Some(audio_config(32)),
            transport: Transport::Udp,
            media_port: 0,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::StreamReady(StreamReady {
            encrypted: true,
            ..
        })
    ));
    assert!(sender.is_streaming());

    write_message(&mut writer, &Message::StopStream)
        .await
        .unwrap();
    assert!(matches!(
        records.read_message(&mut reader).await.unwrap(),
        Message::StreamStopped(_)
    ));
    assert!(!sender.is_streaming());
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_mute_gain_and_state_round_trip() {
    let mut sender = start_audio_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let mut sender_events = sender.take_events().unwrap();
    let mut receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        ConnectOptions {
            audio: Some(audio_config(32)),
            ..options(sender.local_addr(), Transport::Udp, None)
        },
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    let mut receiver_events = receiver.take_events().unwrap();
    wait_receiver_event(&mut receiver_events, |event| {
        matches!(event, ReceiverEvent::StreamStarted { .. })
    })
    .await;
    assert!(matches!(
        next_event(&mut sender_events).await,
        SenderEvent::ClientConnected { .. }
    ));
    assert!(matches!(
        next_event(&mut sender_events).await,
        SenderEvent::StreamStarted(_, Some(_))
    ));

    receiver.set_audio_mute(true).unwrap();
    assert_eq!(
        next_event(&mut sender_events).await,
        SenderEvent::SetAudioMute(true)
    );
    assert_eq!(
        wait_receiver_event(&mut receiver_events, |event| {
            matches!(event, ReceiverEvent::AudioState(_))
        })
        .await,
        ReceiverEvent::AudioState(AudioState {
            muted: true,
            gain: 1.0,
        })
    );

    receiver.set_audio_gain(0.5).unwrap();
    assert_eq!(
        next_event(&mut sender_events).await,
        SenderEvent::SetAudioGain(0.5)
    );
    assert_eq!(
        wait_receiver_event(&mut receiver_events, |event| {
            matches!(event, ReceiverEvent::AudioState(_))
        })
        .await,
        ReceiverEvent::AudioState(AudioState {
            muted: true,
            gain: 0.5,
        })
    );

    receiver.set_audio_gain(-1.0).unwrap();
    assert!(matches!(
        wait_receiver_event(&mut receiver_events, |event| {
            matches!(event, ReceiverEvent::Error { code, .. } if code == "invalid_audio_gain")
        })
        .await,
        ReceiverEvent::Error { .. }
    ));
    receiver.set_audio_gain(0.25).unwrap();
    assert_eq!(
        next_event(&mut sender_events).await,
        SenderEvent::SetAudioGain(0.25)
    );
    assert_eq!(
        wait_receiver_event(&mut receiver_events, |event| {
            matches!(event, ReceiverEvent::AudioState(_))
        })
        .await,
        ReceiverEvent::AudioState(AudioState {
            muted: true,
            gain: 0.25,
        })
    );

    assert!(sender.send_audio_state(AudioState {
        muted: false,
        gain: 1.25,
    }));
    assert_eq!(
        wait_receiver_event(&mut receiver_events, |event| {
            matches!(event, ReceiverEvent::AudioState(_))
        })
        .await,
        ReceiverEvent::AudioState(AudioState {
            muted: false,
            gain: 1.25,
        })
    );
    receiver.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_input_list_and_selection_round_trip() {
    let mut sender = start_audio_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let mut sender_events = sender.take_events().unwrap();
    let mut receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        ConnectOptions {
            audio: Some(audio_config(32)),
            ..options(sender.local_addr(), Transport::Udp, None)
        },
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    let mut receiver_events = receiver.take_events().unwrap();
    wait_receiver_event(&mut receiver_events, |event| {
        matches!(event, ReceiverEvent::StreamStarted { .. })
    })
    .await;
    assert!(matches!(
        next_event(&mut sender_events).await,
        SenderEvent::ClientConnected { .. }
    ));
    assert!(matches!(
        next_event(&mut sender_events).await,
        SenderEvent::StreamStarted(_, Some(_))
    ));

    let state = AudioInputs {
        inputs: vec![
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
        ],
        selected: "11".into(),
    };
    assert!(sender.send_audio_inputs(state.clone()));
    assert_eq!(
        wait_receiver_event(&mut receiver_events, |event| {
            matches!(event, ReceiverEvent::AudioInputs(_))
        })
        .await,
        ReceiverEvent::AudioInputs(state)
    );

    receiver.set_audio_input("12").unwrap();
    assert_eq!(
        next_event(&mut sender_events).await,
        SenderEvent::SetAudioInput("12".into())
    );

    receiver.set_audio_input("").unwrap();
    assert_eq!(
        next_event(&mut sender_events).await,
        SenderEvent::SetAudioInput(String::new())
    );
    receiver.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_queue_drops_oldest_and_does_not_block_video() {
    let mut sender = start_audio_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let _events = sender.take_events().unwrap();
    let mut receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        ConnectOptions {
            audio: Some(audio_config(32)),
            ..options(sender.local_addr(), Transport::Udp, None)
        },
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    let mut video_frames = receiver.take_frames().unwrap();
    let mut audio_frames = receiver.take_audio().unwrap();

    // Do not drain audio: 12 x 20 ms frames overflow the 8-frame queue, which
    // must keep the newest eight (4..=11) and drop the oldest.
    for index in 0..12u64 {
        sender
            .push_audio(&[index as u8; 64], index * 20_000)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    sender
        .push_video(&[0xAB; 16], 1_000_000, true, 0, false)
        .unwrap();
    let video = tokio::time::timeout(Duration::from_secs(5), video_frames.recv())
        .await
        .expect("video must not be blocked by a full audio queue")
        .expect("the video channel should stay open");
    assert!(video.data.ends_with(&[0xAB; 16]));

    let mut received = Vec::new();
    for _ in 0..8 {
        let frame = tokio::time::timeout(Duration::from_secs(5), audio_frames.recv())
            .await
            .expect("the newest eight audio frames should be queued")
            .expect("the audio channel should stay open");
        received.push(frame.data[0]);
    }
    assert_eq!(received, (4..12).collect::<Vec<_>>());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), audio_frames.recv())
            .await
            .is_err(),
        "dropped oldest frames must not reappear"
    );
    receiver.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn tampered_audio_packets_are_rejected_by_the_receiver() {
    let mut sender = start_audio_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Auto,
    )
    .await;
    let _events = sender.take_events().unwrap();
    let mut receiver = Receiver::connect(
        receiver_config(Arc::new(MemoryTrustStore::default())),
        ConnectOptions {
            audio: Some(audio_config(32)),
            ..options(sender.local_addr(), Transport::Udp, None)
        },
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    let mut receiver_events = receiver.take_events().unwrap();
    let session_id = match receiver_events.recv().await {
        Some(ReceiverEvent::StreamStarted { session_id, .. }) => session_id,
        other => panic!("expected stream_started, got {other:?}"),
    };
    let mut audio_frames = receiver.take_audio().unwrap();
    let attacker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let target = ("127.0.0.1", receiver.media_port());

    let header = Header {
        kind: Kind::Audio,
        session_id,
        seq: 0,
        frame_id: 0,
        ts16: 0,
        flags: FLAG_KEY | FLAG_MARKER,
        frag_index: 0,
    }
    .encode();
    // Unsealed plaintext.
    attacker
        .send_to(&[header.as_slice(), &[0xAA; 5]].concat(), target)
        .await
        .unwrap();
    // Ciphertext sealed under an unrelated key.
    let mut sealed_body = vec![0xBB; 5];
    MediaKey::new(&[0xCC; 16])
        .seal(&header, &mut sealed_body, DOMAIN_MEDIA, 0)
        .unwrap();
    attacker
        .send_to(
            &[header.as_slice(), sealed_body.as_slice()].concat(),
            target,
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        audio_frames.try_recv().is_none(),
        "forged audio packets must be dropped"
    );

    sender.push_audio(&[0x42; 7], 33_000).unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(5), audio_frames.recv())
        .await
        .expect("authentic audio should still arrive")
        .expect("the audio channel should stay open");
    assert_eq!(frame.data, [0x42; 7]);
    assert!(frame.is_key());
    assert_eq!(receiver.stats().packets_received, 1);
    receiver.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn stats_report_drops_for_udp_and_usb() {
    for transport in [Transport::Udp, Transport::Usb] {
        let media_addr = match transport {
            Transport::Udp => None,
            Transport::Usb => Some(usb_addr()),
            #[allow(deprecated)]
            Transport::Tcp => unreachable!(),
        };
        let mut sender = start_sender(
            Identity::generate("Shuttercast Test").unwrap(),
            ApprovalPolicy::Auto,
        )
        .await;
        let _events = sender.take_events().unwrap();
        let mut receiver = Receiver::connect(
            receiver_config(Arc::new(MemoryTrustStore::default())),
            options(sender.local_addr(), transport, media_addr),
            |_, _| PairingDecision::Accept,
        )
        .await
        .unwrap();
        let mut receiver_events = receiver.take_events().unwrap();
        // Oversized frame (more than 256 fragments) is a drop on both transports.
        sender
            .push_video(&vec![0u8; MAX_UDP_PAYLOAD * 257], 33_000, true, 0, false)
            .unwrap();
        // Queue overflow is an additional drop path on USB.
        for index in 1..24u64 {
            sender
                .push_video(&[index as u8; 64], index * 1000, false, 0, false)
                .unwrap();
        }
        let mut reported = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while let Ok(Some(event)) = tokio::time::timeout_at(deadline, receiver_events.recv()).await
        {
            if let ReceiverEvent::SenderStats(stats) = event
                && stats.dropped_frames > 0
            {
                reported = Some(stats.dropped_frames);
                break;
            }
        }
        assert!(
            reported.is_some(),
            "{transport:?} must report dropped frames in SenderStats (G06)"
        );
        assert!(sender.is_streaming());
        receiver.close();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_client_is_approved_by_the_asker_once() {
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = asked.clone();
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Ask(Arc::new(move |request| {
            assert_eq!(request.client_name, "Test Workstation");
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            true
        })),
    )
    .await;
    let mut events = sender.take_events().unwrap();
    let trust = Arc::new(MemoryTrustStore::default());
    let first = Receiver::connect(
        receiver_config(trust.clone()),
        options(sender.local_addr(), Transport::Udp, None),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    assert_eq!(
        next_event(&mut events).await,
        SenderEvent::ClientConnected {
            client_id: "a".repeat(32),
            client_name: "Test Workstation".into(),
        }
    );
    drop(first);
    let second = Receiver::connect(
        receiver_config(trust),
        options(sender.local_addr(), Transport::Udp, None),
        |_, _| PairingDecision::Accept,
    )
    .await
    .unwrap();
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    drop(second);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_client_is_asked_again_next_time() {
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = asked.clone();
    let mut sender = start_sender(
        Identity::generate("Shuttercast Test").unwrap(),
        ApprovalPolicy::Ask(Arc::new(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            false
        })),
    )
    .await;
    let _events = sender.take_events().unwrap();
    let trust = Arc::new(MemoryTrustStore::default());
    for _ in 0..2 {
        let result = Receiver::connect(
            receiver_config(trust.clone()),
            options(sender.local_addr(), Transport::Udp, None),
            |_, _| PairingDecision::Accept,
        )
        .await;
        assert!(matches!(
            result,
            Err(shuttercast_core::Error::PairingRejected(_))
        ));
    }
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn rotating_code_pairing_rejects_wrong_code_without_pinning() {
    let identity = Identity::generate("Shuttercast Test").unwrap();
    let sender = start_sender_with(identity, ApprovalPolicy::Auto, 2, 300).await;
    let good = sender.pairing_code();
    assert_eq!(good.len(), 6);
    assert!(good.bytes().all(|b| b.is_ascii_digit()));
    let wrong = if good == "000000" { "000001" } else { "000000" };
    let trust = Arc::new(MemoryTrustStore::default());
    let rejected = Receiver::connect(
        receiver_config(trust.clone()),
        options(sender.local_addr(), Transport::Udp, None),
        |_, _| PairingDecision::AcceptWithCode(wrong.into()),
    )
    .await;
    assert!(matches!(
        rejected,
        Err(shuttercast_core::Error::PairingRejected(_))
    ));
    assert!(
        trust.pinned_fingerprint(DEVICE_ID).is_none(),
        "a rejected rotating code must not pin the device"
    );
    let accepted = Receiver::connect(
        receiver_config(trust.clone()),
        options(sender.local_addr(), Transport::Udp, None),
        |_, _| PairingDecision::AcceptWithCode(good),
    )
    .await;
    assert!(accepted.is_ok());
    assert!(trust.pinned_fingerprint(DEVICE_ID).is_some());
}
