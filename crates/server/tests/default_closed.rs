//! Default-closed guard: every route the server registers, except
//! `/v1/health`, must answer 401 to a request that carries no credentials.
//!
//! The route list is read from the `.route("…", method(…))` calls in
//! `src/*.rs`, so a new route is covered without editing this file. All
//! optional route groups (relay edge, STT proxy, recordings) are enabled.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;
use whispera_auth::{hash_token, StaticTokenAuth, StaticTokenEntry};
use whispera_server::recordings::RecordingsSettings;
use whispera_server::relay_edge::{AdminSecret, EdgeSettings};
use whispera_server::stt_proxy::SttSettings;
use whispera_server::{router, AppState, Settings};
use whispera_store::Store;

const PUBLIC: &[&str] = &["/v1/health"];
const METHODS: &[&str] = &["get", "post", "put", "delete", "patch"];

/// `(METHOD, path)` for every `.route(...)` call in the server sources.
fn declared_routes() -> Vec<(String, String)> {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&src).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for line in text.lines() {
            let Some(at) = line.find(".route(\"") else {
                continue;
            };
            let rest = &line[at + ".route(\"".len()..];
            let end = rest.find('"').unwrap();
            let route = &rest[..end];
            let handlers = &rest[end + 1..];
            let bytes = handlers.as_bytes();
            for m in METHODS {
                let needle = format!("{m}(");
                let mut from = 0;
                while let Some(i) = handlers[from..].find(&needle) {
                    let i = from + i;
                    let boundary =
                        i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                    if boundary {
                        out.push((m.to_uppercase(), route.to_string()));
                    }
                    from = i + needle.len();
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

async fn app() -> (tempfile::TempDir, axum::Router) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::connect(&format!("sqlite://{}", dir.path().join("s.db").display()))
        .await
        .unwrap();
    let auth = StaticTokenAuth::new(vec![StaticTokenEntry {
        account: "me".into(),
        token_sha256: hash_token("wst_default-closed"),
    }])
    .unwrap();
    let settings = Settings {
        edge: EdgeSettings {
            secret: Some(AdminSecret::new("default-closed-edge-secret-0123456789")),
            ..Default::default()
        },
        stt: SttSettings {
            // Never contacted: every request below is refused before proxying.
            upstream_url: Some("http://127.0.0.1:9".into()),
            ..SttSettings::default()
        },
        recordings: RecordingsSettings {
            dir: Some(dir.path().join("rec")),
            ..RecordingsSettings::default()
        },
        rate_burst: 1_000,
        ..Settings::default()
    };
    let state = AppState::new(store, Arc::new(auth), None, settings);
    (dir, router(state))
}

#[tokio::test]
async fn every_route_but_health_requires_auth() {
    let routes = declared_routes();
    assert!(
        routes.len() >= 20,
        "route scan found only {} routes; did the `.route(\"…\", …)` style change?",
        routes.len()
    );
    assert!(routes.iter().any(|(_, p)| p == "/v1/health"));

    let (_dir, app) = app().await;
    let mut open = Vec::new();
    for (method, route) in &routes {
        if PUBLIC.contains(&route.as_str()) {
            continue;
        }
        let uri = route.replace("{id}", "x");
        let req = Request::builder()
            .method(method.as_str())
            .uri(&uri)
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let status = app.clone().oneshot(req).await.unwrap().status();
        if status != StatusCode::UNAUTHORIZED {
            open.push(format!("{method} {route} -> {status}"));
        }
    }
    assert!(
        open.is_empty(),
        "routes not returning 401 without credentials:\n{}",
        open.join("\n")
    );
}

#[tokio::test]
async fn health_is_public() {
    let (_dir, app) = app().await;
    let req = Request::builder()
        .uri("/v1/health")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
}
