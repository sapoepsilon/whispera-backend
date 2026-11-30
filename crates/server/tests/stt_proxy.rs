//! Hosted STT passthrough (`/v1/stt/*`) against a mock OpenAI-compatible
//! upstream on loopback, with OIDC tokens from `whispera-dev-idp`.
//!
//! `alice` is on the hosted-STT allowlist, `bob` is a valid account that is not.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tower::ServiceExt;
use whispera_dev_idp::{spawn, DevIdp, IdpConfig, IdpKey};
use whispera_server::stt_proxy::SttSettings;
use whispera_server::{router, AppState, HostOwners, Settings};
use whispera_store::Store;

const MODEL: &str = "Systran/faster-distil-whisper-large-v3";
const BOUNDARY: &str = "XwhisperaBOUNDARYx";

#[derive(Default)]
struct Upstream {
    /// Requests whose body arrived complete.
    completed: AtomicUsize,
    last_len: AtomicUsize,
    /// When set, transcription requests wait for a permit (concurrency tests).
    gate: Mutex<Option<Arc<Semaphore>>>,
    entered: AtomicUsize,
}

async fn up_transcribe(State(u): State<Arc<Upstream>>, body: Bytes) -> Json<Value> {
    u.entered.fetch_add(1, Ordering::SeqCst);
    let gate = u.gate.lock().unwrap().clone();
    if let Some(g) = gate {
        let _p = g.acquire().await.unwrap();
    }
    u.completed.fetch_add(1, Ordering::SeqCst);
    u.last_len.store(body.len(), Ordering::SeqCst);
    let text = String::from_utf8_lossy(&body);
    if text.contains("verbose_json") {
        Json(json!({"text": "hello world", "duration": 2.0, "language": "en"}))
    } else {
        Json(json!({"text": "hello world"}))
    }
}

async fn up_models() -> Json<Value> {
    Json(json!({"object": "list", "data": [
        {"id": MODEL, "object": "model"},
        {"id": "deepdml/faster-whisper-large-v3-turbo-ct2", "object": "model"},
        {"id": "Systran/faster-whisper-tiny", "object": "model"},
    ]}))
}

async fn spawn_upstream() -> (Arc<Upstream>, String) {
    let u = Arc::new(Upstream::default());
    let app = Router::new()
        .route("/v1/audio/transcriptions", post(up_transcribe))
        .route("/v1/audio/translations", post(up_transcribe))
        .route("/v1/models", get(up_models))
        .layer(DefaultBodyLimit::disable())
        .with_state(u.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (u, format!("http://{addr}/v1"))
}

/// A loopback URL nothing listens on.
async fn dead_url() -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    format!("http://{addr}/v1")
}

struct App {
    _dir: tempfile::TempDir,
    _idp_task: tokio::task::JoinHandle<()>,
    idp: Arc<DevIdp>,
    store: Store,
    router: Router,
}

impl App {
    fn token(&self, user: &str) -> String {
        self.idp.mint_access_token(user, "openid")
    }
}

async fn app(upstream: Option<String>, tweak: impl FnOnce(&mut SttSettings)) -> App {
    let (idp, task) = spawn(
        "127.0.0.1:0".parse().unwrap(),
        IdpConfig::new(""),
        IdpKey::generate(),
    )
    .await
    .unwrap();
    let issuer = idp.config().issuer.clone();
    let cfg = whispera_server::Config::load(|k| match k {
        "WHISPERA_OIDC_ISSUER" => Some(issuer.clone()),
        "WHISPERA_OIDC_AUDIENCES" => Some("whispera".into()),
        _ => None,
    })
    .unwrap();
    let auth = whispera_auth::build_from_config(cfg.auth.as_ref().unwrap())
        .await
        .unwrap();
    let mut stt = SttSettings {
        upstream_url: upstream,
        accounts: HostOwners::from_spec(&format!("{issuer}|alice")).unwrap(),
        ..SttSettings::default()
    };
    tweak(&mut stt);
    let dir = tempfile::tempdir().unwrap();
    let store = Store::connect(&format!("sqlite://{}", dir.path().join("s.db").display()))
        .await
        .unwrap();
    let settings = Settings {
        stt,
        ..Settings::default()
    };
    let state = AppState::new(store.clone(), auth, None, settings);
    App {
        _dir: dir,
        _idp_task: task,
        idp,
        store,
        router: router(state),
    }
}

fn wav(seconds: f64) -> Vec<u8> {
    let rate = 16_000u32;
    let pcm_len = (seconds * f64::from(rate) * 2.0) as u32;
    let mut h = Vec::new();
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(36 + pcm_len).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&rate.to_le_bytes());
    h.extend_from_slice(&(rate * 2).to_le_bytes());
    h.extend_from_slice(&2u16.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&pcm_len.to_le_bytes());
    h.resize(h.len() + pcm_len as usize, 0x11);
    h
}

enum Part<'a> {
    Text(&'a str, &'a str),
    File(&'a [u8]),
}

fn multipart(parts: &[Part]) -> Vec<u8> {
    let mut b = Vec::new();
    for p in parts {
        b.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
        match p {
            Part::Text(name, value) => {
                b.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                        .as_bytes(),
                );
            }
            Part::File(data) => {
                b.extend_from_slice(
                    b"Content-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
                      Content-Type: audio/wav\r\n\r\n",
                );
                b.extend_from_slice(data);
                b.extend_from_slice(b"\r\n");
            }
        }
    }
    b.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    b
}

fn upload(path: &str, token: Option<&str>, body: Vec<u8>, with_length: bool) -> Request<Body> {
    let mut r = Request::post(path).header(
        "content-type",
        format!("multipart/form-data; boundary={BOUNDARY}"),
    );
    if let Some(t) = token {
        r = r.header("authorization", format!("Bearer {t}"));
    }
    if with_length {
        r = r.header("content-length", body.len().to_string());
    }
    r.body(Body::from(body)).unwrap()
}

/// The body as a stream of small chunks without a Content-Length.
fn upload_chunked(path: &str, token: &str, body: Vec<u8>) -> Request<Body> {
    let chunks: Vec<Result<Bytes, std::io::Error>> = body
        .chunks(16 * 1024)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    Request::post(path)
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from_stream(futures_util::stream::iter(chunks)))
        .unwrap()
}

struct Resp {
    status: StatusCode,
    retry_after: Option<u64>,
    body: Value,
}

async fn call(app: &App, req: Request<Body>) -> Resp {
    call_router(app.router.clone(), req).await
}

async fn call_router(r: Router, req: Request<Body>) -> Resp {
    let resp = r.oneshot(req).await.unwrap();
    let status = resp.status();
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    Resp {
        status,
        retry_after,
        body,
    }
}

const TX: &str = "/v1/stt/audio/transcriptions";

fn ok_body(seconds: f64) -> Vec<u8> {
    multipart(&[Part::Text("model", MODEL), Part::File(&wav(seconds))])
}

fn day() -> i64 {
    whispera_server::now() / 86_400
}

#[tokio::test]
async fn requires_an_entitled_account() {
    let (up, url) = spawn_upstream().await;
    let app = app(Some(url), |_| {}).await;
    let bob = app.token("bob");
    for (token, status, code) in [
        (None, 401, "auth_account_missing"),
        (Some("garbage.not.a-jwt"), 401, "auth_account_invalid"),
        (Some(bob.as_str()), 403, "forbidden"),
    ] {
        let r = call(&app, upload(TX, token, ok_body(1.0), true)).await;
        assert_eq!(r.status.as_u16(), status, "{token:?}: {}", r.body);
        assert_eq!(r.body["error"]["code"], code);
        let mut req = Request::get("/v1/stt/models");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let r = call(&app, req.body(Body::empty()).unwrap()).await;
        assert_eq!(r.status.as_u16(), status);
    }
    // A token from a different issuer (forged) is refused too.
    let (other, _t) = spawn(
        "127.0.0.1:0".parse().unwrap(),
        IdpConfig::new(""),
        IdpKey::generate(),
    )
    .await
    .unwrap();
    let forged = other.mint_access_token("alice", "openid");
    let r = call(&app, upload(TX, Some(&forged), ok_body(1.0), true)).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(up.completed.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn success_is_passed_through_and_counted() {
    let (up, url) = spawn_upstream().await;
    let app = app(Some(url), |_| {}).await;
    let alice = app.token("alice");
    // 3 s of 16 kHz PCM16 is ~96 KB; 10 s (~320 KB) is over the global 256 KB JSON limit.
    let body = ok_body(10.0);
    let len = body.len();
    let r = call(&app, upload(TX, Some(&alice), body, true)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body, json!({"text": "hello world"}));
    assert_eq!(up.completed.load(Ordering::SeqCst), 1);
    assert_eq!(up.last_len.load(Ordering::SeqCst), len);
    let acc = app
        .store
        .upsert_account(&app.idp.config().issuer, "alice", 0)
        .await
        .unwrap();
    assert_eq!(
        app.store.stt_seconds_used(&acc.id, day()).await.unwrap(),
        10
    );

    // Chunked (no Content-Length), translations route, upstream-reported duration.
    let body = multipart(&[
        Part::File(&wav(1.0)),
        Part::Text("response_format", "verbose_json"),
        Part::Text("model", MODEL),
    ]);
    let r = call(
        &app,
        upload_chunked("/v1/stt/audio/translations", &alice, body),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["duration"], 2.0);
    assert_eq!(
        app.store.stt_seconds_used(&acc.id, day()).await.unwrap(),
        12
    );
}

#[tokio::test]
async fn models_are_filtered_and_others_rejected() {
    let (up, url) = spawn_upstream().await;
    let app = app(Some(url), |_| {}).await;
    let alice = app.token("alice");
    let r = call(
        &app,
        Request::get("/v1/stt/models")
            .header("authorization", format!("Bearer {alice}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let ids: Vec<&str> = r.body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec![MODEL, "deepdml/faster-whisper-large-v3-turbo-ct2"]
    );

    let w = wav(1.0);
    for (body, needle) in [
        (
            multipart(&[
                Part::Text("model", "Systran/faster-whisper-tiny"),
                Part::File(&w),
            ]),
            "not available",
        ),
        // The model field after the audio is still checked before the upstream sees it all.
        (
            multipart(&[
                Part::File(&w),
                Part::Text("model", "Systran/faster-whisper-tiny"),
            ]),
            "not available",
        ),
        (multipart(&[Part::File(&w)]), "\"model\" is required"),
        (
            multipart(&[Part::Text("model", MODEL)]),
            "\"file\" is required",
        ),
        (b"not multipart at all".to_vec(), "invalid multipart"),
    ] {
        for chunked in [false, true] {
            let req = if chunked {
                upload_chunked(TX, &alice, body.clone())
            } else {
                upload(TX, Some(&alice), body.clone(), true)
            };
            let r = call(&app, req).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
            let msg = r.body["error"]["message"].as_str().unwrap();
            assert!(msg.contains(needle), "{msg}");
        }
    }
    let r = call(
        &app,
        Request::post(TX)
            .header("authorization", format!("Bearer {alice}"))
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(up.completed.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn oversize_upload_is_413() {
    let (up, url) = spawn_upstream().await;
    let app = app(Some(url), |s| s.max_upload_bytes = 100_000).await;
    let alice = app.token("alice");
    let big = ok_body(4.0); // ~128 KB
    let r = call(&app, upload(TX, Some(&alice), big.clone(), true)).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.body["error"]["code"], "payload_too_large");
    // Without a Content-Length the stream is cut off at the limit.
    let r = call(&app, upload_chunked(TX, &alice, big)).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(up.completed.load(Ordering::SeqCst), 0);
    let r = call(&app, upload(TX, Some(&alice), ok_body(1.0), true)).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn daily_quota_is_429_with_retry_after() {
    let (_up, url) = spawn_upstream().await;
    let app = app(Some(url), |s| s.daily_seconds = 2).await;
    let alice = app.token("alice");
    let r = call(&app, upload(TX, Some(&alice), ok_body(2.0), true)).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = call(&app, upload(TX, Some(&alice), ok_body(1.0), true)).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.body["error"]["code"], "quota_exceeded");
    let ra = r.retry_after.unwrap();
    assert!((1..=86_400).contains(&ra), "{ra}");
}

#[tokio::test]
async fn concurrency_limits_are_429_with_retry_after() {
    let (up, url) = spawn_upstream().await;
    let gate = Arc::new(Semaphore::new(0));
    *up.gate.lock().unwrap() = Some(gate.clone());
    let app = app(Some(url), |s| {
        s.max_per_account = 2;
        s.max_concurrency = 4;
    })
    .await;
    let alice = app.token("alice");
    let mut inflight = Vec::new();
    for _ in 0..2 {
        let r = app.router.clone();
        let req = upload(TX, Some(&alice), ok_body(1.0), true);
        inflight.push(tokio::spawn(call_router(r, req)));
    }
    while up.entered.load(Ordering::SeqCst) < 2 {
        tokio::task::yield_now().await;
    }
    let r = call(&app, upload(TX, Some(&alice), ok_body(1.0), true)).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.body["error"]["code"], "rate_limited");
    assert!(r.retry_after.unwrap() >= 1);
    gate.add_permits(10);
    for h in inflight {
        assert_eq!(h.await.unwrap().status, StatusCode::OK);
    }
    // Slots are released afterwards.
    let r = call(&app, upload(TX, Some(&alice), ok_body(1.0), true)).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn global_concurrency_cap() {
    let (up, url) = spawn_upstream().await;
    let gate = Arc::new(Semaphore::new(0));
    *up.gate.lock().unwrap() = Some(gate.clone());
    let app = app(Some(url), |s| s.max_concurrency = 1).await;
    let alice = app.token("alice");
    let first = tokio::spawn(call_router(
        app.router.clone(),
        upload(TX, Some(&alice), ok_body(1.0), true),
    ));
    while up.entered.load(Ordering::SeqCst) < 1 {
        tokio::task::yield_now().await;
    }
    let r = call(&app, upload(TX, Some(&alice), ok_body(1.0), true)).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(r.retry_after.is_some());
    gate.add_permits(10);
    assert_eq!(first.await.unwrap().status, StatusCode::OK);
}

#[tokio::test]
async fn upstream_down_is_503() {
    let app = app(Some(dead_url().await), |_| {}).await;
    let alice = app.token("alice");
    let r = call(&app, upload(TX, Some(&alice), ok_body(1.0), true)).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_eq!(r.body["error"]["code"], "stt_unavailable");
    let r = call(
        &app,
        Request::get("/v1/stt/models")
            .header("authorization", format!("Bearer {alice}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    // Nothing is charged for a failed request.
    let acc = app
        .store
        .upsert_account(&app.idp.config().issuer, "alice", 0)
        .await
        .unwrap();
    assert_eq!(app.store.stt_seconds_used(&acc.id, day()).await.unwrap(), 0);
}

#[tokio::test]
async fn health_reports_stt_and_routes_need_an_upstream() {
    let app_on = app(Some(dead_url().await), |_| {}).await;
    let r = call(
        &app_on,
        Request::get("/v1/health").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["stt"], true);

    let app_off = app(None, |_| {}).await;
    let r = call(
        &app_off,
        Request::get("/v1/health").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.get("stt").is_none());
    let alice = app_off.token("alice");
    let r = call(&app_off, upload(TX, Some(&alice), ok_body(1.0), true)).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}
