//! "Mac unreachable" alerts (push contract §3).
//!
//! A macos device counts as seen whenever it makes a WL1-signed request or
//! holds `/v1/relay/stream` open. The time is persisted in
//! `devices.last_seen_at` (throttled to one write per
//! [`LAST_SEEN_WRITE_INTERVAL_S`] per device). A periodic tick
//! ([`mac_unreachable_tick`]) compares it with each opted-in device's
//! `mac_unreachable_minutes` and sends that device ONE `mac.unreachable`
//! alert per outage (remembered in `unreachable_alerts`), then a silent
//! `mac.reachable` once the Mac is seen again.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use whispera_apns::{DeviceId, PushKind, PushOutcome};
use whispera_store::{Device, StoreError};

use crate::{now, parse_env, AppState};

/// Minimum seconds between two `last_seen_at` writes for one device.
pub const LAST_SEEN_WRITE_INTERVAL_S: i64 = 15;
/// Default watcher period (`WHISPERA_MAC_UNREACHABLE_TICK_SECS`).
pub const DEFAULT_TICK_SECS: u64 = 60;

/// In-memory presence: open relay streams and the last persisted "seen" time.
#[derive(Debug, Default)]
pub struct Presence {
    streams: Mutex<HashMap<String, usize>>,
    written: Mutex<HashMap<String, i64>>,
}

impl Presence {
    /// True while the device has at least one relay stream open.
    pub fn is_streaming(&self, device_id: &str) -> bool {
        self.streams
            .lock()
            .unwrap()
            .get(device_id)
            .is_some_and(|n| *n > 0)
    }

    fn stream_opened(&self, device_id: &str) {
        *self
            .streams
            .lock()
            .unwrap()
            .entry(device_id.to_owned())
            .or_default() += 1;
    }

    fn stream_closed(&self, device_id: &str) {
        let mut m = self.streams.lock().unwrap();
        if let Some(n) = m.get_mut(device_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(device_id);
            }
        }
    }

    /// Claims a write slot: true (and records `now`) if `force` or the last
    /// write for this device is older than [`LAST_SEEN_WRITE_INTERVAL_S`].
    fn claim_write(&self, device_id: &str, now: i64, force: bool) -> bool {
        let mut m = self.written.lock().unwrap();
        match m.get(device_id) {
            Some(t) if !force && now - *t < LAST_SEEN_WRITE_INTERVAL_S && now >= *t => false,
            _ => {
                m.insert(device_id.to_owned(), now);
                true
            }
        }
    }
}

async fn record_seen(state: &AppState, device_id: &str, at: i64, force: bool) {
    if !state.presence.claim_write(device_id, at, force) {
        return;
    }
    if let Err(e) = state.store.touch_last_seen(device_id, at).await {
        tracing::warn!(device = %device_id, error = %e, "last_seen update failed");
    }
}

/// Marks a macos device as seen at `at` (throttled). Other platforms are ignored.
pub async fn seen(state: &AppState, dev: &Device, at: i64) {
    if dev.platform == "macos" {
        record_seen(state, &dev.id, at, false).await;
    }
}

/// Held by an open relay stream of a macos device: the device counts as seen
/// while it lives, and its close time is recorded when it drops.
pub(crate) struct StreamPresence {
    state: AppState,
    device_id: String,
}

impl StreamPresence {
    pub(crate) async fn open(state: &AppState, dev: &Device) -> Option<Self> {
        if dev.platform != "macos" {
            return None;
        }
        state.presence.stream_opened(&dev.id);
        record_seen(state, &dev.id, now(), true).await;
        Some(Self {
            state: state.clone(),
            device_id: dev.id.clone(),
        })
    }
}

impl Drop for StreamPresence {
    fn drop(&mut self) {
        self.state.presence.stream_closed(&self.device_id);
        let state = self.state.clone();
        let id = std::mem::take(&mut self.device_id);
        let at = now();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { record_seen(&state, &id, at, true).await });
        }
    }
}

/// What one [`mac_unreachable_tick`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TickReport {
    pub unreachable_sent: usize,
    pub reachable_sent: usize,
}

async fn push_to(
    state: &AppState,
    device_id: &str,
    token: &str,
    env: &str,
    kind: &PushKind,
) -> Result<bool, StoreError> {
    let (Some(pusher), Some(env)) = (&state.pusher, parse_env(Some(env))) else {
        return Ok(false);
    };
    match pusher.push(token, env, kind).await {
        PushOutcome::Sent => {
            tracing::info!(device = %device_id, kind = kind.label(), "push sent");
            Ok(true)
        }
        PushOutcome::Unregistered => {
            tracing::info!(device = %device_id, "APNs token unregistered; clearing it");
            state.store.clear_apns_token(device_id, token).await?;
            Ok(false)
        }
        PushOutcome::Failed(reason) => {
            tracing::warn!(device = %device_id, %reason, kind = kind.label(), "push failed");
            Ok(false)
        }
    }
}

/// One watcher pass at time `now` (injectable for tests).
pub async fn mac_unreachable_tick(state: &AppState, now: i64) -> Result<TickReport, StoreError> {
    let mut report = TickReport::default();
    if state.pusher.is_none() {
        return Ok(report);
    }
    for mac in state.store.watched_macs().await? {
        let Some(mac_id) = DeviceId::parse(&mac.id) else {
            continue;
        };
        let last_seen = if state.presence.is_streaming(&mac.id) {
            record_seen(state, &mac.id, now, false).await;
            now.max(mac.last_seen_at)
        } else {
            mac.last_seen_at
        };

        // Back again: tell every phone that was alerted, then forget the alert.
        let mut outstanding = Vec::new();
        for (phone, sent_at) in state.store.unreachable_alerts(&mac.id).await? {
            if last_seen <= sent_at {
                outstanding.push(phone);
                continue;
            }
            state
                .store
                .delete_unreachable_alert(&mac.id, &phone)
                .await?;
            if let Some(d) = state.store.get_device(&phone).await? {
                if let (Some(token), Some(env), false) = (
                    d.apns_token.as_deref(),
                    d.apns_env.as_deref(),
                    d.is_revoked(),
                ) {
                    let kind = PushKind::MacReachable {
                        device_id: mac_id.clone(),
                    };
                    if push_to(state, &d.id, token, env, &kind).await? {
                        report.reachable_sent += 1;
                    }
                }
            }
        }

        // Silent too long: one alert per opted-in phone per outage.
        let silent = now - last_seen;
        for sub in state
            .store
            .alert_subscribers(&mac.account_id, &mac.id)
            .await?
        {
            if silent < sub.mac_unreachable_minutes * 60 || outstanding.contains(&sub.id) {
                continue;
            }
            if !state
                .store
                .insert_unreachable_alert(&mac.id, &sub.id, now)
                .await?
            {
                continue;
            }
            let kind = PushKind::MacUnreachable {
                device_id: mac_id.clone(),
            };
            if push_to(state, &sub.id, &sub.apns_token, &sub.apns_env, &kind).await? {
                report.unreachable_sent += 1;
            } else {
                // Not delivered: retry on the next tick.
                state
                    .store
                    .delete_unreachable_alert(&mac.id, &sub.id)
                    .await?;
            }
        }
    }
    Ok(report)
}

/// Runs [`mac_unreachable_tick`] every `period`. A zero period disables it.
pub fn spawn_mac_watcher(state: AppState, period: Duration) -> Option<tokio::task::JoinHandle<()>> {
    if period.is_zero() {
        return None;
    }
    Some(tokio::spawn(async move {
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match mac_unreachable_tick(&state, now()).await {
                Ok(r) if r == TickReport::default() => {}
                Ok(r) => tracing::info!(
                    unreachable = r.unreachable_sent,
                    reachable = r.reachable_sent,
                    "mac reachability alerts"
                ),
                Err(e) => tracing::warn!(error = %e, "mac reachability tick failed"),
            }
        }
    }))
}
