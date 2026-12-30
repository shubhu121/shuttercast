pub mod clock;
pub mod control;
pub mod crypto;
pub mod discovery;
pub mod dsp;
pub mod error;
pub mod packet;
pub mod rate;
pub mod receiver;
pub mod sender;
pub mod session;
pub mod tls;

pub use error::{Error, Result};
pub use packet::{Depacketizer, Fragmenter, Frame, Header, Kind, Packet, RxStats};
pub use receiver::{
    AudioReceiver, Commands, ConnectOptions, DecodeTimeReporter, MemoryTrustStore, PairingDecision,
    Receiver, ReceiverConfig, ReceiverEvent, ReceiverStats, TrustStore,
};
pub use sender::{
    ApprovalPolicy, ClientApproval, MemoryClientApproval, Sender, SenderConfig, SenderEvent,
};

pub const PROTOCOL_VERSION: u16 = 2;
pub const DEFAULT_PORT: u16 = 4747;
pub const MEDIA_PORT_USB: u16 = 4748;
pub const MDNS_SERVICE_TYPE: &str = "_shuttercast._udp.local.";
