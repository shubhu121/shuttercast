mod pattern;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use ffmpeg::codec::Flags;
use ffmpeg::util::format::Pixel;
use ffmpeg::{Dictionary, Rational, frame, picture};
use shuttercast_core::MEDIA_PORT_USB;
use shuttercast_core::sender::{
    ApprovalPolicy, MemoryClientApproval, Sender, SenderConfig, SenderEvent,
};
use shuttercast_core::session::{
    CameraInfo, Facing, Transport, VideoCapability, VideoCodec, VideoConfig,
};
use shuttercast_core::tls::Identity;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum TransportMode {
    Udp,
    Usb,
}

impl TransportMode {
    /// Expected `StartStream.transport` from the receiver. On `Usb`, the v2
    /// `Sender` binds `MEDIA_PORT_USB` and accepts one `u16_be`-prefixed sealed
    /// bulk connection matching `ConnectOptions.media_addr`.
    fn core_transport(self) -> Transport {
        match self {
            Self::Udp => Transport::Udp,
            Self::Usb => Transport::Usb,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "shuttercast-synth",
    about = "Synthetic phone sender for tests and benchmarks"
)]
struct Options {
    #[arg(long, default_value = "127.0.0.1:4747")]
    bind: String,
    /// Media transport requested by the receiver: UDP on LAN or sealed USB bulk on :4748
    #[arg(long, value_enum, default_value_t = TransportMode::Udp)]
    transport: TransportMode,
    #[arg(long, default_value_t = 640)]
    width: u32,
    #[arg(long, default_value_t = 360)]
    height: u32,
    #[arg(long, default_value_t = 30)]
    fps: u32,
    #[arg(long, default_value_t = 2000)]
    bitrate: u32,
    #[arg(long)]
    frames: Option<u64>,
    #[arg(long, value_name = "PATH")]
    dump_yuv: Option<PathBuf>,
    #[arg(long, value_name = "PATH")]
    identity: Option<PathBuf>,
    #[arg(long, default_value_t = 30)]
    seconds: u64,
    #[arg(long, default_value_t = 0)]
    rotation: u16,
    #[arg(long)]
    mirror: bool,
    #[arg(long, default_value = "info")]
    log: String,
}

struct Stream {
    encoder: ffmpeg::codec::encoder::video::Encoder,
    frame: frame::Video,
    dump: Option<File>,
    force_key: bool,
    index: u64,
}

impl Stream {
    fn new(video: &VideoConfig, dump: Option<PathBuf>) -> Result<Self> {
        ffmpeg::init()?;
        let codec = ffmpeg::encoder::find_by_name("libx264")
            .context("this FFmpeg build has no libx264 encoder")?;
        let mut encoder = ffmpeg::codec::context::Context::new().encoder().video()?;
        encoder.set_width(video.width);
        encoder.set_height(video.height);
        encoder.set_format(Pixel::YUV420P);
        encoder.set_time_base(Rational::new(1, video.fps as i32));
        encoder.set_frame_rate(Some(Rational::new(video.fps as i32, 1)));
        encoder.set_bit_rate(video.bitrate_kbps as usize * 1000);
        encoder.set_gop(video.fps.max(1));
        encoder.set_max_b_frames(0);
        encoder.set_flags(Flags::GLOBAL_HEADER);
        let mut options = Dictionary::new();
        options.set("preset", "veryfast");
        options.set("tune", "zerolatency");
        options.set("forced-idr", "1");
        for (key, value) in [
            ("qmin", "-1"),
            ("qmax", "-1"),
            ("qblur", "-1"),
            ("qcomp", "-1"),
            ("qdiff", "-1"),
            ("qfactor", "-1"),
            ("b_qfactor", "-1"),
            ("b_qoffset", "-1"),
        ] {
            options.set(key, value);
        }
        let encoder = encoder.open_as_with(codec, options)?;
        Ok(Self {
            encoder,
            frame: frame::Video::new(Pixel::YUV420P, video.width, video.height),
            dump: match dump {
                Some(path) => Some(File::create(path)?),
                None => None,
            },
            force_key: true,
            index: 0,
        })
    }

    fn config(&self) -> Vec<u8> {
        self.encoder.extradata().unwrap_or_default().to_vec()
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.encoder.set_bit_rate(kbps as usize * 1000);
    }

    fn encode(&mut self, sender: &Sender, rotation: u16, mirror: bool) -> Result<()> {
        pattern::fill(&mut self.frame, self.index);
        if let Some(dump) = &mut self.dump {
            pattern::write_packed(&self.frame, dump)?;
        }
        self.frame.set_pts(Some(self.index as i64));
        self.frame.set_kind(if self.force_key {
            picture::Type::I
        } else {
            picture::Type::None
        });
        self.force_key = false;
        self.encoder.send_frame(&self.frame)?;
        let timestamp = shuttercast_core::clock::monotonic_us();
        loop {
            let mut packet = ffmpeg::Packet::empty();
            match self.encoder.receive_packet(&mut packet) {
                Ok(()) => {
                    if let Some(data) = packet.data() {
                        sender.push_video(data, timestamp, packet.is_key(), rotation, mirror)?;
                    }
                }
                Err(ffmpeg::Error::Other { errno }) if errno == libc::EAGAIN => break,
                Err(ffmpeg::Error::Eof) => break,
                Err(err) => return Err(err.into()),
            }
        }
        self.index += 1;
        Ok(())
    }
}

fn load_identity(path: Option<&Path>) -> Result<Identity> {
    let Some(path) = path else {
        return Ok(Identity::generate("Shuttercast Synthetic Phone")?);
    };
    let key_path = path.with_extension("key");
    if path.exists() && key_path.exists() {
        return Ok(Identity::from_pem(
            &fs::read_to_string(path)?,
            &fs::read_to_string(&key_path)?,
        )?);
    }
    let identity = Identity::generate("Shuttercast Synthetic Phone")?;
    fs::write(path, &identity.certificate_pem)?;
    fs::write(&key_path, &identity.key_pem)?;
    Ok(identity)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    let options = Options::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&options.log)),
        )
        .init();

    let config = SenderConfig {
        device_id: "5ynth0000000000000000000000000000".into(),
        device_name: "Synthetic Phone".into(),
        model: "synth".into(),
        os: "none".into(),
        app_version: env!("CARGO_PKG_VERSION").into(),
        bind: options.bind.parse()?,
        identity: load_identity(options.identity.as_deref())?,
        approval: ApprovalPolicy::Auto,
        clients: Arc::new(MemoryClientApproval::default()),
        cameras: vec![CameraInfo {
            id: "0".into(),
            label: "Synthetic camera".into(),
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
    let mut sender = Sender::start(config).await?;
    let mut events = sender.take_events().expect("the sender has an event queue");
    tracing::info!(address = %sender.local_addr(), code = %sender.pairing_code(), "synthetic phone is listening");
    match options.transport.core_transport() {
        Transport::Udp => {
            tracing::info!("expecting StartStream(transport=udp): sealed 13-byte packets over UDP")
        }
        Transport::Usb => tracing::info!(
            media_addr = %format!("127.0.0.1:{MEDIA_PORT_USB}"),
            "expecting StartStream(transport=usb): core sender will bind the MEDIA_PORT_USB u16_be bulk listener"
        ),
        #[allow(deprecated)]
        Transport::Tcp => unreachable!("TransportMode has no Tcp variant"),
    }

    let mut stream: Option<Stream> = None;
    let mut ticker =
        tokio::time::interval(Duration::from_micros(1_000_000 / u64::from(options.fps)));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(options.seconds);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tokio::time::sleep_until(deadline) => break,
            event = events.recv() => match event {
                Some(SenderEvent::StreamStarted(video, _)) => {
                    match Stream::new(&video, options.dump_yuv.clone()) {
                        Ok(new) => {
                            sender.set_codec_config(new.config());
                            let media_port = sender.media_port();
                            match options.transport {
                                TransportMode::Udp => {
                                    tracing::info!(?video, media_port, "stream started (udp)");
                                }
                                TransportMode::Usb => {
                                    if media_port != MEDIA_PORT_USB {
                                        tracing::warn!(
                                            media_port,
                                            expected = MEDIA_PORT_USB,
                                            "receiver did not request the MEDIA_PORT_USB bulk listener"
                                        );
                                    }
                                    tracing::info!(
                                        ?video,
                                        media_port,
                                        media_addr = %format!("127.0.0.1:{media_port}"),
                                        "stream started (usb u16_be bulk)"
                                    );
                                }
                            }
                            stream = Some(new);
                        }
                        Err(err) => tracing::error!(%err, "cannot start the encoder"),
                    }
                }
                Some(SenderEvent::StreamStopped) | Some(SenderEvent::ClientDisconnected) => {
                    tracing::info!("stream stopped");
                    stream = None;
                }
                Some(SenderEvent::KeyframeRequested) => {
                    if let Some(stream) = &mut stream {
                        stream.force_key = true;
                    }
                }
                Some(SenderEvent::BitrateChanged(kbps)) => {
                    if let Some(stream) = &mut stream {
                        stream.set_bitrate(kbps);
                    }
                }
                Some(_) => {}
                None => break,
            },
            _ = ticker.tick(), if stream.is_some() => {
                let done = match &mut stream {
                    Some(active) => {
                        if let Err(err) = active.encode(&sender, options.rotation, options.mirror) {
                            tracing::error!(%err, "cannot encode a frame");
                        }
                        options.frames.is_some_and(|limit| active.index >= limit)
                    }
                    None => false,
                };
                if done {
                    tracing::info!("frame limit reached");
                    stream = None;
                }
            }
        }
    }
    sender.stop();
    Ok(())
}
