slint::include_modules!();

mod app;
mod audio;
mod config;
mod gpu_preview;
mod pipeline;
mod usb;
mod virtual_mic;

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use shuttercast_core::discovery::Browser;
use shuttercast_core::receiver::{
    ConnectOptions, PairingDecision, Receiver, ReceiverConfig, ReceiverEvent,
};
use shuttercast_core::session::Transport;
use tracing_subscriber::EnvFilter;

use crate::config::{Config, Store};

fn parse_pair_code(value: &str) -> std::result::Result<String, String> {
    if value.len() == 6 && value.chars().all(|c| c.is_ascii_digit()) {
        Ok(value.to_string())
    } else {
        Err("pairing code must be exactly 6 digits".into())
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "shuttercast",
    version,
    about = "Use your Android phone as a webcam"
)]
struct Options {
    /// Phone address as HOST:PORT; connects at startup, or runs headless with --headless
    #[arg(long, value_name = "ADDRESS")]
    connect: Option<String>,
    /// Phone over USB through adb, optionally for a given device serial
    #[arg(long, num_args = 0..=1, value_name = "SERIAL")]
    usb: Option<Option<String>>,
    /// Run without a window
    #[arg(long)]
    headless: bool,
    /// Virtual camera to feed: auto, none, or a device id
    #[arg(long)]
    vcam: Option<String>,
    /// Virtual camera pixel format: nv12 or yuyv
    #[arg(long, value_parser = ["nv12", "yuyv"])]
    vcam_format: Option<String>,
    /// Also write YUYV frames to this file
    #[arg(long, value_name = "PATH")]
    sink_file: Option<std::path::PathBuf>,
    #[arg(long)]
    width: Option<u32>,
    #[arg(long)]
    height: Option<u32>,
    #[arg(long)]
    fps: Option<u32>,
    /// Cap sink and preview playout to this fps (0 = uncapped)
    #[arg(long, value_name = "FPS")]
    playout_fps_cap: Option<u32>,
    #[arg(long)]
    bitrate: Option<u32>,
    #[arg(long, value_parser = ["udp", "usb"])]
    transport: Option<String>,
    /// Phone microphone audio: on or off (default off)
    #[arg(long, value_parser = ["on", "off"])]
    audio: Option<String>,
    /// Opus audio bitrate in kbps
    #[arg(long, value_name = "KBPS")]
    audio_bitrate: Option<u32>,
    /// Audio output when enabled: null, file (WAV), device, or virtual (Linux virtual microphone)
    #[arg(long, value_parser = ["null", "file", "device", "virtual"])]
    audio_monitor: Option<String>,
    /// Write decoded 48 kHz mono PCM to this WAV file (selects --audio-monitor file)
    #[arg(long, value_name = "PATH")]
    audio_file: Option<std::path::PathBuf>,
    /// Trust a phone that has not been paired before
    #[arg(long)]
    accept_new: bool,
    /// Enter the 6-digit pairing code shown on the phone (use with --accept-new)
    #[arg(long, value_name = "CODE", value_parser = parse_pair_code)]
    pair_code: Option<String>,
    /// Stop after this many seconds
    #[arg(long, value_name = "SECONDS")]
    duration: Option<u64>,
    /// List virtual cameras and exit
    #[arg(long)]
    list_devices: bool,
    /// Log level: error, warn, info, debug or trace
    #[arg(long, default_value = "info")]
    log: String,
}

struct Target {
    addr: SocketAddr,
    transport: Transport,
    media_addr: Option<SocketAddr>,
    usb_serial: Option<String>,
}

fn main() -> Result<()> {
    let options = Options::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&options.log)),
        )
        .init();

    let store = Store::open();
    let mut config = store.config();
    if let Some(width) = options.width {
        config.width = width;
    }
    if let Some(height) = options.height {
        config.height = height;
    }
    if let Some(fps) = options.fps {
        config.fps = fps;
    }
    if let Some(playout_fps_cap) = options.playout_fps_cap {
        config.playout_fps_cap = playout_fps_cap;
    }
    if let Some(bitrate) = options.bitrate {
        config.bitrate_kbps = bitrate;
    }
    if let Some(transport) = &options.transport {
        config.transport = transport.clone();
    }
    if let Some(vcam) = &options.vcam {
        config.vcam = vcam.clone();
    }
    if let Some(vcam_format) = &options.vcam_format {
        config.vcam_format = vcam_format.clone();
    }
    if let Some(audio) = &options.audio {
        config.audio = audio == "on";
    }
    if let Some(bitrate) = options.audio_bitrate {
        config.audio_bitrate_kbps = bitrate;
    }
    if let Some(monitor) = &options.audio_monitor {
        config.audio_monitor = monitor.clone();
        config.audio_monitor_explicit = true;
    }
    if let Some(file) = &options.audio_file {
        config.audio_file = file.display().to_string();
        config.audio_monitor_explicit = true;
        if options.audio_monitor.is_none() {
            config.audio_monitor = "file".into();
        }
    }
    // Local dev builds on Linux default to creating the PipeWire/PulseAudio
    // virtual microphone so the device is immediately visible to other apps.
    // Explicit CLI/UI choices still win, and open_sink falls back to null if
    // the audio server is unavailable.
    if cfg!(all(debug_assertions, target_os = "linux"))
        && !config.audio_monitor_explicit
        && config.audio_monitor == "null"
    {
        config.audio_monitor = "virtual".into();
    }

    if options.list_devices {
        for device in shuttercast_vcam::devices()? {
            println!("{}\t{}", device.id, device.name);
        }
        if let Some(hint) = shuttercast_vcam::hint() {
            eprintln!("{hint}");
        }
        return Ok(());
    }

    if options.headless {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        runtime.block_on(run_headless(&options, &store, &config))?;
        runtime.shutdown_timeout(Duration::from_secs(1));
        return Ok(());
    }

    // Hardware rendering only: drop any inherited Mesa/Gallium driver
    // overrides and pin the native hardware driver on Haswell Intel iGPUs.
    // SAFETY: single-threaded startup, before any windowing/GL threads.
    unsafe {
        std::env::remove_var("LIBGL_ALWAYS_SOFTWARE");
        std::env::remove_var("GALLIUM_DRIVER");
        std::env::remove_var("MESA_LOADER_DRIVER_OVERRIDE");
        if std::fs::read_dir("/sys/class/drm").is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                let dir = entry.path().join("device");
                let vendor = std::fs::read_to_string(dir.join("vendor")).unwrap_or_default();
                let device = std::fs::read_to_string(dir.join("device")).unwrap_or_default();
                vendor.trim() == "0x8086"
                    && device
                        .trim()
                        .strip_prefix("0x")
                        .is_some_and(|id| matches!(u32::from_str_radix(id, 16), Ok(v) if (0x0a00..=0x0aff).contains(&v)))
            })
        }) {
            std::env::set_var("MESA_LOADER_DRIVER_OVERRIDE", "crocus");
        }
    }

    // Native Wayland compositors throttle occluded/unfocused windows to ~1
    // frame per second via frame callbacks, which stalls the live preview
    // after a few seconds even though the stream is fine. Prefer X11/XWayland
    // when both are available; set SHUTTERCAST_NATIVE_WAYLAND=1 to opt out.
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var_os("DISPLAY").is_some()
        && std::env::var_os("SHUTTERCAST_NATIVE_WAYLAND").is_none()
    {
        // SAFETY: called once on the main thread before any windowing threads exist.
        unsafe { std::env::remove_var("WAYLAND_DISPLAY") };
    }

    app::run(&options, &config)
}

fn resolve_usb(options: &Options) -> Result<Target> {
    let serial = options.usb.as_ref().and_then(|serial| serial.as_deref());
    let devices = usb::list();
    let device = match serial {
        Some(serial) => devices.iter().find(|device| device.serial == *serial),
        None => devices.first(),
    }
    .context("no phone is connected over USB, or adb is not installed")?;
    // G33: USB requires both the TLS control forward and the sealed bulk media forward.
    Ok(Target {
        addr: device.address.parse()?,
        transport: Transport::Usb,
        media_addr: Some(device.media_address.parse()?),
        usb_serial: Some(device.serial.clone()),
    })
}

/// HIL-04: headless without `--connect`/`--usb` uses mDNS discovery.
async fn discover(config: &Config) -> Result<Target> {
    let mut browser = Browser::start().context("cannot start mDNS discovery")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    while tokio::time::Instant::now() < deadline {
        ticker.tick().await;
        for device in browser.poll() {
            if let Some(addr) = device
                .addresses
                .iter()
                .find(|addr| addr.is_ipv4())
                .or(device.addresses.first())
            {
                tracing::info!(name = %device.name, %addr, "discovered a phone over mDNS");
                browser.stop();
                let transport = config.transport();
                if transport == Transport::Usb {
                    bail!(
                        "--transport usb requires --usb so the bulk media forward can be resolved"
                    );
                }
                return Ok(Target {
                    addr: *addr,
                    transport,
                    media_addr: None,
                    usb_serial: None,
                });
            }
        }
    }
    browser.stop();
    bail!("--headless discovered no phone via mDNS; pass --connect HOST:PORT or --usb")
}

async fn resolve_target(options: &Options, config: &Config) -> Result<Target> {
    if let Some(address) = &options.connect {
        let addr: SocketAddr = address
            .parse()
            .with_context(|| format!("{address} is not a valid HOST:PORT address"))?;
        let transport = config.transport();
        if transport == Transport::Usb {
            bail!("--transport usb requires --usb so the bulk media forward can be resolved");
        }
        return Ok(Target {
            addr,
            transport,
            media_addr: None,
            usb_serial: None,
        });
    }
    if options.usb.is_some() {
        return resolve_usb(options);
    }
    discover(config).await
}

async fn run_headless(options: &Options, store: &Store, config: &Config) -> Result<()> {
    let target = resolve_target(options, config).await?;
    let result = stream_headless(options, store, config, &target).await;
    if let Some(serial) = &target.usb_serial {
        usb::remove_forwards(serial);
    }
    result
}

async fn stream_headless(
    options: &Options,
    store: &Store,
    config: &Config,
    target: &Target,
) -> Result<()> {
    let addr = target.addr;
    let (sinks, label, vcam_format) = pipeline::sinks(
        &config.vcam,
        options.sink_file.as_deref(),
        config.vcam_pixel_format(),
    );
    if sinks.is_empty() {
        tracing::warn!("no output is configured, frames are decoded but not written anywhere");
    }
    tracing::info!(%addr, transport = ?target.transport, virtual_camera = %label, "connecting");
    let audio_config = config.audio_config();
    let audio_enabled = audio_config.is_some();
    let connect_options = ConnectOptions {
        addr,
        transport: target.transport,
        media_addr: target.media_addr,
        video: config.video(),
        audio: audio_config,
        timeout: Duration::from_secs(8),
    };
    let receiver_config = ReceiverConfig {
        client_id: config.client_id.clone(),
        client_name: config.client_name.clone(),
        trust: store.trust.clone(),
    };
    let accept_new = options.accept_new;
    let pair_code = options.pair_code.clone();
    let mut receiver = Receiver::connect(receiver_config, connect_options, move |hello, code| {
        if accept_new {
            if let Some(pair_code) = pair_code {
                tracing::info!(device = %hello.device_name, code = %pair_code, "trusting this phone from now on");
                PairingDecision::AcceptWithCode(pair_code)
            } else {
                tracing::info!(device = %hello.device_name, "trusting this phone from now on");
                PairingDecision::Accept
            }
        } else {
            tracing::error!(device = %hello.device_name, code, "this phone is not paired yet, check the code and rerun with --accept-new --pair-code <CODE>");
            PairingDecision::Reject
        }
    })
    .await
    .context("cannot connect to the phone")?;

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
                equalizer: None,
            })
        })
    } else {
        None
    };
    let handle = pipeline::spawn(pipeline::PipelineInput {
        frames,
        codec: app::codec_of(config.video().codec),
        sinks,
        preview: None,
        preview_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        mirror: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(config.mirror)),
        rotation: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
        vcam_format,
        redraw: None,
        hardware_decode: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        target_fps: config.video().fps,
        playout_fps_cap: config.playout_fps_cap(),
        decode_time: receiver.decode_time_reporter(),
        commands: receiver.commands(),
    });
    tracing::info!("streaming, press Ctrl-C to stop");

    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(options.duration.unwrap_or(365 * 24 * 3600));
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("interrupted");
                break;
            }
            _ = tokio::time::sleep_until(deadline) => {
                tracing::info!("the requested duration has elapsed");
                break;
            }
            event = events.recv() => match event {
                None => {
                    tracing::info!("the phone closed the connection");
                    break;
                }
                Some(ReceiverEvent::Disconnected(reason)) => {
                    tracing::info!(%reason, "disconnected");
                    break;
                }
                Some(ReceiverEvent::Error { code, message }) => tracing::error!(%code, %message, "the phone reported an error"),
                Some(_) => {}
            },
            _ = ticker.tick() => {
                let stats = receiver.stats();
                tracing::info!(
                    fps = stats.fps,
                    bitrate_kbps = stats.bitrate_kbps,
                    latency_ms = stats.latency_us / 1000,
                    frames = stats.frames_delivered,
                    dropped = stats.frames_dropped,
                    lost_packets = stats.packets_lost,
                    decode_us = stats.decode_us,
                    "stats"
                );
            }
        }
    }
    receiver.close();
    handle.join();
    if let Some(audio) = audio {
        audio.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_selects_usb_or_udp_transport() {
        let options = Options::try_parse_from(["shuttercast", "--transport", "usb"]).unwrap();
        assert_eq!(options.transport.as_deref(), Some("usb"));
        let options = Options::try_parse_from(["shuttercast", "--transport", "udp"]).unwrap();
        assert_eq!(options.transport.as_deref(), Some("udp"));
        assert!(
            Options::try_parse_from(["shuttercast", "--transport", "tcp"]).is_err(),
            "v2 CLI uses --transport udp|usb"
        );
        let options =
            Options::try_parse_from(["shuttercast", "--headless", "--usb", "SERIAL"]).unwrap();
        assert_eq!(
            options.usb.as_ref().map(|s| s.as_deref()),
            Some(Some("SERIAL"))
        );
        assert!(options.headless);
    }

    #[test]
    fn cli_selects_vcam_pixel_format() {
        let options = Options::try_parse_from(["shuttercast", "--vcam-format", "nv12"]).unwrap();
        assert_eq!(options.vcam_format.as_deref(), Some("nv12"));
        let options = Options::try_parse_from(["shuttercast", "--vcam-format", "yuyv"]).unwrap();
        assert_eq!(options.vcam_format.as_deref(), Some("yuyv"));
        assert!(Options::try_parse_from(["shuttercast", "--vcam-format", "rgb"]).is_err());
    }

    #[test]
    fn cli_overrides_playout_fps_cap() {
        let options = Options::try_parse_from(["shuttercast"]).unwrap();
        assert_eq!(options.playout_fps_cap, None);
        for fps in [0, 30, 60] {
            let options =
                Options::try_parse_from(["shuttercast", "--playout-fps-cap", &fps.to_string()])
                    .unwrap();
            assert_eq!(options.playout_fps_cap, Some(fps));
        }
        assert!(Options::try_parse_from(["shuttercast", "--playout-fps-cap", "-1"]).is_err());
    }

    #[test]
    fn cli_accepts_six_digit_pair_code() {
        let options =
            Options::try_parse_from(["shuttercast", "--accept-new", "--pair-code", "123456"])
                .unwrap();
        assert!(options.accept_new);
        assert_eq!(options.pair_code.as_deref(), Some("123456"));
        for invalid in ["12345", "1234567", "12345a", ""] {
            assert!(
                Options::try_parse_from(["shuttercast", "--pair-code", invalid]).is_err(),
                "{invalid} is not a 6-digit code"
            );
        }
    }

    #[test]
    fn cli_parses_audio_options() {
        let options = Options::try_parse_from([
            "shuttercast",
            "--audio",
            "on",
            "--audio-bitrate",
            "48",
            "--audio-monitor",
            "file",
            "--audio-file",
            "mic.wav",
        ])
        .unwrap();
        let options2 = Options::try_parse_from(["shuttercast", "--audio", "off"]).unwrap();
        assert_eq!(options2.audio.as_deref(), Some("off"));
        assert_eq!(options.audio.as_deref(), Some("on"));
        assert_eq!(options.audio_bitrate, Some(48));
        assert_eq!(options.audio_monitor.as_deref(), Some("file"));
        assert_eq!(
            options.audio_file.as_deref(),
            Some(std::path::Path::new("mic.wav"))
        );
        assert!(Options::try_parse_from(["shuttercast", "--audio", "maybe"]).is_err());
        assert!(Options::try_parse_from(["shuttercast", "--audio-monitor", "speaker"]).is_err());
    }

    #[test]
    fn cli_accepts_virtual_audio_monitor() {
        let options =
            Options::try_parse_from(["shuttercast", "--audio", "on", "--audio-monitor", "virtual"])
                .unwrap();
        assert_eq!(options.audio.as_deref(), Some("on"));
        assert_eq!(options.audio_monitor.as_deref(), Some("virtual"));
        for monitor in ["null", "file", "device", "virtual"] {
            let options =
                Options::try_parse_from(["shuttercast", "--audio-monitor", monitor]).unwrap();
            assert_eq!(options.audio_monitor.as_deref(), Some(monitor));
        }
    }

    #[test]
    fn legacy_tcp_config_maps_to_usb_transport() {
        let config = Config {
            transport: "tcp".into(),
            ..Config::default()
        };
        assert_eq!(config.transport(), Transport::Usb);
        let config = Config {
            transport: "usb".into(),
            ..Config::default()
        };
        assert_eq!(config.transport(), Transport::Usb);
        let config = Config {
            transport: "udp".into(),
            ..Config::default()
        };
        assert_eq!(config.transport(), Transport::Udp);
    }
}
