use crate::ProtoError;

pub const RTM_MAGIC: [u8; 2] = [0xCB, 0x52];
pub const RTM_VERSION: u8 = 1;
pub const RTM_HEADER_BYTES: usize = 28;
pub const MAX_SHARD_PAYLOAD_BYTES: usize = 1120;
pub const AEAD_TAG_BYTES: usize = 16;
pub const MAX_UDP_PACKET_BYTES: usize = 1180;

/// Strict DoS / OOM hardening caps
pub const MAX_DATA_SHARDS: u16 = 8192;
pub const MAX_FEC_SHARDS: u16 = 2048;
pub const MAX_ASSEMBLED_FRAME_BYTES: usize = 8 * 1024 * 1024; // 8 MiB
pub const MIN_FRAME_DIM: u16 = 16;
pub const MAX_FRAME_DIM: u16 = 4096;

pub const FLAG_KEYFRAME: u8 = 0x01;
pub const FLAG_FEC_PARITY: u8 = 0x02;
pub const FLAG_CONFIG_CHANGE: u8 = 0x04;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CodecFormat {
    H264AnnexB = 1,
    HevcAnnexB = 2,
    RawNv12 = 3,
}

impl CodecFormat {
    pub fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            1 => Ok(Self::H264AnnexB),
            2 => Ok(Self::HevcAnnexB),
            3 => Ok(Self::RawNv12),
            other => Err(ProtoError::UnsupportedCodec(other)),
        }
    }
}

/// 28-byte CamBus-RTM binary wire header (network byte order / big-endian).
/// Also passed directly as AEAD Associated Authenticated Data (AAD).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtmHeader {
    pub version: u8,
    pub flags: u8,
    pub codec: CodecFormat,
    pub frame_id: u32,
    pub slice_idx: u16,
    pub data_count: u16,
    pub fec_count: u16,
    pub width: u16,
    pub height: u16,
    /// Unpadded byte length of the final data shard (`1..=1120`), or `0` if empty/legacy.
    pub reserved: u16,
    pub pts_us: u64,
}

impl RtmHeader {
    #[inline]
    pub fn is_keyframe(&self) -> bool {
        (self.flags & FLAG_KEYFRAME) != 0
    }

    #[inline]
    pub fn is_fec_parity(&self) -> bool {
        (self.flags & FLAG_FEC_PARITY) != 0
    }

    #[inline]
    pub fn is_config_change(&self) -> bool {
        (self.flags & FLAG_CONFIG_CHANGE) != 0
    }

    #[inline]
    pub fn total_shards(&self) -> u32 {
        self.data_count as u32 + self.fec_count as u32
    }

    /// Validates shard counts, dimensions, and maximum assembled frame bounds before any allocation.
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.data_count == 0
            || self.data_count > MAX_DATA_SHARDS
            || self.fec_count > MAX_FEC_SHARDS
            || (self.slice_idx as u32) >= (self.data_count as u32 + self.fec_count as u32)
            || (self.reserved as usize) > MAX_SHARD_PAYLOAD_BYTES
        {
            return Err(ProtoError::InvalidShardGeometry {
                slice_idx: self.slice_idx,
                data_count: self.data_count,
                fec_count: self.fec_count,
            });
        }

        let is_parity_flag = (self.flags & FLAG_FEC_PARITY) != 0;
        if (self.slice_idx >= self.data_count) != is_parity_flag {
            return Err(ProtoError::InvalidShardGeometry {
                slice_idx: self.slice_idx,
                data_count: self.data_count,
                fec_count: self.fec_count,
            });
        }

        if !(MIN_FRAME_DIM..=MAX_FRAME_DIM).contains(&self.width)
            || !(MIN_FRAME_DIM..=MAX_FRAME_DIM).contains(&self.height)
        {
            return Err(ProtoError::InvalidDimensions {
                width: self.width,
                height: self.height,
            });
        }
        if self.codec == CodecFormat::RawNv12 && ((self.width & 1) != 0 || (self.height & 1) != 0)
        {
            return Err(ProtoError::InvalidDimensions {
                width: self.width,
                height: self.height,
            });
        }

        let tail = if self.reserved == 0 {
            MAX_SHARD_PAYLOAD_BYTES
        } else {
            self.reserved as usize
        };
        let estimated_bytes = (self.data_count as usize - 1)
            .checked_mul(MAX_SHARD_PAYLOAD_BYTES)
            .and_then(|prefix| prefix.checked_add(tail))
            .ok_or(ProtoError::FrameTooLarge(usize::MAX))?;
        if estimated_bytes > MAX_ASSEMBLED_FRAME_BYTES {
            return Err(ProtoError::FrameTooLarge(estimated_bytes));
        }

        Ok(())
    }

    pub fn encode(&self) -> [u8; RTM_HEADER_BYTES] {
        let mut buf = [0u8; RTM_HEADER_BYTES];
        self.encode_into(&mut buf);
        buf
    }

    pub fn encode_into(&self, out: &mut [u8]) {
        debug_assert!(out.len() >= RTM_HEADER_BYTES);
        out[0] = RTM_MAGIC[0];
        out[1] = RTM_MAGIC[1];
        out[2] = ((self.version & 0x0F) << 4) | (self.flags & 0x0F);
        out[3] = self.codec as u8;
        out[4..8].copy_from_slice(&self.frame_id.to_be_bytes());
        out[8..10].copy_from_slice(&self.slice_idx.to_be_bytes());
        out[10..12].copy_from_slice(&self.data_count.to_be_bytes());
        out[12..14].copy_from_slice(&self.fec_count.to_be_bytes());
        out[14..16].copy_from_slice(&self.width.to_be_bytes());
        out[16..18].copy_from_slice(&self.height.to_be_bytes());
        out[18..20].copy_from_slice(&self.reserved.to_be_bytes());
        out[20..28].copy_from_slice(&self.pts_us.to_be_bytes());
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < RTM_HEADER_BYTES {
            return Err(ProtoError::InvalidHeader);
        }
        if buf[0] != RTM_MAGIC[0] || buf[1] != RTM_MAGIC[1] {
            return Err(ProtoError::InvalidHeader);
        }
        let version = (buf[2] >> 4) & 0x0F;
        if version != RTM_VERSION {
            return Err(ProtoError::UnsupportedVersion(version));
        }
        let flags = buf[2] & 0x0F;
        let codec = CodecFormat::from_u8(buf[3])?;
        let frame_id = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let slice_idx = u16::from_be_bytes([buf[8], buf[9]]);
        let data_count = u16::from_be_bytes([buf[10], buf[11]]);
        let fec_count = u16::from_be_bytes([buf[12], buf[13]]);
        let width = u16::from_be_bytes([buf[14], buf[15]]);
        let height = u16::from_be_bytes([buf[16], buf[17]]);
        let reserved = u16::from_be_bytes([buf[18], buf[19]]);
        let pts_us = u64::from_be_bytes([
            buf[20], buf[21], buf[22], buf[23], buf[24], buf[25], buf[26], buf[27],
        ]);

        let hdr = Self {
            version,
            flags,
            codec,
            frame_id,
            slice_idx,
            data_count,
            fec_count,
            width,
            height,
            reserved,
            pts_us,
        };
        hdr.validate()?;
        Ok(hdr)
    }
}
