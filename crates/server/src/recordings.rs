//! Server-side audio history for accounts entitled to hosted STT, so any of
//! the account's devices can list, play and re-transcribe it later.
//!
//! | Method | Path | |
//! |---|---|---|
//! | POST | `/v1/recordings` | multipart upload of an on-device recording (`201`, or `200` for a known `client_id`) |
//! | GET | `/v1/recordings?limit=&cursor=` | newest first, `{"data":[…],"next_cursor":…}` |
//! | GET | `/v1/recordings/{id}` | one record |
//! | GET | `/v1/recordings/{id}/audio` | the audio (single `Range` supported) |
//! | POST | `/v1/recordings/{id}/transcribe` | re-run hosted STT on it, update and return the record |
//! | DELETE | `/v1/recordings/{id}` | `204`, file and row |
//!
//! Hosted transcription (`/v1/stt/audio/*`) also stores the upload when the
//! request carries `X-Whispera-Keep-Audio: 1` and the upstream answers 200;
//! the response then has `X-Whispera-Recording-Id`.
//!
//! Same auth as `/v1/stt`: account bearer plus
//! [`crate::entitlements::account_can_use_hosted_stt`]. Every query is scoped
//! to the caller's account, so another account's id is `404`. The routes
//! exist only when hosted STT is configured and a recordings directory is set.
//!
//! Audio lives at `{dir}/{account_id}/{recording_id}` (temporary uploads in
//! `{dir}/.tmp`); the `recordings` table indexes it. Recordings are swept
//! [`RecordingsSettings::retention_days`] after the server stored them (not
//! after their client-supplied `created_at`). Storing over
//! [`RecordingsSettings::max_bytes_per_account`] is `507 storage_full` on
//! `POST /v1/recordings`; a hosted transcription still succeeds but is not kept.
//! Transcript text and audio are never logged.
#![allow(clippy::result_large_err)]

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use whispera_proto::ErrorCode;
use whispera_store::{Account, Recording};

use crate::stt_proxy::{
    self, admit, charged_seconds, entitled, read_capped, unavailable, upstream_duration,
    wav_seconds, MAX_RESPONSE_BYTES, WAV_HEAD_BYTES,
};
use crate::{json_body, now, ApiError, AppState};

/// Request header asking hosted STT to keep the uploaded audio.
pub const KEEP_AUDIO_HEADER: &str = "x-whispera-keep-audio";
/// Response header carrying the id of the kept recording.
pub const RECORDING_ID_HEADER: &str = "x-whispera-recording-id";
/// Engine recorded for audio kept from hosted transcription.
pub const ENGINE_HOSTED: &str = "hosted";
/// Model used by `POST /v1/recordings/{id}/transcribe` when none is given
/// (falls back to the first allowed model if it is not allowed).
pub const DEFAULT_TRANSCRIBE_MODEL: &str = "deepdml/faster-whisper-large-v3-turbo-ct2";

pub const DEFAULT_DIR: &str = "/var/lib/whispera/recordings";
pub const DEFAULT_RETENTION_DAYS: i64 = 30;
pub const DEFAULT_MAX_BYTES_PER_ACCOUNT: u64 = 2 * 1024 * 1024 * 1024;

const DEFAULT_PAGE: i64 = 50;
const MAX_PAGE: i64 = 200;
const MAX_TEXT_BYTES: usize = 1024 * 1024;
const MAX_SMALL_FIELD: usize = 256;
const SWEEP_BATCH: i64 = 500;
pub const SWEEP_EVERY: Duration = Duration::from_secs(3600);

/// Effective recordings settings.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordingsSettings {
    /// Storage directory; `None` = feature off.
    pub dir: Option<PathBuf>,
    /// Days to keep a recording after it was stored; 0 = forever.
    pub retention_days: i64,
    pub max_bytes_per_account: u64,
}

impl Default for RecordingsSettings {
    /// Off (no directory). The binary's config defaults to [`DEFAULT_DIR`].
    fn default() -> Self {
        Self {
            dir: None,
            retention_days: DEFAULT_RETENTION_DAYS,
            max_bytes_per_account: DEFAULT_MAX_BYTES_PER_ACCOUNT,
        }
    }
}

pub struct Recordings {
    pub settings: RecordingsSettings,
}

impl Recordings {
    /// `stt_enabled` = hosted STT configured; recordings need it.
    pub fn new(mut settings: RecordingsSettings, stt_enabled: bool) -> Self {
        if !stt_enabled {
            settings.dir = None;
        }
        Self { settings }
    }

    pub fn enabled(&self) -> bool {
        self.settings.dir.is_some()
    }

    fn file_path(&self, account_id: &str, id: &str) -> Option<PathBuf> {
        Some(self.settings.dir.as_ref()?.join(account_id).join(id))
    }

    /// A fresh temporary upload path (nothing is created yet).
    pub(crate) fn temp_file(&self) -> Option<TempFile> {
        let dir = self.settings.dir.as_ref()?.join(".tmp");
        Some(TempFile {
            path: dir.join(whispera_proto::sign::new_prefixed_id("up")),
            keep: false,
        })
    }
}

/// Create the storage directory and empty its temp area (startup).
pub fn prepare_dir(dir: &Path) -> std::io::Result<()> {
    let tmp = dir.join(".tmp");
    std::fs::create_dir_all(&tmp)?;
    for e in std::fs::read_dir(&tmp)?.flatten() {
        let _ = std::fs::remove_file(e.path());
    }
    Ok(())
}

/// A temporary upload file, removed on drop unless persisted.
#[derive(Debug)]
pub(crate) struct TempFile {
    path: PathBuf,
    keep: bool,
}

impl TempFile {
    /// Create (truncate) the file; `None` if that fails.
    pub(crate) async fn create(&self) -> Option<tokio::fs::File> {
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await.ok()?;
        }
        match tokio::fs::File::create(&self.path).await {
            Ok(f) => Some(f),
            Err(e) => {
                tracing::warn!(error = %e, "cannot create recording temp file");
                None
            }
        }
    }

    async fn persist(mut self, dest: &Path) -> std::io::Result<()> {
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::rename(&self.path, dest).await?;
        self.keep = true;
        Ok(())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/recordings", post(upload).get(list))
        .route("/v1/recordings/{id}", get(get_one).delete(delete_one))
        .route("/v1/recordings/{id}/audio", get(audio))
        .route("/v1/recordings/{id}/transcribe", post(transcribe))
}

// ---------------------------------------------------------------- helpers

fn not_found() -> Response {
    ApiError::new(ErrorCode::NotFound, "recording not found").into_response()
}

fn storage_full(max: u64) -> Response {
    ApiError::new(
        ErrorCode::StorageFull,
        format!("recording storage for this account is full ({max} bytes)"),
    )
    .into_response()
}

fn rfc3339_ms(ms: i64) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|t| t.format(&Rfc3339).ok())
        .unwrap_or_default()
}

fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let t = OffsetDateTime::parse(s.trim(), &Rfc3339).ok()?;
    i64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok()
}

fn now_ms() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp_nanos() as i64 / 1_000_000
}

pub fn record_json(r: &Recording) -> Value {
    json!({
        "id": r.id,
        "client_id": r.client_id,
        "created_at": rfc3339_ms(r.created_at_ms),
        "duration_s": r.duration_s,
        "bytes": r.bytes,
        "content_type": r.content_type,
        "engine": r.engine,
        "model": r.model,
        "language": r.language,
        "text": r.text,
    })
}

fn encode_cursor(r: &Recording) -> String {
    URL_SAFE_NO_PAD.encode(format!("{}:{}", r.created_at_ms, r.id))
}

fn decode_cursor(c: &str) -> Option<(i64, String)> {
    let raw = String::from_utf8(URL_SAFE_NO_PAD.decode(c).ok()?).ok()?;
    let (ms, id) = raw.split_once(':')?;
    Some((ms.parse().ok()?, id.to_string()))
}

/// A safe `Content-Type` for stored audio: the declared `audio/*` or
/// `video/*` type, else one guessed from the file name, else sniffed.
pub fn audio_content_type(declared: Option<&str>, file_name: Option<&str>, head: &[u8]) -> String {
    if let Some(ct) = declared {
        let ct = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let safe = ct.len() <= 64
            && (ct.starts_with("audio/") || ct.starts_with("video/"))
            && ct
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/-+.".contains(c));
        if safe {
            return ct;
        }
    }
    let by_ext = file_name
        .and_then(|n| n.rsplit_once('.'))
        .map(|(_, e)| e.to_ascii_lowercase())
        .and_then(|e| {
            Some(match e.as_str() {
                "wav" => "audio/wav",
                "mp3" => "audio/mpeg",
                "m4a" | "mp4" => "audio/mp4",
                "aac" => "audio/aac",
                "caf" => "audio/x-caf",
                "ogg" | "oga" | "opus" => "audio/ogg",
                "webm" => "audio/webm",
                "flac" => "audio/flac",
                _ => return None,
            })
        });
    if let Some(ct) = by_ext {
        return ct.into();
    }
    let sniffed = if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        "audio/wav"
    } else if head.starts_with(b"ID3") || head.starts_with(&[0xFF, 0xFB]) {
        "audio/mpeg"
    } else if head.starts_with(b"fLaC") {
        "audio/flac"
    } else if head.starts_with(b"OggS") {
        "audio/ogg"
    } else if head.starts_with(b"caff") {
        "audio/x-caf"
    } else if head.len() >= 8 && &head[4..8] == b"ftyp" {
        "audio/mp4"
    } else {
        "application/octet-stream"
    };
    sniffed.into()
}

fn extension_for(ct: &str) -> &'static str {
    match ct {
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" | "video/mp4" => "m4a",
        "audio/aac" => "aac",
        "audio/x-caf" => "caf",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/webm" | "video/webm" => "webm",
        "audio/flac" | "audio/x-flac" => "flac",
        _ => "bin",
    }
}

fn is_json(ctype: Option<&HeaderValue>) -> bool {
    ctype
        .and_then(|v| v.to_str().ok())
        .is_some_and(|c| c.contains("json"))
}

/// The transcript in an upstream response: JSON `text`, or a `text/*` body.
pub(crate) fn transcript_text(body: &[u8], ctype: Option<&HeaderValue>) -> Option<String> {
    let t = if is_json(ctype) {
        serde_json::from_slice::<Value>(body)
            .ok()?
            .get("text")?
            .as_str()?
            .to_string()
    } else if ctype
        .and_then(|v| v.to_str().ok())
        .is_some_and(|c| c.starts_with("text/"))
    {
        String::from_utf8_lossy(body).into_owned()
    } else {
        return None;
    };
    Some(truncate(t, MAX_TEXT_BYTES))
}

pub(crate) fn response_language(body: &[u8], ctype: Option<&HeaderValue>) -> Option<String> {
    if !is_json(ctype) {
        return None;
    }
    let v: Value = serde_json::from_slice(body).ok()?;
    let l = v.get("language")?.as_str()?.trim();
    (!l.is_empty() && l.len() <= 32).then(|| l.to_string())
}

fn truncate(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut i = max;
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        s.truncate(i);
    }
    s
}

/// True when `used + bytes` fits the per-account budget.
async fn fits(state: &AppState, account_id: &str, bytes: u64) -> Result<bool, ApiError> {
    let used = state.store.recordings_bytes(account_id).await?;
    Ok(used.max(0) as u64 + bytes <= state.recordings.settings.max_bytes_per_account)
}

/// Move `file` into place and index it. On failure nothing is left behind.
async fn store_file(state: &AppState, file: TempFile, rec: &Recording) -> Result<bool, ApiError> {
    let dest = state
        .recordings
        .file_path(&rec.account_id, &rec.id)
        .ok_or_else(|| ApiError::code(ErrorCode::NotFound))?;
    file.persist(&dest).await.map_err(ApiError::internal)?;
    match state.store.insert_recording(rec).await {
        Ok(true) => Ok(true),
        Ok(false) => {
            let _ = tokio::fs::remove_file(&dest).await;
            Ok(false)
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&dest).await;
            Err(e.into())
        }
    }
}

// ---------------------------------------------------------------- keep (hosted STT)

/// An upload accepted by hosted STT that the client asked to keep.
pub(crate) struct KeptUpload<'a> {
    pub file: TempFile,
    pub bytes: u64,
    pub head: &'a [u8],
    pub declared_type: Option<&'a str>,
    pub file_name: Option<&'a str>,
    pub model: &'a str,
    pub language: Option<String>,
    pub text: Option<String>,
    pub duration_s: Option<f64>,
}

/// Store a kept upload; `None` (logged) when over budget or on error.
pub(crate) async fn keep_hosted(
    state: &AppState,
    acct: &Account,
    k: KeptUpload<'_>,
) -> Option<String> {
    match fits(state, &acct.id, k.bytes).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::info!(account = %acct.id, bytes = k.bytes, "recording not kept: storage full");
            return None;
        }
        Err(_) => return None,
    }
    let rec = Recording {
        id: whispera_proto::sign::new_prefixed_id("rec"),
        account_id: acct.id.clone(),
        client_id: None,
        created_at_ms: now_ms(),
        stored_at: now(),
        duration_s: k.duration_s,
        bytes: k.bytes as i64,
        content_type: audio_content_type(k.declared_type, k.file_name, k.head),
        engine: ENGINE_HOSTED.into(),
        model: Some(k.model.to_string()),
        language: k.language,
        text: k.text,
    };
    match store_file(state, k.file, &rec).await {
        Ok(true) => {
            tracing::info!(account = %acct.id, recording = %rec.id, bytes = rec.bytes, "recording kept");
            Some(rec.id)
        }
        _ => {
            tracing::warn!(account = %acct.id, "recording not kept: store failed");
            None
        }
    }
}

// ---------------------------------------------------------------- handlers

fn too_large(max: usize) -> Response {
    ApiError::new(
        ErrorCode::PayloadTooLarge,
        format!("audio upload exceeds {max} bytes"),
    )
    .into_response()
}

fn valid_token(s: &str, max: usize, extra: &str) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

async fn read_small(field: &mut multer::Field<'_>, cap: usize) -> Result<String, Response> {
    let mut raw = Vec::new();
    loop {
        match field.chunk().await {
            Ok(Some(c)) => {
                if raw.len() + c.len() > cap {
                    return Err(ApiError::bad(format!(
                        "multipart field {:?} too long",
                        field.name().unwrap_or("")
                    ))
                    .into_response());
                }
                raw.extend_from_slice(&c);
            }
            Ok(None) => break,
            Err(e) => return Err(multipart_error(e)),
        }
    }
    String::from_utf8(raw)
        .map_err(|_| ApiError::bad("multipart text fields must be UTF-8").into_response())
}

fn multipart_error(e: multer::Error) -> Response {
    match e {
        multer::Error::StreamSizeExceeded { .. } | multer::Error::FieldSizeExceeded { .. } => {
            ApiError::new(ErrorCode::PayloadTooLarge, "upload too large").into_response()
        }
        e => ApiError::bad(format!("invalid multipart body: {e}")).into_response(),
    }
}

struct UploadedFile {
    tmp: TempFile,
    bytes: u64,
    head: Vec<u8>,
    declared_type: Option<String>,
    name: Option<String>,
}

async fn upload(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    upload_inner(state, headers, body)
        .await
        .unwrap_or_else(|r| r)
}

async fn upload_inner(
    state: AppState,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    let acct = entitled(&state, &headers).await?;
    let max = state.stt.settings.max_upload_bytes;
    let whole = max + MAX_TEXT_BYTES + 64 * 1024;
    let ctype = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let boundary = multer::parse_boundary(ctype).map_err(|_| {
        ApiError::bad("expected a multipart/form-data body with a boundary").into_response()
    })?;
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > whole as u64) {
        return Err(too_large(max));
    }
    let limits = multer::Constraints::new().size_limit(
        multer::SizeLimit::new()
            .whole_stream(whole as u64)
            .per_field(MAX_TEXT_BYTES as u64)
            .for_field("file", max as u64),
    );
    let mut mp = multer::Multipart::with_constraints(body.into_data_stream(), boundary, limits);

    let mut file: Option<UploadedFile> = None;
    let (mut text, mut engine, mut language, mut created, mut client_id) =
        (None, None, None, None, None);
    loop {
        let mut field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return Err(multipart_error(e)),
        };
        match field.name().unwrap_or("") {
            "file" => {
                let tmp = state
                    .recordings
                    .temp_file()
                    .ok_or_else(|| ApiError::code(ErrorCode::NotFound).into_response())?;
                let mut f = tmp
                    .create()
                    .await
                    .ok_or_else(|| ApiError::code(ErrorCode::Internal).into_response())?;
                let declared_type = field.content_type().map(|m| m.essence_str().to_string());
                let name = field.file_name().map(str::to_owned);
                let (mut n, mut head) = (0u64, Vec::new());
                loop {
                    match field.chunk().await {
                        Ok(Some(c)) => {
                            n += c.len() as u64;
                            if head.len() < WAV_HEAD_BYTES {
                                let take = (WAV_HEAD_BYTES - head.len()).min(c.len());
                                head.extend_from_slice(&c[..take]);
                            }
                            tokio::io::AsyncWriteExt::write_all(&mut f, &c)
                                .await
                                .map_err(|e| ApiError::internal(e).into_response())?;
                        }
                        Ok(None) => break,
                        Err(e) => return Err(multipart_error(e)),
                    }
                }
                tokio::io::AsyncWriteExt::flush(&mut f)
                    .await
                    .map_err(|e| ApiError::internal(e).into_response())?;
                file = Some(UploadedFile {
                    tmp,
                    bytes: n,
                    head,
                    declared_type,
                    name,
                });
            }
            "text" => text = Some(read_small(&mut field, MAX_TEXT_BYTES).await?),
            "engine" => engine = Some(read_small(&mut field, MAX_SMALL_FIELD).await?),
            "language" => language = Some(read_small(&mut field, MAX_SMALL_FIELD).await?),
            "created_at" => created = Some(read_small(&mut field, MAX_SMALL_FIELD).await?),
            "client_id" => client_id = Some(read_small(&mut field, MAX_SMALL_FIELD).await?),
            _ => {
                read_small(&mut field, MAX_TEXT_BYTES).await?;
            }
        }
    }

    let Some(UploadedFile {
        tmp,
        bytes,
        head,
        declared_type,
        name,
    }) = file
    else {
        return Err(ApiError::bad("multipart field \"file\" is required").into_response());
    };
    if bytes == 0 {
        return Err(ApiError::bad("the audio file is empty").into_response());
    }
    let trim = |o: Option<String>| o.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let (engine, language, client_id) = (trim(engine), trim(language), trim(client_id));
    let engine = engine.unwrap_or_else(|| "unknown".into());
    if !valid_token(&engine, 64, "-_.") {
        return Err(ApiError::bad("invalid engine").into_response());
    }
    if language
        .as_deref()
        .is_some_and(|l| !valid_token(l, 16, "-_"))
    {
        return Err(ApiError::bad("invalid language").into_response());
    }
    if client_id
        .as_deref()
        .is_some_and(|c| !valid_token(c, 128, "-_."))
    {
        return Err(ApiError::bad("invalid client_id").into_response());
    }
    let created_at_ms = match trim(created) {
        Some(c) => parse_rfc3339_ms(&c).ok_or_else(|| {
            ApiError::bad("created_at must be an RFC 3339 timestamp").into_response()
        })?,
        None => now_ms(),
    };

    let existing = |state: AppState, acct: String, cid: String| async move {
        state
            .store
            .recording_by_client_id(&acct, &cid)
            .await
            .map_err(|e| ApiError::from(e).into_response())
    };
    if let Some(cid) = &client_id {
        if let Some(r) = existing(state.clone(), acct.id.clone(), cid.clone()).await? {
            return Ok((StatusCode::OK, Json(record_json(&r))).into_response());
        }
    }
    if !fits(&state, &acct.id, bytes)
        .await
        .map_err(IntoResponse::into_response)?
    {
        tracing::info!(account = %acct.id, bytes, "recording refused: storage full");
        return Err(storage_full(
            state.recordings.settings.max_bytes_per_account,
        ));
    }
    let rec = Recording {
        id: whispera_proto::sign::new_prefixed_id("rec"),
        account_id: acct.id.clone(),
        client_id: client_id.clone(),
        created_at_ms,
        stored_at: now(),
        duration_s: wav_seconds(&head, bytes),
        bytes: bytes as i64,
        content_type: audio_content_type(declared_type.as_deref(), name.as_deref(), &head),
        engine,
        model: None,
        language,
        text: text.map(|t| truncate(t, MAX_TEXT_BYTES)),
    };
    if !store_file(&state, tmp, &rec)
        .await
        .map_err(IntoResponse::into_response)?
    {
        // Lost a race with the same client_id.
        let cid = client_id.unwrap_or_default();
        if let Some(r) = existing(state.clone(), acct.id.clone(), cid).await? {
            return Ok((StatusCode::OK, Json(record_json(&r))).into_response());
        }
        return Err(ApiError::code(ErrorCode::Internal).into_response());
    }
    tracing::info!(account = %acct.id, recording = %rec.id, bytes, engine = %rec.engine, "recording uploaded");
    Ok((StatusCode::CREATED, Json(record_json(&rec))).into_response())
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<i64>,
    cursor: Option<String>,
}

async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListQuery>,
) -> Response {
    let acct = match entitled(&state, &headers).await {
        Ok(a) => a,
        Err(r) => return r,
    };
    let limit = q.limit.unwrap_or(DEFAULT_PAGE);
    if !(1..=MAX_PAGE).contains(&limit) {
        return ApiError::bad(format!("limit must be 1..={MAX_PAGE}")).into_response();
    }
    let cursor = match q.cursor.as_deref().filter(|c| !c.is_empty()) {
        Some(c) => match decode_cursor(c) {
            Some(c) => Some(c),
            None => return ApiError::bad("invalid cursor").into_response(),
        },
        None => None,
    };
    let mut rows = match state
        .store
        .list_recordings(
            &acct.id,
            cursor.as_ref().map(|(ms, id)| (*ms, id.as_str())),
            limit + 1,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => return ApiError::from(e).into_response(),
    };
    let next = if rows.len() as i64 > limit {
        rows.truncate(limit as usize);
        rows.last().map(encode_cursor)
    } else {
        None
    };
    Json(json!({
        "data": rows.iter().map(record_json).collect::<Vec<_>>(),
        "next_cursor": next,
    }))
    .into_response()
}

async fn find(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<(Account, Recording), Response> {
    let acct = entitled(state, headers).await?;
    match state.store.get_recording(&acct.id, id).await {
        Ok(Some(r)) => Ok((acct, r)),
        Ok(None) => Err(not_found()),
        Err(e) => Err(ApiError::from(e).into_response()),
    }
}

async fn get_one(
    State(state): State<AppState>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    match find(&state, &headers, &id).await {
        Ok((_, r)) => Json(record_json(&r)).into_response(),
        Err(r) => r,
    }
}

async fn delete_one(
    State(state): State<AppState>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let (acct, r) = match find(&state, &headers, &id).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    match state.store.delete_recording(&acct.id, &r.id).await {
        Ok(_) => {}
        Err(e) => return ApiError::from(e).into_response(),
    }
    if let Some(p) = state.recordings.file_path(&acct.id, &r.id) {
        if let Err(e) = tokio::fs::remove_file(&p).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(recording = %r.id, error = %e, "recording file not removed");
            }
        }
    }
    tracing::info!(account = %acct.id, recording = %r.id, "recording deleted");
    StatusCode::NO_CONTENT.into_response()
}

/// Parse a single `bytes=` range against `len`. `None` = no usable header
/// (serve everything); `Some(Err(()))` = unsatisfiable.
fn parse_range(h: Option<&HeaderValue>, len: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = h?.to_str().ok()?.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    let r = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 || len == 0 {
            return Some(Err(()));
        }
        (len.saturating_sub(n), len - 1)
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() {
            len.saturating_sub(1)
        } else {
            b.parse::<u64>().ok()?.min(len.saturating_sub(1))
        };
        if start >= len || end < start {
            return Some(Err(()));
        }
        (start, end)
    };
    Some(Ok(r))
}

async fn audio(
    State(state): State<AppState>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let (acct, r) = match find(&state, &headers, &id).await {
        Ok(x) => x,
        Err(r) => return r,
    };
    let Some(path) = state.recordings.file_path(&acct.id, &r.id) else {
        return not_found();
    };
    let mut f = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            tracing::error!(recording = %r.id, error = %e, "recording file missing");
            return not_found();
        }
    };
    let len = match f.metadata().await {
        Ok(m) => m.len(),
        Err(e) => return ApiError::internal(e).into_response(),
    };
    let ct = HeaderValue::from_str(&r.content_type)
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    let mut resp = Response::builder()
        .header(header::CONTENT_TYPE, ct)
        .header(header::ACCEPT_RANGES, "bytes")
        .header("x-content-type-options", "nosniff")
        .header(header::CACHE_CONTROL, "private, max-age=0");
    let (start, end, status) = match parse_range(headers.get(header::RANGE), len) {
        None => (0, len.saturating_sub(1), StatusCode::OK),
        Some(Ok((s, e))) => {
            resp = resp.header(header::CONTENT_RANGE, format!("bytes {s}-{e}/{len}"));
            (s, e, StatusCode::PARTIAL_CONTENT)
        }
        Some(Err(())) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .expect("response");
        }
    };
    let n = if len == 0 { 0 } else { end - start + 1 };
    if start > 0 {
        if let Err(e) = f.seek(SeekFrom::Start(start)).await {
            return ApiError::internal(e).into_response();
        }
    }
    let stream = tokio_util::io::ReaderStream::new(f.take(n));
    resp.status(status)
        .header(header::CONTENT_LENGTH, n)
        .body(Body::from_stream(stream))
        .expect("response")
}

#[derive(Deserialize)]
struct TranscribeRequest {
    model: Option<String>,
    language: Option<String>,
    response_format: Option<String>,
}

async fn transcribe(
    State(state): State<AppState>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    body: axum::body::Bytes,
) -> Response {
    transcribe_inner(state, headers, id, body)
        .await
        .unwrap_or_else(|r| r)
}

async fn transcribe_inner(
    state: AppState,
    headers: HeaderMap,
    id: String,
    body: axum::body::Bytes,
) -> Result<Response, Response> {
    let started = std::time::Instant::now();
    let (acct, rec) = find(&state, &headers, &id).await?;
    let req: TranscribeRequest = if body.iter().all(u8::is_ascii_whitespace) {
        TranscribeRequest {
            model: None,
            language: None,
            response_format: None,
        }
    } else {
        json_body(&body).map_err(IntoResponse::into_response)?
    };
    let stt = state.stt.clone();
    let models = &stt.settings.models;
    let model = match req.model.map(|m| m.trim().to_string()) {
        Some(m) if models.contains(&m) => m,
        Some(m) => {
            let m: String = m.chars().take(100).collect();
            return Err(ApiError::bad(format!(
                "model {m:?} is not available; see GET /v1/stt/models"
            ))
            .into_response());
        }
        None if models.iter().any(|m| m == DEFAULT_TRANSCRIBE_MODEL) => {
            DEFAULT_TRANSCRIBE_MODEL.to_string()
        }
        None => models
            .first()
            .cloned()
            .ok_or_else(|| ApiError::code(ErrorCode::Internal).into_response())?,
    };
    let format = req.response_format.unwrap_or_else(|| "json".into());
    if format != "json" && format != "verbose_json" {
        return Err(
            ApiError::bad("response_format must be \"json\" or \"verbose_json\"").into_response(),
        );
    }
    let language = req
        .language
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty());
    if language
        .as_deref()
        .is_some_and(|l| !valid_token(l, 16, "-_"))
    {
        return Err(ApiError::bad("invalid language").into_response());
    }
    let base = stt.settings.upstream_url.clone().ok_or_else(not_found)?;
    let path = state
        .recordings
        .file_path(&acct.id, &rec.id)
        .ok_or_else(not_found)?;

    let (_slot, day) = admit(&state, &acct).await?;
    let mut f = tokio::fs::File::open(&path).await.map_err(|e| {
        tracing::error!(recording = %rec.id, error = %e, "recording file missing");
        not_found()
    })?;
    let len = f
        .metadata()
        .await
        .map_err(|e| ApiError::internal(e).into_response())?
        .len();
    let mut head = vec![0u8; WAV_HEAD_BYTES.min(len as usize)];
    f.read_exact(&mut head)
        .await
        .map_err(|e| ApiError::internal(e).into_response())?;
    f.seek(SeekFrom::Start(0))
        .await
        .map_err(|e| ApiError::internal(e).into_response())?;
    let part = reqwest::multipart::Part::stream_with_length(
        reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(f)),
        len,
    )
    .file_name(format!("audio.{}", extension_for(&rec.content_type)))
    .mime_str(&rec.content_type)
    .map_err(|e| ApiError::internal(e).into_response())?;
    let mut form = reqwest::multipart::Form::new()
        .part("file", part)
        .text("model", model.clone())
        .text("response_format", format.clone());
    if let Some(l) = &language {
        form = form.text("language", l.clone());
    }
    let log_done = |status: u16, audio_s: Option<i64>| {
        tracing::info!(
            account = %acct.id,
            recording = %rec.id,
            route = "recordings/transcribe",
            model = %model,
            bytes = len,
            audio_s,
            status,
            latency_ms = started.elapsed().as_millis() as u64,
            "stt request"
        );
    };
    let resp = match stt
        .client
        .post(format!("{base}/audio/transcriptions"))
        .multipart(form)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let r = unavailable(&e).into_response();
            log_done(r.status().as_u16(), None);
            return Err(r);
        }
    };
    let status = resp.status();
    let ctype = resp.headers().get(header::CONTENT_TYPE).cloned();
    let bytes = read_capped(resp, MAX_RESPONSE_BYTES)
        .await
        .map_err(IntoResponse::into_response)?;
    if !status.is_success() {
        log_done(status.as_u16(), None);
        if matches!(status.as_u16(), 401 | 403 | 407) {
            return Err(ApiError::new(
                ErrorCode::UpstreamError,
                "speech-to-text server refused the request",
            )
            .into_response());
        }
        let mut out = Response::new(Body::from(bytes));
        *out.status_mut() =
            StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        if let Some(ct) = ctype {
            out.headers_mut().insert(header::CONTENT_TYPE, ct);
        }
        return Err(out);
    }
    let secs = charged_seconds(&bytes, ctype.as_ref(), Some((&head, len)));
    if let Err(e) = state.store.add_stt_seconds(&acct.id, day, secs).await {
        tracing::error!(account = %acct.id, error = %e, "stt usage not recorded");
    }
    log_done(status.as_u16(), Some(secs));
    let text = transcript_text(&bytes, ctype.as_ref());
    let language = language
        .or_else(|| response_language(&bytes, ctype.as_ref()))
        .or(rec.language.clone());
    let duration = upstream_duration(&bytes, ctype.as_ref());
    state
        .store
        .update_recording_transcript(
            &acct.id,
            &rec.id,
            text.as_deref(),
            Some(&model),
            language.as_deref(),
            duration,
        )
        .await
        .map_err(|e| ApiError::from(e).into_response())?;
    let updated = state
        .store
        .get_recording(&acct.id, &rec.id)
        .await
        .map_err(|e| ApiError::from(e).into_response())?
        .ok_or_else(not_found)?;
    Ok(Json(record_json(&updated)).into_response())
}

// ---------------------------------------------------------------- retention

/// Delete recordings stored more than `retention_days` before `now`
/// (files, then rows). Returns how many were removed.
pub async fn sweep(state: &AppState, now: i64) -> usize {
    let days = state.recordings.settings.retention_days;
    if !state.recordings.enabled() || days <= 0 {
        return 0;
    }
    let cutoff = now - days * stt_proxy::DAY_S;
    let mut n = 0;
    loop {
        let batch = match state.store.expired_recordings(cutoff, SWEEP_BATCH).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e, "recording sweep failed");
                break;
            }
        };
        if batch.is_empty() {
            break;
        }
        let mut progressed = false;
        for (acc, id) in batch {
            if let Some(p) = state.recordings.file_path(&acc, &id) {
                let _ = tokio::fs::remove_file(&p).await;
            }
            if let Ok(true) = state.store.delete_recording(&acc, &id).await {
                n += 1;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    if n > 0 {
        tracing::info!(removed = n, "expired recordings swept");
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        let h = |s: &'static str| HeaderValue::from_static(s);
        assert_eq!(parse_range(None, 10), None);
        assert_eq!(parse_range(Some(&h("bytes=0-3")), 10), Some(Ok((0, 3))));
        assert_eq!(parse_range(Some(&h("bytes=4-")), 10), Some(Ok((4, 9))));
        assert_eq!(parse_range(Some(&h("bytes=-3")), 10), Some(Ok((7, 9))));
        assert_eq!(parse_range(Some(&h("bytes=5-99")), 10), Some(Ok((5, 9))));
        assert_eq!(parse_range(Some(&h("bytes=10-")), 10), Some(Err(())));
        assert_eq!(parse_range(Some(&h("bytes=0-1,4-5")), 10), None);
        assert_eq!(parse_range(Some(&h("items=0-1")), 10), None);
    }

    #[test]
    fn content_types_and_times() {
        assert_eq!(
            audio_content_type(Some("audio/x-m4a"), None, b""),
            "audio/x-m4a"
        );
        assert_eq!(
            audio_content_type(Some("text/html"), Some("a.wav"), b""),
            "audio/wav"
        );
        assert_eq!(
            audio_content_type(None, None, b"RIFF\0\0\0\0WAVEfmt "),
            "audio/wav"
        );
        assert_eq!(
            audio_content_type(None, None, b"<html>"),
            "application/octet-stream"
        );
        let ms = parse_rfc3339_ms("2026-12-01T10:00:00.250+01:00").unwrap();
        assert_eq!(rfc3339_ms(ms), "2026-12-01T09:00:00.25Z");
        assert!(parse_rfc3339_ms("yesterday").is_none());
        let r = Recording {
            id: "rec_x".into(),
            account_id: "a".into(),
            client_id: None,
            created_at_ms: 5,
            stored_at: 0,
            duration_s: None,
            bytes: 1,
            content_type: "audio/wav".into(),
            engine: "e".into(),
            model: None,
            language: None,
            text: None,
        };
        assert_eq!(decode_cursor(&encode_cursor(&r)), Some((5, "rec_x".into())));
        assert_eq!(decode_cursor("!!"), None);
    }
}
