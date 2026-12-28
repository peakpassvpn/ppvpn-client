//! Anonymized per-endpoint telemetry aggregation, error classification, and
//! bounded 300s window rotation for [`crate::route_failover::RouteFailoverTracker`].
//!
//! Enforces strict data minimization:
//! - Failed dial attempts are counted exclusively from `Kinds::DIAL`
//!   (`stage != "transfer"`), never double-counted on `Kinds::CONNECTION`
//!   `Outcome::DialFailed` close records.
//! - `handshake_timeouts` counts only genuine timeout errors (`TimedOut`),
//!   while local-stack unreachability errors (`NetworkUnreachable`,
//!   `HostUnreachable`, `AddrNotAvailable`) are ignored.
//! - Clean 300s windows rotate autonomously in memory (retaining at most one
//!   completed 300s window with its true `sampled_at`), while partial windows
//!   spanning offline periods, network switches, or system sleep/clock jumps
//!   are discarded rather than misstamped onto wake time.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

/// Autonomous telemetry rotation period (5 minutes).
pub(crate) const TELEMETRY_WINDOW_SECS: i64 = 300;
/// Maximum wall-clock span allowed for an open telemetry bucket before it is
/// treated as sleep/clock-jump tainted and discarded (300s + 30s jitter grace).
pub(crate) const TELEMETRY_STALE_JUMP_SECS: i64 = 330;
/// Maximum age of a retained completed 300s window before expiry on drain.
const MAX_COMPLETED_WINDOW_AGE_SECS: i64 = 600;
/// Maximum stored RTT/throughput samples per endpoint per telemetry window.
const MAX_TELEMETRY_SAMPLES_PER_ENDPOINT: usize = 512;

/// Anonymized per-endpoint aggregate counters drained by the host for
/// `POST /api/v1/teams/{team_id}/route-reports`. Contains zero IP addresses,
/// destinations, or user/device identifiers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteTelemetrySample {
    pub endpoint_key: String,
    pub sampled_at: String,
    pub window_seconds: u32,
    pub attempts: u32,
    pub successes: u32,
    pub handshake_timeouts: u32,
    pub rtt_p50_ms: u32,
    pub rtt_p90_ms: u32,
    pub loss_ppm: u32,
    pub download_bps_p50: u64,
    pub stall_events: u32,
    /// Total downloaded bytes across valid throughput measurement intervals in
    /// this window (`0` when `download_bps_p50 == 0`), used by multi-core hosts
    /// to weight `download_bps_p50` by actual carried download volume.
    #[serde(default)]
    pub download_bytes: u64,
    /// Number of valid throughput measurement intervals in this window.
    #[serde(default)]
    pub download_sample_count: u32,
}

impl RouteTelemetrySample {
    /// Returns the 5-minute UTC epoch bucket index for `sampled_at` (`0` if
    /// unparseable), allowing multi-core hosts to merge concurrent same-window
    /// drains without collapsing previously rotated 300s windows.
    pub fn window_bucket_5m(&self) -> i64 {
        DateTime::parse_from_rfc3339(&self.sampled_at)
            .map(|dt| dt.timestamp().div_euclid(TELEMETRY_WINDOW_SECS))
            .unwrap_or(0)
    }
}

#[derive(Debug, Default)]
pub(crate) struct EndpointTelemetryBucket {
    pub(crate) attempts: u32,
    pub(crate) successes: u32,
    pub(crate) handshake_timeouts: u32,
    pub(crate) rtt_ms: Vec<u32>,
    pub(crate) download_bps: Vec<u64>,
    pub(crate) download_bytes: u64,
    pub(crate) stall_events: u32,
}

impl EndpointTelemetryBucket {
    pub(crate) fn push_rtt(&mut self, rtt: u32) {
        if self.rtt_ms.len() < MAX_TELEMETRY_SAMPLES_PER_ENDPOINT {
            self.rtt_ms.push(rtt);
        }
    }

    pub(crate) fn push_download_bps(&mut self, bps: u64, interval_bytes: u64) {
        self.download_bytes = self.download_bytes.saturating_add(interval_bytes);
        if self.download_bps.len() < MAX_TELEMETRY_SAMPLES_PER_ENDPOINT {
            self.download_bps.push(bps);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.attempts == 0
            && self.successes == 0
            && self.handshake_timeouts == 0
            && self.rtt_ms.is_empty()
            && self.download_bps.is_empty()
            && self.stall_events == 0
    }
}

#[derive(Debug)]
pub(crate) struct CompletedTelemetryWindow {
    pub(crate) ended_at: DateTime<Utc>,
    pub(crate) samples: Vec<RouteTelemetrySample>,
}

/// Returns `true` when `error` indicates the local OS network stack had no
/// route or interface address (`NetworkUnreachable`, `HostUnreachable`,
/// `AddrNotAvailable`), which reflects local link loss rather than remote
/// ingress degradation.
pub(crate) fn is_local_unreachability_error(error: &str) -> bool {
    let trimmed = error.trim();
    if trimmed.eq_ignore_ascii_case("NetworkUnreachable")
        || trimmed.eq_ignore_ascii_case("HostUnreachable")
        || trimmed.eq_ignore_ascii_case("AddrNotAvailable")
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("networkunreachable")
        || lower.contains("network unreachable")
        || lower.contains("hostunreachable")
        || lower.contains("host unreachable")
        || lower.contains("addrnotavailable")
        || lower.contains("address not available")
}

/// Returns `true` strictly when `error` represents a dial or handshake timeout.
pub(crate) fn is_timeout_error(error: &str) -> bool {
    let trimmed = error.trim();
    if trimmed.eq_ignore_ascii_case("TimedOut") || trimmed.contains("TimedOut") {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("timedout") || lower.contains("timed out")
}

pub(crate) fn seal_buckets(
    buckets: BTreeMap<String, EndpointTelemetryBucket>,
    ended_at: DateTime<Utc>,
    window_seconds: u32,
) -> Vec<RouteTelemetrySample> {
    let sampled_at = ended_at.to_rfc3339_opts(SecondsFormat::Secs, true);
    buckets
        .into_iter()
        .filter(|(_, bucket)| !bucket.is_empty())
        .map(|(endpoint_key, mut bucket)| {
            let rtt_p50_ms = percentile_u32(&mut bucket.rtt_ms, 50);
            let rtt_p90_ms = percentile_u32(&mut bucket.rtt_ms, 90);
            let download_sample_count =
                u32::try_from(bucket.download_bps.len()).unwrap_or(u32::MAX);
            let download_bps_p50 = percentile_u64(&mut bucket.download_bps, 50);
            let download_bytes = if download_bps_p50 > 0 {
                bucket.download_bytes
            } else {
                0
            };
            let loss_ppm = if bucket.attempts == 0 {
                0
            } else {
                let failed = bucket.attempts.saturating_sub(bucket.successes);
                let ppm = (u64::from(failed) * 1_000_000) / u64::from(bucket.attempts);
                u32::try_from(ppm.min(1_000_000)).unwrap_or(1_000_000)
            };
            RouteTelemetrySample {
                endpoint_key,
                sampled_at: sampled_at.clone(),
                window_seconds,
                attempts: bucket.attempts,
                successes: bucket.successes,
                handshake_timeouts: bucket.handshake_timeouts,
                rtt_p50_ms,
                rtt_p90_ms,
                loss_ppm,
                download_bps_p50,
                stall_events: bucket.stall_events,
                download_bytes,
                download_sample_count,
            }
        })
        .collect()
}

pub(crate) fn rotate_if_due(
    telemetry: &mut BTreeMap<String, EndpointTelemetryBucket>,
    window_started_at: &mut DateTime<Utc>,
    completed: &mut Option<CompletedTelemetryWindow>,
    now_utc: DateTime<Utc>,
) {
    let elapsed = (now_utc - *window_started_at).num_seconds();
    if !(0..=TELEMETRY_STALE_JUMP_SECS).contains(&elapsed) {
        // Wall-clock jump or prolonged system sleep across the open bucket:
        // discard partial counters so historical failures are never stamped
        // onto wake time.
        telemetry.clear();
        *window_started_at = now_utc;
        if completed
            .as_ref()
            .is_some_and(|w| (now_utc - w.ended_at).num_seconds() > MAX_COMPLETED_WINDOW_AGE_SECS)
        {
            *completed = None;
        }
        return;
    }
    if elapsed >= TELEMETRY_WINDOW_SECS {
        let ended_at = *window_started_at + ChronoDuration::seconds(TELEMETRY_WINDOW_SECS);
        let buckets = std::mem::take(telemetry);
        let samples = seal_buckets(buckets, ended_at, TELEMETRY_WINDOW_SECS as u32);
        if !samples.is_empty() {
            *completed = Some(CompletedTelemetryWindow { ended_at, samples });
        }
        *window_started_at = ended_at;
    }
}

pub(crate) fn drain_windows(
    telemetry: &mut BTreeMap<String, EndpointTelemetryBucket>,
    window_started_at: &mut DateTime<Utc>,
    completed: &mut Option<CompletedTelemetryWindow>,
    now_utc: DateTime<Utc>,
) -> Vec<RouteTelemetrySample> {
    let mut out = Vec::new();
    if let Some(prev) = completed.take() {
        let age = (now_utc - prev.ended_at).num_seconds();
        if (0..=MAX_COMPLETED_WINDOW_AGE_SECS).contains(&age) {
            out.extend(prev.samples);
        }
    }

    let elapsed = (now_utc - *window_started_at).num_seconds();
    *window_started_at = now_utc;
    let buckets = std::mem::take(telemetry);
    if (0..=TELEMETRY_STALE_JUMP_SECS).contains(&elapsed) {
        let window_secs = elapsed.clamp(1, TELEMETRY_STALE_JUMP_SECS) as u32;
        out.extend(seal_buckets(buckets, now_utc, window_secs));
    }
    out
}

fn percentile_u32(values: &mut [u32], pct: usize) -> u32 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let idx = ((values.len() - 1) * pct) / 100;
    values[idx]
}

fn percentile_u64(values: &mut [u64], pct: usize) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let idx = ((values.len() - 1) * pct) / 100;
    values[idx]
}
