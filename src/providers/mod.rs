/// Provider trait 定义与工厂
pub mod aliyun_asr;
pub mod aliyun_tts;
pub(crate) mod tts_guard;
pub(crate) mod tts_text;
pub mod vllm_asr;
pub mod vllm_tts;

use async_trait::async_trait;
use bytes::Bytes;
use std::sync::Arc;
use tokio::sync::Semaphore;

/// Provider lifecycle state exposed for session orchestration and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[allow(dead_code)]
pub enum ProviderState {
    Idle,
    Connecting,
    Ready,
    Streaming,
    Stopping,
    Stopped,
    Failed,
}

/// Stable provider error code. These codes are mapped to HTTP/Socket.IO errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ProviderErrorCode {
    Busy,
    Connect,
    Send,
    Receive,
    Timeout,
    Cancelled,
    Config,
    InvalidState,
    External,
    Internal,
}

impl ProviderErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "PROVIDER_BUSY",
            Self::Connect => "PROVIDER_CONNECT_ERROR",
            Self::Send => "PROVIDER_SEND_ERROR",
            Self::Receive => "PROVIDER_RECEIVE_ERROR",
            Self::Timeout => "PROVIDER_TIMEOUT",
            Self::Cancelled => "PROVIDER_CANCELLED",
            Self::Config => "PROVIDER_CONFIG_ERROR",
            Self::InvalidState => "PROVIDER_INVALID_STATE",
            Self::External => "PROVIDER_EXTERNAL_ERROR",
            Self::Internal => "PROVIDER_INTERNAL_ERROR",
        }
    }
}

/// Provider error with a stable code and client-safe message.
#[derive(Debug, Clone)]
pub struct ProviderError {
    code: ProviderErrorCode,
    message: String,
}

impl ProviderError {
    pub fn new(code: ProviderErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorCode::Busy, message)
    }

    pub fn connect(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorCode::Connect, message)
    }

    pub fn send(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorCode::Send, message)
    }

    pub fn receive(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorCode::Receive, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorCode::Timeout, message)
    }

    #[allow(dead_code)]
    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorCode::Cancelled, message)
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorCode::Config, message)
    }

    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorCode::InvalidState, message)
    }

    pub fn external(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorCode::External, message)
    }

    #[allow(dead_code)]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorCode::Internal, message)
    }

    pub fn code(&self) -> ProviderErrorCode {
        self.code
    }

    pub fn code_str(&self) -> &'static str {
        self.code.as_str()
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code_str(), self.message)
    }
}

impl std::error::Error for ProviderError {}

pub type ProviderResult<T> = Result<T, ProviderError>;

/// ASR 识别结果
#[derive(Debug, Clone, serde::Serialize)]
pub struct AsrResult {
    pub text: String,
    pub language: Option<String>,
    pub emotion: Option<String>,
}

/// TTS 会话配置（从 StartSessionOptions 透传）
#[derive(Debug, Clone, Default)]
pub struct TtsSessionConfig {
    pub voice: String,
    pub instructions: Option<String>,
    pub task_type: Option<String>,
    pub language: String,
    pub ref_audio: Option<String>,
    pub ref_text: Option<String>,
    pub sample_rate: u32,
}

/// ASR 会话配置
#[derive(Debug, Clone, Default)]
pub struct AsrSessionConfig {
    pub language: String,
    pub sample_rate: u32,
}

/// ASR Provider trait
#[async_trait]
// `async_trait` expands methods into pinned boxed futures marked `#[must_use]`,
// and `ProviderResult` is already `must_use`; the duplicate cannot be removed
// because it is macro-generated.
#[allow(clippy::double_must_use)]
pub trait AsrProvider: Send + Sync {
    async fn init(&self) -> ProviderResult<()>;
    async fn preconnect(&self) -> ProviderResult<()> {
        Ok(())
    }
    /// 配置 ASR 会话参数（语言、采样率等）
    async fn configure(&self, _config: &AsrSessionConfig) -> ProviderResult<()> {
        Ok(())
    }
    async fn recognize(&self, audio: &[u8], session_id: &str) -> ProviderResult<AsrResult>;
    async fn start_session(&self, session_id: &str) -> ProviderResult<()>;
    async fn send_audio(&self, audio: Bytes) -> ProviderResult<()>;
    async fn end_session(&self) -> ProviderResult<AsrResult>;
    async fn cancel_session(&self) -> ProviderResult<()>;
    async fn on_interim(&self, _callback: Box<dyn Fn(String) + Send + Sync>) -> ProviderResult<()> {
        Ok(())
    }
    async fn on_error(
        &self,
        _callback: Box<dyn Fn(ProviderError) + Send + Sync>,
    ) -> ProviderResult<()> {
        Ok(())
    }
    #[allow(dead_code)]
    async fn on_closed(&self, _callback: Box<dyn Fn() + Send + Sync>) -> ProviderResult<()> {
        Ok(())
    }
    async fn health_check(&self) -> (bool, Option<u64>);
    #[allow(dead_code)]
    async fn state(&self) -> ProviderState;
    async fn destroy(&self) -> ProviderResult<()>;
}

/// TTS Provider trait
#[async_trait]
// See `AsrProvider`: duplicate `#[must_use]` comes from the `async_trait` expansion.
#[allow(clippy::double_must_use)]
pub trait TtsProvider: Send + Sync {
    async fn init(&self) -> ProviderResult<()>;
    async fn preconnect(&self) -> ProviderResult<()> {
        Ok(())
    }
    /// 配置 TTS 会话参数（voice、task_type、language、ref_audio 等）
    async fn configure(&self, config: &TtsSessionConfig) -> ProviderResult<()>;
    async fn start_sentence(&self, sentence_id: u32, text: &str) -> ProviderResult<()>;
    async fn end_sentence(&self) -> ProviderResult<()>;
    async fn finish_input(&self) -> ProviderResult<()> {
        Ok(())
    }
    async fn on_audio_chunk(
        &self,
        _callback: Box<dyn Fn(Bytes, u32) + Send + Sync>,
    ) -> ProviderResult<()> {
        Ok(())
    }
    async fn on_sentence_done(
        &self,
        _callback: Box<dyn Fn(u32) + Send + Sync>,
    ) -> ProviderResult<()> {
        Ok(())
    }
    async fn on_session_done(&self, _callback: Box<dyn Fn() + Send + Sync>) -> ProviderResult<()> {
        Ok(())
    }
    async fn on_error(
        &self,
        _callback: Box<dyn Fn(ProviderError) + Send + Sync>,
    ) -> ProviderResult<()> {
        Ok(())
    }
    async fn stop(&self) -> ProviderResult<()>;
    #[allow(dead_code)]
    async fn reset_stale_state(&self) -> ProviderResult<()> {
        Ok(())
    }
    async fn health_check(&self) -> (bool, Option<u64>);
    #[allow(dead_code)]
    async fn state(&self) -> ProviderState;
    async fn destroy(&self) -> ProviderResult<()>;
}

/// Provider 工厂
pub struct ProviderFactory {
    config: crate::config::AppConfig,
    asr: Option<Box<dyn AsrProvider>>,
    tts: Option<Box<dyn TtsProvider>>,
    vllm_limit: Arc<Semaphore>,
}

impl ProviderFactory {
    pub fn new(config: &crate::config::AppConfig) -> Self {
        Self {
            config: config.clone(),
            asr: None,
            tts: None,
            vllm_limit: Arc::new(Semaphore::new(config.vllm_max_concurrent.max(1))),
        }
    }

    pub async fn init_all(&mut self) -> ProviderResult<()> {
        let asr: Box<dyn AsrProvider> = match self.config.voice_mode.as_str() {
            "aliyun" => Box::new(aliyun_asr::AliyunAsrProvider::new(&self.config)),
            _ => Box::new(vllm_asr::VllmAsrProvider::new(
                &self.config,
                self.vllm_limit.clone(),
            )),
        };
        let tts: Box<dyn TtsProvider> = match self.config.voice_mode.as_str() {
            "aliyun" => Box::new(aliyun_tts::AliyunTtsProvider::new(&self.config)),
            _ => Box::new(vllm_tts::VllmTtsProvider::new(
                &self.config,
                self.vllm_limit.clone(),
            )),
        };
        asr.init().await?;
        tts.init().await?;
        self.asr = Some(asr);
        self.tts = Some(tts);
        Ok(())
    }

    pub fn get_asr(&self) -> &dyn AsrProvider {
        self.asr.as_ref().unwrap().as_ref()
    }

    pub fn get_tts(&self) -> &dyn TtsProvider {
        self.tts.as_ref().unwrap().as_ref()
    }

    pub fn config(&self) -> &crate::config::AppConfig {
        &self.config
    }

    pub fn create_asr(&self) -> Box<dyn AsrProvider> {
        match self.config.voice_mode.as_str() {
            "aliyun" => Box::new(aliyun_asr::AliyunAsrProvider::new(&self.config)),
            _ => Box::new(vllm_asr::VllmAsrProvider::new(
                &self.config,
                self.vllm_limit.clone(),
            )),
        }
    }

    pub fn create_tts(&self) -> Box<dyn TtsProvider> {
        match self.config.voice_mode.as_str() {
            "aliyun" => Box::new(aliyun_tts::AliyunTtsProvider::new(&self.config)),
            _ => Box::new(vllm_tts::VllmTtsProvider::new(
                &self.config,
                self.vllm_limit.clone(),
            )),
        }
    }

    pub fn current_mode(&self) -> &str {
        &self.config.voice_mode
    }

    pub async fn recognize_once(
        &self,
        audio: &[u8],
        session_id: &str,
    ) -> ProviderResult<AsrResult> {
        let asr = self.create_asr();
        asr.init().await?;
        if let Err(e) = asr
            .configure(&AsrSessionConfig {
                language: "Auto".to_string(),
                sample_rate: self.config.asr_sample_rate,
            })
            .await
        {
            let _ = asr.destroy().await;
            return Err(e);
        }
        let result = asr.recognize(audio, session_id).await;
        if let Err(e) = asr.destroy().await {
            tracing::warn!("[{session_id}] ASR one-shot destroy failed: {e}");
        }
        result
    }
}
