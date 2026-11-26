//! Origin side of the Cloudflare edge relay (relay CONTRACT §3, §5).
//!
//! All of it is off unless configured:
//! - `[relay_edge] public_url` is advertised as `relay_url` in `/v1/health`.
//! - The admin secret (`RELAY_ADMIN_HMAC` / `RELAY_ADMIN_HMAC_FILE`) enables
//!   the Worker -> origin routes under `/internal/v1/`.
//! - `[relay_edge] admin_url` plus the secret enables the origin -> Worker
//!   device webhook (`POST {admin_url}/admin/v1/devices`) on register, revoke
//!   and once at startup.
//!
//! Both directions sign with WLADM1: HMAC-SHA256 over
//! `WLADM1\n<METHOD>\n<path+query>\n<unix ts>\n<sha256 hex of body>`, sent as
//! `X-WL-Admin-Timestamp` / `X-WL-Admin-Signature` (lowercase hex).

use std::fmt;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::routing::{get, post};
use axum::{Json, Router};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use whispera_apns::PushKind;
use whispera_proto::wire::NotifyResponse;
use whispera_proto::ErrorCode;
use whispera_store::Device;

use crate::{now, presence, ApiError, ApiResult, AppState};

pub const HDR_TIMESTAMP: &str = "x-wl-admin-timestamp";
pub const HDR_SIGNATURE: &str = "x-wl-admin-signature";
/// Allowed clock skew for admin signatures, in seconds.
pub const ADMIN_SKEW_S: i64 = 60;
/// Most devices per webhook call.
pub const WEBHOOK_BATCH: usize = 100;
pub const DEVICES_PATH: &str = "/admin/v1/devices";

type HmacSha256 = Hmac<Sha256>;

/// The shared admin HMAC secret. Its `Debug` never shows the value.
#[derive(Clone, PartialEq, Eq)]
pub struct AdminSecret(Vec<u8>);

impl AdminSecret {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }
    fn bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for AdminSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AdminSecret(<redacted>)")
    }
}

/// Effective edge-relay settings (from `[relay_edge]` and the environment).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EdgeSettings {
    /// Advertised as `relay_url` in `/v1/health`.
    pub public_url: Option<String>,
    /// Worker base URL for the device webhook.
    pub admin_url: Option<String>,
    /// Enables `/internal/v1/*` and signs the webhook.
    pub secret: Option<AdminSecret>,
}

impl EdgeSettings {
    pub fn webhook_enabled(&self) -> bool {
        self.admin_url.is_some() && self.secret.is_some()
    }
}

/// Runtime edge state held by [`AppState`].
#[derive(Debug, Default)]
pub struct Edge {
    pub settings: EdgeSettings,
    http: Option<reqwest::Client>,
}

impl Edge {
    pub fn new(settings: EdgeSettings) -> Self {
        let http = settings.webhook_enabled().then(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_default()
        });
        Self { settings, http }
    }
}

// ---------------------------------------------------------------- WLADM1

/// The WLADM1 canonical string that gets signed.
pub fn canonical(method: &str, target: &str, ts: i64, body: &[u8]) -> String {
    let digest = hex::encode(Sha256::digest(body));
    format!(
        "WLADM1\n{}\n{target}\n{ts}\n{digest}",
        method.to_ascii_uppercase()
    )
}

fn mac(secret: &[u8], method: &str, target: &str, ts: i64, body: &[u8]) -> HmacSha256 {
    let mut m = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    m.update(canonical(method, target, ts, body).as_bytes());
    m
}

/// Lowercase hex HMAC-SHA256 of the canonical string.
pub fn sign(secret: &[u8], method: &str, target: &str, ts: i64, body: &[u8]) -> String {
    hex::encode(
        mac(secret, method, target, ts, body)
            .finalize()
            .into_bytes(),
    )
}

/// Verify WLADM1 headers: timestamp within ±[`ADMIN_SKEW_S`] of `now`, then
/// a constant-time signature compare.
pub fn verify(
    secret: &[u8],
    method: &str,
    target: &str,
    timestamp: Option<&str>,
    signature: Option<&str>,
    body: &[u8],
    now: i64,
) -> Result<(), ErrorCode> {
    let (Some(ts), Some(sig)) = (timestamp, signature) else {
        return Err(ErrorCode::AuthMissing);
    };
    let ts: i64 = ts.trim().parse().map_err(|_| ErrorCode::AuthBadSignature)?;
    if (now - ts).abs() > ADMIN_SKEW_S {
        return Err(ErrorCode::AuthClockSkew);
    }
    let sig = hex::decode(sig.trim()).map_err(|_| ErrorCode::AuthBadSignature)?;
    mac(secret, method, target, ts, body)
        .verify_slice(&sig)
        .map_err(|_| ErrorCode::AuthBadSignature)
}

// ---------------------------------------------------------------- wire

/// A device as the Worker stores it.
///
/// `role` and `host_allowed` are present only for host devices. The Worker
/// must treat a host whose `host_allowed` is not `true` as unusable: refuse
/// its WL1 requests (`403 forbidden`) and answer sends to it like an unknown
/// recipient. The origin recomputes `host_allowed` from the host-owner
/// allowlist on every sync (and on the startup full sync after a restart).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub device_id: String,
    pub account_id: String,
    pub platform: String,
    pub link_pub: String,
    pub revoked_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_allowed: Option<bool>,
}

impl DeviceRecord {
    /// The record for `d`; `host_allowed` is only used (and sent) for hosts.
    pub fn new(d: &Device, host_allowed: bool) -> Self {
        Self {
            device_id: d.id.clone(),
            account_id: d.account_id.clone(),
            platform: d.platform.clone(),
            link_pub: d.link_pub.clone(),
            revoked_at: d.revoked_at,
            role: d.role.clone(),
            host_allowed: d.is_host().then_some(host_allowed),
        }
    }

    /// The record for `d` with `host_allowed` computed from the allowlist.
    pub async fn of(state: &AppState, d: &Device) -> Result<Self, whispera_store::StoreError> {
        let allowed = state.host_owners.device_allowed(&state.store, d).await?;
        Ok(Self::new(d, allowed))
    }
}

#[derive(Debug, Serialize)]
struct DevicesBody<'a> {
    devices: &'a [DeviceRecord],
}

#[derive(Debug, Deserialize)]
struct PresenceBody {
    device_id: String,
    seen_at: i64,
}

#[derive(Debug, Deserialize)]
struct WakeBody {
    device_id: String,
    from: String,
}

// ---------------------------------------------------------------- Worker -> origin

/// `/internal/v1/*` routes; the caller mounts them only when a secret is set.
pub fn internal_routes() -> Router<AppState> {
    Router::new()
        .route("/internal/v1/devices/{id}", get(internal_device))
        .route("/internal/v1/relay/presence", post(internal_presence))
        .route("/internal/v1/relay/wake", post(internal_wake))
}

fn admin_verified(
    state: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<()> {
    let Some(secret) = &state.edge.settings.secret else {
        return Err(ApiError::code(ErrorCode::NotFound));
    };
    let target = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or_else(|| uri.path());
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
    verify(
        secret.bytes(),
        method.as_str(),
        target,
        h(HDR_TIMESTAMP),
        h(HDR_SIGNATURE),
        body,
        now(),
    )
    .map_err(|code| {
        tracing::debug!(code = code.as_str(), "admin signature rejected");
        ApiError::code(code)
    })
}

async fn internal_device(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<DeviceRecord>> {
    admin_verified(&state, &method, &uri, &headers, &body)?;
    match state.store.get_device(&id).await? {
        Some(d) => Ok(Json(DeviceRecord::of(&state, &d).await?)),
        None => Err(ApiError::code(ErrorCode::NotFound)),
    }
}

async fn internal_presence(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<StatusCode> {
    admin_verified(&state, &method, &uri, &headers, &body)?;
    let req: PresenceBody = crate::json_body(&body)?;
    let dev = match state.store.get_device(&req.device_id).await? {
        Some(d) if !d.is_revoked() => d,
        _ => return Err(ApiError::code(ErrorCode::NotFound)),
    };
    if !crate::host_allowed(&state, &dev).await? {
        return Err(ApiError::code(ErrorCode::NotFound));
    }
    // Never record a time in the future; touch_last_seen never moves backwards.
    presence::seen(&state, &dev, req.seen_at.min(now())).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn internal_wake(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<NotifyResponse>> {
    admin_verified(&state, &method, &uri, &headers, &body)?;
    let req: WakeBody = crate::json_body(&body)?;
    let from = state.store.get_device(&req.from).await?;
    let target = state.store.get_device(&req.device_id).await?;
    let target = match (from, target) {
        (Some(f), Some(t))
            if f.account_id == t.account_id && !f.is_revoked() && !t.is_revoked() =>
        {
            t
        }
        _ => return Err(ApiError::code(ErrorCode::NotFound)),
    };
    if !crate::host_allowed(&state, &target).await? {
        return Err(ApiError::code(ErrorCode::NotFound));
    }
    if let Err(retry) = state.notify_limiter.check(req.from.clone()) {
        tracing::warn!(device = %req.from, retry, "wake quota exceeded");
        return Err(ApiError::new(
            ErrorCode::RateLimited,
            "notify quota exceeded for this device",
        ));
    }
    let push = crate::deliver_push(&state, &target, &PushKind::Legacy).await?;
    Ok(Json(NotifyResponse { push: push.into() }))
}

// ---------------------------------------------------------------- origin -> Worker

async fn post_devices(edge: &Edge, records: &[DeviceRecord]) -> Result<(), String> {
    let (Some(http), Some(base), Some(secret)) =
        (&edge.http, &edge.settings.admin_url, &edge.settings.secret)
    else {
        return Ok(());
    };
    let body = serde_json::to_vec(&DevicesBody { devices: records }).map_err(|e| e.to_string())?;
    let ts = now();
    let sig = sign(secret.bytes(), "POST", DEVICES_PATH, ts, &body);
    let resp = http
        .post(format!("{base}{DEVICES_PATH}"))
        .header("content-type", "application/json")
        .header(HDR_TIMESTAMP, ts.to_string())
        .header(HDR_SIGNATURE, sig)
        .body(body)
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(format!("HTTP {}", resp.status().as_u16()))
    }
}

/// Push one device's current record to the Worker in the background. Never
/// blocks or fails the caller; failures are logged with the device id only.
pub fn sync_device(state: &AppState, device_id: &str) {
    if !state.edge.settings.webhook_enabled() {
        return;
    }
    let state = state.clone();
    let id = device_id.to_owned();
    tokio::spawn(async move {
        let dev = match state.store.get_device(&id).await {
            Ok(Some(d)) => d,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(device = %id, error = %e, "edge device sync: lookup failed");
                return;
            }
        };
        let rec = match DeviceRecord::of(&state, &dev).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(device = %id, error = %e, "edge device sync: host check failed");
                return;
            }
        };
        if let Err(e) = post_devices(&state.edge, &[rec]).await {
            tracing::warn!(device = %id, error = %e, "edge device sync failed");
        }
    });
}

/// Send every device (revoked ones included) to the Worker in batches of
/// [`WEBHOOK_BATCH`]. Returns the number of devices sent.
pub async fn full_sync(state: &AppState) -> Result<usize, String> {
    if !state.edge.settings.webhook_enabled() {
        return Ok(0);
    }
    let mut after: Option<String> = None;
    let mut sent = 0;
    let mut allowed_accounts: std::collections::HashMap<String, bool> = Default::default();
    loop {
        let page = state
            .store
            .devices_page(after.as_deref(), WEBHOOK_BATCH as i64)
            .await
            .map_err(|e| e.to_string())?;
        if page.is_empty() {
            return Ok(sent);
        }
        let mut records = Vec::with_capacity(page.len());
        for d in &page {
            let allowed = match d.is_host() {
                false => true,
                true => match allowed_accounts.get(&d.account_id) {
                    Some(a) => *a,
                    None => {
                        let a = state
                            .host_owners
                            .allows_account(&state.store, &d.account_id)
                            .await
                            .map_err(|e| e.to_string())?;
                        allowed_accounts.insert(d.account_id.clone(), a);
                        a
                    }
                },
            };
            records.push(DeviceRecord::new(d, allowed));
        }
        post_devices(&state.edge, &records)
            .await
            .map_err(|e| format!("batch after {sent} devices: {e}"))?;
        sent += records.len();
        if page.len() < WEBHOOK_BATCH {
            return Ok(sent);
        }
        after = page.last().map(|d| d.id.clone());
    }
}

/// Run [`full_sync`] once in the background (startup), retrying a few times
/// if the Worker is not reachable yet.
pub fn spawn_full_sync(state: AppState) -> Option<tokio::task::JoinHandle<()>> {
    if !state.edge.settings.webhook_enabled() {
        return None;
    }
    Some(tokio::spawn(async move {
        for attempt in 1..=3u32 {
            match full_sync(&state).await {
                Ok(n) => {
                    tracing::info!(devices = n, "edge device full sync done");
                    return;
                }
                Err(e) => {
                    tracing::warn!(attempt, error = %e, "edge device full sync failed");
                    tokio::time::sleep(Duration::from_secs(5 * u64::from(attempt))).await;
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"test-secret";
    const TS: i64 = 1_791_158_400;
    const BODY: &[u8] = br#"{"devices":[]}"#;

    #[test]
    fn canonical_string() {
        assert_eq!(
            canonical("post", "/admin/v1/devices", TS, BODY),
            "WLADM1\nPOST\n/admin/v1/devices\n1791158400\n\
             f7d5d95e2efc41c3038a634cd2d8fdef61c26847cee8819598ade0f2f62e26d2"
        );
        assert!(canonical("GET", "/x?a=1", 1, b"")
            .ends_with("\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"));
    }

    #[test]
    fn fixed_vector() {
        let sig = sign(SECRET, "POST", "/admin/v1/devices", TS, BODY);
        // Shared with the TypeScript Worker's tests (cloudflare/relay).
        assert_eq!(
            sig,
            "55815c97f311f990f6706af355fb794499f9b9cce8a221c8dca8c76c4b7585c1"
        );
    }

    #[test]
    fn verify_accepts_and_rejects() {
        let sig = sign(SECRET, "POST", "/p", TS, BODY);
        let v = |ts: &str, s: &str, body: &[u8], now: i64| {
            verify(SECRET, "POST", "/p", Some(ts), Some(s), body, now)
        };
        assert_eq!(v("1791158400", &sig, BODY, TS), Ok(()));
        assert_eq!(v("1791158400", &sig, BODY, TS + 60), Ok(()));
        assert_eq!(v("1791158400", &sig, BODY, TS - 60), Ok(()));
        assert_eq!(
            v("1791158400", &sig, BODY, TS + 61),
            Err(ErrorCode::AuthClockSkew)
        );
        assert_eq!(
            v("1791158400", &sig, b"{}", TS),
            Err(ErrorCode::AuthBadSignature)
        );
        assert_eq!(
            v("1791158401", &sig, BODY, TS),
            Err(ErrorCode::AuthBadSignature)
        );
        assert_eq!(v("x", &sig, BODY, TS), Err(ErrorCode::AuthBadSignature));
        assert_eq!(
            v("1791158400", "zz", BODY, TS),
            Err(ErrorCode::AuthBadSignature)
        );
        assert_eq!(
            v("1791158400", &sig.to_uppercase(), BODY, TS),
            Ok(()),
            "hex decoding is case-insensitive"
        );
        assert_eq!(
            verify(
                b"other",
                "POST",
                "/p",
                Some("1791158400"),
                Some(&sig),
                BODY,
                TS
            ),
            Err(ErrorCode::AuthBadSignature)
        );
        assert_eq!(
            verify(
                SECRET,
                "GET",
                "/p",
                Some("1791158400"),
                Some(&sig),
                BODY,
                TS
            ),
            Err(ErrorCode::AuthBadSignature)
        );
        assert_eq!(
            verify(SECRET, "POST", "/p", None, Some(&sig), BODY, TS),
            Err(ErrorCode::AuthMissing)
        );
    }

    #[test]
    fn secret_debug_is_redacted() {
        let s = EdgeSettings {
            secret: Some(AdminSecret::new("super-secret-value")),
            ..Default::default()
        };
        let d = format!("{s:?}");
        assert!(!d.contains("super-secret-value"), "{d}");
        assert!(d.contains("redacted"));
    }
}
