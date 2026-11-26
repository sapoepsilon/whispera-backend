//! Host devices (`role: "host"`): only allowlisted owner accounts may register
//! or use one, and it is never visible or reachable from another account.
//!
//! Two static-token accounts: `owner` (on the host-owner allowlist as
//! `static|owner`) and `other`. Requests go through the real router on a temp
//! SQLite database via `tower::ServiceExt::oneshot`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use whispera_auth::{hash_token, StaticTokenAuth, StaticTokenEntry};
use whispera_proto::keys::SigningKey;
use whispera_proto::sign::{new_device_id, new_nonce, SignedHeaders};
use whispera_server::relay_edge::{self, AdminSecret, EdgeSettings};
use whispera_server::{now, router, AppState, HostOwners, Settings};
use whispera_store::Store;

const OWNER: &str = "wst_host-test-owner-token";
const OTHER: &str = "wst_host-test-other-token";
const ADMIN_SECRET: &str = "0123456789abcdef0123456789abcdef";

struct App {
    _dir: Arc<tempfile::TempDir>,
    store: Store,
    router: Router,
}

fn auth() -> Arc<StaticTokenAuth> {
    Arc::new(
        StaticTokenAuth::new(vec![
            StaticTokenEntry {
                account: "owner".into(),
                token_sha256: hash_token(OWNER),
            },
            StaticTokenEntry {
                account: "other".into(),
                token_sha256: hash_token(OTHER),
            },
        ])
        .unwrap(),
    )
}

fn settings(owners: &str) -> Settings {
    Settings {
        host_owners: HostOwners::from_spec(owners).unwrap(),
        edge: EdgeSettings {
            secret: Some(AdminSecret::new(ADMIN_SECRET)),
            ..Default::default()
        },
        ..Settings::default()
    }
}

/// A fresh database with `owners` as the host-owner allowlist.
async fn app(owners: &str) -> App {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::connect(&format!("sqlite://{}", dir.path().join("s.db").display()))
        .await
        .unwrap();
    let state = AppState::new(store.clone(), auth(), None, settings(owners));
    App {
        _dir: Arc::new(dir),
        store,
        router: router(state),
    }
}

impl App {
    /// The same database served with a different allowlist (config change + restart).
    fn reconfigured(&self, owners: &str) -> App {
        let state = AppState::new(self.store.clone(), auth(), None, settings(owners));
        App {
            _dir: self._dir.clone(),
            store: self.store.clone(),
            router: router(state),
        }
    }
}

async fn call(app: &App, req: Request<Body>) -> (StatusCode, Value) {
    let resp = app.router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into_owned()))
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

fn admin_get(target: &str) -> Request<Body> {
    let ts = now();
    let sig = relay_edge::sign(ADMIN_SECRET.as_bytes(), "GET", target, ts, b"");
    Request::get(target)
        .header("x-wl-admin-timestamp", ts.to_string())
        .header("x-wl-admin-signature", sig)
        .body(Body::empty())
        .unwrap()
}

struct Dev {
    id: String,
    key: SigningKey,
}

impl Dev {
    fn req(&self, method: &str, target: &str, body: Option<Value>) -> Request<Body> {
        let bytes = body.map(|v| v.to_string().into_bytes()).unwrap_or_default();
        let h = SignedHeaders::sign(
            &self.key,
            &self.id,
            method,
            target,
            &bytes,
            now(),
            &new_nonce(),
        );
        let mut b = Request::builder().method(method).uri(target);
        for (k, v) in h.header_pairs() {
            b = b.header(k, v);
        }
        b.header("content-type", "application/json")
            .body(Body::from(bytes))
            .unwrap()
    }
}

fn device_body(key: &SigningKey, name: &str, platform: &str, role: Option<&str>) -> Value {
    let mut body = json!({
        "name": name,
        "platform": platform,
        "link_pubkey": key.public_key().to_x963_b64(),
    });
    if let Some(r) = role {
        body["role"] = json!(r);
    }
    body
}

async fn try_register(
    app: &App,
    token: &str,
    platform: &str,
    role: Option<&str>,
) -> (StatusCode, Value, SigningKey) {
    let key = SigningKey::generate();
    let body = device_body(&key, platform, platform, role);
    let (s, v) = call(app, bearer("POST", "/v1/devices", token, Some(body))).await;
    (s, v, key)
}

async fn register(app: &App, token: &str, platform: &str, role: Option<&str>) -> (Dev, Value) {
    let (s, v, key) = try_register(app, token, platform, role).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["device_id"].as_str().unwrap().to_string();
    (Dev { id, key }, v)
}

fn ids(list: &Value) -> Vec<String> {
    list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["device_id"].as_str().unwrap().to_string())
        .collect()
}

fn send_body(to: &str) -> Value {
    json!({"to": to, "ciphertext": STANDARD.encode(b"sealed-envelope")})
}

/// owner (allowlisted), its phone and its host; other and its phone.
struct World {
    app: App,
    host: Dev,
    owner_phone: Dev,
    other_phone: Dev,
}

async fn world() -> World {
    let app = app("static|owner").await;
    let (host, _) = register(&app, OWNER, "linux", Some("host")).await;
    let (owner_phone, _) = register(&app, OWNER, "ios", None).await;
    let (other_phone, _) = register(&app, OTHER, "ios", None).await;
    World {
        app,
        host,
        owner_phone,
        other_phone,
    }
}

#[tokio::test]
async fn owner_registers_host_with_role_host() {
    let app = app("static|owner").await;
    let (host, v) = register(&app, OWNER, "linux", Some("host")).await;
    assert_eq!(v["role"], "host", "{v}");
    let (_, phone) = register(&app, OWNER, "ios", None).await;
    assert!(
        phone.get("role").is_none(),
        "ordinary devices omit role: {phone}"
    );
    let (s, list) = call(&app, bearer("GET", "/v1/devices", OWNER, None)).await;
    assert_eq!(s, StatusCode::OK);
    let rec = list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device_id"] == host.id.as_str())
        .expect("owner lists its host");
    assert_eq!(rec["role"], "host");
}

#[tokio::test]
async fn non_owner_registering_host_is_forbidden() {
    let app = app("static|owner").await;
    let (s, v, _) = try_register(&app, OTHER, "linux", Some("host")).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["error"]["code"], "forbidden");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not allowed to register host devices"),
        "{v}"
    );
    let (_, list) = call(&app, bearer("GET", "/v1/devices", OTHER, None)).await;
    assert!(ids(&list).is_empty(), "nothing was stored: {list}");
    // An unknown role is a bad request, not a silent ordinary device.
    let (s, _, _) = try_register(&app, OWNER, "linux", Some("admin")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn empty_allowlist_forbids_every_host() {
    let app = app("").await;
    for token in [OWNER, OTHER] {
        let (s, v, _) = try_register(&app, token, "linux", Some("host")).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
        assert_eq!(v["error"]["code"], "forbidden");
    }
}

#[tokio::test]
async fn host_is_not_listed_for_other_account() {
    let w = world().await;
    let (s, list) = call(&w.app, bearer("GET", "/v1/devices", OTHER, None)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ids(&list), vec![w.other_phone.id.clone()]);
    let (s, peers) = call(&w.app, w.other_phone.req("GET", "/v1/device/peers", None)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ids(&peers), vec![w.other_phone.id.clone()]);
    // The owner's views do include it.
    let (_, peers) = call(&w.app, w.owner_phone.req("GET", "/v1/device/peers", None)).await;
    assert!(ids(&peers).contains(&w.host.id), "{peers}");
}

#[tokio::test]
async fn other_account_send_to_host_looks_like_unknown_recipient() {
    let w = world().await;
    let to_host = call(
        &w.app,
        w.other_phone
            .req("POST", "/v1/relay/send", Some(send_body(&w.host.id))),
    )
    .await;
    let to_nobody = call(
        &w.app,
        w.other_phone
            .req("POST", "/v1/relay/send", Some(send_body(&new_device_id()))),
    )
    .await;
    assert_eq!(to_host.0, StatusCode::NOT_FOUND, "{}", to_host.1);
    assert_eq!(to_host, to_nobody);
    // Notify to the host leaks nothing either.
    let notify = |to: &str| {
        w.other_phone
            .req("POST", "/v1/notify", Some(json!({"device_id": to})))
    };
    let a = call(&w.app, notify(&w.host.id)).await;
    let b = call(&w.app, notify(&new_device_id())).await;
    assert_eq!(a.0, StatusCode::NOT_FOUND);
    assert_eq!(a, b);
}

#[tokio::test]
async fn owner_phone_sends_to_host_and_host_fetches() {
    let w = world().await;
    let (s, v) = call(
        &w.app,
        w.owner_phone
            .req("POST", "/v1/relay/send", Some(send_body(&w.host.id))),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let (s, v) = call(&w.app, w.host.req("GET", "/v1/relay/messages", None)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let msgs = v["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["from"], w.owner_phone.id.as_str());
    assert_eq!(msgs[0]["ciphertext"], STANDARD.encode(b"sealed-envelope"));
    // And the host can answer.
    let (s, v) = call(
        &w.app,
        w.host
            .req("POST", "/v1/relay/send", Some(send_body(&w.owner_phone.id))),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
}

#[tokio::test]
async fn delisted_owner_host_is_refused_and_hidden() {
    let w = world().await;
    // Queue mail before the config change.
    let (s, _) = call(
        &w.app,
        w.owner_phone
            .req("POST", "/v1/relay/send", Some(send_body(&w.host.id))),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);

    let app = w.app.reconfigured("static|someone-else");

    // Every WL1 route refuses the host.
    let ack = json!({"up_to_seq": 1});
    for (method, path, body) in [
        ("GET", "/v1/relay/messages", None),
        ("POST", "/v1/relay/ack", Some(ack)),
        ("GET", "/v1/relay/stream", None),
        ("GET", "/v1/device/peers", None),
        ("POST", "/v1/relay/send", Some(send_body(&w.owner_phone.id))),
    ] {
        let (s, v) = call(&app, w.host.req(method, path, body)).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{method} {path}: {v}");
        assert_eq!(v["error"]["code"], "forbidden", "{method} {path}");
    }

    // Gone from the owner's listings.
    let (_, list) = call(&app, bearer("GET", "/v1/devices", OWNER, None)).await;
    assert_eq!(ids(&list), vec![w.owner_phone.id.clone()]);
    let (_, peers) = call(&app, w.owner_phone.req("GET", "/v1/device/peers", None)).await;
    assert_eq!(ids(&peers), vec![w.owner_phone.id.clone()]);

    // Not reachable even from its own account, indistinguishable from unknown.
    let to_host = call(
        &app,
        w.owner_phone
            .req("POST", "/v1/relay/send", Some(send_body(&w.host.id))),
    )
    .await;
    let to_nobody = call(
        &app,
        w.owner_phone
            .req("POST", "/v1/relay/send", Some(send_body(&new_device_id()))),
    )
    .await;
    assert_eq!(to_host.0, StatusCode::NOT_FOUND);
    assert_eq!(to_host, to_nobody);

    // No new host either; ordinary devices are unaffected.
    let (s, _, _) = try_register(&app, OWNER, "linux", Some("host")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = call(&app, w.other_phone.req("GET", "/v1/device/peers", None)).await;
    assert_eq!(s, StatusCode::OK);

    // Re-listing the owner restores the host (and its queued mail).
    let app = w.app.reconfigured("static|owner");
    let (s, v) = call(&app, w.host.req("GET", "/v1/relay/messages", None)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["messages"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn edge_device_record_carries_role_and_host_allowed() {
    let w = world().await;
    let (s, rec) = call(
        &w.app,
        admin_get(&format!("/internal/v1/devices/{}", w.host.id)),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{rec}");
    assert_eq!(rec["role"], "host");
    assert_eq!(rec["host_allowed"], true);
    let (_, phone) = call(
        &w.app,
        admin_get(&format!("/internal/v1/devices/{}", w.owner_phone.id)),
    )
    .await;
    assert!(phone.get("role").is_none(), "{phone}");
    assert!(phone.get("host_allowed").is_none(), "{phone}");

    let app = w.app.reconfigured("");
    let (s, rec) = call(
        &app,
        admin_get(&format!("/internal/v1/devices/{}", w.host.id)),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(rec["host_allowed"], false);
}
