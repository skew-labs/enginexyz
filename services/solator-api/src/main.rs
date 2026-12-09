mod candle_engine;
mod catalog;
mod decoder;
mod oracle_engine;
mod phoenix_sync;
mod routes;
mod solana_sync;
mod solana_ws;
mod state;
mod types;

use axum::http::{header, HeaderValue, Method};
use axum::routing::{get, post};
use axum::Router;
use state::EngineState;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::time::{interval, Duration};
use tower_http::cors::CorsLayer;

#[tokio::main]
async fn main() {
    let bind_addr = std::env::var("SOLATOR_API_BIND").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let addr: SocketAddr = bind_addr.parse().expect("valid bind address");

    let state = EngineState::new();
    phoenix_sync::spawn_phoenix_workers(Arc::clone(&state));
    solana_sync::spawn_solana_workers(Arc::clone(&state));
    oracle_engine::spawn_oracle_engine_workers(Arc::clone(&state));
    candle_engine::spawn_hl_candle_refresher(Arc::clone(&state));

    {
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            let mut tick = interval(Duration::from_secs(60));
            tick.tick().await;
            loop {
                tick.tick().await;
                st.save_disk_snapshot().await;
            }
        });
    }

    let allowed_origins = [
        HeaderValue::from_static("https://solator.xyz"),
        HeaderValue::from_static("https://www.solator.xyz"),
        HeaderValue::from_static("http://127.0.0.1:3200"),
        HeaderValue::from_static("http://localhost:3200"),
    ];
    let cors = CorsLayer::new()
        .allow_origin(allowed_origins)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE, header::ACCEPT]);

    let app = Router::new()
        .route("/health", get(routes::health))
        .route("/oracle/status", get(routes::oracle_status))
        .route("/info", post(routes::info_handler))
        .route("/api/info", post(routes::info_handler))
        .route("/exchange", post(routes::exchange_handler))
        .route("/api/exchange", post(routes::exchange_handler))
        .route("/api/leaderboard", get(routes::get_leaderboard))
        .route("/ws", get(routes::ws_handler))
        .layer(cors)
        .with_state(state);

    eprintln!("[solator-engine] zero-copy exchange core listening on http://{}", addr);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("bind solator-api port");
    axum::serve(listener, app)
        .await
        .expect("serve solator-api");
}
