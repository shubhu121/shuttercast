use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use shuttercast_core::receiver::TrustStore;
use shuttercast_core::session::{
    AudioCodec, AudioConfig, QualityProfile, Transport, VideoCodec, VideoConfig,
};

pub const BITRATES: [u32; 4] = [1500, 4000, 8000, 12000];

fn default_vcam_format() -> String {
    "nv12".into()
}

fn default_playout_fps_cap() -> u32 {
    60
}

fn default_audio_bitrate_kbps() -> u32 {
    32
}

fn default_audio_monitor() -> String {
    "null".into()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub client_id: String,
    pub client_name: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    #[serde(default)]
    pub quality: QualityProfile,
    pub transport: String,
    pub vcam: String,
    #[serde(default = "default_vcam_format")]
    pub vcam_format: String,
    /// Maximum playout rate in fps for sinks and preview; 0 means uncapped.
    #[serde(default = "default_playout_fps_cap")]
    pub playout_fps_cap: u32,
    /// Negotiate phone microphone audio (Opus 48 kHz mono) for the next stream.
    #[serde(default)]
    pub audio: bool,
    /// Opus audio bitrate requested in kbps.
    #[serde(default = "default_audio_bitrate_kbps")]
    pub audio_bitrate_kbps: u32,
    /// Decoded audio output: "null" (discard), "file" (WAV), "device"
    /// (default output), or "virtual" (Linux virtual microphone).
    #[serde(default = "default_audio_monitor")]
    pub audio_monitor: String,
    /// True once the monitor output was explicitly chosen by CLI/UI, so the
    /// local-dev Linux virtual-microphone default does not override it.
    #[serde(default)]
    pub audio_monitor_explicit: bool,
    /// WAV path used when `audio_monitor = "file"`.
    #[serde(default)]
    pub audio_file: String,
    pub mirror: bool,
    pub auto_connect: bool,
    #[serde(default)]
    pub auto_scan: bool,
    pub last_address: String,
    /// Targets ("usb:<serial>" or "HOST:PORT") that have completed pairing at
    /// least once. Auto-connect only reconnects these, so opening the app never
    /// pops a pairing dialog for an unpaired device without user action.
    #[serde(default)]
    pub paired_targets: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_name: host_name(),
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_kbps: 4000,
            quality: QualityProfile::default(),
            transport: "udp".into(),
            vcam: "auto".into(),
            vcam_format: default_vcam_format(),
            playout_fps_cap: default_playout_fps_cap(),
            audio: false,
            audio_bitrate_kbps: default_audio_bitrate_kbps(),
            audio_monitor: default_audio_monitor(),
            audio_monitor_explicit: false,
            audio_file: String::new(),
            mirror: false,
            auto_connect: true,
            auto_scan: false,
            last_address: String::new(),
            paired_targets: Vec::new(),
        }
    }
}

impl Config {
    pub fn playout_fps_cap(&self) -> u32 {
        self.playout_fps_cap
    }

    pub fn vcam_pixel_format(&self) -> shuttercast_vcam::PixelFormat {
        match self.vcam_format.as_str() {
            "nv12" => shuttercast_vcam::PixelFormat::Nv12,
            _ => shuttercast_vcam::PixelFormat::Yuyv,
        }
    }

    pub fn video(&self) -> VideoConfig {
        VideoConfig {
            codec: VideoCodec::H264,
            width: self.width,
            height: self.height,
            fps: self.fps.clamp(15, 240),
            bitrate_kbps: self.bitrate_kbps,
            gop_seconds: 1.0,
            low_latency: true,
            quality: self.quality,
        }
    }

    pub fn transport(&self) -> Transport {
        match self.transport.as_str() {
            "tcp" | "usb" => Transport::Usb,
            _ => Transport::Udp,
        }
    }

    /// Audio negotiated with the phone, or `None` when audio is disabled.
    pub fn audio_config(&self) -> Option<AudioConfig> {
        self.audio.then_some(AudioConfig {
            codec: AudioCodec::Opus,
            sample_rate: shuttercast_codec::OPUS_SAMPLE_RATE,
            channels: shuttercast_codec::OPUS_CHANNELS as u8,
            bitrate_kbps: self.audio_bitrate_kbps,
        })
    }

    pub fn bitrate_index(&self) -> i32 {
        BITRATES
            .iter()
            .position(|bitrate| *bitrate == self.bitrate_kbps)
            .unwrap_or(1) as i32
    }
}

fn host_name() -> String {
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(value) = std::env::var(key)
            && !value.trim().is_empty()
        {
            return value.trim().to_string();
        }
    }
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Computer".to_string())
}

fn random_id() -> String {
    let mut bytes = [0u8; 16];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or_default();
        bytes[..8].copy_from_slice(&seed.to_le_bytes());
    }
    encode_hex(&bytes)
}

pub fn encode_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn decode_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedDevice {
    pub id: String,
    pub name: String,
    pub fingerprint: [u8; 32],
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Fingerprint(String),
    Device { name: String, fingerprint: String },
}

#[derive(Serialize)]
struct StoredDevice<'a> {
    name: &'a str,
    fingerprint: String,
}

pub struct FileTrustStore {
    path: PathBuf,
    entries: Mutex<HashMap<String, TrustedDevice>>,
}

impl FileTrustStore {
    pub fn load(path: PathBuf) -> Self {
        let entries = fs::read_to_string(&path)
            .ok()
            .and_then(|text| toml::from_str::<HashMap<String, Stored>>(&text).ok())
            .map(|map| {
                map.into_iter()
                    .filter_map(|(id, stored)| {
                        let (name, hex) = match stored {
                            Stored::Fingerprint(hex) => (id.clone(), hex),
                            Stored::Device { name, fingerprint } => (name, fingerprint),
                        };
                        let fingerprint = decode_hex(&hex)?;
                        Some((
                            id.clone(),
                            TrustedDevice {
                                id,
                                name,
                                fingerprint,
                            },
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    pub fn paired(&self) -> Vec<TrustedDevice> {
        let mut devices: Vec<_> = self.entries.lock().unwrap().values().cloned().collect();
        devices.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        devices
    }

    pub fn forget(&self, device_id: &str) {
        let mut entries = self.entries.lock().unwrap();
        if entries.remove(device_id).is_some() {
            self.save(&entries);
        }
    }

    fn save(&self, entries: &HashMap<String, TrustedDevice>) {
        let map: HashMap<&str, StoredDevice> = entries
            .iter()
            .map(|(id, device)| {
                (
                    id.as_str(),
                    StoredDevice {
                        name: &device.name,
                        fingerprint: encode_hex(&device.fingerprint),
                    },
                )
            })
            .collect();
        match toml::to_string(&map) {
            Ok(text) => {
                if let Err(err) = fs::write(&self.path, text) {
                    tracing::warn!(%err, path = %self.path.display(), "cannot save the trust store");
                }
            }
            Err(err) => tracing::warn!(%err, "cannot serialise the trust store"),
        }
    }
}

impl TrustStore for FileTrustStore {
    fn pinned_fingerprint(&self, device_id: &str) -> Option<[u8; 32]> {
        self.entries
            .lock()
            .unwrap()
            .get(device_id)
            .map(|device| device.fingerprint)
    }

    fn pin(&self, device_id: &str, fingerprint: [u8; 32]) {
        self.pin_with_name(device_id, device_id, fingerprint);
    }

    fn pin_with_name(&self, device_id: &str, name: &str, fingerprint: [u8; 32]) {
        let mut entries = self.entries.lock().unwrap();
        entries.insert(
            device_id.to_string(),
            TrustedDevice {
                id: device_id.to_string(),
                name: name.to_string(),
                fingerprint,
            },
        );
        self.save(&entries);
    }
}

pub struct Store {
    dir: PathBuf,
    pub trust: Arc<FileTrustStore>,
}

impl Store {
    pub fn open() -> Self {
        let dir = dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("shuttercast");
        let _ = fs::create_dir_all(&dir);
        let trust = FileTrustStore::load(dir.join("trusted.toml"));
        Self {
            dir,
            trust: Arc::new(trust),
        }
    }

    pub fn config(&self) -> Config {
        let mut config: Config = fs::read_to_string(self.dir.join("config.toml"))
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default();
        if config.client_id.len() != 32 {
            config.client_id = random_id();
            let _ = self.save(&config);
        }
        config
    }

    pub fn save(&self, config: &Config) -> io::Result<()> {
        let text = toml::to_string_pretty(config).map_err(io::Error::other)?;
        fs::write(self.dir.join("config.toml"), text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips() {
        let mut fingerprint = [0u8; 32];
        for (index, byte) in fingerprint.iter_mut().enumerate() {
            *byte = index as u8 * 7;
        }
        let hex = encode_hex(&fingerprint);
        assert_eq!(hex.len(), 64);
        assert_eq!(decode_hex(&hex), Some(fingerprint));
        assert_eq!(decode_hex("abc"), None);
        assert_eq!(decode_hex(&"z".repeat(64)), None);
    }

    #[test]
    fn indexes_follow_the_config() {
        let mut config = Config::default();
        assert_eq!(config.bitrate_index(), 1);
        config.width = 1920;
        config.height = 1080;
        config.fps = 120;
        config.bitrate_kbps = 12000;
        config.quality = QualityProfile::Graphic;
        assert_eq!(config.bitrate_index(), 3);
        assert_eq!(config.video().fps, 120);
        assert_eq!((config.video().width, config.video().height), (1920, 1080));
        assert_eq!(config.video().quality, QualityProfile::Graphic);
        assert_eq!(config.transport(), Transport::Udp);
        config.transport = "tcp".into();
        assert_eq!(config.transport(), Transport::Usb);
        config.transport = "usb".into();
        assert_eq!(config.transport(), Transport::Usb);
        config.transport = "udp".into();
        assert_eq!(config.transport(), Transport::Udp);
        assert_eq!(config.vcam_format, "nv12");
        assert_eq!(
            config.vcam_pixel_format(),
            shuttercast_vcam::PixelFormat::Nv12
        );
        config.vcam_format = "yuyv".into();
        assert_eq!(
            config.vcam_pixel_format(),
            shuttercast_vcam::PixelFormat::Yuyv
        );
        config.vcam_format = "legacy".into();
        assert_eq!(
            config.vcam_pixel_format(),
            shuttercast_vcam::PixelFormat::Yuyv
        );
    }

    #[test]
    fn old_config_files_default_to_60_fps_playout_cap() {
        let config: Config = toml::from_str("vcam = \"none\"\n").unwrap();
        assert_eq!(config.playout_fps_cap, 60);
        assert_eq!(config.playout_fps_cap(), 60);
        assert_eq!(Config::default().playout_fps_cap(), 60);
    }

    #[test]
    fn explicit_playout_fps_cap_values_are_preserved() {
        for fps in [0, 30, 60] {
            let config: Config = toml::from_str(&format!("playout_fps_cap = {fps}\n")).unwrap();
            assert_eq!(config.playout_fps_cap, fps);
            assert_eq!(config.playout_fps_cap(), fps);
        }
    }

    #[test]
    fn the_trust_store_persists_names_and_pins() {
        let dir = std::env::temp_dir().join(format!("shuttercast-trust-{}", random_id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("trusted.toml");
        let store = FileTrustStore::load(path.clone());
        assert_eq!(store.pinned_fingerprint("device"), None);
        let fingerprint = [9u8; 32];
        store.pin_with_name("device", "Pixel 9", fingerprint);
        assert_eq!(store.pinned_fingerprint("device"), Some(fingerprint));
        let reloaded = FileTrustStore::load(path.clone());
        let paired = reloaded.paired();
        assert_eq!(paired.len(), 1);
        assert_eq!(paired[0].name, "Pixel 9");
        assert_eq!(reloaded.pinned_fingerprint("device"), Some(fingerprint));
        reloaded.forget("device");
        assert!(FileTrustStore::load(path).paired().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_trust_files_without_names_still_load() {
        let dir = std::env::temp_dir().join(format!("shuttercast-trust-{}", random_id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("trusted.toml");
        fs::write(&path, format!("device = \"{}\"\n", encode_hex(&[3u8; 32]))).unwrap();
        let store = FileTrustStore::load(path);
        assert_eq!(store.pinned_fingerprint("device"), Some([3u8; 32]));
        assert_eq!(store.paired()[0].name, "device");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_files_round_trip() {
        let dir = std::env::temp_dir().join(format!("shuttercast-config-{}", random_id()));
        fs::create_dir_all(&dir).unwrap();
        let store = Store {
            dir: dir.clone(),
            trust: Arc::new(FileTrustStore::load(dir.join("trusted.toml"))),
        };
        let mut config = store.config();
        assert_eq!(config.client_id.len(), 32);
        config.width = 640;
        config.height = 360;
        config.mirror = true;
        config.auto_connect = false;
        config.auto_scan = true;
        config.last_address = "192.168.1.20:4747".into();
        config.vcam_format = "yuyv".into();
        store.save(&config).unwrap();
        assert_eq!(store.config(), config);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_config_files_default_auto_scan_off() {
        let config: Config = toml::from_str("vcam = \"none\"\n").unwrap();
        assert!(!config.auto_scan);
        assert!(!Config::default().auto_scan);
    }

    #[test]
    fn explicit_auto_scan_values_are_preserved() {
        let enabled: Config = toml::from_str("auto_scan = true\n").unwrap();
        assert!(enabled.auto_scan);
        let disabled: Config = toml::from_str("auto_scan = false\n").unwrap();
        assert!(!disabled.auto_scan);
    }

    #[test]
    fn old_config_files_default_audio_off_and_null_sink() {
        let config: Config = toml::from_str("vcam = \"none\"\n").unwrap();
        assert!(!config.audio);
        assert_eq!(config.audio_bitrate_kbps, 32);
        assert_eq!(config.audio_monitor, "null");
        assert_eq!(config.audio_file, "");
        assert_eq!(config.audio_config(), None);
    }

    #[test]
    fn audio_config_uses_opus_48k_mono_and_configured_bitrate() {
        let mut config = Config {
            audio: true,
            audio_bitrate_kbps: 48,
            ..Config::default()
        };
        let audio = config.audio_config().expect("audio enabled");
        assert_eq!(audio.codec, shuttercast_core::session::AudioCodec::Opus);
        assert_eq!(audio.sample_rate, 48_000);
        assert_eq!(audio.channels, 1);
        assert_eq!(audio.bitrate_kbps, 48);
        config.audio = false;
        assert_eq!(config.audio_config(), None);
    }

    #[test]
    fn audio_config_fields_round_trip() {
        let config = Config {
            audio: true,
            audio_bitrate_kbps: 64,
            audio_monitor: "file".into(),
            audio_file: "/tmp/mic.wav".into(),
            ..Config::default()
        };
        let text = toml::to_string(&config).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }

    #[test]
    fn virtual_audio_monitor_round_trips_and_keeps_default_null() {
        let config = Config {
            audio: true,
            audio_monitor: "virtual".into(),
            ..Config::default()
        };
        let text = toml::to_string(&config).unwrap();
        let loaded: Config = toml::from_str(&text).unwrap();
        assert_eq!(loaded.audio_monitor, "virtual");
        assert!(loaded.audio);
        assert_eq!(Config::default().audio_monitor, "null");
        assert!(!Config::default().audio);
    }

    #[test]
    fn old_config_files_default_to_nv12_vcam_format() {
        let mut config: Config = toml::from_str("vcam = \"none\"\n").unwrap();
        assert_eq!(config.vcam_format, "nv12");
        assert_eq!(
            config.vcam_pixel_format(),
            shuttercast_vcam::PixelFormat::Nv12
        );
        config.vcam_format = "yuyv".into();
        assert_eq!(
            config.vcam_pixel_format(),
            shuttercast_vcam::PixelFormat::Yuyv
        );
    }
}
