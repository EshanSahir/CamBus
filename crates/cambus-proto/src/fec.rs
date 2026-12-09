use crate::{
    ProtoError, MAX_ASSEMBLED_FRAME_BYTES, MAX_DATA_SHARDS, MAX_FEC_SHARDS,
    MAX_SHARD_PAYLOAD_BYTES,
};

/// Maximum data shards per single Reed-Solomon Cauchy block (`k <= 128`, `p <= 64`, `k+p <= 192 < 255`).
pub const MAX_RS_DATA_SHARDS: usize = 128;
pub const MAX_RS_PARITY_SHARDS: usize = 64;

/// Primitive polynomial for GF(2^8): x^8 + x^4 + x^3 + x^2 + 1 (0x11D).
const GF_POLY: u16 = 0x11D;

struct GfTables {
    exp: [u8; 512],
    log: [u8; 256],
    mul: [[u8; 256]; 256],
}

const fn build_gf_tables() -> GfTables {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= GF_POLY;
        }
        i += 1;
    }
    exp[510] = exp[0];
    exp[511] = exp[1];

    let mut mul = [[0u8; 256]; 256];
    let mut a = 1;
    while a < 256 {
        let mut b = 1;
        while b < 256 {
            let sum = log[a] as usize + log[b] as usize;
            mul[a][b] = exp[sum];
            b += 1;
        }
        a += 1;
    }

    GfTables { exp, log, mul }
}

static GF: GfTables = build_gf_tables();

#[inline]
pub fn gf_mul(a: u8, b: u8) -> u8 {
    GF.mul[a as usize][b as usize]
}

#[inline]
pub fn gf_inv(a: u8) -> u8 {
    debug_assert!(a != 0, "cannot invert 0 in GF(2^8)");
    if a == 0 {
        return 0;
    }
    GF.exp[255 - GF.log[a as usize] as usize]
}

#[inline]
pub fn gf_div(a: u8, b: u8) -> u8 {
    debug_assert!(b != 0, "division by 0 in GF(2^8)");
    if a == 0 || b == 0 {
        return 0;
    }
    let diff = GF.log[a as usize] as usize + 255 - GF.log[b as usize] as usize;
    GF.exp[diff]
}

#[inline]
fn gf_mul_add_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 0 {
        return;
    }
    if coeff == 1 {
        for (d, &s) in dst.iter_mut().zip(src.iter()) {
            *d ^= s;
        }
        return;
    }
    let row = &GF.mul[coeff as usize];
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d ^= row[s as usize];
    }
}

/// Adaptive FEC profile matching link conditions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FecProfile {
    /// Direct GbE: 0 parity shards.
    GbE,
    /// Normal Wi-Fi: 2 parity shards per 8 data shards (minimum 2 when enabled).
    NormalWifi,
    /// Lossy Wi-Fi: 2 parity shards per 4 data shards (minimum 3 when `data_count >= 2` for 3-packet burst tolerance).
    LossyWifi,
    /// Explicit `(group_k, parity_p)` ratio.
    Custom { group_k: u16, parity_p: u16 },
}

impl FecProfile {
    pub fn parity_count_for(&self, data_count: usize) -> usize {
        if data_count == 0 {
            return 0;
        }
        match *self {
            Self::GbE => 0,
            Self::NormalWifi => ((data_count + 7) / 8) * 2,
            Self::LossyWifi => {
                let scaled = ((data_count + 3) / 4) * 2;
                if data_count >= 2 {
                    scaled.max(3)
                } else {
                    scaled.max(1)
                }
            }
            Self::Custom { group_k, parity_p } => {
                if group_k == 0 || parity_p == 0 {
                    0
                } else {
                    let gk = group_k as usize;
                    ((data_count + gk - 1) / gk) * (parity_p as usize)
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct EncodedShards {
    pub data_shards: Vec<Vec<u8>>,
    pub parity_shards: Vec<Vec<u8>>,
    pub data_count: u16,
    pub fec_count: u16,
    pub last_shard_len: u16,
}

#[derive(Debug, Clone, Copy)]
struct RsBlockPlan {
    data_start: usize,
    data_len: usize,
    parity_start: usize,
    parity_len: usize,
}

fn compute_block_plans(data_count: usize, fec_count: usize) -> Vec<RsBlockPlan> {
    if data_count == 0 {
        return Vec::new();
    }
    let num_blocks = (data_count + MAX_RS_DATA_SHARDS - 1) / MAX_RS_DATA_SHARDS;
    let base_k = data_count / num_blocks;
    let rem_k = data_count % num_blocks;
    let base_p = fec_count / num_blocks;
    let rem_p = fec_count % num_blocks;

    let mut plans = Vec::with_capacity(num_blocks);
    let mut d_off = 0usize;
    let mut p_off = 0usize;
    for b in 0..num_blocks {
        let dk = base_k + usize::from(b < rem_k);
        let pk = (base_p + usize::from(b < rem_p)).min(MAX_RS_PARITY_SHARDS);
        plans.push(RsBlockPlan {
            data_start: d_off,
            data_len: dk,
            parity_start: p_off,
            parity_len: pk,
        });
        d_off += dk;
        p_off += pk;
    }
    plans
}

/// Returns systematic Cauchy parity matrix coefficient for `(block_k, parity_row, data_col)`.
/// For `parity_count == 1`, row 0 is pure XOR (`1` everywhere) for zero-multiply fast path.
#[inline]
fn parity_coeff(block_k: usize, parity_count: usize, parity_row: usize, data_col: usize) -> u8 {
    if parity_count == 1 {
        1
    } else {
        let x = (block_k + parity_row) as u8;
        let y = data_col as u8;
        gf_inv(x ^ y)
    }
}

pub struct FecEncoder;

impl FecEncoder {
    /// Splits `frame` into `<= 1120`-byte data shards and generates systematic GF(2^8) RS/XOR parity shards.
    pub fn encode_frame(frame: &[u8], profile: FecProfile) -> Result<EncodedShards, ProtoError> {
        if frame.is_empty() {
            return Ok(EncodedShards {
                data_shards: vec![Vec::new()],
                parity_shards: Vec::new(),
                data_count: 1,
                fec_count: 0,
                last_shard_len: 0,
            });
        }

        if frame.len() > MAX_ASSEMBLED_FRAME_BYTES {
            return Err(ProtoError::FrameTooLarge(frame.len()));
        }
        let data_count = (frame.len() + MAX_SHARD_PAYLOAD_BYTES - 1) / MAX_SHARD_PAYLOAD_BYTES;
        if data_count > MAX_DATA_SHARDS as usize {
            return Err(ProtoError::FrameTooLarge(frame.len()));
        }

        let requested_fec = profile.parity_count_for(data_count);
        let plans = compute_block_plans(data_count, requested_fec);
        let actual_fec: usize = plans.iter().map(|p| p.parity_len).sum();
        if actual_fec > MAX_FEC_SHARDS as usize {
            return Err(ProtoError::InvalidShardGeometry {
                slice_idx: 0,
                data_count: data_count as u16,
                fec_count: actual_fec.min(u16::MAX as usize) as u16,
            });
        }

        let mut data_shards = Vec::with_capacity(data_count);
        for chunk in frame.chunks(MAX_SHARD_PAYLOAD_BYTES) {
            data_shards.push(chunk.to_vec());
        }
        let last_shard_len = data_shards.last().map(|s| s.len()).unwrap_or(0) as u16;

        let mut parity_shards = Vec::with_capacity(actual_fec);

        for plan in plans {
            if plan.parity_len == 0 {
                continue;
            }
            let block_shard_len = data_shards[plan.data_start..plan.data_start + plan.data_len]
                .iter()
                .map(|s| s.len())
                .max()
                .unwrap_or(0);

            for p_row in 0..plan.parity_len {
                let mut parity = vec![0u8; block_shard_len];
                for d_col in 0..plan.data_len {
                    let coeff = parity_coeff(plan.data_len, plan.parity_len, p_row, d_col);
                    let src = &data_shards[plan.data_start + d_col];
                    gf_mul_add_slice(&mut parity[..src.len()], src, coeff);
                }
                parity_shards.push(parity);
            }
        }

        Ok(EncodedShards {
            data_shards,
            parity_shards,
            data_count: data_count as u16,
            fec_count: actual_fec as u16,
            last_shard_len,
        })
    }
}

pub struct FecDecoder;

impl FecDecoder {
    /// Checks whether all blocks in `received` (length `data_count + fec_count`) have enough shards to decode.
    pub fn can_reconstruct(data_count: u16, fec_count: u16, received: &[Option<Vec<u8>>]) -> bool {
        let dc = data_count as usize;
        let fc = fec_count as usize;
        if dc == 0
            || data_count > MAX_DATA_SHARDS
            || fec_count > MAX_FEC_SHARDS
            || received.len() < dc + fc
        {
            return false;
        }
        let plans = compute_block_plans(dc, fc);
        for plan in plans {
            let have_data = (0..plan.data_len)
                .filter(|&j| received[plan.data_start + j].is_some())
                .count();
            if have_data == plan.data_len {
                continue;
            }
            let have_parity = (0..plan.parity_len)
                .filter(|&i| received[dc + plan.parity_start + i].is_some())
                .count();
            if have_data + have_parity < plan.data_len {
                return false;
            }
        }
        true
    }

    /// Reconstructs the original frame bytes from `received` shards (`0..data_count` data, `data_count..` parity).
    /// Returns `(frame_bytes, used_fec)`.
    pub fn reconstruct_frame(
        data_count: u16,
        fec_count: u16,
        last_shard_len: u16,
        received: &[Option<Vec<u8>>],
    ) -> Result<(Vec<u8>, bool), ProtoError> {
        let dc = data_count as usize;
        let fc = fec_count as usize;
        if dc == 0
            || data_count > MAX_DATA_SHARDS
            || fec_count > MAX_FEC_SHARDS
            || (last_shard_len as usize) > MAX_SHARD_PAYLOAD_BYTES
            || received.len() < dc + fc
        {
            return Err(ProtoError::InvalidShardGeometry {
                slice_idx: 0,
                data_count,
                fec_count,
            });
        }
        let tail = if last_shard_len == 0 {
            MAX_SHARD_PAYLOAD_BYTES
        } else {
            last_shard_len as usize
        };
        let estimated_len = (dc - 1)
            .checked_mul(MAX_SHARD_PAYLOAD_BYTES)
            .and_then(|v| v.checked_add(tail))
            .ok_or(ProtoError::FrameTooLarge(usize::MAX))?;
        if estimated_len > MAX_ASSEMBLED_FRAME_BYTES {
            return Err(ProtoError::FrameTooLarge(estimated_len));
        }
        for shard in received.iter().take(dc + fc).flatten() {
            if shard.len() > MAX_SHARD_PAYLOAD_BYTES {
                return Err(ProtoError::PacketTooLarge(shard.len()));
            }
        }

        let plans = compute_block_plans(dc, fc);
        let mut recovered_shards: Vec<Vec<u8>> = vec![Vec::new(); dc];
        let mut used_fec = false;

        for plan in plans {
            let k = plan.data_len;
            let p = plan.parity_len;

            let missing_data: Vec<usize> = (0..k)
                .filter(|&j| received[plan.data_start + j].is_none())
                .collect();

            if missing_data.is_empty() {
                for j in 0..k {
                    recovered_shards[plan.data_start + j] =
                        received[plan.data_start + j].as_ref().unwrap().clone();
                }
                continue;
            }

            used_fec = true;

            // Collect k rows: available data rows first, then available parity rows.
            let mut row_sources: Vec<(usize, &[u8])> = Vec::with_capacity(k);
            let mut matrix_rows: Vec<Vec<u8>> = Vec::with_capacity(k);
            let mut max_len = 0usize;

            for j in 0..k {
                if let Some(ref buf) = received[plan.data_start + j] {
                    let mut row = vec![0u8; k];
                    row[j] = 1;
                    matrix_rows.push(row);
                    max_len = max_len.max(buf.len());
                    row_sources.push((row_sources.len(), buf.as_slice()));
                }
            }

            for i in 0..p {
                if matrix_rows.len() == k {
                    break;
                }
                if let Some(ref buf) = received[dc + plan.parity_start + i] {
                    let mut row = vec![0u8; k];
                    for c in 0..k {
                        row[c] = parity_coeff(k, p, i, c);
                    }
                    matrix_rows.push(row);
                    max_len = max_len.max(buf.len());
                    row_sources.push((row_sources.len(), buf.as_slice()));
                }
            }

            if matrix_rows.len() < k {
                return Err(ProtoError::InsufficientShards {
                    have: matrix_rows.len(),
                    need: k,
                });
            }

            // Invert `matrix_rows` (k x k) via Gauss-Jordan over GF(2^8).
            let inv = invert_gf_matrix(&mut matrix_rows)?;

            // Reconstruct each missing data shard in this block.
            for j in 0..k {
                let global_idx = plan.data_start + j;
                if let Some(ref buf) = received[global_idx] {
                    recovered_shards[global_idx] = buf.clone();
                    continue;
                }

                let mut out = vec![0u8; max_len];
                for (col_idx, &(_, src)) in row_sources.iter().enumerate() {
                    let coeff = inv[j][col_idx];
                    if coeff != 0 {
                        gf_mul_add_slice(&mut out[..src.len()], src, coeff);
                    }
                }
                recovered_shards[global_idx] = out;
            }
        }

        // Trim padded final shard to `last_shard_len` if known.
        if last_shard_len > 0 {
            if let Some(last) = recovered_shards.last_mut() {
                let target_len = (last_shard_len as usize).min(MAX_SHARD_PAYLOAD_BYTES);
                if last.len() > target_len {
                    last.truncate(target_len);
                }
            }
        }

        let total_len: usize = recovered_shards.iter().map(|s| s.len()).sum();
        let mut frame = Vec::with_capacity(total_len);
        for (idx, shard) in recovered_shards.into_iter().enumerate() {
            if idx + 1 < dc && shard.len() > MAX_SHARD_PAYLOAD_BYTES {
                frame.extend_from_slice(&shard[..MAX_SHARD_PAYLOAD_BYTES]);
            } else {
                frame.extend_from_slice(&shard);
            }
        }

        Ok((frame, used_fec))
    }
}

fn invert_gf_matrix(mat: &mut [Vec<u8>]) -> Result<Vec<Vec<u8>>, ProtoError> {
    let n = mat.len();
    let mut inv = vec![vec![0u8; n]; n];
    for i in 0..n {
        inv[i][i] = 1;
    }

    for col in 0..n {
        let pivot_row = (col..n).find(|&r| mat[r][col] != 0).ok_or(ProtoError::InsufficientShards {
            have: col,
            need: n,
        })?;
        if pivot_row != col {
            mat.swap(col, pivot_row);
            inv.swap(col, pivot_row);
        }

        let pivot_val = mat[col][col];
        if pivot_val != 1 {
            let scale = gf_inv(pivot_val);
            for j in 0..n {
                mat[col][j] = gf_mul(mat[col][j], scale);
                inv[col][j] = gf_mul(inv[col][j], scale);
            }
        }

        for r in 0..n {
            if r == col {
                continue;
            }
            let factor = mat[r][col];
            if factor == 0 {
                continue;
            }
            for j in 0..n {
                mat[r][j] ^= gf_mul(factor, mat[col][j]);
                inv[r][j] ^= gf_mul(factor, inv[col][j]);
            }
        }
    }

    Ok(inv)
}
