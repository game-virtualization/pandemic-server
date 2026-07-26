mod config;
mod error;
mod state;
mod ws;

use anyhow::Context;
use axum::{Json, Router, routing};
use serde::Serialize;
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;
use tracing::info;
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

use config::Config;
use state::AppState;
use ws::ws_handler;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "server=debug".into()))
        .init();

    let config = Config::from_env()?;
    let state = AppState::new(config);
    let port = state.config.port;

    let app = Router::new()
        .route("/health", routing::get(health))
        .route("/ws", routing::get(ws_handler))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("failed to bind to 0.0.0.0:{port}"))?;
    info!(
        "listening on {}",
        listener
            .local_addr()
            .expect("bound listener has local addr")
    );
    axum::serve(listener, app).await.context("server error")?;

    Ok(())
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    name: &'static str,
    version: &'static str,
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        name: env!("CARGO_PKG_NAME"),
        version: env!("CARGO_PKG_VERSION"),
    })
}
