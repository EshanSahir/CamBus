use serde::{Deserialize, Deserializer, Serialize};

use crate::ProtoError;

pub const DISCOVERY_MAGIC: [u8; 4] = *b"CBSD";
pub const MAX_CONTROL_FRAME_BYTES: usize = 64 * 1024;
pub const MAX_DISPLAY_NAME_BYTES: usize = 64;

/// Strips ANSI escape sequences, ASCII/Unicode control chars, and bidi overrides,
/// then truncates cleanly on a UTF-8 boundary to `<= 64` bytes.
pub fn sanitize_display_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_DISPLAY_NAME_BYTES));
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1B' {
            // Strip ESC [ ... <final> (CSI) or ESC <char>
            if matches!(chars.peek(), Some('[')) {
                let _ = chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            } else {
                let _ = chars.next();
            }
            continue;
        }
        if ch.is_control()
            || matches!(
                ch,
                '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}'
            )
        {
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_DISPLAY_NAME_BYTES {
            break;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn deserialize_sanitized_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    Ok(sanitize_display_name(&raw))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeRole {
    Client,
    Server,
}

/// UDP:47770 discovery beacon payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryBeacon {
    pub magic: [u8; 4],
    pub device_id: [u8; 16],
    #[serde(deserialize_with = "deserialize_sanitized_string")]
    pub display_name: String,
    pub ed25519_pub_prefix: [u8; 8],
    pub x25519_pub: [u8; 32],
    pub control_port: u16,
    pub media_port: u16,
    pub role: NodeRole,
    pub signature: Vec<u8>,
}

impl DiscoveryBeacon {
    pub fn sanitize(&mut self) {
        self.display_name = sanitize_display_name(&self.display_name);
    }

    pub fn signable_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(64 + self.display_name.len());
        buf.extend_from_slice(&self.magic);
        buf.extend_from_slice(&self.device_id);
        buf.extend_from_slice(self.display_name.as_bytes());
        buf.extend_from_slice(&self.ed25519_pub_prefix);
        buf.extend_from_slice(&self.x25519_pub);
        buf.extend_from_slice(&self.control_port.to_be_bytes());
        buf.extend_from_slice(&self.media_port.to_be_bytes());
        buf.push(match self.role {
            NodeRole::Client => 1,
            NodeRole::Server => 2,
        });
        buf
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamFormat {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub fourcc: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraCapability {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub fourcc: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CameraPropId {
    Brightness,
    Contrast,
    Hue,
    Saturation,
    Sharpness,
    Gamma,
    WhiteBalance,
    BacklightComp,
    Gain,
    Exposure,
    Focus,
    Zoom,
    Pan,
    Tilt,
    Roll,
    Iris,
    LowLightComp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairingMsg {
    Request {
        device_id: [u8; 16],
        #[serde(deserialize_with = "deserialize_sanitized_string")]
        display_name: String,
        ed25519_pub: [u8; 32],
        x25519_pub: [u8; 32],
    },
    Challenge {
        #[serde(deserialize_with = "deserialize_sanitized_string")]
        sas_pin: String,
        ed25519_pub: [u8; 32],
        x25519_pub: [u8; 32],
    },
    Confirm {
        #[serde(deserialize_with = "deserialize_sanitized_string")]
        sas_pin: String,
    },
    Accepted,
    Rejected {
        #[serde(deserialize_with = "deserialize_sanitized_string")]
        reason: String,
    },
}

impl PairingMsg {
    pub fn sanitize(&mut self) {
        match self {
            Self::Request { display_name, .. } => {
                *display_name = sanitize_display_name(display_name);
            }
            Self::Challenge { sas_pin, .. } | Self::Confirm { sas_pin } => {
                *sas_pin = sanitize_display_name(sas_pin);
            }
            Self::Rejected { reason } => {
                *reason = sanitize_display_name(reason);
            }
            Self::Accepted => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryStats {
    pub pkt_loss_pct: f32,
    pub rtt_ms: f32,
    pub jitter_ms: f32,
    pub fec_recovered_pct: f32,
    pub rx_fps: f32,
    pub bitrate_kbps: u32,
}

/// TCP:47771 control-channel RPC message enum.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMsg {
    Pairing(PairingMsg),
    Caps(Vec<CameraCapability>),
    Wake(StreamFormat),
    Sleep,
    SetFormat(StreamFormat),
    Pli {
        frame_id: u32,
    },
    PropGet {
        prop: CameraPropId,
    },
    PropSet {
        prop: CameraPropId,
        value: i32,
        auto_flag: bool,
    },
    PropValue {
        prop: CameraPropId,
        value: i32,
        auto_flag: bool,
        min: i32,
        max: i32,
        step: i32,
        default: i32,
    },
    Telemetry(TelemetryStats),
    Kill {
        #[serde(deserialize_with = "deserialize_sanitized_string")]
        reason: String,
    },
    Heartbeat {
        timestamp_us: u64,
    },
    Ack {
        seq: u32,
    },
}

impl ControlMsg {
    pub fn sanitize(&mut self) {
        match self {
            Self::Pairing(p) => p.sanitize(),
            Self::Kill { reason } => *reason = sanitize_display_name(reason),
            _ => {}
        }
    }
}

/// Encodes a `ControlMsg` as a 4-byte big-endian length-prefixed frame.
pub fn encode_control_frame(msg: &ControlMsg) -> Result<Vec<u8>, ProtoError> {
    let payload =
        serde_json::to_vec(msg).map_err(|e| ProtoError::Serialization(e.to_string()))?;
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtoError::Serialization("control frame exceeds 64 KiB".into()));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| ProtoError::Serialization("control frame too large".into()))?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decodes a 4-byte big-endian length-prefixed `ControlMsg` frame, returning `(msg, bytes_consumed)`.
pub fn decode_control_frame(buf: &[u8]) -> Result<(ControlMsg, usize), ProtoError> {
    if buf.len() < 4 {
        return Err(ProtoError::IncompleteFrame);
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtoError::Serialization("control frame exceeds 64 KiB".into()));
    }
    if buf.len() < 4 + len {
        return Err(ProtoError::IncompleteFrame);
    }
    let msg: ControlMsg = serde_json::from_slice(&buf[4..4 + len])
        .map_err(|e| ProtoError::Serialization(e.to_string()))?;
    Ok((msg, 4 + len))
}
