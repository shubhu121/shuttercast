use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    H264,
    Hevc,
    Vp9,
    Av1,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Vp9 => "vp9",
            VideoCodec::Av1 => "av1",
        }
    }
}

impl FromStr for VideoCodec {
    type Err = ();

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "h264" => Ok(VideoCodec::H264),
            "hevc" => Ok(VideoCodec::Hevc),
            "vp9" => Ok(VideoCodec::Vp9),
            "av1" => Ok(VideoCodec::Av1),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    Opus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Udp,
    Usb,
    #[deprecated(note = "renamed to Transport::Usb in v2")]
    Tcp,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Udp => "udp",
            Transport::Usb => "usb",
            #[allow(deprecated)]
            Transport::Tcp => "usb",
        }
    }
}

impl Serialize for Transport {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Transport {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let name = String::deserialize(deserializer)?;
        match name.as_str() {
            "udp" => Ok(Transport::Udp),
            "usb" | "tcp" => Ok(Transport::Usb),
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["udp", "usb", "tcp"],
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_and_deprecated_tcp_serialize_as_usb() {
        let usb = Transport::Usb;
        #[allow(deprecated)]
        let tcp = Transport::Tcp;
        let mut a = Vec::new();
        let mut b = Vec::new();
        ciborium::into_writer(&usb, &mut a).unwrap();
        ciborium::into_writer(&tcp, &mut b).unwrap();
        assert_eq!(a, b);
        assert_eq!(
            ciborium::from_reader::<Transport, _>(a.as_slice()).unwrap(),
            Transport::Usb
        );
        assert_eq!(
            ciborium::from_reader::<Transport, _>(b.as_slice()).unwrap(),
            Transport::Usb
        );
    }

    #[test]
    fn legacy_tcp_txt_decodes_to_usb_and_udp_stays_udp() {
        let mut udp = Vec::new();
        ciborium::into_writer(&Transport::Udp, &mut udp).unwrap();
        assert_eq!(
            ciborium::from_reader::<Transport, _>(udp.as_slice()).unwrap(),
            Transport::Udp
        );
        let mut legacy = Vec::new();
        ciborium::into_writer("tcp", &mut legacy).unwrap();
        assert_eq!(
            ciborium::from_reader::<Transport, _>(legacy.as_slice()).unwrap(),
            Transport::Usb
        );
        let mut unknown = Vec::new();
        ciborium::into_writer("sdp", &mut unknown).unwrap();
        assert!(ciborium::from_reader::<Transport, _>(unknown.as_slice()).is_err());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Facing {
    Front,
    Back,
    External,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraInfo {
    pub id: String,
    pub label: String,
    pub facing: Facing,
    pub rotation: u16,
    /// Feasible video targets for this camera, enumerated from Camera2 +
    /// MediaCodec capabilities by the phone. Never hardcoded on the desktop.
    #[serde(default)]
    pub targets: Vec<VideoTarget>,
}

/// One device-feasible video mode. `sensor_fps` is the capture/sensor rate
/// (HFR may run at 120/240 Hz); `fps` is the requested output/playout rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoTarget {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub sensor_fps: u32,
    pub max_bitrate_kbps: u32,
}

impl VideoTarget {
    pub fn high_speed(&self) -> bool {
        self.sensor_fps > 30
    }
}

/// Encoder quality profile. Names mirror familiar encoder presets; on hardware
/// encoders they select bitrate mode / bitrate budget / quality hints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityProfile {
    Ultrafast,
    Superfast,
    #[default]
    Fast,
    Medium,
    Slow,
    Graphic,
}

impl QualityProfile {
    pub const ALL: [QualityProfile; 6] = [
        Self::Ultrafast,
        Self::Superfast,
        Self::Fast,
        Self::Medium,
        Self::Slow,
        Self::Graphic,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ultrafast => "ultrafast",
            Self::Superfast => "superfast",
            Self::Fast => "fast",
            Self::Medium => "medium",
            Self::Slow => "slow",
            Self::Graphic => "graphic",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ultrafast => "Ultrafast",
            Self::Superfast => "Superfast",
            Self::Fast => "Fast",
            Self::Medium => "Medium",
            Self::Slow => "Slow",
            Self::Graphic => "Graphic (cooked)",
        }
    }

    /// Minimum adaptive bitrate floor (kbps) for this profile. `ceiling==0`
    /// means "no down-adaptation" (Graphic lets the hardware encoder cook).
    pub fn bitrate_floor(self, ceiling: u32) -> u32 {
        let ceiling = ceiling.max(1);
        match self {
            Self::Ultrafast => 300.min(ceiling),
            Self::Superfast => 500.min(ceiling),
            Self::Fast => 800.min(ceiling),
            Self::Medium => 1200.min(ceiling),
            Self::Slow => 1800.min(ceiling),
            Self::Graphic => ceiling,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoCapability {
    pub codec: VideoCodec,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioCapability {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub gop_seconds: f32,
    pub low_latency: bool,
    #[serde(default)]
    pub quality: QualityProfile,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioConfig {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
    pub bitrate_kbps: u32,
}
