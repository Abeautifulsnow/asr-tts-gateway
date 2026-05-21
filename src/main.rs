// sime-asr-tts: 高性能语音服务 (ASR/TTS)
// 100% 兼容前端 socket.io-client v4

mod config;
mod error;
mod http_routes;
mod providers;
mod session;
mod socket;
mod task;

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::http::Method;
use axum::Router;
use socketioxide::extract::SocketRef;
use socketioxide::SocketIo;
use tower_http::cors::{AllowHeaders, CorsLayer};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{fmt, EnvFilter};

use config::{AppConfig, LogRetentionConfig, LogRotationConfig};
use providers::ProviderFactory;

#[derive(Clone, Copy)]
struct ShanghaiTimer;

impl FormatTime for ShanghaiTimer {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", format_shanghai_time(chrono::Utc::now()))
    }
}

fn format_shanghai_time(now_utc: chrono::DateTime<chrono::Utc>) -> String {
    let offset = chrono::FixedOffset::east_opt(8 * 3600).expect("valid Shanghai UTC offset");
    now_utc
        .with_timezone(&offset)
        .format("%Y-%m-%dT%H:%M:%S%.6f%:z")
        .to_string()
}

fn open_log_file(path: impl AsRef<Path>) -> io::Result<std::fs::File> {
    let path = path.as_ref();
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

struct RotatingLogWriter {
    path: PathBuf,
    max_size_bytes: u64,
    max_age: Option<Duration>,
    max_files: usize,
    file: std::fs::File,
    current_size: u64,
}

impl RotatingLogWriter {
    fn new(
        path: impl AsRef<Path>,
        rotation: &LogRotationConfig,
        retention: &LogRetentionConfig,
    ) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = open_log_file(&path)?;
        let current_size = file.metadata()?.len();

        let writer = Self {
            path,
            max_size_bytes: rotation.max_size_bytes,
            max_age: retention_max_age(retention.max_age_days),
            max_files: retention.max_files,
            file,
            current_size,
        };
        writer.enforce_retention()?;
        Ok(writer)
    }

    fn rotate_if_needed(&mut self, incoming_len: usize) -> io::Result<()> {
        if self.max_size_bytes == 0
            || self.max_files == 0
            || self.current_size.saturating_add(incoming_len as u64) <= self.max_size_bytes
        {
            return Ok(());
        }

        self.file.flush()?;
        self.rotate_existing_files()?;
        if self.path.exists() {
            std::fs::rename(&self.path, rotated_log_path(&self.path, 1))?;
        }

        self.file = open_log_file(&self.path)?;
        self.current_size = 0;
        self.enforce_retention()?;
        Ok(())
    }

    fn rotate_existing_files(&self) -> io::Result<()> {
        if self.max_files == 0 {
            return Ok(());
        }

        for index in (1..=self.max_files).rev() {
            let source = rotated_log_path(&self.path, index);
            if source.exists() {
                if index == self.max_files {
                    std::fs::remove_file(&source)?;
                } else {
                    std::fs::rename(&source, rotated_log_path(&self.path, index + 1))?;
                }
            }
        }
        Ok(())
    }

    fn enforce_retention(&self) -> io::Result<()> {
        let rotated_files = existing_rotated_log_files(&self.path)?;
        remove_expired_rotated_logs(&rotated_files, self.max_age)?;
        remove_excess_rotated_logs(&self.path, self.max_files)
    }
}

impl Write for RotatingLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.rotate_if_needed(buf.len())?;
        let written = self.file.write(buf)?;
        self.current_size = self.current_size.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn rotated_log_path(path: &Path, index: usize) -> PathBuf {
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{file_name}.{index}"))
}

fn retention_max_age(max_age_days: u64) -> Option<Duration> {
    if max_age_days == 0 {
        None
    } else {
        Some(Duration::from_secs(
            max_age_days.saturating_mul(24 * 60 * 60),
        ))
    }
}

fn existing_rotated_log_files(path: &Path) -> io::Result<Vec<(usize, PathBuf, SystemTime)>> {
    let mut files = Vec::new();
    let parent = path.parent().filter(|path| !path.as_os_str().is_empty());
    let parent = parent.unwrap_or_else(|| Path::new("."));
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return Ok(files);
    };
    let prefix = format!("{file_name}.");

    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let entry_path = entry.path();
        let Some(entry_name) = entry_path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(index) = entry_name
            .strip_prefix(&prefix)
            .and_then(|value| value.parse::<usize>().ok())
        else {
            continue;
        };
        let Ok(modified) = entry.metadata()?.modified() else {
            continue;
        };
        files.push((index, entry_path, modified));
    }

    files.sort_by_key(|(index, _, _)| *index);
    Ok(files)
}

fn remove_expired_rotated_logs(
    files: &[(usize, PathBuf, SystemTime)],
    max_age: Option<Duration>,
) -> io::Result<()> {
    let Some(max_age) = max_age else {
        return Ok(());
    };
    remove_expired_rotated_logs_at(files, max_age, SystemTime::now())
}

fn remove_expired_rotated_logs_at(
    files: &[(usize, PathBuf, SystemTime)],
    max_age: Duration,
    now: SystemTime,
) -> io::Result<()> {
    for (_, path, modified) in files {
        if now.duration_since(*modified).is_ok_and(|age| age > max_age) && path.exists() {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn remove_excess_rotated_logs(path: &Path, max_files: usize) -> io::Result<()> {
    if max_files == 0 {
        return Ok(());
    }

    let files = existing_rotated_log_files(path)?;
    for (index, rotated_path, _) in files {
        if index > max_files && rotated_path.exists() {
            std::fs::remove_file(rotated_path)?;
        }
    }
    Ok(())
}

fn init_logging(config: &AppConfig) -> io::Result<()> {
    let filter = EnvFilter::try_new(&config.log_filter).unwrap_or_else(|_| EnvFilter::new("info"));
    let timer = ShanghaiTimer;
    let stdout_layer = fmt::layer()
        .with_timer(timer)
        .with_file(config.log_location)
        .with_line_number(config.log_location);

    if let Some(log_file) = config.log_file.as_deref() {
        let file = RotatingLogWriter::new(log_file, &config.log_rotation, &config.log_retention)?;
        let file_layer = fmt::layer()
            .with_timer(timer)
            .with_ansi(false)
            .with_file(config.log_location)
            .with_line_number(config.log_location)
            .with_writer(std::sync::Mutex::new(file));
        tracing_subscriber::registry()
            .with(filter)
            .with(stdout_layer)
            .with(file_layer)
            .init();
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(stdout_layer)
            .init();
    }

    Ok(())
}

#[tokio::main]
async fn main() {
    let config = AppConfig::load().expect("Failed to load configuration");
    init_logging(&config).expect("Failed to initialize logging");
    tracing::info!("Config: {config}");
    tracing::info!("Logging initialized");
    if let Some(log_file) = config.log_file.as_deref() {
        tracing::info!("File logging enabled: {log_file}");
    }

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
        .iter()
        .map(|origin| {
            origin
                .parse()
                .unwrap_or_else(|e| panic!("Invalid allowed origin `{origin}`: {e}"))
        })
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
            // move keyword to take ownership of variable of `sm_shutdown`
            sm_shutdown.destroy_all().await;
            tracing::info!("All sessions destroyed, shutting down");
        })
        .await
        .expect("Server error");
}

#[cfg(test)]
mod tests {
    use super::{
        format_shanghai_time, open_log_file, remove_expired_rotated_logs_at, RotatingLogWriter,
    };
    use crate::config::{LogRetentionConfig, LogRotationConfig};
    use chrono::TimeZone;
    use std::io::Write;
    use std::time::{Duration, SystemTime};

    #[test]
    fn formats_log_time_as_asia_shanghai() {
        let utc = chrono::Utc
            .with_ymd_and_hms(2026, 5, 15, 1, 23, 19)
            .single()
            .expect("valid utc time");

        assert_eq!(
            format_shanghai_time(utc),
            "2026-05-15T09:23:19.000000+08:00"
        );
    }

    #[test]
    fn open_log_file_creates_parent_directory() {
        let dir =
            std::env::temp_dir().join(format!("sime-asr-tts-log-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("service.log");

        {
            let mut file = open_log_file(&path).expect("open log file");
            file.write_all(b"test log line\n").expect("write log file");
        }

        assert!(path.exists());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn rotating_log_writer_rotates_by_size_and_retains_max_files() {
        let dir = std::env::temp_dir().join(format!(
            "sime-asr-tts-rotation-test-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join("service.log");
        let rotation = LogRotationConfig { max_size_bytes: 10 };
        let retention = LogRetentionConfig {
            max_age_days: 0,
            max_files: 2,
        };

        {
            let mut writer =
                RotatingLogWriter::new(&path, &rotation, &retention).expect("open log writer");
            writer.write_all(b"first line").expect("write first log");
            writer.write_all(b"second line").expect("write second log");
            writer.write_all(b"third line").expect("write third log");
            writer.flush().expect("flush logs");
        }

        assert_eq!(
            std::fs::read_to_string(&path).expect("read active"),
            "third line"
        );
        assert_eq!(
            std::fs::read_to_string(path.with_file_name("service.log.1")).expect("read .1"),
            "second line"
        );
        assert_eq!(
            std::fs::read_to_string(path.with_file_name("service.log.2")).expect("read .2"),
            "first line"
        );
        assert!(!path.with_file_name("service.log.3").exists());

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_file_name("service.log.1"));
        let _ = std::fs::remove_file(path.with_file_name("service.log.2"));
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn retention_removes_rotated_logs_older_than_max_age() {
        let dir = std::env::temp_dir().join(format!(
            "sime-asr-tts-retention-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&dir).expect("create temp dir");
        let old_path = dir.join("service.log.1");
        let fresh_path = dir.join("service.log.2");
        std::fs::write(&old_path, "old").expect("write old log");
        std::fs::write(&fresh_path, "fresh").expect("write fresh log");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10 * 24 * 60 * 60);
        let files = vec![
            (
                1,
                old_path.clone(),
                now - Duration::from_secs(8 * 24 * 60 * 60),
            ),
            (
                2,
                fresh_path.clone(),
                now - Duration::from_secs(2 * 24 * 60 * 60),
            ),
        ];

        remove_expired_rotated_logs_at(&files, Duration::from_secs(7 * 24 * 60 * 60), now)
            .expect("apply retention");

        assert!(!old_path.exists());
        assert!(fresh_path.exists());

        let _ = std::fs::remove_file(&fresh_path);
        let _ = std::fs::remove_dir(&dir);
    }
}
