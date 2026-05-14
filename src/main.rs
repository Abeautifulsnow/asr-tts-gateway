// sime-asr-tts: 高性能语音服务 (ASR/TTS)
// 100% 兼容前端 socket.io-client v4

mod config;
mod error;
mod http_routes;
mod providers;
mod session;
mod socket;
mod task;

use std::sync::Arc;

use axum::http::Method;
use axum::Router;
use socketioxide::extract::SocketRef;
use socketioxide::SocketIo;
use tower_http::cors::{AllowHeaders, CorsLayer};
use tracing_subscriber::{fmt, EnvFilter};

use config::AppConfig;
use providers::ProviderFactory;

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    let log_filter = std::env::var("RUST_LOG")
        .or_else(|_| std::env::var("LOG_LEVEL").map(|level| format!("sime_asr_tts={level},info")))
        .unwrap_or_else(|_| "info".to_string());
    let log_location = std::env::var("LOG_LOCATION")
        .map(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false);

    fmt()
        .with_env_filter(EnvFilter::try_new(log_filter).unwrap_or_else(|_| EnvFilter::new("info")))
        .with_file(log_location)
        .with_line_number(log_location)
        .init();

    let config = AppConfig::from_env();
    tracing::info!("Config: mode={}, port={}", config.voice_mode, config.port);

    let mut factory = ProviderFactory::new(&config);
    factory.init_all().await.expect("Failed to init providers");
    let factory = Arc::new(factory);

    let (layer, io) = SocketIo::new_layer();

    let session_mgr = Arc::new(session::SessionManager::new(
        config.max_concurrent_sessions,
        config.session_idle_timeout_ms,
        factory.clone(),
        io.clone(),
    ));
    session_mgr.spawn_idle_reaper();

    {
        let sm = session_mgr.clone();
        io.ns("/audio", move |socket: SocketRef| {
            let sm = sm.clone();
            async move {
                socket::audio::handle_connection(socket, sm).await;
            }
        });
    }

    let origins: Vec<_> = config
        .allowed_origins
        .split(',')
        .map(|s| s.trim().parse().unwrap())
        .collect();

    let cors = CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers(AllowHeaders::mirror_request())
        .allow_credentials(true);

    let app = Router::new()
        .merge(http_routes::voice_routes(factory.clone()))
        .layer(cors)
        .layer(layer);

    let port = config.port;
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}"))
        .await
        .expect("Failed to bind");

    tracing::info!("Sime ASR-TTS running on http://0.0.0.0:{port}");
    tracing::info!("WebSocket Gateway: ws://0.0.0.0:{port}/audio");
    tracing::info!("Health Check: http://0.0.0.0:{port}/voice/health");

    // 优雅关闭：监听 Ctrl+C 信号
    let sm_shutdown = session_mgr.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::signal::ctrl_c()
                .await
                .expect("Failed to install Ctrl+C handler");
            tracing::info!("Shutdown signal received, cleaning up sessions...");
            sm_shutdown.destroy_all().await;
            tracing::info!("All sessions destroyed, shutting down");
        })
        .await
        .expect("Server error");
}
