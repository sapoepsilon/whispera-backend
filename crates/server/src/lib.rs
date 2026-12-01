//! Whispera server: account-authenticated device registry, WL1-signed E2E
//! relay, and APNs "notify device" pushes built only from typed push kinds.
//!
//! Routes (all JSON, errors use the PROTOCOL §13 envelope):
//!
//! | Method | Path | Auth |
//! |---|---|---|
//! | GET | `/v1/health` | none |
//! | POST | `/v1/devices` | account bearer |
//! | GET | `/v1/devices` | account bearer |
//! | DELETE | `/v1/devices/{id}` | account bearer |
//! | GET | `/v1/device/peers` | WL1 device |
//! | PUT | `/v1/device/apns` | WL1 device |
//! | GET, PUT | `/v1/device/alerts` | WL1 device |
//! | POST | `/v1/relay/send` | WL1 device |
//! | GET | `/v1/relay/messages` | WL1 device (long-poll with `wait`) |
//! | POST | `/v1/relay/ack` | WL1 device |
//! | GET | `/v1/relay/stream` | WL1 device (SSE) |
//! | POST | `/v1/notify` | WL1 device (kinds below) |
//! | POST | `/v1/stt/audio/transcriptions` | account bearer + hosted-STT entitlement |
//! | POST | `/v1/stt/audio/translations` | account bearer + hosted-STT entitlement |
//! | GET | `/v1/stt/models` | account bearer + hosted-STT entitlement |
//! | POST, GET | `/v1/recordings` | account bearer + hosted-STT entitlement |
//! | GET, DELETE | `/v1/recordings/{id}` | account bearer + hosted-STT entitlement |
//! | GET | `/v1/recordings/{id}/audio` | account bearer + hosted-STT entitlement |
//! | POST | `/v1/recordings/{id}/transcribe` | account bearer + hosted-STT entitlement |
//! | GET | `/internal/v1/devices/{id}` | WLADM1 admin HMAC (edge relay only) |
//! | POST | `/internal/v1/relay/presence` | WLADM1 admin HMAC (edge relay only) |
//! | POST | `/internal/v1/relay/wake` | WLADM1 admin HMAC (edge relay only) |
//!
//! Host devices (`role: "host"`) are allowed only for accounts on the
//! host-owner allowlist ([`hosts`]): registering one from any other account is
//! `403 forbidden`; a host whose account is not (or no longer) listed cannot
//! authenticate WL1 requests (`403`), is left out of `/v1/devices` and
//! `/v1/device/peers`, and is answered like an unknown recipient by
//! `/v1/relay/send` and `/v1/notify`.
//!
//! The `/internal/v1/*` routes exist only when the edge-relay admin secret is
//! configured (see [`relay_edge`]); the `/v1/stt/*` routes only when an STT
//! upstream is configured (see [`stt_proxy`]); `/v1/recordings*` only when
//! hosted STT and a recordings directory are configured (see [`recordings`]).
//!
//! `/v1/notify` kinds: absent (legacy generic alert), `approval`,
//! `approval.resolved`, `agent.event` (sealed required) and
//! `agent.event.resolved`; all but the legacy one are macos-only. The relay
//! itself sends `mac.unreachable` / `mac.reachable` to devices that opted in
//! via `/v1/device/alerts` (see [`presence`]).

pub mod config;
pub mod entitlements;
pub mod hosts;
pub mod presence;
pub mod ratelimit;
pub mod recordings;
pub mod relay_edge;
pub mod stt_proxy;

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::Deserialize;
use tower_http::trace::TraceLayer;
use whispera_apns::{ApnsClient, EventId, PushKind, PushOutcome, RequestId, SealedBlob};
use whispera_auth::{bearer_from_header, AccountAuth, AuthError};
use whispera_proto::keys::PublicKey;
use whispera_proto::sign::{self, SignedHeaders};
use whispera_proto::wire::{
    apns_token_suffix, push_status, ApnsEnv, DeviceAlerts, DeviceList, DeviceRole, Health,
    NotifyKind, NotifyRequest, NotifyResponse, PublicDevice, RegisterDeviceRequest,
    RelayAckRequest, RelayAckResponse, RelayFetchResponse, RelaySendRequest, UpdateApnsRequest,
};
use whispera_proto::{ErrorCode, ErrorEnvelope};
use whispera_relay::{DeviceAuth, Relay, RelayError, RelayLimits};
use whispera_store::{Account, Device, Store, ROLE_HOST};

pub use config::Config;
pub use hosts::HostOwners;
pub use presence::{mac_unreachable_tick, spawn_mac_watcher, Presence, TickReport};

/// Wire protocol version reported by `/v1/health`.
pub const PROTOCOL_VERSION: u32 = 1;
/// Largest accepted KEM public key (decoded bytes); fits ML-KEM-1024.
pub const MAX_KEM_PUBKEY_BYTES: usize = 2048;

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------- errors

/// An API error rendered as the §13 envelope.
#[derive(Debug)]
pub struct ApiError {
    code: ErrorCode,
    message: String,
    server_time: bool,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            server_time: false,
        }
    }

    fn code(code: ErrorCode) -> Self {
        let msg = match code {
            ErrorCode::AuthMissing => "missing WL1 signature headers",
            ErrorCode::AuthUnknownDevice => "unknown device",
            ErrorCode::AuthRevoked => "device revoked",
            ErrorCode::AuthClockSkew => "timestamp outside the allowed clock skew",
            ErrorCode::AuthBadSignature => "bad signature",
            ErrorCode::AuthReplay => "nonce already used",
            ErrorCode::AuthAccountMissing => "missing bearer token",
            ErrorCode::AuthAccountInvalid => "invalid bearer token",
            ErrorCode::AuthUnavailable => "account authentication temporarily unavailable",
            ErrorCode::NotFound => "not found",
            _ => "internal error",
        };
        Self {
            code,
            message: msg.into(),
            server_time: code == ErrorCode::AuthClockSkew,
        }
    }

    fn bad(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::BadRequest, message)
    }

    fn internal<E: std::fmt::Display>(e: E) -> Self {
        tracing::error!(error = %e, "internal error");
        Self::code(ErrorCode::Internal)
    }
}

impl From<RelayError> for ApiError {
    fn from(e: RelayError) -> Self {
        match e {
            RelayError::Store(s) => Self::internal(s),
            other => Self::new(other.code(), other.to_string()),
        }
    }
}

impl From<whispera_store::StoreError> for ApiError {
    fn from(e: whispera_store::StoreError) -> Self {
        Self::internal(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut env = ErrorEnvelope::new(self.code, self.message);
        if self.server_time {
            env = env.with_server_time(now());
        }
        let status = StatusCode::from_u16(self.code.http_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(env)).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

// ---------------------------------------------------------------- push

/// Sends a push to one device token. The payload is derived from the typed
/// [`PushKind`] only, never from free request text.
#[async_trait::async_trait]
pub trait Pusher: Send + Sync + 'static {
    async fn push(&self, token: &str, env: ApnsEnv, kind: &PushKind) -> PushOutcome;
}

#[async_trait::async_trait]
impl Pusher for ApnsClient {
    async fn push(&self, token: &str, env: ApnsEnv, kind: &PushKind) -> PushOutcome {
        self.send(token, env, kind).await
    }
}

/// Validates a `/v1/notify` body and maps it to the typed push kind.
pub fn push_kind(req: &NotifyRequest) -> Result<PushKind, &'static str> {
    req.validate()?;
    const BAD: &str = "invalid notify request";
    let request_id = || {
        req.request_id
            .as_deref()
            .and_then(RequestId::parse)
            .ok_or(BAD)
    };
    let event_id = || {
        req.request_id
            .as_deref()
            .and_then(EventId::parse)
            .ok_or(BAD)
    };
    Ok(match req.kind {
        None => PushKind::Legacy,
        Some(NotifyKind::Approval) => PushKind::Approval {
            request_id: request_id()?,
            sealed: match req.sealed.as_deref() {
                Some(s) => Some(SealedBlob::parse(s).ok_or(BAD)?),
                None => None,
            },
        },
        Some(NotifyKind::ApprovalResolved) => PushKind::Resolved {
            request_id: request_id()?,
        },
        Some(NotifyKind::AgentEvent) => PushKind::AgentEvent {
            event_id: event_id()?,
            sealed: req
                .sealed
                .as_deref()
                .and_then(SealedBlob::parse)
                .ok_or(BAD)?,
        },
        Some(NotifyKind::AgentEventResolved) => PushKind::AgentEventResolved {
            event_id: event_id()?,
        },
    })
}

// ---------------------------------------------------------------- state

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub auth: Arc<dyn AccountAuth>,
    pub relay: Arc<Relay>,
    pub device_auth: Arc<DeviceAuth>,
    pub pusher: Option<Arc<dyn Pusher>>,
    pub rate_limiter: Arc<ratelimit::RateLimiter>,
    /// Per-sender-device quota on `/v1/notify`.
    pub notify_limiter: Arc<ratelimit::RateLimiter<String>>,
    pub trust_proxy_headers: bool,
    pub max_devices_per_account: i64,
    pub max_body_bytes: usize,
    /// Open relay streams and throttled "last seen" writes (Mac unreachable alerts).
    pub presence: Arc<Presence>,
    /// Period of the "Mac unreachable" watcher (zero disables it).
    pub mac_unreachable_tick: Duration,
    /// Cloudflare edge relay integration (all parts optional).
    pub edge: Arc<relay_edge::Edge>,
    /// Accounts allowed to own host devices (empty = none).
    pub host_owners: Arc<HostOwners>,
    /// Hosted STT passthrough (off unless an upstream is configured).
    pub stt: Arc<stt_proxy::Stt>,
    /// Server-side recordings (off unless hosted STT and a directory are set).
    pub recordings: Arc<recordings::Recordings>,
}

/// Default `/v1/notify` quota per sender device: 30/min, burst 10.
const NOTIFY_PER_SECOND: f64 = 0.5;
const NOTIFY_BURST: u32 = 10;

/// Knobs for [`AppState::new`] that are not services.
#[derive(Debug, Clone)]
pub struct Settings {
    pub clock_skew_s: i64,
    pub relay: RelayLimits,
    pub rate_per_second: f64,
    pub rate_burst: u32,
    /// `/v1/notify` quota per sender device (0 disables).
    pub notify_per_second: f64,
    pub notify_burst: u32,
    pub trust_proxy_headers: bool,
    pub max_devices_per_account: i64,
    pub max_body_bytes: usize,
    /// Seconds between "Mac unreachable" watcher passes (0 disables).
    pub mac_unreachable_tick_secs: u64,
    /// Edge relay settings; default = off.
    pub edge: relay_edge::EdgeSettings,
    /// Accounts allowed to own host devices; default = none.
    pub host_owners: HostOwners,
    /// Hosted STT passthrough; default = off.
    pub stt: stt_proxy::SttSettings,
    /// Server-side recordings; default = off.
    pub recordings: recordings::RecordingsSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            clock_skew_s: sign::DEFAULT_CLOCK_SKEW_S,
            relay: RelayLimits::default(),
            rate_per_second: 0.0,
            rate_burst: 1,
            notify_per_second: NOTIFY_PER_SECOND,
            notify_burst: NOTIFY_BURST,
            trust_proxy_headers: false,
            max_devices_per_account: 50,
            max_body_bytes: 256 * 1024,
            mac_unreachable_tick_secs: presence::DEFAULT_TICK_SECS,
            edge: relay_edge::EdgeSettings::default(),
            host_owners: HostOwners::default(),
            stt: stt_proxy::SttSettings::default(),
            recordings: recordings::RecordingsSettings::default(),
        }
    }
}

impl Settings {
    pub fn from_config(c: &Config) -> Self {
        Self {
            clock_skew_s: c.clock_skew_s,
            relay: c.relay.limits(),
            rate_per_second: c.rate_limit.per_second,
            rate_burst: c.rate_limit.burst,
            notify_per_second: NOTIFY_PER_SECOND,
            notify_burst: NOTIFY_BURST,
            trust_proxy_headers: c.trust_proxy_headers,
            max_devices_per_account: c.max_devices_per_account,
            max_body_bytes: c.max_body_bytes,
            mac_unreachable_tick_secs: c.mac_unreachable_tick_secs,
            edge: c.relay_edge_settings.clone(),
            host_owners: c.host_owners.clone(),
            stt: c.stt_settings.clone(),
            recordings: c.recordings_settings.clone(),
        }
    }
}

impl AppState {
    pub fn new(
        store: Store,
        auth: Arc<dyn AccountAuth>,
        pusher: Option<Arc<dyn Pusher>>,
        s: Settings,
    ) -> Self {
        Self {
            relay: Arc::new(Relay::new(store.clone(), s.relay)),
            device_auth: Arc::new(DeviceAuth::new(store.clone(), s.clock_skew_s)),
            store,
            auth,
            pusher,
            rate_limiter: Arc::new(ratelimit::RateLimiter::new(s.rate_per_second, s.rate_burst)),
            notify_limiter: Arc::new(ratelimit::RateLimiter::new(
                s.notify_per_second,
                s.notify_burst,
            )),
            trust_proxy_headers: s.trust_proxy_headers,
            max_devices_per_account: s.max_devices_per_account,
            max_body_bytes: s.max_body_bytes,
            presence: Arc::new(Presence::default()),
            mac_unreachable_tick: Duration::from_secs(s.mac_unreachable_tick_secs),
            edge: Arc::new(relay_edge::Edge::new(s.edge)),
            host_owners: Arc::new(s.host_owners),
            recordings: Arc::new(recordings::Recordings::new(
                s.recordings,
                s.stt.upstream_url.is_some(),
            )),
            stt: Arc::new(stt_proxy::Stt::new(s.stt)),
        }
    }
}

pub fn router(state: AppState) -> Router {
    let limit = state.max_body_bytes;
    let mut app = Router::new();
    if state.edge.settings.secret.is_some() {
        app = app.merge(relay_edge::internal_routes());
    }
    if state.stt.enabled() {
        app = app.merge(stt_proxy::routes());
    }
    if state.recordings.enabled() {
        app = app.merge(recordings::routes());
    }
    app.route("/v1/health", get(health))
        .route("/v1/devices", post(register_device).get(list_devices))
        .route("/v1/devices/{id}", delete(revoke_device))
        .route("/v1/device/peers", get(peers))
        .route("/v1/device/apns", put(update_apns))
        .route("/v1/device/alerts", get(get_alerts).put(update_alerts))
        .route("/v1/relay/send", post(relay_send))
        .route("/v1/relay/messages", get(relay_fetch))
        .route("/v1/relay/ack", post(relay_ack))
        .route("/v1/relay/stream", get(relay_stream))
        .route("/v1/notify", post(notify))
        .fallback(|| async { ApiError::code(ErrorCode::NotFound) })
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            ratelimit::middleware,
        ))
        .layer(DefaultBodyLimit::max(limit))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Periodically drop expired relay messages, and start the "Mac unreachable"
/// watcher ([`spawn_mac_watcher`]) unless its period is zero.
pub fn spawn_maintenance(state: AppState) -> tokio::task::JoinHandle<()> {
    spawn_mac_watcher(state.clone(), state.mac_unreachable_tick);
    if state.recordings.enabled() {
        let st = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(recordings::SWEEP_EVERY);
            loop {
                tick.tick().await;
                recordings::sweep(&st, now()).await;
            }
        });
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            match state.relay.purge_expired(now()).await {
                Ok(0) => {}
                Ok(n) => tracing::debug!(purged = n, "expired relay messages"),
                Err(e) => tracing::warn!(error = %e, "relay purge failed"),
            }
        }
    })
}

// ---------------------------------------------------------------- auth helpers

async fn account(state: &AppState, headers: &HeaderMap) -> ApiResult<Account> {
    let raw = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let token =
        bearer_from_header(raw).ok_or_else(|| ApiError::code(ErrorCode::AuthAccountMissing))?;
    let id = state.auth.authenticate(token).await.map_err(|e| {
        tracing::debug!(reason = %e, "account auth failed");
        ApiError::code(match e {
            AuthError::Missing => ErrorCode::AuthAccountMissing,
            AuthError::Invalid(_) => ErrorCode::AuthAccountInvalid,
            AuthError::Unavailable(_) => ErrorCode::AuthUnavailable,
        })
    })?;
    Ok(state
        .store
        .upsert_account(&id.issuer, &id.subject, now())
        .await?)
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

/// Verify a WL1-signed request (PROTOCOL §4) and return the active device.
async fn signed(
    state: &AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<Device> {
    let get = |n| header(headers, n).map(str::to_owned);
    let (Some(device_id), Some(timestamp), Some(nonce), Some(signature)) = (
        get(sign::HDR_DEVICE),
        get(sign::HDR_TIMESTAMP),
        get(sign::HDR_NONCE),
        get(sign::HDR_SIGNATURE),
    ) else {
        return Err(ApiError::code(ErrorCode::AuthMissing));
    };
    let target = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or_else(|| uri.path());
    let h = SignedHeaders {
        device_id,
        timestamp,
        nonce,
        signature,
    };
    let dev = state
        .device_auth
        .verify(&h, method.as_str(), target, body, now())
        .await
        .map_err(ApiError::code)?;
    if !host_allowed(state, &dev).await? {
        tracing::warn!(device = %dev.id, "host device refused: account not on the host-owner allowlist");
        return Err(host_refused());
    }
    presence::seen(state, &dev, now()).await;
    Ok(dev)
}

/// True unless `d` is a host device whose account is not an allowlisted host owner.
pub(crate) async fn host_allowed(state: &AppState, d: &Device) -> ApiResult<bool> {
    Ok(state.host_owners.device_allowed(&state.store, d).await?)
}

fn host_refused() -> ApiError {
    ApiError::new(
        ErrorCode::Forbidden,
        "this host device's account is not allowed to own host devices",
    )
}

pub(crate) fn json_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(body).map_err(|e| ApiError::bad(format!("invalid JSON body: {e}")))
}

// ---------------------------------------------------------------- handlers

async fn health(State(state): State<AppState>) -> Response {
    let db_ok = state.store.ping().await.is_ok();
    let body = Health {
        ok: db_ok,
        service: "whispera-server".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        protocol: PROTOCOL_VERSION,
        server_time: now(),
        apns: if state.pusher.is_some() {
            "configured"
        } else {
            "unconfigured"
        }
        .into(),
        relay_url: state.edge.settings.public_url.clone(),
        stt: state.stt.enabled(),
        recordings: state.recordings.enabled(),
    };
    let status = if db_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(body)).into_response()
}

pub(crate) fn parse_env(s: Option<&str>) -> Option<ApnsEnv> {
    match s? {
        "sandbox" => Some(ApnsEnv::Sandbox),
        "production" => Some(ApnsEnv::Production),
        _ => None,
    }
}

fn public_device(d: &Device) -> PublicDevice {
    let fp = |k: &str| PublicKey::from_x963_b64(k).map(|k| k.fingerprint()).ok();
    PublicDevice {
        device_id: d.id.clone(),
        name: d.name.clone(),
        platform: d
            .platform
            .parse()
            .unwrap_or(whispera_proto::wire::Platform::Other),
        link_pubkey: d.link_pub.clone(),
        approve_pubkey: d.approve_pub.clone(),
        kem_pubkey: d.kem_pub.clone(),
        link_fp: fp(&d.link_pub).unwrap_or_default(),
        approve_fp: d.approve_pub.as_deref().and_then(fp),
        apns_token_suffix: d.apns_token.as_deref().map(apns_token_suffix),
        apns_env: parse_env(d.apns_env.as_deref()),
        created_at: d.created_at,
        revoked_at: d.revoked_at,
        role: d.role.as_deref().and_then(|r| r.parse::<DeviceRole>().ok()),
    }
}

fn is_apns_token(t: &str) -> bool {
    (64..=200).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn register_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let acc = account(&state, &headers).await?;
    let req: RegisterDeviceRequest = json_body(&body)?;
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(ApiError::bad("name must be 1-64 printable characters"));
    }
    let link = PublicKey::from_x963_b64(&req.link_pubkey)
        .map_err(|e| ApiError::bad(format!("link_pubkey: {e}")))?;
    let approve = req
        .approve_pubkey
        .as_deref()
        .map(PublicKey::from_x963_b64)
        .transpose()
        .map_err(|e| ApiError::bad(format!("approve_pubkey: {e}")))?;
    if let Some(k) = &req.kem_pubkey {
        let ok = STANDARD
            .decode(k)
            .map(|b| !b.is_empty() && b.len() <= MAX_KEM_PUBKEY_BYTES)
            .unwrap_or(false);
        if !ok {
            return Err(ApiError::bad(format!(
                "kem_pubkey must be standard base64, 1-{MAX_KEM_PUBKEY_BYTES} bytes"
            )));
        }
    }
    if let Some(a) = &req.apns {
        if !is_apns_token(&a.token) {
            return Err(ApiError::bad("apns.token must be 64-200 hex characters"));
        }
    }
    if req.role == Some(DeviceRole::Host)
        && !entitlements::account_can_use_host(&state.host_owners, &acc)
    {
        tracing::warn!(account = %acc.id, "host device registration refused: not a host owner");
        return Err(ApiError::new(
            ErrorCode::Forbidden,
            "this account is not allowed to register host devices",
        ));
    }
    if state.store.count_active_devices(&acc.id).await? >= state.max_devices_per_account {
        return Err(ApiError::new(
            ErrorCode::Forbidden,
            "device limit reached; revoke a device first",
        ));
    }
    let device = Device {
        id: sign::new_device_id(),
        account_id: acc.id,
        name: name.to_string(),
        platform: req.platform.as_str().to_string(),
        link_pub: link.to_x963_b64(),
        approve_pub: approve.map(|k| k.to_x963_b64()),
        kem_pub: req.kem_pubkey,
        apns_token: req.apns.as_ref().map(|a| a.token.to_ascii_lowercase()),
        apns_env: req.apns.as_ref().map(|a| a.env.as_str().to_string()),
        created_at: now(),
        revoked_at: None,
        role: req.role.map(|_| ROLE_HOST.to_string()),
    };
    state.store.insert_device(&device).await?;
    tracing::info!(device = %device.id, platform = %device.platform, "device registered");
    relay_edge::sync_device(&state, &device.id);
    Ok((StatusCode::CREATED, Json(public_device(&device))).into_response())
}

async fn device_list(state: &AppState, account_id: &str) -> ApiResult<DeviceList> {
    let mut devices = state.store.list_devices(account_id).await?;
    // Hosts of an account that may not own them are invisible.
    if devices.iter().any(Device::is_host)
        && !state
            .host_owners
            .allows_account(&state.store, account_id)
            .await?
    {
        devices.retain(|d| !d.is_host());
    }
    Ok(DeviceList {
        devices: devices.iter().map(public_device).collect(),
    })
}

async fn list_devices(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<DeviceList>> {
    let acc = account(&state, &headers).await?;
    Ok(Json(device_list(&state, &acc.id).await?))
}

async fn revoke_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let acc = account(&state, &headers).await?;
    if !state.store.revoke_device(&acc.id, &id, now()).await? {
        return Err(ApiError::code(ErrorCode::NotFound));
    }
    // End this device's open long-polls and streams.
    state.relay.wake(&id);
    tracing::info!(device = %id, "device revoked");
    relay_edge::sync_device(&state, &id);
    Ok(StatusCode::NO_CONTENT)
}

async fn peers(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<DeviceList>> {
    let dev = signed(&state, &method, &uri, &headers, &body).await?;
    Ok(Json(device_list(&state, &dev.account_id).await?))
}

/// Set or clear the calling device's APNs registration; returns its public record.
async fn update_apns(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<PublicDevice>> {
    let dev = signed(&state, &method, &uri, &headers, &body).await?;
    let req: UpdateApnsRequest = json_body(&body)?;
    let token = match &req.apns {
        Some(a) if !is_apns_token(&a.token) => {
            return Err(ApiError::bad("apns.token must be 64-200 hex characters"))
        }
        Some(a) => Some((a.token.to_ascii_lowercase(), a.env.as_str())),
        None => None,
    };
    let set = token.as_ref().map(|(t, e)| (t.as_str(), *e));
    if !state.store.set_apns(&dev.id, set).await? {
        // Revoked between signature check and update.
        return Err(ApiError::code(ErrorCode::AuthRevoked));
    }
    let updated = state
        .store
        .get_device(&dev.id)
        .await?
        .ok_or_else(|| ApiError::code(ErrorCode::AuthRevoked))?;
    tracing::info!(device = %dev.id, set = set.is_some(), "APNs registration updated");
    Ok(Json(public_device(&updated)))
}

/// The calling device's relay-side alert preferences.
async fn get_alerts(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<DeviceAlerts>> {
    let dev = signed(&state, &method, &uri, &headers, &body).await?;
    let minutes = state
        .store
        .mac_unreachable_minutes(&dev.id)
        .await?
        .ok_or_else(|| ApiError::code(ErrorCode::AuthRevoked))?;
    Ok(Json(DeviceAlerts {
        mac_unreachable_minutes: u32::try_from(minutes).unwrap_or(0),
    }))
}

/// Set the calling device's alert preferences; returns the stored value.
async fn update_alerts(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<DeviceAlerts>> {
    let dev = signed(&state, &method, &uri, &headers, &body).await?;
    let req: DeviceAlerts = json_body(&body)?;
    req.validate().map_err(ApiError::bad)?;
    if !state
        .store
        .set_mac_unreachable_minutes(&dev.id, i64::from(req.mac_unreachable_minutes))
        .await?
    {
        return Err(ApiError::code(ErrorCode::AuthRevoked));
    }
    tracing::info!(device = %dev.id, minutes = req.mac_unreachable_minutes, "alert preferences updated");
    Ok(Json(req))
}

async fn relay_send(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let dev = signed(&state, &method, &uri, &headers, &body).await?;
    let req: RelaySendRequest = json_body(&body)?;
    // The relay already requires a same-account recipient; a host recipient
    // additionally needs that (shared) account to be an allowlisted host
    // owner. Otherwise it is answered exactly like an unknown id.
    let hosts_ok = state
        .host_owners
        .allows_account(&state.store, &dev.account_id)
        .await?;
    let out = state
        .relay
        .send_with(&dev, &req.to, &req.ciphertext, req.ttl_s, now(), |r| {
            !r.is_host() || hosts_ok
        })
        .await?;
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

#[derive(Debug, Deserialize)]
struct FetchQuery {
    #[serde(default)]
    after: i64,
    limit: Option<i64>,
    /// Long-poll: seconds to wait for a message when none is queued.
    #[serde(default)]
    wait: u64,
}

async fn device_still_active(state: &AppState, id: &str) -> ApiResult<()> {
    match state.store.get_device(id).await? {
        Some(d) if !d.is_revoked() => Ok(()),
        _ => Err(ApiError::code(ErrorCode::AuthRevoked)),
    }
}

async fn relay_fetch(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Query(q): Query<FetchQuery>,
    body: Bytes,
) -> ApiResult<Json<RelayFetchResponse>> {
    let dev = signed(&state, &method, &uri, &headers, &body).await?;
    let wait = Duration::from_secs(q.wait.min(state.relay.limits().max_wait_s));
    let deadline = tokio::time::Instant::now() + wait;
    let mut rx = state.relay.subscribe(&dev.id);
    loop {
        let messages = state.relay.fetch(&dev, q.after, q.limit, now()).await?;
        if !messages.is_empty() || wait.is_zero() {
            return Ok(Json(RelayFetchResponse { messages }));
        }
        match tokio::time::timeout_at(deadline, rx.changed()).await {
            Ok(Ok(())) => device_still_active(&state, &dev.id).await?,
            _ => return Ok(Json(RelayFetchResponse { messages: vec![] })),
        }
    }
}

async fn relay_ack(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<RelayAckResponse>> {
    let dev = signed(&state, &method, &uri, &headers, &body).await?;
    let req: RelayAckRequest = json_body(&body)?;
    let deleted = state.relay.ack(&dev, req.up_to_seq).await?;
    Ok(Json(RelayAckResponse { deleted }))
}

#[derive(Debug, Deserialize)]
struct StreamQuery {
    after: Option<i64>,
}

struct StreamState {
    state: AppState,
    device: Device,
    _presence: Option<presence::StreamPresence>,
    rx: tokio::sync::watch::Receiver<u64>,
    cursor: i64,
    buf: VecDeque<whispera_proto::wire::RelayMessage>,
}

/// Server-sent events: one `message` event per relay message (`id` = seq).
/// Resume with `?after=N` or `Last-Event-ID`. Ends when the device is revoked.
async fn relay_stream(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Query(q): Query<StreamQuery>,
    body: Bytes,
) -> ApiResult<Response> {
    let dev = signed(&state, &method, &uri, &headers, &body).await?;
    let last_event = header(&headers, "last-event-id").and_then(|v| v.trim().parse::<i64>().ok());
    let cursor = q.after.or(last_event).unwrap_or(0);
    let rx = state.relay.subscribe(&dev.id);
    let presence = presence::StreamPresence::open(&state, &dev).await;
    let init = StreamState {
        state,
        device: dev,
        _presence: presence,
        rx,
        cursor,
        buf: VecDeque::new(),
    };
    let stream = futures_util::stream::unfold(init, |mut s| async move {
        loop {
            if let Some(m) = s.buf.pop_front() {
                s.cursor = m.seq;
                let ev = Event::default()
                    .event("message")
                    .id(m.seq.to_string())
                    .json_data(&m)
                    .unwrap_or_else(|_| Event::default().comment("encode error"));
                return Some((Ok::<_, Infallible>(ev), s));
            }
            match s.state.store.get_device(&s.device.id).await {
                Ok(Some(d)) if !d.is_revoked() => {}
                _ => return None,
            }
            s.rx.mark_unchanged();
            match s.state.relay.fetch(&s.device, s.cursor, None, now()).await {
                Ok(msgs) if !msgs.is_empty() => s.buf.extend(msgs),
                Ok(_) => {
                    if s.rx.changed().await.is_err() {
                        return None;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "relay stream fetch failed");
                    return None;
                }
            }
        }
    });
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response())
}

async fn notify(
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<NotifyResponse>> {
    let dev = signed(&state, &method, &uri, &headers, &body).await?;
    let req: NotifyRequest = json_body(&body)?;
    let kind = push_kind(&req).map_err(ApiError::bad)?;
    if let Err(retry) = state.notify_limiter.check(dev.id.clone()) {
        tracing::warn!(device = %dev.id, retry, "notify quota exceeded");
        return Err(ApiError::new(
            ErrorCode::RateLimited,
            "notify quota exceeded for this device",
        ));
    }
    // Only a Mac may raise or resolve approval and agent alerts; a phone (or
    // any other same-account device) must not be able to spoof them.
    let mac_only = match kind {
        PushKind::Approval { .. } | PushKind::Resolved { .. } => Some("approval"),
        PushKind::AgentEvent { .. } | PushKind::AgentEventResolved { .. } => Some("agent event"),
        _ => None,
    };
    if let (Some(what), false) = (mac_only, dev.platform == "macos") {
        return Err(ApiError::new(
            ErrorCode::Forbidden,
            format!("only a macos device may send {what} pushes"),
        ));
    }
    let target = match state.store.get_device(&req.device_id).await? {
        Some(d) if d.account_id == dev.account_id && !d.is_revoked() => d,
        _ => return Err(ApiError::code(ErrorCode::NotFound)),
    };
    if !host_allowed(&state, &target).await? {
        return Err(ApiError::code(ErrorCode::NotFound));
    }
    let push = deliver_push(&state, &target, &kind).await?;
    Ok(Json(NotifyResponse { push: push.into() }))
}

/// Push `kind` to `target`'s APNs token; returns a [`push_status`] value.
pub(crate) async fn deliver_push(
    state: &AppState,
    target: &Device,
    kind: &PushKind,
) -> ApiResult<&'static str> {
    let Some(pusher) = &state.pusher else {
        return Ok(push_status::UNCONFIGURED);
    };
    let (Some(token), Some(env)) = (
        target.apns_token.as_deref(),
        parse_env(target.apns_env.as_deref()),
    ) else {
        return Ok(push_status::NO_TOKEN);
    };
    Ok(match pusher.push(token, env, kind).await {
        PushOutcome::Sent => {
            tracing::info!(device = %target.id, kind = kind.label(), "push sent");
            push_status::SENT
        }
        PushOutcome::Unregistered => {
            tracing::info!(device = %target.id, "APNs token unregistered; clearing it");
            state.store.clear_apns_token(&target.id, token).await?;
            push_status::NO_TOKEN
        }
        PushOutcome::Failed(reason) => {
            tracing::warn!(device = %target.id, %reason, "push failed");
            push_status::FAILED
        }
    })
}
