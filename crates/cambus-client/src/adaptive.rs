use std::time::{Duration, Instant};

use cambus_net::LinkPlane;
use cambus_proto::{FecProfile, TelemetryStats};

const MIN_BITRATE_BPS: u32 = 1_000_000;
const MAX_GBE_BITRATE_BPS: u32 = 20_000_000;
const MAX_WIFI_BITRATE_BPS: u32 = 10_000_000;
const ADDITIVE_STEP_BPS: u32 = 500_000;

/// Adaptive bitrate & FEC controller driven by 200ms server `TelemetryStats`.
#[derive(Debug, Clone)]
pub struct AdaptiveController {
    plane: LinkPlane,
    bitrate_bps: u32,
    fec_profile: FecProfile,
    baseline_rtt_ms: Option<f32>,
    clean_since: Option<Instant>,
    last_increase: Option<Instant>,
}

impl AdaptiveController {
    pub fn new(plane: LinkPlane) -> Self {
        let (bitrate_bps, fec_profile) = match plane {
            LinkPlane::DirectGbE => (12_000_000, FecProfile::GbE),
            LinkPlane::LanWifi => (4_500_000, FecProfile::NormalWifi),
            LinkPlane::WifiDirectP2p => (6_000_000, FecProfile::NormalWifi),
        };
        Self {
            plane,
            bitrate_bps,
            fec_profile,
            baseline_rtt_ms: None,
            clean_since: None,
            last_increase: None,
        }
    }

    pub fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    pub fn fec_profile(&self) -> FecProfile {
        self.fec_profile
    }

    pub fn max_bitrate_bps(&self) -> u32 {
        match self.plane {
            LinkPlane::DirectGbE => MAX_GBE_BITRATE_BPS,
            LinkPlane::LanWifi | LinkPlane::WifiDirectP2p => MAX_WIFI_BITRATE_BPS,
        }
    }

    /// Update bitrate and FEC profile from `TelemetryStats`. Returns `Some(new_bitrate_bps)`
    /// whenever the encoder bitrate should be updated.
    pub fn on_telemetry(&mut self, stats: &TelemetryStats, now: Instant) -> Option<u32> {
        let prev_bitrate = self.bitrate_bps;

        if stats.rtt_ms > 0.0 {
            self.baseline_rtt_ms = Some(match self.baseline_rtt_ms {
                Some(b) => (b * 0.9 + stats.rtt_ms * 0.1).min(b.max(stats.rtt_ms)),
                None => stats.rtt_ms,
            });
        }

        let rtt_spike = self
            .baseline_rtt_ms
            .map(|base| base > 0.5 && stats.rtt_ms > base * 2.0)
            .unwrap_or(false);

        if stats.pkt_loss_pct > 2.0 || rtt_spike {
            let decreased = ((self.bitrate_bps as f64) * 0.75) as u32;
            self.bitrate_bps = decreased.max(MIN_BITRATE_BPS);
            self.fec_profile = match self.plane {
                LinkPlane::DirectGbE if stats.pkt_loss_pct <= 2.0 => FecProfile::NormalWifi,
                _ => FecProfile::LossyWifi,
            };
            self.clean_since = None;
            self.last_increase = None;
        } else if stats.pkt_loss_pct <= 0.01 {
            let clean_start = *self.clean_since.get_or_insert(now);
            if now.duration_since(clean_start) >= Duration::from_secs(2) {
                let can_step = self
                    .last_increase
                    .map(|t| now.duration_since(t) >= Duration::from_secs(2))
                    .unwrap_or(true);
                if can_step {
                    self.bitrate_bps =
                        (self.bitrate_bps + ADDITIVE_STEP_BPS).min(self.max_bitrate_bps());
                    self.last_increase = Some(now);
                    if stats.fec_recovered_pct <= 0.01 {
                        self.fec_profile = match self.plane {
                            LinkPlane::DirectGbE => FecProfile::GbE,
                            LinkPlane::LanWifi | LinkPlane::WifiDirectP2p => FecProfile::NormalWifi,
                        };
                    }
                }
            }
        } else {
            // Minor loss (0 < loss <= 2%): hold steady and keep NormalWifi FEC active.
            self.clean_since = None;
            if matches!(self.fec_profile, FecProfile::GbE) {
                self.fec_profile = FecProfile::NormalWifi;
            }
        }

        if self.bitrate_bps != prev_bitrate {
            Some(self.bitrate_bps)
        } else {
            None
        }
    }
}
