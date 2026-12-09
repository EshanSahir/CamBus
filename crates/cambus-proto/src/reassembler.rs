use std::time::{Duration, Instant};

use crate::{CodecFormat, FecDecoder, ProtoError, RtmHeader, MAX_SHARD_PAYLOAD_BYTES};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledFrame {
    pub frame_id: u32,
    pub codec: CodecFormat,
    pub width: u16,
    pub height: u16,
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub config_change: bool,
    pub fec_recovered: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReassembleOutcome {
    Pending,
    DroppedLate,
    DuplicateShard,
    FrameReady {
        frame: AssembledFrame,
        /// Set when an older incomplete frame was evicted (`CMD_PLI` should be sent).
        evicted_incomplete: Option<u32>,
    },
    EvictedIncomplete {
        dropped_frame_id: u32,
    },
}

#[derive(Debug)]
struct InFlightFrame {
    frame_id: u32,
    codec: CodecFormat,
    width: u16,
    height: u16,
    pts_us: u64,
    is_keyframe: bool,
    config_change: bool,
    data_count: u16,
    fec_count: u16,
    last_shard_len: u16,
    shards: Vec<Option<Vec<u8>>>,
    received_count: usize,
    superseded_at: Option<Instant>,
}

impl InFlightFrame {
    fn new(header: &RtmHeader) -> Self {
        let total = header.data_count as usize + header.fec_count as usize;
        Self {
            frame_id: header.frame_id,
            codec: header.codec,
            width: header.width,
            height: header.height,
            pts_us: header.pts_us,
            is_keyframe: header.is_keyframe(),
            config_change: header.is_config_change(),
            data_count: header.data_count,
            fec_count: header.fec_count,
            last_shard_len: header.reserved,
            shards: vec![None; total],
            received_count: 0,
            superseded_at: None,
        }
    }

    fn insert(&mut self, slice_idx: u16, payload: Vec<u8>) -> Result<bool, ProtoError> {
        let idx = slice_idx as usize;
        if idx >= self.shards.len() {
            return Err(ProtoError::InvalidShardGeometry {
                slice_idx,
                data_count: self.data_count,
                fec_count: self.fec_count,
            });
        }
        if self.shards[idx].is_some() {
            return Ok(false);
        }
        self.shards[idx] = Some(payload);
        self.received_count += 1;
        Ok(true)
    }

    fn try_complete(&self) -> Result<Option<AssembledFrame>, ProtoError> {
        if self.received_count < self.data_count as usize {
            return Ok(None);
        }
        if !FecDecoder::can_reconstruct(self.data_count, self.fec_count, &self.shards) {
            return Ok(None);
        }
        let (data, fec_recovered) = FecDecoder::reconstruct_frame(
            self.data_count,
            self.fec_count,
            self.last_shard_len,
            &self.shards,
        )?;
        Ok(Some(AssembledFrame {
            frame_id: self.frame_id,
            codec: self.codec,
            width: self.width,
            height: self.height,
            pts_us: self.pts_us,
            is_keyframe: self.is_keyframe,
            config_change: self.config_change,
            fec_recovered,
            data,
        }))
    }
}

/// Bounded 1-frame eviction reassembler (`current_assembling` + `latest_assembling`).
/// Never buffers >2 incomplete frames; evicts stale incomplete frames after `grace_window`
/// (default 4 ms) or immediately when `latest` completes.
#[derive(Debug)]
pub struct FrameReassembler {
    last_decoded_frame_id: Option<u32>,
    current: Option<InFlightFrame>,
    latest: Option<InFlightFrame>,
    grace_window: Duration,
}

impl Default for FrameReassembler {
    fn default() -> Self {
        Self::new(Duration::from_millis(4))
    }
}

impl FrameReassembler {
    pub fn new(grace_window: Duration) -> Self {
        Self {
            last_decoded_frame_id: None,
            current: None,
            latest: None,
            grace_window,
        }
    }

    pub fn last_decoded_frame_id(&self) -> Option<u32> {
        self.last_decoded_frame_id
    }

    pub fn in_flight_count(&self) -> usize {
        usize::from(self.current.is_some()) + usize::from(self.latest.is_some())
    }

    /// Expires `current` if it has been superseded by `latest` for at least `grace_window`.
    /// Returns the evicted incomplete `frame_id` (triggering `CMD_PLI`).
    pub fn poll_expired(&mut self, now: Instant) -> Option<u32> {
        let should_evict = self
            .current
            .as_ref()
            .and_then(|c| c.superseded_at)
            .map(|t| now.duration_since(t) >= self.grace_window)
            .unwrap_or(false);

        if should_evict {
            let dropped = self.current.take().map(|c| c.frame_id);
            self.current = self.latest.take();
            if let Some(id) = dropped {
                self.last_decoded_frame_id = Some(
                    self.last_decoded_frame_id
                        .map_or(id, |prev| prev.max(id)),
                );
            }
            dropped
        } else {
            None
        }
    }

    pub fn push_shard(
        &mut self,
        header: &RtmHeader,
        payload: Vec<u8>,
        now: Instant,
    ) -> Result<ReassembleOutcome, ProtoError> {
        header.validate()?;
        if payload.len() > MAX_SHARD_PAYLOAD_BYTES {
            return Err(ProtoError::PacketTooLarge(payload.len()));
        }
        if let Some(last) = self.last_decoded_frame_id {
            if header.frame_id <= last {
                return Ok(ReassembleOutcome::DroppedLate);
            }
        }

        // First check if the superseded current frame's grace window already expired.
        let mut evicted_on_entry = self.poll_expired(now);

        if self.current.is_none() {
            let mut slot = InFlightFrame::new(header);
            slot.insert(header.slice_idx, payload)?;
            if let Some(frame) = slot.try_complete()? {
                self.last_decoded_frame_id = Some(frame.frame_id);
                return Ok(ReassembleOutcome::FrameReady {
                    frame,
                    evicted_incomplete: evicted_on_entry,
                });
            }
            self.current = Some(slot);
            return Ok(match evicted_on_entry {
                Some(dropped_frame_id) => ReassembleOutcome::EvictedIncomplete { dropped_frame_id },
                None => ReassembleOutcome::Pending,
            });
        }

        let cur_id = self.current.as_ref().unwrap().frame_id;
        if header.frame_id < cur_id {
            return Ok(ReassembleOutcome::DroppedLate);
        }

        if header.frame_id == cur_id {
            let cur = self.current.as_mut().unwrap();
            if !cur.insert(header.slice_idx, payload)? {
                return Ok(ReassembleOutcome::DuplicateShard);
            }
            if let Some(frame) = cur.try_complete()? {
                self.current = self.latest.take();
                if let Some(ref mut new_cur) = self.current {
                    new_cur.superseded_at = None;
                }
                self.last_decoded_frame_id = Some(frame.frame_id);
                return Ok(ReassembleOutcome::FrameReady {
                    frame,
                    evicted_incomplete: evicted_on_entry,
                });
            }
            return Ok(ReassembleOutcome::Pending);
        }

        // header.frame_id > cur_id
        if let Some(ref mut cur) = self.current {
            if cur.superseded_at.is_none() {
                cur.superseded_at = Some(now);
            }
        }

        if let Some(ref mut lat) = self.latest {
            if header.frame_id < lat.frame_id {
                return Ok(ReassembleOutcome::DroppedLate);
            }
            if header.frame_id > lat.frame_id {
                // Evict `current` immediately, promote `latest` -> `current`, and place new frame in `latest`.
                let dropped = self.current.take().map(|c| c.frame_id);
                if let Some(id) = dropped {
                    self.last_decoded_frame_id = Some(
                        self.last_decoded_frame_id
                            .map_or(id, |prev| prev.max(id)),
                    );
                    evicted_on_entry = Some(id);
                }
                let mut promoted = self.latest.take().unwrap();
                promoted.superseded_at = Some(now);
                self.current = Some(promoted);

                let mut new_latest = InFlightFrame::new(header);
                new_latest.insert(header.slice_idx, payload)?;
                if let Some(frame) = new_latest.try_complete()? {
                    // Evict new current as well since an even newer frame completed.
                    if let Some(c) = self.current.take() {
                        evicted_on_entry = Some(c.frame_id);
                    }
                    self.last_decoded_frame_id = Some(frame.frame_id);
                    return Ok(ReassembleOutcome::FrameReady {
                        frame,
                        evicted_incomplete: evicted_on_entry,
                    });
                }
                self.latest = Some(new_latest);
                return Ok(match evicted_on_entry {
                    Some(dropped_frame_id) => {
                        ReassembleOutcome::EvictedIncomplete { dropped_frame_id }
                    }
                    None => ReassembleOutcome::Pending,
                });
            }

            // Matches `latest.frame_id`
            if !lat.insert(header.slice_idx, payload)? {
                return Ok(ReassembleOutcome::DuplicateShard);
            }
            if let Some(frame) = lat.try_complete()? {
                // `latest` completed -> evict `current` unconditionally!
                let dropped = self.current.take().map(|c| c.frame_id);
                self.latest = None;
                self.last_decoded_frame_id = Some(frame.frame_id);
                return Ok(ReassembleOutcome::FrameReady {
                    frame,
                    evicted_incomplete: dropped.or(evicted_on_entry),
                });
            }
            return Ok(ReassembleOutcome::Pending);
        }

        // `latest` is empty: allocate into `latest`
        let mut lat = InFlightFrame::new(header);
        lat.insert(header.slice_idx, payload)?;
        if let Some(frame) = lat.try_complete()? {
            let dropped = self.current.take().map(|c| c.frame_id);
            self.last_decoded_frame_id = Some(frame.frame_id);
            return Ok(ReassembleOutcome::FrameReady {
                frame,
                evicted_incomplete: dropped.or(evicted_on_entry),
            });
        }
        self.latest = Some(lat);

        Ok(match evicted_on_entry {
            Some(dropped_frame_id) => ReassembleOutcome::EvictedIncomplete { dropped_frame_id },
            None => ReassembleOutcome::Pending,
        })
    }
}
