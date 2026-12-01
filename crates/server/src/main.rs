//! `whispera-server` binary.
//!
//! ```text
//! whispera-server                 run the server (config: WHISPERA_CONFIG + env)
//! whispera-server gen-token NAME  print a new static token and its config line
//! ```

use std::net::SocketAddr;
use std::sync::Arc;

use tracing_subscriber::EnvFilter;
use whispera_apns::{ApnsClient, ApnsConfig, PRODUCTION_URL, SANDBOX_URL};
use whispera_server::{router, spawn_maintenance, AppState, Config, Pusher, Settings};
use whispera_store::Store;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => {}
        Some("gen-token") => {
            let Some(name) = args.get(1) else {
                eprintln!("usage: whispera-server gen-token <account-name>");
                std::process::exit(2);
            };
            let token = whispera_auth::generate_token();
            println!("token (give to the client, shown once): {token}");
            println!(
                "WHISPERA_STATIC_TOKENS entry: {name}:{}",
                whispera_auth::hash_token(&token)
            );
            return;
        }
        Some("--version" | "-V") => {
            println!("whispera-server {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some(other) => {
            eprintln!("unknown argument {other:?}; usage: whispera-server [gen-token <name>]");
            std::process::exit(2);
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,tower_http=info,sqlx=warn")),
        )
        .init();

    if let Err(e) = run().await {
        tracing::error!("{e}");
        std::process::exit(1);
    }
}

fn apns_config(cfg: &Config) -> Result<Option<ApnsConfig>, String> {
    if let Some(c) = ApnsConfig::from_env().map_err(|e| format!("APNs config: {e}"))? {
        return Ok(Some(c));
    }
    match &cfg.apns {
        Some(a) => ApnsConfig::from_key_file(&a.key_path, &a.key_id, &a.team_id, &a.topic)
            .map(Some)
            .map_err(|e| format!("APNs config: {e}")),
        None => Ok(None),
    }
}

/// Apple's endpoints, or the `[apns] sandbox_url` / `production_url`
/// (`APNS_SANDBOX_URL` / `APNS_PRODUCTION_URL`) overrides, e.g. for
/// `whispera-apns-mock`. Logs which endpoints are in use, never key material.
fn apns_client(cfg: &Config, c: ApnsConfig) -> Result<ApnsClient, String> {
    let ep = &cfg.apns_endpoints;
    let client = if ep.is_custom() {
        let sandbox = ep.sandbox_url.as_deref().unwrap_or(SANDBOX_URL);
        let production = ep.production_url.as_deref().unwrap_or(PRODUCTION_URL);
        ApnsClient::with_base_urls(c, production, sandbox)
    } else {
        ApnsClient::new(c)
    }
    .map_err(|e| format!("APNs: {e}"))?;
    let describe = |o: &Option<String>| match o {
        Some(u) => format!("custom URL {u}"),
        None => "Apple".to_string(),
    };
    tracing::info!(
        sandbox = %describe(&ep.sandbox_url),
        production = %describe(&ep.production_url),
        "APNs endpoints"
    );
    if ep.is_custom() {
        tracing::warn!("APNs custom endpoint in use: pushes for that environment go to the custom URL, not Apple");
    }
    Ok(client)
}

async fn run() -> Result<(), String> {
    let cfg = Config::from_env().map_err(|e| format!("config: {e}"))?;
    let auth = whispera_auth::build_from_config(cfg.auth.as_ref().expect("validated"))
        .await
        .map_err(|e| format!("auth: {e}"))?;
    let store = Store::connect(&cfg.database_url)
        .await
        .map_err(|e| format!("database: {e}"))?;
    let pusher: Option<Arc<dyn Pusher>> = match apns_config(&cfg)? {
        Some(c) => Some(Arc::new(apns_client(&cfg, c)?)),
        None => {
            tracing::info!("APNs not configured; push disabled");
            if cfg.apns_endpoints.is_custom() {
                tracing::warn!("APNs endpoint override set but no APNs key configured; ignored");
            }
            None
        }
    };
    tracing::info!(
        auth = auth.kind(),
        db = ?store.backend(),
        push = pusher.is_some(),
        "starting whispera-server"
    );
    let edge = &cfg.relay_edge_settings;
    tracing::info!(
        relay_url = edge.public_url.as_deref().unwrap_or("-"),
        internal_routes = edge.secret.is_some(),
        device_webhook = edge.webhook_enabled(),
        "edge relay"
    );
    let stt = &cfg.stt_settings;
    tracing::info!(
        upstream = stt.upstream_url.as_deref().unwrap_or("-"),
        accounts = stt.accounts.len(),
        models = stt.models.len(),
        max_upload_bytes = stt.max_upload_bytes,
        max_concurrency = stt.max_concurrency,
        daily_seconds = stt.daily_seconds,
        "hosted stt"
    );
    let rec = &cfg.recordings_settings;
    let recordings_on = stt.upstream_url.is_some() && rec.dir.is_some();
    if let (true, Some(dir)) = (recordings_on, &rec.dir) {
        whispera_server::recordings::prepare_dir(dir)
            .map_err(|e| format!("recordings dir {}: {e}", dir.display()))?;
    }
    tracing::info!(
        enabled = recordings_on,
        dir = %rec.dir.as_deref().map(|d| d.display().to_string()).unwrap_or_else(|| "-".into()),
        retention_days = rec.retention_days,
        max_bytes_per_account = rec.max_bytes_per_account,
        "recordings"
    );
    let state = AppState::new(store, auth, pusher, Settings::from_config(&cfg));
    spawn_maintenance(state.clone());
    whispera_server::relay_edge::spawn_full_sync(state.clone());
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .map_err(|e| format!("bind {}: {e}", cfg.listen))?;
    tracing::info!(addr = %cfg.listen, "listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown())
    .await
    .map_err(|e| format!("server: {e}"))
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    tracing::info!("shutting down");
}
