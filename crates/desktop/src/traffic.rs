//! Once-per-second throughput while signed in: the standard-mode core
//! (system proxy and local proxies) plus the enhanced-mode core when it is on,
//! summed into one [`TrafficSample`] for [`crate::ClientListener::on_traffic`].

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::time::Instant;

use crate::core_ipc;
use crate::enhanced::TrafficMeter;
use crate::session::ClientRef;
use crate::{Client, TrafficSample, BLOCK_NOTICE_COOLDOWN};

const TRAFFIC_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(1)
};

/// Adds one source's cumulative counters to `sample`; a source that is not
/// running resets its meter so a restart starts from a clean baseline.
pub(crate) fn accumulate(
    sample: &mut TrafficSample,
    meter: &mut TrafficMeter,
    totals: Option<core_ipc::CoreTraffic>,
    now: Instant,
) {
    match totals {
        Some(traffic) => {
            let part = meter.sample_core(traffic, now);
            sample.up_bps = sample.up_bps.saturating_add(part.up_bps);
            sample.down_bps = sample.down_bps.saturating_add(part.down_bps);
            sample.up_total = sample.up_total.saturating_add(part.up_total);
            sample.down_total = sample.down_total.saturating_add(part.down_total);
        }
        None => *meter = TrafficMeter::default(),
    }
}

impl Client {
    /// Starts the sampler of `session`; it ends with the session (reset
    /// aborts it) or at shutdown.
    pub(crate) fn spawn_traffic_loop(&self, session: u64) {
        let weak = self.this.clone();
        let task = self.runtime.spawn(async move {
            let mut standard_meter = TrafficMeter::default();
            let mut enhanced_meter = TrafficMeter::default();
            let mut notice_cooldowns: HashMap<String, Instant> = HashMap::new();
            loop {
                tokio::time::sleep(TRAFFIC_INTERVAL).await;
                let Some(client) = ClientRef::upgrade(&weak) else {
                    return;
                };
                if !client.session_is(session) || client.is_shut_down() {
                    return;
                }
                let standard_transport = client.standard.transport().ok();
                let standard = match &standard_transport {
                    Some(transport) => core_ipc::get_traffic(transport.as_ref()).await.ok(),
                    None => None,
                };
                let enhanced = match &client.tunnel {
                    Some(tunnel) => tunnel.traffic_sample().await,
                    None => client.enhanced.traffic_sample().await,
                };
                let poll_mobile_notices =
                    client.tunnel.is_none() || client.ui_foreground.load(Ordering::Relaxed);
                let mut drained_notices = Vec::new();
                if let Some(transport) = &standard_transport {
                    if let Ok(notices) = core_ipc::drain_block_notices(transport.as_ref()).await {
                        drained_notices.extend(notices);
                    }
                }
                if poll_mobile_notices {
                    let tun_notices = match &client.tunnel {
                        Some(tunnel) => tunnel.drain_block_notices().await,
                        None => client.enhanced.drain_block_notices().await,
                    };
                    drained_notices.extend(tun_notices);
                }
                let now = Instant::now();
                let mut sample = TrafficSample {
                    up_bps: 0,
                    down_bps: 0,
                    up_total: 0,
                    down_total: 0,
                };
                accumulate(&mut sample, &mut standard_meter, standard, now);
                accumulate(&mut sample, &mut enhanced_meter, enhanced, now);
                if !client.session_is(session) {
                    return;
                }
                client.listener.on_traffic(sample);
                for notice in drained_notices {
                    if notice_cooldowns.get(&notice.domain).is_some_and(|&last| {
                        now.saturating_duration_since(last) < BLOCK_NOTICE_COOLDOWN
                    }) {
                        continue;
                    }
                    notice_cooldowns.insert(notice.domain.clone(), now);
                    client.listener.on_block_notice(notice);
                }
            }
        });
        let mut state = self.session_state();
        if state.is_session(session) {
            if let Some(previous) = state.traffic_task.replace(task) {
                previous.abort();
            }
        } else {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty() -> TrafficSample {
        TrafficSample {
            up_bps: 0,
            down_bps: 0,
            up_total: 0,
            down_total: 0,
        }
    }

    #[test]
    fn sources_are_summed_and_a_stopped_source_resets() {
        let start = Instant::now();
        let (mut standard, mut enhanced) = (TrafficMeter::default(), TrafficMeter::default());
        let mut first = empty();
        accumulate(
            &mut first,
            &mut standard,
            Some(core_ipc::CoreTraffic {
                upload_bytes: 100,
                download_bytes: 1_000,
                measured_at: None,
            }),
            start,
        );
        accumulate(
            &mut first,
            &mut enhanced,
            Some(core_ipc::CoreTraffic {
                upload_bytes: 50,
                download_bytes: 500,
                measured_at: None,
            }),
            start,
        );
        assert_eq!((first.up_bps, first.down_bps), (0, 0));
        assert_eq!((first.up_total, first.down_total), (150, 1_500));

        let later = start + Duration::from_secs(1);
        let mut second = empty();
        accumulate(
            &mut second,
            &mut standard,
            Some(core_ipc::CoreTraffic {
                upload_bytes: 300,
                download_bytes: 2_000,
                measured_at: None,
            }),
            later,
        );
        accumulate(
            &mut second,
            &mut enhanced,
            Some(core_ipc::CoreTraffic {
                upload_bytes: 150,
                download_bytes: 700,
                measured_at: None,
            }),
            later,
        );
        assert_eq!((second.up_bps, second.down_bps), (300, 1_200));

        // Enhanced mode turned off: only the standard core counts.
        let third_at = later + Duration::from_secs(1);
        let mut third = empty();
        accumulate(
            &mut third,
            &mut standard,
            Some(core_ipc::CoreTraffic {
                upload_bytes: 400,
                download_bytes: 2_100,
                measured_at: None,
            }),
            third_at,
        );
        accumulate(&mut third, &mut enhanced, None, third_at);
        assert_eq!((third.up_bps, third.down_bps), (100, 100));

        // Back on with fresh counters: the first tick is a baseline.
        let fourth_at = third_at + Duration::from_secs(1);
        let mut fourth = empty();
        accumulate(
            &mut fourth,
            &mut enhanced,
            Some(core_ipc::CoreTraffic {
                upload_bytes: 10,
                download_bytes: 10,
                measured_at: None,
            }),
            fourth_at,
        );
        assert_eq!((fourth.up_bps, fourth.down_bps), (0, 0));
    }
}
