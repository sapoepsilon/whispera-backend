//! Server-side recordings (`/v1/recordings*` and the hosted-STT keep-audio
//! header) against a mock OpenAI-compatible upstream, with OIDC tokens from
//! `whispera-dev-idp`. `alice` and `bob` are entitled to hosted STT, `carol`
//! is a valid account that is not.

use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use whispera_dev_idp::{spawn, DevIdp, IdpConfig, IdpKey};
use whispera_server::recordings::{self, RecordingsSettings};
use whispera_server::stt_proxy::SttSettings;
use whispera_server::{router, AppState, HostOwners, Settings};

const MODEL: &str = "Systran/faster-distil-whisper-large-v3";
const TURBO: &str = "deepdml/faster-whisper-large-v3-turbo-ct2";
const BOUNDARY: &str = "XrecBOUNDARYx";

#[derive(Default)]
struct Upstream {
    bodies: Mutex<Vec<Vec<u8>>>,
}

async fn up_transcribe(State(u): State<Arc<Upstream>>, body: Bytes) -> Json<Value> {
    let verbose = String::from_utf8_lossy(&body).contains("verbose_json");
    u.bodies.lock().unwrap().push(body.to_vec());
    if verbose {
        Json(json!({"text": "hello world", "duration": 1.0, "language": "en"}))
    } else {
        Json(json!({"text": "hello world"}))
    }
}

async fn spawn_upstream() -> (Arc<Upstream>, String) {
    let u = Arc::new(Upstream::default());
    let app = Router::new()
        .route("/v1/audio/transcriptions", post(up_transcribe))
        .route("/v1/audio/translations", post(up_transcribe))
        .layer(DefaultBodyLimit::disable())
        .with_state(u.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (u, format!("http://{addr}/v1"))
}

struct App {
    dir: tempfile::TempDir,
    _idp_task: tokio::task::JoinHandle<()>,
    idp: Arc<DevIdp>,
    state: AppState,
    router: Router,
    up: Arc<Upstream>,
}

impl App {
    fn token(&self, user: &str) -> String {
        self.idp.mint_access_token(user, "openid")
    }
    fn rec_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("rec")
    }
    async fn account_id(&self, user: &str) -> String {
        self.state
            .store
            .upsert_account(&self.idp.config().issuer, user, 0)
            .await
            .unwrap()
            .id
    }
}

async fn app_with(recordings_on: bool, tweak: impl FnOnce(&mut Settings)) -> App {
    let (up, url) = spawn_upstream().await;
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
    let dir = tempfile::tempdir().unwrap();
    let mut settings = Settings {
        stt: SttSettings {
            upstream_url: Some(url),
            accounts: HostOwners::from_spec(&format!("{issuer}|alice,{issuer}|bob")).unwrap(),
            ..SttSettings::default()
        },
        recordings: RecordingsSettings {
            dir: recordings_on.then(|| dir.path().join("rec")),
            ..RecordingsSettings::default()
        },
        ..Settings::default()
    };
    tweak(&mut settings);
    let store =
        whispera_store::Store::connect(&format!("sqlite://{}", dir.path().join("s.db").display()))
            .await
            .unwrap();
    let state = AppState::new(store, auth, None, settings);
    App {
        dir,
        _idp_task: task,
        idp,
        router: router(state.clone()),
        state,
        up,
    }
}

async fn app() -> App {
    app_with(true, |_| {}).await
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
    for i in 0..pcm_len {
        h.push((i % 251) as u8);
    }
    h
}

fn multipart(text: &[(&str, &str)], file: Option<&[u8]>) -> Vec<u8> {
    let mut b = Vec::new();
    for (name, value) in text {
        b.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    if let Some(data) = file {
        b.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
                 filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
            )
            .as_bytes(),
        );
        b.extend_from_slice(data);
        b.extend_from_slice(b"\r\n");
    }
    b.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    b
}

fn post_multipart(path: &str, token: Option<&str>, body: Vec<u8>, keep: bool) -> Request<Body> {
    let mut r = Request::post(path)
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("content-length", body.len().to_string());
    if let Some(t) = token {
        r = r.header("authorization", format!("Bearer {t}"));
    }
    if keep {
        r = r.header("x-whispera-keep-audio", "1");
    }
    r.body(Body::from(body)).unwrap()
}

fn req(method: &str, path: &str, token: Option<&str>, body: Option<Value>) -> Request<Body> {
    let mut r = Request::builder().method(method).uri(path);
    if let Some(t) = token {
        r = r.header("authorization", format!("Bearer {t}"));
    }
    match body {
        Some(v) => r
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => r.body(Body::empty()).unwrap(),
    }
}

struct Resp {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    raw: Bytes,
    body: Value,
}

async fn call(app: &App, r: Request<Body>) -> Resp {
    let resp = app.router.clone().oneshot(r).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let raw = resp.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    Resp {
        status,
        headers,
        raw,
        body,
    }
}

async fn upload(app: &App, token: &str, fields: &[(&str, &str)], audio: &[u8]) -> Resp {
    call(
        app,
        post_multipart(
            "/v1/recordings",
            Some(token),
            multipart(fields, Some(audio)),
            false,
        ),
    )
    .await
}

fn tmp_files(app: &App) -> usize {
    std::fs::read_dir(app.rec_dir().join(".tmp"))
        .map(|d| d.count())
        .unwrap_or(0)
}

#[tokio::test]
async fn auth_and_entitlement() {
    let app = app().await;
    let carol = app.token("carol");
    for token in [None, Some("garbage.not.jwt"), Some(carol.as_str())] {
        let want = if token == Some(carol.as_str()) {
            403
        } else {
            401
        };
        let r = call(&app, req("GET", "/v1/recordings", token, None)).await;
        assert_eq!(r.status.as_u16(), want, "{token:?}");
        let r = call(
            &app,
            post_multipart(
                "/v1/recordings",
                token,
                multipart(&[], Some(&wav(0.5))),
                false,
            ),
        )
        .await;
        assert_eq!(r.status.as_u16(), want);
        let r = call(&app, req("GET", "/v1/recordings/rec_x/audio", token, None)).await;
        assert_eq!(r.status.as_u16(), want);
    }
}

#[tokio::test]
async fn keep_audio_on_hosted_transcription() {
    let app = app().await;
    let alice = app.token("alice");
    let audio = wav(1.0);
    let body = multipart(&[("model", MODEL), ("language", "en")], Some(&audio));

    // Without the header nothing is stored.
    let r = call(
        &app,
        post_multipart(
            "/v1/stt/audio/transcriptions",
            Some(&alice),
            body.clone(),
            false,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.headers.get("x-whispera-recording-id").is_none());
    let r = call(&app, req("GET", "/v1/recordings", Some(&alice), None)).await;
    assert_eq!(r.body, json!({"data": [], "next_cursor": null}));

    let r = call(
        &app,
        post_multipart("/v1/stt/audio/transcriptions", Some(&alice), body, true),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, json!({"text": "hello world"}));
    let id = r.headers["x-whispera-recording-id"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(id.starts_with("rec_"));

    let r = call(
        &app,
        req("GET", &format!("/v1/recordings/{id}"), Some(&alice), None),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let rec = r.body;
    assert_eq!(rec["id"], id.as_str());
    assert_eq!(rec["engine"], "hosted");
    assert_eq!(rec["model"], MODEL);
    assert_eq!(rec["language"], "en");
    assert_eq!(rec["text"], "hello world");
    assert_eq!(rec["bytes"], audio.len());
    assert_eq!(rec["content_type"], "audio/wav");
    assert_eq!(rec["duration_s"], 1.0);
    assert_eq!(rec["client_id"], Value::Null);
    assert!(rec["created_at"].as_str().unwrap().ends_with('Z'));

    let r = call(
        &app,
        req(
            "GET",
            &format!("/v1/recordings/{id}/audio"),
            Some(&alice),
            None,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["content-type"], "audio/wav");
    assert_eq!(r.raw.as_ref(), audio.as_slice());
    assert_eq!(tmp_files(&app), 0);

    // Translations keep too.
    let r = call(
        &app,
        post_multipart(
            "/v1/stt/audio/translations",
            Some(&alice),
            multipart(&[("model", MODEL)], Some(&audio)),
            true,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.headers.get("x-whispera-recording-id").is_some());

    // A refused upload keeps nothing.
    let r = call(
        &app,
        post_multipart(
            "/v1/stt/audio/transcriptions",
            Some(&alice),
            multipart(&[("model", "nope")], Some(&audio)),
            true,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(&app, req("GET", "/v1/recordings", Some(&alice), None)).await;
    assert_eq!(r.body["data"].as_array().unwrap().len(), 2);
    assert_eq!(tmp_files(&app), 0);
}

#[tokio::test]
async fn upload_is_idempotent_per_client_id_and_validated() {
    let app = app().await;
    let alice = app.token("alice");
    let bob = app.token("bob");
    let audio = wav(0.5);
    let fields = [
        ("client_id", "6F9619FF-8B86-D011-B42D-00C04FC964FF"),
        ("engine", "whisperkit"),
        ("language", "en"),
        ("text", "on device text"),
        ("created_at", "2026-11-30T12:00:00.500+02:00"),
    ];
    let r = upload(&app, &alice, &fields, &audio).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let rec = r.body.clone();
    assert_eq!(rec["client_id"], fields[0].1);
    assert_eq!(rec["engine"], "whisperkit");
    assert_eq!(rec["text"], "on device text");
    assert_eq!(rec["created_at"], "2026-11-30T10:00:00.5Z");
    assert_eq!(rec["duration_s"], 0.5);
    assert_eq!(rec["model"], Value::Null);

    let r = upload(&app, &alice, &fields, &wav(0.25)).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, rec);
    // The same client_id in another account is a different recording.
    let r = upload(&app, &bob, &fields, &audio).await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_ne!(r.body["id"], rec["id"]);

    // Minimal upload: engine defaults, created_at = now, no text.
    let r = upload(&app, &alice, &[], &audio).await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.body["engine"], "unknown");
    assert_eq!(r.body["text"], Value::Null);

    for (f, a) in [
        (vec![("created_at", "yesterday")], Some(audio.as_slice())),
        (vec![("engine", "bad engine!")], Some(audio.as_slice())),
        (
            vec![("client_id", "x".repeat(200).leak() as &str)],
            Some(audio.as_slice()),
        ),
        (vec![("engine", "apple")], None),
        (vec![], Some(&[][..])),
    ] {
        let r = call(
            &app,
            post_multipart("/v1/recordings", Some(&alice), multipart(&f, a), false),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{f:?}: {}", r.body);
    }
    assert_eq!(tmp_files(&app), 0);
}

#[tokio::test]
async fn upload_size_cap() {
    let app = app_with(true, |s| s.stt.max_upload_bytes = 50_000).await;
    let alice = app.token("alice");
    let r = upload(&app, &alice, &[], &wav(2.0)).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", r.body);
    let r = upload(&app, &alice, &[], &wav(1.0)).await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(tmp_files(&app), 0);
}

#[tokio::test]
async fn pagination_newest_first() {
    let app = app().await;
    let alice = app.token("alice");
    let audio = wav(0.1);
    for i in 0..5 {
        let ts = format!("2026-11-0{}T00:00:00Z", i + 1);
        let r = upload(
            &app,
            &alice,
            &[("created_at", &ts), ("text", &format!("n{i}"))],
            &audio,
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let path = match &cursor {
            Some(c) => format!("/v1/recordings?limit=2&cursor={c}"),
            None => "/v1/recordings?limit=2".to_string(),
        };
        let r = call(&app, req("GET", &path, Some(&alice), None)).await;
        assert_eq!(r.status, StatusCode::OK);
        let data = r.body["data"].as_array().unwrap();
        assert!(data.len() <= 2);
        seen.extend(data.iter().map(|d| d["text"].as_str().unwrap().to_string()));
        match r.body["next_cursor"].as_str() {
            Some(c) => cursor = Some(c.to_string()),
            None => break,
        }
    }
    assert_eq!(seen, vec!["n4", "n3", "n2", "n1", "n0"]);
    let r = call(
        &app,
        req("GET", "/v1/recordings?cursor=%21%21", Some(&alice), None),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(
        &app,
        req("GET", "/v1/recordings?limit=0", Some(&alice), None),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(&app, req("GET", "/v1/recordings", Some(&alice), None)).await;
    assert_eq!(r.body["data"].as_array().unwrap().len(), 5);
    assert_eq!(r.body["next_cursor"], Value::Null);
}

#[tokio::test]
async fn audio_ranges_cross_account_and_delete() {
    let app = app().await;
    let alice = app.token("alice");
    let bob = app.token("bob");
    let audio = wav(0.5);
    let id = upload(&app, &alice, &[], &audio).await.body["id"]
        .as_str()
        .unwrap()
        .to_string();
    let audio_path = format!("/v1/recordings/{id}/audio");

    let mut r = req("GET", &audio_path, Some(&alice), None);
    r.headers_mut()
        .insert("range", "bytes=0-3".parse().unwrap());
    let r = call(&app, r).await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.raw.as_ref(), b"RIFF");
    assert_eq!(
        r.headers["content-range"],
        format!("bytes 0-3/{}", audio.len()).as_str()
    );
    let mut r = req("GET", &audio_path, Some(&alice), None);
    r.headers_mut()
        .insert("range", format!("bytes={}-", audio.len()).parse().unwrap());
    assert_eq!(
        call(&app, r).await.status,
        StatusCode::RANGE_NOT_SATISFIABLE
    );

    // Another entitled account cannot see, fetch, re-transcribe or delete it.
    for (m, p, b) in [
        ("GET", format!("/v1/recordings/{id}"), None),
        ("GET", audio_path.clone(), None),
        (
            "POST",
            format!("/v1/recordings/{id}/transcribe"),
            Some(json!({})),
        ),
        ("DELETE", format!("/v1/recordings/{id}"), None),
    ] {
        let r = call(&app, req(m, &p, Some(&bob), b)).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{m} {p}");
        assert_eq!(r.body["error"]["code"], "not_found");
    }
    let r = call(&app, req("GET", "/v1/recordings", Some(&bob), None)).await;
    assert_eq!(r.body["data"], json!([]));

    let file = app.rec_dir().join(app.account_id("alice").await).join(&id);
    assert!(file.exists());
    let r = call(
        &app,
        req(
            "DELETE",
            &format!("/v1/recordings/{id}"),
            Some(&alice),
            None,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(!file.exists());
    let r = call(
        &app,
        req("GET", &format!("/v1/recordings/{id}"), Some(&alice), None),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = call(
        &app,
        req(
            "DELETE",
            &format!("/v1/recordings/{id}"),
            Some(&alice),
            None,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn retranscribe_updates_record_and_counts_quota() {
    let app = app_with(true, |s| s.stt.daily_seconds = 2).await;
    let alice = app.token("alice");
    let audio = wav(1.0);
    let id = upload(
        &app,
        &alice,
        &[("engine", "apple"), ("text", "old")],
        &audio,
    )
    .await
    .body["id"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/v1/recordings/{id}/transcribe");
    let acc = app.account_id("alice").await;
    let day = whispera_server::now() / 86_400;

    for bad in [
        json!({"model": "Systran/faster-whisper-tiny"}),
        json!({"response_format": "srt"}),
        json!({"language": "not a language"}),
    ] {
        let r = call(&app, req("POST", &path, Some(&alice), Some(bad.clone()))).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert!(app.up.bodies.lock().unwrap().is_empty());

    let r = call(&app, req("POST", &path, Some(&alice), Some(json!({})))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["text"], "hello world");
    assert_eq!(r.body["model"], TURBO);
    assert_eq!(r.body["engine"], "apple");
    assert_eq!(r.body["id"], id.as_str());
    {
        let bodies = app.up.bodies.lock().unwrap();
        let sent = String::from_utf8_lossy(&bodies[0]);
        assert!(sent.contains(TURBO));
        assert!(sent.contains("audio/wav"));
        assert!(bodies[0]
            .windows(audio.len())
            .any(|w| w == audio.as_slice()));
    }
    assert_eq!(
        app.state.store.stt_seconds_used(&acc, day).await.unwrap(),
        1
    );

    let r = call(
        &app,
        req(
            "POST",
            &path,
            Some(&alice),
            Some(json!({"model": MODEL, "response_format": "verbose_json"})),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["model"], MODEL);
    assert_eq!(r.body["language"], "en");
    assert_eq!(
        app.state.store.stt_seconds_used(&acc, day).await.unwrap(),
        2
    );
    let r = call(
        &app,
        req("GET", &format!("/v1/recordings/{id}"), Some(&alice), None),
    )
    .await;
    assert_eq!(r.body["model"], MODEL);

    // Quota used up.
    let r = call(&app, req("POST", &path, Some(&alice), None)).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.body["error"]["code"], "quota_exceeded");
    assert!(r.headers.get("retry-after").is_some());
}

#[tokio::test]
async fn retention_sweep_removes_old_recordings() {
    let app = app().await;
    let alice = app.token("alice");
    let id = upload(&app, &alice, &[], &wav(0.2)).await.body["id"]
        .as_str()
        .unwrap()
        .to_string();
    let file = app.rec_dir().join(app.account_id("alice").await).join(&id);
    assert!(file.exists());
    let now = whispera_server::now();
    assert_eq!(recordings::sweep(&app.state, now + 29 * 86_400).await, 0);
    assert_eq!(recordings::sweep(&app.state, now + 31 * 86_400).await, 1);
    assert!(!file.exists());
    let r = call(
        &app,
        req("GET", &format!("/v1/recordings/{id}"), Some(&alice), None),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn storage_full() {
    let app = app_with(true, |s| s.recordings.max_bytes_per_account = 50_000).await;
    let alice = app.token("alice");
    let r = upload(&app, &alice, &[], &wav(1.0)).await; // ~32 KB
    assert_eq!(r.status, StatusCode::CREATED);
    let r = upload(&app, &alice, &[], &wav(1.0)).await;
    assert_eq!(r.status.as_u16(), 507);
    assert_eq!(r.body["error"]["code"], "storage_full");

    // Hosted transcription still works; the audio is just not kept.
    let r = call(
        &app,
        post_multipart(
            "/v1/stt/audio/transcriptions",
            Some(&alice),
            multipart(&[("model", MODEL)], Some(&wav(1.0))),
            true,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["text"], "hello world");
    assert!(r.headers.get("x-whispera-recording-id").is_none());
    let r = call(&app, req("GET", "/v1/recordings", Some(&alice), None)).await;
    assert_eq!(r.body["data"].as_array().unwrap().len(), 1);
    assert_eq!(tmp_files(&app), 0);
}

#[tokio::test]
async fn health_and_routes_follow_the_setting() {
    let on = app().await;
    let r = call(&on, req("GET", "/v1/health", None, None)).await;
    assert_eq!(r.body["recordings"], true);
    assert_eq!(r.body["stt"], true);

    let off = app_with(false, |_| {}).await;
    let r = call(&off, req("GET", "/v1/health", None, None)).await;
    assert!(r.body.get("recordings").is_none());
    let alice = off.token("alice");
    let r = call(&off, req("GET", "/v1/recordings", Some(&alice), None)).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // The keep header is ignored when recordings are off.
    let r = call(
        &off,
        post_multipart(
            "/v1/stt/audio/transcriptions",
            Some(&alice),
            multipart(&[("model", MODEL)], Some(&wav(0.5))),
            true,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.headers.get("x-whispera-recording-id").is_none());
}
