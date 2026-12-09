pub mod control;
pub mod crypto;
pub mod fec;
pub mod reassembler;
pub mod rtm;

pub use control::{
    decode_control_frame, encode_control_frame, sanitize_display_name, CameraCapability,
    CameraPropId, ControlMsg, DiscoveryBeacon, NodeRole, PairingMsg, StreamFormat, TelemetryStats,
    DISCOVERY_MAGIC, MAX_CONTROL_FRAME_BYTES, MAX_DISPLAY_NAME_BYTES,
};
pub use crypto::{
    compute_sas_pin, Direction, MediaCipher, NodeIdentity, NoiseChannel, NoiseHandshake,
    ReplayWindow, SessionMediaKeys, MAX_FRAMES_PER_SESSION_KEY,
};
pub use fec::{EncodedShards, FecDecoder, FecEncoder, FecProfile, MAX_RS_DATA_SHARDS};
pub use reassembler::{AssembledFrame, FrameReassembler, ReassembleOutcome};
pub use rtm::{
    CodecFormat, RtmHeader, AEAD_TAG_BYTES, FLAG_CONFIG_CHANGE, FLAG_FEC_PARITY, FLAG_KEYFRAME,
    MAX_ASSEMBLED_FRAME_BYTES, MAX_DATA_SHARDS, MAX_FEC_SHARDS, MAX_FRAME_DIM,
    MAX_SHARD_PAYLOAD_BYTES, MAX_UDP_PACKET_BYTES, MIN_FRAME_DIM, RTM_HEADER_BYTES, RTM_MAGIC,
    RTM_VERSION,
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("invalid packet magic or header length")]
    InvalidHeader,
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    #[error("unsupported codec id: {0}")]
    UnsupportedCodec(u8),
    #[error("packet exceeds MTU limit ({0} > {MAX_UDP_PACKET_BYTES})")]
    PacketTooLarge(usize),
    #[error("assembled frame exceeds 8 MiB limit ({0} > {MAX_ASSEMBLED_FRAME_BYTES})")]
    FrameTooLarge(usize),
    #[error("invalid frame dimensions: {width}x{height}")]
    InvalidDimensions { width: u16, height: u16 },
    #[error("invalid shard geometry: slice {slice_idx}, data {data_count}, fec {fec_count}")]
    InvalidShardGeometry {
        slice_idx: u16,
        data_count: u16,
        fec_count: u16,
    },
    #[error("insufficient shards for FEC recovery (have {have}, need {need})")]
    InsufficientShards { have: usize, need: usize },
    #[error("AEAD authentication/decryption failed")]
    CryptoAuthFailed,
    #[error("session nonce space exhausted; key rotation required")]
    NonceExhausted,
    #[error("Noise handshake/transport error: {0}")]
    NoiseError(String),
    #[error("replayed or expired packet (frame_id={frame_id}, slice_idx={slice_idx})")]
    ReplayRejected { frame_id: u32, slice_idx: u16 },
    #[error("incomplete control frame")]
    IncompleteFrame,
    #[error("control serialization error: {0}")]
    Serialization(String),
}
