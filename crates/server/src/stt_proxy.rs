//! Hosted STT passthrough: account-authenticated access to an
//! OpenAI-compatible transcription server (e.g. speaches) that is only
//! reachable from this box.
//!
//! | Method | Path | |
//! |---|---|---|
//! | POST | `/v1/stt/audio/transcriptions` | multipart, forwarded to `{upstream}/audio/transcriptions` |
//! | POST | `/v1/stt/audio/translations` | multipart, forwarded to `{upstream}/audio/translations` |
//! | GET | `/v1/stt/models` | upstream `/models`, filtered to the model allowlist |
//!
//! All three need an account bearer whose account passes
//! [`crate::entitlements::account_can_use_hosted_stt`]. The routes exist only
//! when an upstream URL is configured (`/v1/health` then reports `"stt": true`).
//!
//! The multipart upload is streamed to the upstream as it arrives, with its
//! own size limit (the global JSON body limit does not apply). A copy of the
//! stream is parsed on the side to check the `model` field against the
//! allowlist and to read the WAV header; the final chunk is held back until
//! that check is done, so the upstream never receives a complete request that
//! fails it.
//!
//! Limits: a global concurrency cap, a per-account concurrency cap and a daily
//! audio-seconds quota per account (UTC days, kept in the `stt_usage` table).
//! The seconds charged for a successful request are, in order of preference:
//! the `duration` the upstream reports (`response_format=verbose_json`), the
//! duration computed from the WAV header (`data` bytes / `byte_rate`), or the
//! uploaded file size at [`FALLBACK_BYTES_PER_SECOND`] (128 kbit/s), rounded
//! up to whole seconds. The quota is checked before a request starts, so one
//! request may take an account past its limit; the next one gets `429`.
//!
//! Audio and transcript text are never logged: only the account id, sizes,
//! duration, status and latency.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{Stream, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use whispera_proto::ErrorCode;
use whispera_store::Account;

use crate::entitlements::account_can_use_hosted_stt;
use crate::recordings::{self, TempFile, KEEP_AUDIO_HEADER, RECORDING_ID_HEADER};
use crate::{account, now, ApiError, AppState, HostOwners};

/// Upstream model ids offered by default.
pub const DEFAULT_MODELS: &[&str] = &[
    "Systran/faster-distil-whisper-large-v3",
    "deepdml/faster-whisper-large-v3-turbo-ct2",
];
/// Default per-request upload limit (the OpenAI audio API's 25 MB).
pub const DEFAULT_MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;
pub const DEFAULT_MAX_CONCURRENCY: usize = 4;
pub const DEFAULT_MAX_PER_ACCOUNT: usize = 2;
/// Default daily audio quota per account (seconds).
pub const DEFAULT_DAILY_SECONDS: i64 = 3600;
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Duration estimate for non-WAV uploads when the upstream reports none.
pub const FALLBACK_BYTES_PER_SECOND: u64 = 16_000;

pub(crate) const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const WAV_HEAD_BYTES: usize = 4096;
const MAX_MODEL_FIELD_BYTES: usize = 256;
const BUSY_RETRY_AFTER_S: u64 = 2;
const MODELS_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const DAY_S: i64 = 86_400;

/// Effective hosted STT settings (see [`crate::config::SttConfig`]).
#[derive(Debug, Clone, PartialEq)]
pub struct SttSettings {
    /// OpenAI-compatible base URL (no trailing `/`); `None` = feature off.
    pub upstream_url: Option<String>,
    /// Accounts entitled to hosted STT (`issuer|subject`).
    pub accounts: HostOwners,
    /// Model ids clients may request.
    pub models: Vec<String>,
    pub max_upload_bytes: usize,
    pub max_concurrency: usize,
    pub max_per_account: usize,
    /// Audio seconds per account per UTC day; 0 = unlimited.
    pub daily_seconds: i64,
    /// Upstream request timeout, upload included.
    pub timeout_secs: u64,
}

impl Default for SttSettings {
    fn default() -> Self {
        Self {
            upstream_url: None,
            accounts: HostOwners::default(),
            models: DEFAULT_MODELS.iter().map(|s| s.to_string()).collect(),
            max_upload_bytes: DEFAULT_MAX_UPLOAD_BYTES,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            max_per_account: DEFAULT_MAX_PER_ACCOUNT,
            daily_seconds: DEFAULT_DAILY_SECONDS,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

/// Runtime state: HTTP client and concurrency accounting.
pub struct Stt {
    pub settings: SttSettings,
    pub(crate) client: reqwest::Client,
    global: Arc<Semaphore>,
    per_account: Mutex<HashMap<String, usize>>,
}

impl Stt {
    pub fn new(settings: SttSettings) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(settings.timeout_secs.max(1)))
            .build()
            .expect("reqwest client");
        Self {
            global: Arc::new(Semaphore::new(settings.max_concurrency)),
            per_account: Mutex::new(HashMap::new()),
            client,
            settings,
        }
    }

    pub fn enabled(&self) -> bool {
        self.settings.upstream_url.is_some()
    }

    fn acquire(self: &Arc<Self>, account_id: &str) -> Option<Slot> {
        let mut m = self.per_account.lock().unwrap_or_else(|e| e.into_inner());
        let n = m.entry(account_id.to_string()).or_insert(0);
        if *n >= self.settings.max_per_account {
            return None;
        }
        let permit = self.global.clone().try_acquire_owned().ok()?;
        *n += 1;
        Some(Slot {
            stt: self.clone(),
            account_id: account_id.to_string(),
            _permit: permit,
        })
    }
}

/// One in-flight request: releases its global permit and per-account count on drop.
pub(crate) struct Slot {
    stt: Arc<Stt>,
    account_id: String,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut m = self
            .stt
            .per_account
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&self.account_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&self.account_id);
            }
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/stt/audio/transcriptions", post(transcriptions))
        .route("/v1/stt/audio/translations", post(translations))
        .route("/v1/stt/models", get(models))
}

// ---------------------------------------------------------------- errors

pub(crate) fn with_retry_after(err: ApiError, secs: u64) -> Response {
    let mut r = err.into_response();
    r.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_str(&secs.max(1).to_string()).expect("digits"),
    );
    r
}

/// Why a streamed upload was refused.
#[derive(Debug, Clone, PartialEq)]
enum Reject {
    TooLarge,
    Model(String),
    MissingModel,
    MissingFile,
    Malformed(String),
    ClientBody,
}

impl Reject {
    fn into_api(self, max: usize) -> ApiError {
        match self {
            Reject::TooLarge => ApiError::new(
                ErrorCode::PayloadTooLarge,
                format!("audio upload exceeds {max} bytes"),
            ),
            Reject::Model(m) => {
                let m: String = m.chars().take(100).collect();
                ApiError::bad(format!(
                    "model {m:?} is not available; see GET /v1/stt/models"
                ))
            }
            Reject::MissingModel => ApiError::bad("multipart field \"model\" is required"),
            Reject::MissingFile => ApiError::bad("multipart field \"file\" is required"),
            Reject::Malformed(e) => ApiError::bad(format!("invalid multipart body: {e}")),
            Reject::ClientBody => ApiError::bad("could not read the request body"),
        }
    }
}

/// What the side parser learned about an upload.
#[derive(Debug, Default)]
struct Verdict {
    model: String,
    file_bytes: u64,
    head: Vec<u8>,
    language: Option<String>,
    file_type: Option<String>,
    file_name: Option<String>,
    /// The uploaded file on disk when the client asked to keep it.
    kept: Option<TempFile>,
}

#[derive(Default)]
struct Shared {
    reject: Option<Reject>,
    verdict: Option<Verdict>,
    total: usize,
}

type SharedRef = Arc<Mutex<Shared>>;

fn lock(s: &SharedRef) -> std::sync::MutexGuard<'_, Shared> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------- handlers

async fn transcriptions(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    forward(state, headers, body, "audio/transcriptions")
        .await
        .unwrap_or_else(|r| r)
}

async fn translations(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    forward(state, headers, body, "audio/translations")
        .await
        .unwrap_or_else(|r| r)
}

/// Authenticate and check the hosted-STT entitlement.
// The error is a ready-made response on a cold path; boxing it buys nothing.
#[allow(clippy::result_large_err)]
pub(crate) async fn entitled(state: &AppState, headers: &HeaderMap) -> Result<Account, Response> {
    let acct = account(state, headers)
        .await
        .map_err(IntoResponse::into_response)?;
    if !account_can_use_hosted_stt(&state.stt.settings.accounts, &acct) {
        tracing::warn!(account = %acct.id, "hosted STT refused: account not entitled");
        return Err(ApiError::new(
            ErrorCode::Forbidden,
            "this account is not allowed to use hosted speech-to-text",
        )
        .into_response());
    }
    Ok(acct)
}

pub(crate) fn unavailable(e: &reqwest::Error) -> ApiError {
    if e.is_timeout() {
        ApiError::new(
            ErrorCode::UpstreamTimeout,
            "speech-to-text server timed out",
        )
    } else {
        ApiError::new(
            ErrorCode::SttUnavailable,
            "speech-to-text server unavailable",
        )
    }
}

/// Check the daily quota and take a concurrency slot for `acct`.
/// Returns the slot (release by dropping) and the current UTC day.
#[allow(clippy::result_large_err)]
pub(crate) async fn admit(state: &AppState, acct: &Account) -> Result<(Slot, i64), Response> {
    let stt = &state.stt;
    let t = now();
    let day = t / DAY_S;
    let daily = stt.settings.daily_seconds;
    if daily > 0 {
        let used = state
            .store
            .stt_seconds_used(&acct.id, day)
            .await
            .map_err(|e| ApiError::from(e).into_response())?;
        if used >= daily {
            tracing::info!(account = %acct.id, used_s = used, "stt daily quota exhausted");
            let reset = (DAY_S - t.rem_euclid(DAY_S)) as u64;
            return Err(with_retry_after(
                ApiError::new(
                    ErrorCode::QuotaExceeded,
                    format!("daily speech-to-text quota of {daily} s used up; resets at 00:00 UTC"),
                ),
                reset,
            ));
        }
    }
    let slot = stt.acquire(&acct.id).ok_or_else(|| {
        tracing::info!(account = %acct.id, "stt busy");
        with_retry_after(
            ApiError::new(
                ErrorCode::RateLimited,
                "too many concurrent speech-to-text requests",
            ),
            BUSY_RETRY_AFTER_S,
        )
    })?;
    Ok((slot, day))
}

#[allow(clippy::result_large_err)]
async fn forward(
    state: AppState,
    headers: HeaderMap,
    body: Body,
    path: &'static str,
) -> Result<Response, Response> {
    let started = Instant::now();
    let stt = state.stt.clone();
    let base = stt
        .settings
        .upstream_url
        .clone()
        .ok_or_else(|| ApiError::code(ErrorCode::NotFound).into_response())?;
    let acct = entitled(&state, &headers).await?;

    let ctype = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let boundary = multer::parse_boundary(&ctype).map_err(|_| {
        ApiError::bad("expected a multipart/form-data body with a boundary").into_response()
    })?;
    let max = stt.settings.max_upload_bytes;
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max as u64) {
        tracing::info!(account = %acct.id, bytes = declared, route = path, "stt upload too large");
        return Err(Reject::TooLarge.into_api(max).into_response());
    }

    let keep = state.recordings.enabled()
        && headers
            .get(KEEP_AUDIO_HEADER)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim() == "1");
    let (_slot, day) = admit(&state, &acct).await?;

    let shared: SharedRef = Arc::default();
    let (tx, rx) = mpsc::channel(8);
    let inspector = tokio::spawn(inspect(
        rx,
        boundary,
        stt.settings.models.clone(),
        shared.clone(),
        keep.then(|| state.recordings.temp_file()).flatten(),
    ));
    let upload = upload_stream(body.into_data_stream(), tx, inspector, shared.clone(), max);
    let mut req = stt
        .client
        .post(format!("{base}/{path}"))
        .header(header::CONTENT_TYPE, &ctype);
    if let Some(n) = declared {
        req = req.header(header::CONTENT_LENGTH, n);
    }
    let result = req.body(reqwest::Body::wrap_stream(upload)).send().await;

    let (reject, verdict, total) = {
        let mut s = lock(&shared);
        (s.reject.take(), s.verdict.take(), s.total)
    };
    let log_done = |status: u16, audio_s: Option<i64>, model: Option<&str>| {
        tracing::info!(
            account = %acct.id,
            route = path,
            model = model.unwrap_or("-"),
            bytes = total,
            audio_s,
            status,
            latency_ms = started.elapsed().as_millis() as u64,
            "stt request"
        );
    };
    if let Some(r) = reject {
        let resp = r.into_api(max).into_response();
        log_done(resp.status().as_u16(), None, None);
        return Err(resp);
    }
    let resp = match result {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(account = %acct.id, timeout = e.is_timeout(), connect = e.is_connect(), "stt upstream request failed");
            let resp = unavailable(&e).into_response();
            log_done(resp.status().as_u16(), None, None);
            return Err(resp);
        }
    };
    let status = resp.status();
    let resp_ctype = resp.headers().get(header::CONTENT_TYPE).cloned();
    let bytes = match read_capped(resp, MAX_RESPONSE_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            let resp = e.into_response();
            log_done(resp.status().as_u16(), None, None);
            return Err(resp);
        }
    };
    if matches!(status.as_u16(), 401 | 403 | 407) {
        tracing::error!(
            status = status.as_u16(),
            "stt upstream refused the proxy (upstream auth misconfigured?)"
        );
        log_done(502, None, None);
        return Err(ApiError::new(
            ErrorCode::UpstreamError,
            "speech-to-text server refused the request",
        )
        .into_response());
    }

    let mut verdict = verdict;
    let model = verdict.as_ref().map(|v| v.model.clone());
    let mut audio_s = None;
    let mut recording_id = None;
    if status.is_success() {
        let head = verdict.as_ref().map(|v| (v.head.as_slice(), v.file_bytes));
        let secs = charged_seconds(&bytes, resp_ctype.as_ref(), head);
        audio_s = Some(secs);
        if let Err(e) = state.store.add_stt_seconds(&acct.id, day, secs).await {
            tracing::error!(account = %acct.id, error = %e, "stt usage not recorded");
        }
        if let Some(v) = verdict.as_mut() {
            if let Some(tmp) = v.kept.take() {
                let duration_s = upstream_duration(&bytes, resp_ctype.as_ref())
                    .or_else(|| wav_seconds(&v.head, v.file_bytes));
                let kept = recordings::KeptUpload {
                    file: tmp,
                    bytes: v.file_bytes,
                    head: &v.head,
                    declared_type: v.file_type.as_deref(),
                    file_name: v.file_name.as_deref(),
                    model: &v.model,
                    language: v
                        .language
                        .clone()
                        .or_else(|| recordings::response_language(&bytes, resp_ctype.as_ref())),
                    text: recordings::transcript_text(&bytes, resp_ctype.as_ref()),
                    duration_s,
                };
                recording_id = recordings::keep_hosted(&state, &acct, kept).await;
            }
        }
    }
    drop(verdict);
    log_done(status.as_u16(), audio_s, model.as_deref());
    let mut out = Response::new(Body::from(bytes));
    if let Some(id) = recording_id {
        if let Ok(v) = HeaderValue::from_str(&id) {
            out.headers_mut().insert(RECORDING_ID_HEADER, v);
        }
    }
    *out.status_mut() = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if let Some(ct) = resp_ctype {
        out.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    Ok(out)
}

pub(crate) async fn read_capped(
    mut resp: reqwest::Response,
    cap: usize,
) -> Result<Bytes, ApiError> {
    let mut buf = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(c)) => {
                if buf.len() + c.len() > cap {
                    return Err(ApiError::new(
                        ErrorCode::UpstreamError,
                        "speech-to-text response too large",
                    ));
                }
                buf.extend_from_slice(&c);
            }
            Ok(None) => return Ok(Bytes::from(buf)),
            Err(e) if e.is_timeout() => return Err(unavailable(&e)),
            Err(_) => {
                return Err(ApiError::new(
                    ErrorCode::UpstreamError,
                    "speech-to-text response interrupted",
                ))
            }
        }
    }
}

async fn models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let stt = state.stt.clone();
    let Some(base) = stt.settings.upstream_url.clone() else {
        return ApiError::code(ErrorCode::NotFound).into_response();
    };
    let acct = match entitled(&state, &headers).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let resp = match stt
        .client
        .get(format!("{base}/models"))
        .timeout(MODELS_TIMEOUT)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(account = %acct.id, timeout = e.is_timeout(), "stt upstream /models failed");
            return unavailable(&e).into_response();
        }
    };
    if !resp.status().is_success() {
        return ApiError::new(
            ErrorCode::UpstreamError,
            format!("speech-to-text server answered {}", resp.status().as_u16()),
        )
        .into_response();
    }
    let v: Value = match read_capped(resp, MAX_RESPONSE_BYTES).await {
        Ok(b) => serde_json::from_slice(&b).unwrap_or(Value::Null),
        Err(e) => return e.into_response(),
    };
    Json(filter_models(&v, &stt.settings.models)).into_response()
}

/// Keep only allowlisted entries of an OpenAI `/models` list.
fn filter_models(v: &Value, allowed: &[String]) -> Value {
    let data: Vec<Value> = v
        .get("data")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|m| {
                    m.get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| allowed.iter().any(|a| a == id))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    json!({"object": "list", "data": data})
}

// ---------------------------------------------------------------- streaming

struct Upload<S> {
    body: S,
    tx: Option<mpsc::Sender<Result<Bytes, std::io::Error>>>,
    inspector: Option<JoinHandle<Result<Verdict, Reject>>>,
    held: Option<Bytes>,
    shared: SharedRef,
    max: usize,
    done: bool,
}

fn abort<S>(
    st: Upload<S>,
    r: Option<Reject>,
) -> Option<(Result<Bytes, std::io::Error>, Upload<S>)> {
    let mut st = st;
    st.done = true;
    st.tx = None;
    if let Some(r) = r {
        let mut s = lock(&st.shared);
        if s.reject.is_none() {
            s.reject = Some(r);
        }
    }
    Some((Err(std::io::Error::other("upload refused")), st))
}

/// Forward the client body chunk by chunk, feeding a copy to the inspector.
/// The last chunk is released only after the inspector accepted the body.
fn upload_stream<S, E>(
    body: S,
    tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
    inspector: JoinHandle<Result<Verdict, Reject>>,
    shared: SharedRef,
    max: usize,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + 'static,
{
    let st = Upload {
        body,
        tx: Some(tx),
        inspector: Some(inspector),
        held: None,
        shared,
        max,
        done: false,
    };
    futures_util::stream::unfold(st, |mut st| async move {
        loop {
            if st.done {
                return None;
            }
            if lock(&st.shared).reject.is_some() {
                return abort(st, None);
            }
            match st.body.next().await {
                Some(Ok(chunk)) => {
                    let total = {
                        let mut s = lock(&st.shared);
                        s.total += chunk.len();
                        s.total
                    };
                    if total > st.max {
                        return abort(st, Some(Reject::TooLarge));
                    }
                    if let Some(tx) = &st.tx {
                        // A closed channel means the inspector already decided.
                        let _ = tx.send(Ok(chunk.clone())).await;
                    }
                    if let Some(prev) = st.held.replace(chunk) {
                        if !prev.is_empty() {
                            return Some((Ok(prev), st));
                        }
                    }
                }
                Some(Err(_)) => return abort(st, Some(Reject::ClientBody)),
                None => {
                    st.tx = None;
                    let verdict = match st.inspector.take() {
                        Some(h) => h
                            .await
                            .unwrap_or_else(|_| Err(Reject::Malformed("parser failed".into()))),
                        None => Err(Reject::Malformed("parser failed".into())),
                    };
                    match verdict {
                        Ok(v) => {
                            lock(&st.shared).verdict = Some(v);
                            st.done = true;
                            return st.held.take().map(|b| (Ok(b), st));
                        }
                        Err(r) => return abort(st, Some(r)),
                    }
                }
            }
        }
    })
}

/// Parse the multipart copy: check `model`, measure `file`, keep its head.
async fn inspect(
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
    boundary: String,
    allowed: Vec<String>,
    shared: SharedRef,
    mut keep: Option<TempFile>,
) -> Result<Verdict, Reject> {
    let stream =
        futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|x| (x, rx)) });
    let mut mp = multer::Multipart::new(stream, boundary);
    let malformed = |e: multer::Error| Reject::Malformed(e.to_string());
    let mut v = Verdict::default();
    let mut model = None;
    let mut has_file = false;
    while let Some(mut field) = mp.next_field().await.map_err(malformed)? {
        let name = field.name().unwrap_or("").to_string();
        if name == "model" {
            let mut raw = Vec::new();
            while let Some(c) = field.chunk().await.map_err(malformed)? {
                if raw.len() + c.len() > MAX_MODEL_FIELD_BYTES {
                    return Err(Reject::Malformed("model field too long".into()));
                }
                raw.extend_from_slice(&c);
            }
            let m = String::from_utf8_lossy(&raw).trim().to_string();
            if !allowed.contains(&m) {
                let r = Reject::Model(m);
                lock(&shared).reject = Some(r.clone());
                return Err(r);
            }
            model = Some(m);
        } else if name == "language" {
            let raw = small_field(&mut field, MAX_MODEL_FIELD_BYTES).await?;
            let l = String::from_utf8_lossy(&raw).trim().to_string();
            v.language = (!l.is_empty()).then_some(l);
        } else if name == "file" {
            has_file = true;
            v.file_type = field.content_type().map(|m| m.essence_str().to_string());
            v.file_name = field.file_name().map(str::to_owned);
            let mut sink = match keep {
                Some(ref t) => t.create().await,
                None => None,
            };
            while let Some(c) = field.chunk().await.map_err(malformed)? {
                if let Some(f) = sink.as_mut() {
                    if tokio::io::AsyncWriteExt::write_all(f, &c).await.is_err() {
                        tracing::warn!("keep-audio temp write failed; recording not kept");
                        sink = None;
                    }
                }
                v.file_bytes += c.len() as u64;
                if v.head.len() < WAV_HEAD_BYTES {
                    let take = (WAV_HEAD_BYTES - v.head.len()).min(c.len());
                    v.head.extend_from_slice(&c[..take]);
                }
            }
            if let Some(mut f) = sink {
                if tokio::io::AsyncWriteExt::flush(&mut f).await.is_ok() {
                    v.kept = keep.take();
                }
            }
        } else {
            while field.chunk().await.map_err(malformed)?.is_some() {}
        }
    }
    v.model = model.ok_or(Reject::MissingModel)?;
    if v.file_bytes == 0 {
        v.kept = None;
    }
    if !has_file {
        return Err(Reject::MissingFile);
    }
    Ok(v)
}

async fn small_field(field: &mut multer::Field<'_>, cap: usize) -> Result<Vec<u8>, Reject> {
    let mut raw = Vec::new();
    while let Some(c) = field
        .chunk()
        .await
        .map_err(|e| Reject::Malformed(e.to_string()))?
    {
        if raw.len() + c.len() > cap {
            return Err(Reject::Malformed("field too long".into()));
        }
        raw.extend_from_slice(&c);
    }
    Ok(raw)
}

// ---------------------------------------------------------------- duration

/// Seconds of audio in a WAV file whose first bytes are `head` and whose
/// total size is `file_len`: `data` chunk bytes / `fmt ` byte rate.
pub fn wav_seconds(head: &[u8], file_len: u64) -> Option<f64> {
    if head.len() < 12 || &head[0..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return None;
    }
    let u32_at = |i: usize| -> Option<u32> {
        head.get(i..i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let mut pos = 12usize;
    let mut byte_rate = None;
    while pos + 8 <= head.len() {
        let id = &head[pos..pos + 4];
        let size = u32_at(pos + 4)?;
        let body = pos + 8;
        if id == b"fmt " {
            byte_rate = u32_at(body + 8);
        } else if id == b"data" {
            let rate = byte_rate.filter(|r| *r > 0)?;
            let avail = file_len.saturating_sub(body as u64);
            let size = u64::from(size);
            // Streaming writers leave the size 0 or 0xFFFFFFFF.
            let data = if size == 0 || size == u64::from(u32::MAX) || size > avail {
                avail
            } else {
                size
            };
            return Some(data as f64 / f64::from(rate));
        }
        pos = body
            .checked_add(size as usize)?
            .checked_add((size & 1) as usize)?;
    }
    None
}

pub(crate) fn upstream_duration(body: &[u8], ctype: Option<&HeaderValue>) -> Option<f64> {
    let is_json = ctype
        .and_then(|v| v.to_str().ok())
        .is_some_and(|c| c.contains("json"));
    if !is_json {
        return None;
    }
    let v: Value = serde_json::from_slice(body).ok()?;
    v.get("duration")
        .and_then(Value::as_f64)
        .filter(|d| d.is_finite() && *d >= 0.0)
}

/// Seconds to charge: upstream `duration`, else the WAV header of the file
/// (`head`, total size), else size / [`FALLBACK_BYTES_PER_SECOND`].
pub(crate) fn charged_seconds(
    body: &[u8],
    ctype: Option<&HeaderValue>,
    file: Option<(&[u8], u64)>,
) -> i64 {
    let secs = upstream_duration(body, ctype)
        .or_else(|| file.and_then(|(h, n)| wav_seconds(h, n)))
        .unwrap_or_else(|| {
            file.map(|(_, n)| n).unwrap_or(0) as f64 / FALLBACK_BYTES_PER_SECOND as f64
        });
    (secs.ceil() as i64).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(pcm_len: usize, rate: u32) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&((36 + pcm_len) as u32).to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&rate.to_le_bytes());
        h.extend_from_slice(&(rate * 2).to_le_bytes());
        h.extend_from_slice(&2u16.to_le_bytes());
        h.extend_from_slice(&16u16.to_le_bytes());
        h.extend_from_slice(b"LIST");
        h.extend_from_slice(&3u32.to_le_bytes());
        h.extend_from_slice(b"abc\0");
        h.extend_from_slice(b"data");
        h.extend_from_slice(&(pcm_len as u32).to_le_bytes());
        h
    }

    #[test]
    fn wav_duration_from_header() {
        let h = wav(64_000, 16_000);
        let total = h.len() as u64 + 64_000;
        assert_eq!(wav_seconds(&h, total), Some(2.0));
        // Streaming header (size 0): use the bytes actually present.
        let mut s = h.clone();
        let n = s.len();
        s[n - 4..].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(wav_seconds(&s, total), Some(2.0));
        assert_eq!(wav_seconds(b"ID3\x04garbage-mp3", 100_000), None);
        assert_eq!(wav_seconds(&h[..20], total), None);
    }

    #[test]
    fn charge_prefers_upstream_then_wav_then_bytes() {
        let json_ct = HeaderValue::from_static("application/json");
        let h = wav(32_000, 16_000);
        let n = h.len() as u64 + 32_000;
        let v = (h.as_slice(), n);
        assert_eq!(
            charged_seconds(br#"{"text":"x","duration":7.2}"#, Some(&json_ct), Some(v)),
            8
        );
        assert_eq!(
            charged_seconds(br#"{"text":"x"}"#, Some(&json_ct), Some(v)),
            1
        );
        let mp3: (&[u8], u64) = (b"ID3", 160_000);
        assert_eq!(charged_seconds(b"hello", None, Some(mp3)), 10);
    }

    #[test]
    fn models_filter() {
        let v = json!({"object":"list","data":[{"id":"a"},{"id":"b"},{"nope":1}]});
        let f = filter_models(&v, &["b".to_string()]);
        assert_eq!(f, json!({"object":"list","data":[{"id":"b"}]}));
        assert_eq!(
            filter_models(&Value::Null, &["b".to_string()]),
            json!({"object":"list","data":[]})
        );
    }
}
