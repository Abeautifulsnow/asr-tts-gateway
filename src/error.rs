use std::fmt;

/// 统一错误类型
#[derive(Debug)]
pub enum AppError {
    SessionNotFound(String),
    SessionLimitReached(usize),
    ProviderError(String),
    AsrError(String),
    TtsError(String),
    ConfigError(String),
    Internal(String),
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AppError::SessionNotFound(id) => write!(f, "Session not found: {id}"),
            AppError::SessionLimitReached(limit) => {
                write!(f, "Max concurrent sessions ({limit}) reached")
            }
            AppError::ProviderError(msg) => write!(f, "Provider error: {msg}"),
            AppError::AsrError(msg) => write!(f, "ASR error: {msg}"),
            AppError::TtsError(msg) => write!(f, "TTS error: {msg}"),
            AppError::ConfigError(msg) => write!(f, "Config error: {msg}"),
            AppError::Internal(msg) => write!(f, "Internal error: {msg}"),
        }
    }
}

impl std::error::Error for AppError {}

/// Socket.IO 事件 payload 中的 error 字段
#[derive(serde::Serialize)]
pub struct SocketError {
    pub code: String,
    pub message: String,
}

impl From<&AppError> for SocketError {
    fn from(err: &AppError) -> Self {
        let code = match err {
            AppError::SessionNotFound(_) => "SESSION_NOT_FOUND",
            AppError::SessionLimitReached(_) => "SESSION_LIMIT_REACHED",
            AppError::ProviderError(_) => "PROVIDER_ERROR",
            AppError::AsrError(_) => "ASR_ERROR",
            AppError::TtsError(_) => "TTS_ERROR",
            AppError::ConfigError(_) => "CONFIG_ERROR",
            AppError::Internal(_) => "INTERNAL_ERROR",
        };
        SocketError {
            code: code.to_string(),
            message: err.to_string(),
        }
    }
}
