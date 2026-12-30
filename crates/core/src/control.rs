use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::{Error, Result};
use crate::session::{
    AudioCapability, AudioConfig, CameraInfo, Transport, VideoCapability, VideoConfig,
};

pub const RECORD_CONTROL: u8 = 0x01;
pub const RECORD_MEDIA: u8 = 0x02;
pub const MAX_RECORD_LEN: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Message {
    Hello(Hello),
    PairRequest(PairRequest),
    PairResult(PairResult),
    StartStream(StartStream),
    StreamReady(StreamReady),
    StopStream,
    StreamStopped(StreamStopped),
    KeyframeRequest,
    Feedback(Feedback),
    Ping(Ping),
    Pong(Pong),
    SetCamera(SetCamera),
    SetTorch(SetTorch),
    SetZoom(SetZoom),
    SetMirror(SetMirror),
    SetRotation(SetRotation),
    SetAudioMute(SetAudioMute),
    SetAudioGain(SetAudioGain),
    SetAudioInput(SetAudioInput),
    CameraState(CameraState),
    AudioState(AudioState),
    AudioInputs(AudioInputs),
    Stats(SenderStats),
    Error(ErrorMessage),
    Goodbye,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u16,
    pub device_id: String,
    pub device_name: String,
    pub model: String,
    pub os: String,
    pub app: String,
    pub cameras: Vec<CameraInfo>,
    pub video: Vec<VideoCapability>,
    pub audio: Vec<AudioCapability>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairRequest {
    pub client_id: String,
    pub client_name: String,
    pub protocol: u16,
    /// Six-digit rotating code shown on the phone. `None` for already-paired
    /// clients or legacy clients when the sender has rotation disabled.
    #[serde(default)]
    pub code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairResult {
    pub approved: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StartStream {
    pub video: VideoConfig,
    pub audio: Option<AudioConfig>,
    pub transport: Transport,
    pub media_port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamReady {
    pub session_id: u32,
    pub media_port: u16,
    pub encrypted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamStopped {
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Feedback {
    pub rtt_us: u32,
    pub loss_permille: u32,
    pub jitter_us: u32,
    pub decode_us: u32,
    pub received_kbps: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ping {
    pub t1: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pong {
    pub t1: u64,
    pub t2: u64,
    pub t3: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetCamera {
    pub camera_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetTorch {
    pub on: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetZoom {
    pub factor: f32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetMirror {
    pub on: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetRotation {
    pub quarter_turns: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CameraState {
    pub camera_id: String,
    pub rotation: u16,
    pub mirror: bool,
    pub torch: bool,
    pub zoom: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetAudioMute {
    pub muted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetAudioGain {
    pub gain: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AudioState {
    pub muted: bool,
    pub gain: f32,
}

/// One microphone source reported by the phone. `id` is an opaque Android
/// `AudioDeviceInfo.id`; an empty id means the system default/automatic route.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioInputInfo {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub kind: String,
}

/// Phone -> desktop: every currently available microphone source plus the
/// currently selected source id (`""` = system default / auto).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioInputs {
    pub inputs: Vec<AudioInputInfo>,
    #[serde(default)]
    pub selected: String,
}

/// Desktop -> phone: select a source id, or `""` for system default / auto.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetAudioInput {
    pub input_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderStats {
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub dropped_frames: u64,
    #[serde(default)]
    pub capture_us: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorMessage {
    pub code: String,
    pub message: String,
}

pub fn encode(message: &Message) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(128);
    ciborium::into_writer(message, &mut bytes)
        .map_err(|err| Error::Protocol(format!("cannot encode control message: {err}")))?;
    Ok(bytes)
}

pub fn decode(bytes: &[u8]) -> Result<Message> {
    ciborium::from_reader(bytes)
        .map_err(|err| Error::Protocol(format!("cannot decode control message: {err}")))
}

pub async fn write_record<W>(writer: &mut W, record_type: u8, body: &[u8]) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let len = body
        .len()
        .checked_add(1)
        .filter(|len| *len <= MAX_RECORD_LEN)
        .ok_or_else(|| Error::Protocol("record too large".into()))?;
    let mut head = [0u8; 5];
    head[..4].copy_from_slice(&(len as u32).to_be_bytes());
    head[4] = record_type;
    writer.write_all(&head).await?;
    writer.write_all(body).await?;
    Ok(())
}

pub async fn write_message<W>(writer: &mut W, message: &Message) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let body = encode(message)?;
    write_record(writer, RECORD_CONTROL, &body).await
}

#[derive(Default)]
pub struct RecordReader {
    buf: Vec<u8>,
}

impl RecordReader {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn read<R>(&mut self, reader: &mut R) -> Result<(u8, &[u8])>
    where
        R: AsyncRead + Unpin,
    {
        let mut head = [0u8; 4];
        read_exact(reader, &mut head).await?;
        let len = u32::from_be_bytes(head) as usize;
        if len == 0 || len > MAX_RECORD_LEN {
            return Err(Error::Protocol(format!("invalid record length {len}")));
        }
        self.buf.clear();
        self.buf.resize(len, 0);
        read_exact(reader, &mut self.buf).await?;
        Ok((self.buf[0], &self.buf[1..]))
    }

    pub async fn read_message<R>(&mut self, reader: &mut R) -> Result<Message>
    where
        R: AsyncRead + Unpin,
    {
        let (record_type, body) = self.read(reader).await?;
        if record_type != RECORD_CONTROL {
            return Err(Error::Protocol(format!(
                "expected a control record, got type {record_type}"
            )));
        }
        decode(body)
    }
}

async fn read_exact<R>(reader: &mut R, buf: &mut [u8]) -> Result<()>
where
    R: AsyncRead + Unpin,
{
    match reader.read_exact(buf).await {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Err(Error::Closed),
        Err(err) => Err(Error::Io(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{AudioCodec, Facing, VideoCodec};

    fn sample_messages() -> Vec<Message> {
        vec![
            Message::Hello(Hello {
                protocol: crate::PROTOCOL_VERSION,
                device_id: "00112233445566778899aabbccddeeff".into(),
                device_name: "Pixel 9".into(),
                model: "Pixel 9".into(),
                os: "Android 16".into(),
                app: "0.1.0".into(),
                cameras: vec![CameraInfo {
                    id: "0".into(),
                    label: "Back".into(),
                    facing: Facing::Back,
                    rotation: 90,
                    targets: Vec::new(),
                }],
                video: vec![VideoCapability {
                    codec: VideoCodec::H264,
                    max_width: 1920,
                    max_height: 1080,
                    max_fps: 60,
                }],
                audio: vec![AudioCapability {
                    codec: AudioCodec::Opus,
                    sample_rate: 48000,
                    channels: 1,
                }],
            }),
            Message::PairRequest(PairRequest {
                client_id: "client".into(),
                client_name: "Workstation".into(),
                protocol: crate::PROTOCOL_VERSION,
                code: Some("123456".into()),
            }),
            Message::PairResult(PairResult {
                approved: false,
                reason: Some("declined".into()),
            }),
            Message::StartStream(StartStream {
                video: VideoConfig {
                    codec: VideoCodec::H264,
                    width: 1280,
                    height: 720,
                    fps: 30,
                    bitrate_kbps: 4000,
                    gop_seconds: 1.0,
                    low_latency: true,
                    quality: Default::default(),
                },
                audio: Some(AudioConfig {
                    codec: AudioCodec::Opus,
                    sample_rate: 48_000,
                    channels: 1,
                    bitrate_kbps: 32,
                }),
                transport: Transport::Usb,
                media_port: crate::MEDIA_PORT_USB,
            }),
            Message::StreamReady(StreamReady {
                session_id: 7,
                media_port: 40000,
                encrypted: true,
            }),
            Message::StopStream,
            Message::StreamStopped(StreamStopped {
                reason: "stopped by receiver".into(),
            }),
            Message::KeyframeRequest,
            Message::Feedback(Feedback {
                rtt_us: 2300,
                loss_permille: 12,
                jitter_us: 400,
                decode_us: 3100,
                received_kbps: 3950,
            }),
            Message::Ping(Ping { t1: 123 }),
            Message::Pong(Pong {
                t1: 123,
                t2: 456,
                t3: 457,
            }),
            Message::SetCamera(SetCamera {
                camera_id: "1".into(),
            }),
            Message::SetTorch(SetTorch { on: true }),
            Message::SetZoom(SetZoom { factor: 2.0 }),
            Message::SetMirror(SetMirror { on: false }),
            Message::SetRotation(SetRotation { quarter_turns: 1 }),
            Message::SetAudioMute(SetAudioMute { muted: true }),
            Message::SetAudioGain(SetAudioGain { gain: 0.75 }),
            Message::SetAudioInput(SetAudioInput {
                input_id: "12".into(),
            }),
            Message::CameraState(CameraState {
                camera_id: "1".into(),
                rotation: 270,
                mirror: true,
                torch: false,
                zoom: 1.5,
            }),
            Message::AudioState(AudioState {
                muted: false,
                gain: 1.25,
            }),
            Message::AudioInputs(AudioInputs {
                inputs: vec![
                    AudioInputInfo {
                        id: "11".into(),
                        name: "Phone microphone".into(),
                        kind: "builtin_mic".into(),
                    },
                    AudioInputInfo {
                        id: "12".into(),
                        name: "Bluetooth headset".into(),
                        kind: "bluetooth".into(),
                    },
                ],
                selected: "12".into(),
            }),
            Message::Stats(SenderStats {
                fps: 30,
                bitrate_kbps: 4100,
                dropped_frames: 2,
                capture_us: Some(1_700_000_000_123_456),
            }),
            Message::Error(ErrorMessage {
                code: "busy".into(),
                message: "another client is connected".into(),
            }),
            Message::Goodbye,
        ]
    }

    #[test]
    fn every_message_round_trips_through_cbor() {
        for message in sample_messages() {
            let bytes = encode(&message).unwrap();
            assert_eq!(decode(&bytes).unwrap(), message, "{message:?}");
        }
    }

    #[test]
    fn usb_transport_and_optional_capture_us_round_trip() {
        let usb = Message::StartStream(StartStream {
            video: VideoConfig {
                codec: VideoCodec::H264,
                width: 1280,
                height: 720,
                fps: 30,
                bitrate_kbps: 4000,
                gop_seconds: 1.0,
                low_latency: true,
                quality: Default::default(),
            },
            audio: None,
            transport: Transport::Usb,
            media_port: crate::MEDIA_PORT_USB,
        });
        assert_eq!(decode(&encode(&usb).unwrap()).unwrap(), usb);

        let stats = SenderStats {
            fps: 60,
            bitrate_kbps: 8000,
            dropped_frames: 0,
            capture_us: Some(42_000),
        };
        let bytes = encode(&Message::Stats(stats.clone())).unwrap();
        assert_eq!(decode(&bytes).unwrap(), Message::Stats(stats));
    }

    #[test]
    fn audio_inputs_messages_round_trip_default_and_explicit_source() {
        for state in [
            AudioInputs {
                inputs: vec![AudioInputInfo {
                    id: "7".into(),
                    name: "Phone microphone".into(),
                    kind: "builtin_mic".into(),
                }],
                selected: String::new(),
            },
            AudioInputs {
                inputs: vec![AudioInputInfo {
                    id: "9".into(),
                    name: "Bluetooth headset".into(),
                    kind: "bluetooth".into(),
                }],
                selected: "9".into(),
            },
        ] {
            let message = Message::AudioInputs(state);
            assert_eq!(decode(&encode(&message).unwrap()).unwrap(), message);
        }
        for input_id in ["", "12"] {
            let message = Message::SetAudioInput(SetAudioInput {
                input_id: input_id.into(),
            });
            assert_eq!(decode(&encode(&message).unwrap()).unwrap(), message);
        }
    }

    #[test]
    fn legacy_sender_stats_without_capture_us_decode_as_none() {
        let legacy = SenderStats {
            fps: 30,
            bitrate_kbps: 2000,
            dropped_frames: 1,
            capture_us: None,
        };
        let entries = vec![
            (
                ciborium::value::Value::Text("fps".into()),
                ciborium::value::Value::Integer(30.into()),
            ),
            (
                ciborium::value::Value::Text("bitrate_kbps".into()),
                ciborium::value::Value::Integer(2000.into()),
            ),
            (
                ciborium::value::Value::Text("dropped_frames".into()),
                ciborium::value::Value::Integer(1.into()),
            ),
        ];
        let value = ciborium::value::Value::Map(vec![(
            ciborium::value::Value::Text("stats".into()),
            ciborium::value::Value::Map(entries),
        )]);
        let mut bytes = Vec::new();
        ciborium::into_writer(&value, &mut bytes).unwrap();
        assert_eq!(
            decode(&bytes).unwrap(),
            Message::Stats(SenderStats {
                capture_us: None,
                ..legacy
            })
        );
    }

    #[test]
    fn unknown_fields_inside_a_message_are_ignored() {
        let hello = Hello {
            protocol: 1,
            device_id: "id".into(),
            device_name: "name".into(),
            model: "model".into(),
            os: "os".into(),
            app: "app".into(),
            cameras: vec![],
            video: vec![],
            audio: vec![],
        };
        let ciborium::value::Value::Map(mut entries) =
            ciborium::value::Value::serialized(&hello).unwrap()
        else {
            panic!("a struct serializes to a map");
        };
        entries.push((
            ciborium::value::Value::Text("future_field".into()),
            ciborium::value::Value::Integer(42.into()),
        ));
        let value = ciborium::value::Value::Map(vec![(
            ciborium::value::Value::Text("hello".into()),
            ciborium::value::Value::Map(entries),
        )]);
        let mut bytes = Vec::new();
        ciborium::into_writer(&value, &mut bytes).unwrap();
        assert_eq!(decode(&bytes).unwrap(), Message::Hello(hello));
    }

    #[tokio::test]
    async fn records_round_trip_and_report_clean_eof() {
        let mut wire = Vec::new();
        let message = Message::KeyframeRequest;
        write_message(&mut wire, &message).await.unwrap();
        write_record(&mut wire, RECORD_MEDIA, &[1, 2, 3])
            .await
            .unwrap();

        let mut reader = wire.as_slice();
        let mut records = RecordReader::new();
        assert_eq!(records.read_message(&mut reader).await.unwrap(), message);
        let (record_type, body) = records.read(&mut reader).await.unwrap();
        assert_eq!(record_type, RECORD_MEDIA);
        assert_eq!(body, [1, 2, 3]);
        assert!(matches!(
            records.read(&mut reader).await,
            Err(Error::Closed)
        ));
    }

    #[tokio::test]
    async fn zero_length_records_are_rejected() {
        let mut reader: &[u8] = &[0, 0, 0, 0];
        let mut records = RecordReader::new();
        assert!(matches!(
            records.read(&mut reader).await,
            Err(Error::Protocol(_))
        ));
    }
}
