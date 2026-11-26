//! Edge relay (relay CONTRACT §3, §5): `relay_url` in health, the WLADM1
//! `/internal/v1/*` routes, and the origin -> Worker device webhook against a
//! local mock listener.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tower::ServiceExt;
use whispera_apns::{PushKind, PushOutcome};
use whispera_auth::{hash_token, StaticTokenAuth, StaticTokenEntry};
use whispera_proto::keys::SigningKey;
use whispera_proto::wire::ApnsEnv;
use whispera_server::relay_edge::{self, AdminSecret, EdgeSettings};
use whispera_server::{now, router, AppState, Pusher, Settings};
use whispera_store::{Device, Store};

const TOKEN: &str = "wst_edge-test-token-one";
const OTHER: &str = "wst_edge-test-token-two";
const SECRET: &str = "0123456789abcdef0123456789abcdef";
const APNS_B: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

#[derive(Default)]
struct FakePusher {
    kinds: Mutex<Vec<PushKind>>,
}

#[async_trait::async_trait]
impl Pusher for FakePusher {
    async fn push(&self, _token: &str, _env: ApnsEnv, kind: &PushKind) -> PushOutcome {
        self.kinds.lock().unwrap().push(kind.clone());
        PushOutcome::Sent
    }
}

struct App {
    _dir: tempfile::TempDir,
    router: Router,
    state: AppState,
    store: Store,
    pusher: Arc<FakePusher>,
}

async fn app(edge: EdgeSettings, notify_burst: u32) -> App {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::connect(&format!("sqlite://{}", dir.path().join("s.db").display()))
        .await
        .unwrap();
    let auth = StaticTokenAuth::new(vec![
        StaticTokenEntry {
            account: "me".into(),
            token_sha256: hash_token(TOKEN),
        },
        StaticTokenEntry {
            account: "other".into(),
            token_sha256: hash_token(OTHER),
        },
    ])
    .unwrap();
    let pusher = Arc::new(FakePusher::default());
    let state = AppState::new(
        store.clone(),
        Arc::new(auth),
        Some(pusher.clone() as Arc<dyn Pusher>),
        Settings {
            edge,
            notify_burst,
            ..Settings::default()
        },
    );
    App {
        _dir: dir,
        router: router(state.clone()),
        state,
        store,
        pusher,
    }
}

fn secret_only() -> EdgeSettings {
    EdgeSettings {
        secret: Some(AdminSecret::new(SECRET)),
        ..Default::default()
    }
}

async fn call(app: &App, req: Request<Body>) -> (StatusCode, Value) {
    let resp = app.router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, v)
}

fn bearer(method: &str, path: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let b = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"));
    match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    }
}

async fn register(app: &App, token: &str, platform: &str, apns: bool) -> String {
    let key = SigningKey::generate();
    let mut body = json!({
        "name": platform,
        "platform": platform,
        "link_pubkey": key.public_key().to_x963_b64(),
    });
    if apns {
        body["apns"] = json!({"token": APNS_B, "env": "sandbox"});
    }
    let (s, v) = call(app, bearer("POST", "/v1/devices", token, Some(body))).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    v["device_id"].as_str().unwrap().to_string()
}

/// A WLADM1-signed request; `ts` / `secret` overrides let tests break it.
fn admin(method: &str, target: &str, body: Option<Value>, ts: i64, secret: &str) -> Request<Body> {
    let bytes = body.map(|v| v.to_string().into_bytes()).unwrap_or_default();
    let sig = relay_edge::sign(secret.as_bytes(), method, target, ts, &bytes);
    Request::builder()
        .method(method)
        .uri(target)
        .header("x-wl-admin-timestamp", ts.to_string())
        .header("x-wl-admin-signature", sig)
        .header("content-type", "application/json")
        .body(Body::from(bytes))
        .unwrap()
}

fn ok(method: &str, target: &str, body: Option<Value>) -> Request<Body> {
    admin(method, target, body, now(), SECRET)
}

// ---------------------------------------------------------------- health

#[tokio::test]
async fn health_relay_url_absent_by_default_and_present_when_set() {
    let a = app(EdgeSettings::default(), 10).await;
    let (s, v) = call(&a, Request::get("/v1/health").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(v.get("relay_url").is_none(), "{v}");

    let a = app(
        EdgeSettings {
            public_url: Some("https://relay.example.com".into()),
            ..Default::default()
        },
        10,
    )
    .await;
    let (_, v) = call(&a, Request::get("/v1/health").body(Body::empty()).unwrap()).await;
    assert_eq!(v["relay_url"], "https://relay.example.com");
    // A public URL alone does not enable the internal routes.
    let (s, _) = call(&a, ok("GET", "/internal/v1/devices/dev_x", None)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------- internal routes

#[tokio::test]
async fn internal_routes_absent_without_secret() {
    let a = app(EdgeSettings::default(), 10).await;
    let id = register(&a, TOKEN, "macos", false).await;
    let (s, v) = call(&a, ok("GET", &format!("/internal/v1/devices/{id}"), None)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "not_found");
    let (s, _) = call(
        &a,
        ok(
            "POST",
            "/internal/v1/relay/presence",
            Some(json!({"device_id": id, "seen_at": now()})),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn internal_device_lookup_auth() {
    let a = app(secret_only(), 10).await;
    let id = register(&a, TOKEN, "macos", false).await;
    let path = format!("/internal/v1/devices/{id}");

    let (s, v) = call(&a, ok("GET", &path, None)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["device_id"], id.as_str());
    assert_eq!(v["platform"], "macos");
    assert!(v["account_id"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(v["link_pub"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(v.get("revoked_at").is_some_and(Value::is_null), "{v}");
    assert_eq!(v.as_object().unwrap().len(), 5, "{v}");

    // Bad signature (wrong secret).
    let (s, v) = call(
        &a,
        admin(
            "GET",
            &path,
            None,
            now(),
            "wrong-secret-wrong-secret-wrong!",
        ),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "auth_bad_signature");
    // Signed for another path.
    let mut r = ok("GET", "/internal/v1/devices/dev_other", None);
    *r.uri_mut() = path.parse().unwrap();
    let (s, v) = call(&a, r).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "auth_bad_signature");
    // Clock skew, both directions.
    for ts in [now() - 120, now() + 120] {
        let (s, v) = call(&a, admin("GET", &path, None, ts, SECRET)).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert_eq!(v["error"]["code"], "auth_clock_skew");
        assert!(v["error"]["server_time"].is_i64());
    }
    // Missing headers.
    let (s, v) = call(&a, Request::get(&path).body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "auth_missing");
    // Unknown device.
    let (s, v) = call(&a, ok("GET", "/internal/v1/devices/dev_nope", None)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "not_found");

    // Revoked device shows revoked_at.
    let (s, _) = call(
        &a,
        bearer("DELETE", &format!("/v1/devices/{id}"), TOKEN, None),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (_, v) = call(&a, ok("GET", &path, None)).await;
    assert!(v["revoked_at"].is_i64(), "{v}");
}

#[tokio::test]
async fn internal_presence_touches_last_seen() {
    let a = app(secret_only(), 10).await;
    let mac = register(&a, TOKEN, "macos", false).await;
    let phone = register(&a, TOKEN, "ios", false).await;
    assert_eq!(a.store.last_seen(&mac).await.unwrap(), None);

    let at = now() - 5;
    let body = json!({"device_id": mac, "seen_at": at});
    let (s, v) = call(
        &a,
        admin(
            "POST",
            "/internal/v1/relay/presence",
            Some(body.clone()),
            now() - 90,
            SECRET,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "auth_clock_skew");
    assert_eq!(a.store.last_seen(&mac).await.unwrap(), None);

    let (s, v) = call(&a, ok("POST", "/internal/v1/relay/presence", Some(body))).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{v}");
    assert_eq!(a.store.last_seen(&mac).await.unwrap(), Some(at));

    // Non-macos devices are ignored (204, nothing recorded).
    let (s, _) = call(
        &a,
        ok(
            "POST",
            "/internal/v1/relay/presence",
            Some(json!({"device_id": phone, "seen_at": at})),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert_eq!(a.store.last_seen(&phone).await.unwrap(), None);

    // Unknown device and bad body.
    let (s, _) = call(
        &a,
        ok(
            "POST",
            "/internal/v1/relay/presence",
            Some(json!({"device_id": "dev_nope", "seen_at": at})),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = call(
        &a,
        ok("POST", "/internal/v1/relay/presence", Some(json!({"x": 1}))),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn internal_wake_pushes_legacy_same_account_only() {
    let a = app(secret_only(), 2).await;
    let mac = register(&a, TOKEN, "macos", false).await;
    let phone = register(&a, TOKEN, "ios", true).await;
    let stranger = register(&a, OTHER, "macos", false).await;
    let wake = |to: &str, from: &str| {
        ok(
            "POST",
            "/internal/v1/relay/wake",
            Some(json!({"device_id": to, "from": from})),
        )
    };

    let (s, v) = call(
        &a,
        admin(
            "POST",
            "/internal/v1/relay/wake",
            Some(json!({"device_id": phone, "from": mac})),
            now(),
            "nope-nope-nope-nope-nope-nope-nope",
        ),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "auth_bad_signature");
    assert!(a.pusher.kinds.lock().unwrap().is_empty());

    let (s, v) = call(&a, wake(&phone, &mac)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"push": "sent"}));
    assert_eq!(
        a.pusher.kinds.lock().unwrap().as_slice(),
        &[PushKind::Legacy]
    );

    // Target without an APNs token.
    let (_, v) = call(&a, wake(&mac, &phone)).await;
    assert_eq!(v, json!({"push": "no_token"}));

    // Cross-account and unknown devices are 404 (and do not push).
    let (s, _) = call(&a, wake(&phone, &stranger)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = call(&a, wake(&phone, "dev_nope")).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Per-sender notify quota (burst 2): the third wake from `mac` is limited.
    let (s, _) = call(&a, wake(&phone, &mac)).await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = call(&a, wake(&phone, &mac)).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert_eq!(v["error"]["code"], "rate_limited");

    // Revoked sender.
    let (s, _) = call(
        &a,
        bearer("DELETE", &format!("/v1/devices/{phone}"), TOKEN, None),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = call(&a, wake(&phone, &phone)).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(a.pusher.kinds.lock().unwrap().len(), 2);
}

// ---------------------------------------------------------------- webhook

struct Hit {
    headers: HeaderMap,
    path: String,
    body: Bytes,
}

/// A local stand-in for the Worker's `POST /admin/v1/devices`.
async fn mock_worker() -> (String, mpsc::UnboundedReceiver<Hit>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/admin/v1/devices",
        axum::routing::post(
            move |headers: HeaderMap, uri: axum::http::Uri, body: Bytes| {
                let tx = tx.clone();
                async move {
                    let n = serde_json::from_slice::<Value>(&body).unwrap()["devices"]
                        .as_array()
                        .unwrap()
                        .len();
                    let _ = tx.send(Hit {
                        headers,
                        path: uri.path().to_string(),
                        body,
                    });
                    axum::Json(json!({"ok": true, "stored": n}))
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), rx)
}

async fn next_hit(rx: &mut mpsc::UnboundedReceiver<Hit>) -> Value {
    let hit = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("webhook not called")
        .unwrap();
    assert_eq!(hit.path, "/admin/v1/devices");
    let h = |n: &str| hit.headers.get(n).and_then(|v| v.to_str().ok());
    relay_edge::verify(
        SECRET.as_bytes(),
        "POST",
        "/admin/v1/devices",
        h("x-wl-admin-timestamp"),
        h("x-wl-admin-signature"),
        &hit.body,
        now(),
    )
    .expect("webhook signature verifies");
    serde_json::from_slice(&hit.body).unwrap()
}

fn webhook(url: &str) -> EdgeSettings {
    EdgeSettings {
        public_url: None,
        admin_url: Some(url.to_string()),
        secret: Some(AdminSecret::new(SECRET)),
    }
}

#[tokio::test]
async fn webhook_fires_on_register_and_revoke() {
    let (url, mut rx) = mock_worker().await;
    let a = app(webhook(&url), 10).await;
    let id = register(&a, TOKEN, "macos", false).await;
    let v = next_hit(&mut rx).await;
    let devices = v["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["device_id"], id.as_str());
    assert_eq!(devices[0]["platform"], "macos");
    assert!(devices[0]["revoked_at"].is_null());

    let (s, _) = call(
        &a,
        bearer("DELETE", &format!("/v1/devices/{id}"), TOKEN, None),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let v = next_hit(&mut rx).await;
    assert_eq!(v["devices"][0]["device_id"], id.as_str());
    assert!(v["devices"][0]["revoked_at"].is_i64(), "{v}");
}

#[tokio::test]
async fn webhook_failure_never_fails_the_api_call() {
    // Nothing listens on this port.
    let a = app(webhook("http://127.0.0.1:9"), 10).await;
    let id = register(&a, TOKEN, "macos", false).await;
    let (s, _) = call(
        &a,
        bearer("DELETE", &format!("/v1/devices/{id}"), TOKEN, None),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn full_sync_sends_all_devices_in_batches() {
    let (url, mut rx) = mock_worker().await;
    let a = app(webhook(&url), 10).await;
    let acc = a.store.upsert_account("test", "bulk", now()).await.unwrap();
    for i in 0..150 {
        a.store
            .insert_device(&Device {
                id: format!("dev_{i:024}"),
                account_id: acc.id.clone(),
                name: format!("d{i}"),
                platform: "ios".into(),
                link_pub: "pub".into(),
                approve_pub: None,
                kem_pub: None,
                apns_token: None,
                apns_env: None,
                created_at: now(),
                revoked_at: (i % 10 == 0).then(now),
                role: None,
            })
            .await
            .unwrap();
    }
    assert_eq!(relay_edge::full_sync(&a.state).await.unwrap(), 150);
    let first = next_hit(&mut rx).await;
    let second = next_hit(&mut rx).await;
    let a1 = first["devices"].as_array().unwrap();
    let a2 = second["devices"].as_array().unwrap();
    assert_eq!((a1.len(), a2.len()), (100, 50));
    let mut ids: Vec<&str> = a1
        .iter()
        .chain(a2)
        .map(|d| d["device_id"].as_str().unwrap())
        .collect();
    ids.dedup();
    assert_eq!(ids.len(), 150);
    assert!(
        a1[0]["revoked_at"].is_i64(),
        "revoked devices are synced too"
    );
    assert!(rx.try_recv().is_err());

    // Without an admin URL nothing is sent.
    let b = app(secret_only(), 10).await;
    assert_eq!(relay_edge::full_sync(&b.state).await.unwrap(), 0);
    assert!(relay_edge::spawn_full_sync(b.state.clone()).is_none());
}
