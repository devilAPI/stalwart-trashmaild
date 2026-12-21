mod blob;
mod cleanup;
mod config;
mod db;
mod error;
mod jmap;
mod routes;
mod state;

use anyhow::{Context, Result};
use axum::routing::{get, post};
use axum::Router;
use sqlx::mysql::MySqlPoolOptions;
use std::sync::Arc;
use std::time::Duration;
use state::AppState;
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("stalwart_trashmaild=info,tower_http=info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();

    let cfg = config::Config::load().context("reading configuration")?;
    info!(
        version = env!("CARGO_PKG_VERSION"),
        bind = %cfg.bind_addr,
        domains = ?cfg.domains,
        default_domain = %cfg.default_domain,
        stalwart = %cfg.stalwart_url,
        ttl_min = cfg.ttl.min_minutes,
        ttl_max = cfg.ttl.max_minutes,
        ttl_step = cfg.ttl.step_minutes,
        "starting stalwart-trashmaild"
    );

    let pool = MySqlPoolOptions::new()
        .max_connections(8)
        .acquire_timeout(Duration::from_secs(10))
        .connect(&cfg.database_url)
        .await
        .context("connecting to MariaDB (DATABASE_URL)")?;
    db::migrate(&pool).await.context("applying database schema")?;
    info!("database schema is up to date");

    let jmap = Arc::new(jmap::JmapClient::new(&cfg)?);
    let state = AppState {
        pool,
        cfg: Arc::new(cfg),
        jmap,
    };

    let cleanup_state = state.clone();
    tokio::spawn(async move {
        cleanup::cleanup_loop(cleanup_state).await;
    });

    let app = Router::new()
        .route("/", get(routes::ui_index))
        .route("/ui-config", get(routes::ui_config))
        .route("/healthz", get(routes::health))
        .route("/address/generate", post(routes::generate_address))
        .route("/address/{address}", get(routes::get_address))
        .route("/address/{address}/messages", get(routes::list_messages))
        .route(
            "/address/{address}/messages/{message_id}",
            get(routes::get_message),
        )
        .fallback(routes::fallback)
        .layer(TraceLayer::new_for_http())
        .with_state(state.clone());

    let listener = TcpListener::bind(state.cfg.bind_addr)
        .await
        .with_context(|| format!("binding {}", state.cfg.bind_addr))?;
    info!(addr = %state.cfg.bind_addr, "HTTP server listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP server error")?;
    info!("trashmaild stopped");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "cannot install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("shutdown signal received");
}
