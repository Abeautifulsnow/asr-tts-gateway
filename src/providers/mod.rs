/// Provider trait 定义与工厂
pub mod aliyun_asr;
pub mod aliyun_tts;
pub mod vllm_asr;
pub mod vllm_tts;

use async_trait::async_trait;
use bytes::Bytes;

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
pub trait AsrProvider: Send + Sync {
    async fn init(&self) -> Result<(), String>;
    async fn preconnect(&self) {}
    /// 配置 ASR 会话参数（语言、采样率等）
    async fn configure(&self, _config: &AsrSessionConfig) {}
    async fn recognize(&self, audio: &[u8], session_id: &str) -> Result<AsrResult, String>;
    async fn start_session(&self, session_id: &str) -> Result<(), String>;
    async fn send_audio(&self, audio: Bytes) -> Result<(), String>;
    async fn end_session(&self) -> Result<AsrResult, String>;
    async fn cancel_session(&self);
    async fn on_interim(&self, _callback: Box<dyn Fn(String) + Send + Sync>) {}
    async fn on_error(&self, _callback: Box<dyn Fn(String) + Send + Sync>) {}
    async fn health_check(&self) -> (bool, Option<u64>);
    async fn destroy(&self);
}

/// TTS Provider trait
#[async_trait]
pub trait TtsProvider: Send + Sync {
    async fn init(&self) -> Result<(), String>;
    async fn preconnect(&self) {}
    /// 配置 TTS 会话参数（voice、task_type、language、ref_audio 等）
    async fn configure(&self, config: &TtsSessionConfig);
    fn start_sentence(&self, sentence_id: u32, text: &str);
    fn end_sentence(&self);
    async fn on_audio_chunk(&self, _callback: Box<dyn Fn(Bytes, u32) + Send + Sync>) {}
    async fn on_sentence_done(&self, _callback: Box<dyn Fn(u32) + Send + Sync>) {}
    async fn on_session_done(&self, _callback: Box<dyn Fn() + Send + Sync>) {}
    fn stop(&self);
    fn reset_stale_state(&self) {}
    async fn health_check(&self) -> (bool, Option<u64>);
    async fn destroy(&self);
}

/// Provider 工厂
pub struct ProviderFactory {
    config: crate::config::AppConfig,
    asr: Option<Box<dyn AsrProvider>>,
    tts: Option<Box<dyn TtsProvider>>,
}

impl ProviderFactory {
    pub fn new(config: &crate::config::AppConfig) -> Self {
        Self {
            config: config.clone(),
            asr: None,
            tts: None,
        }
    }

    pub async fn init_all(&mut self) -> Result<(), String> {
        let asr: Box<dyn AsrProvider> = match self.config.voice_mode.as_str() {
            "aliyun" => Box::new(aliyun_asr::AliyunAsrProvider::new(&self.config)),
            _ => Box::new(vllm_asr::VllmAsrProvider::new(&self.config)),
        };
        let tts: Box<dyn TtsProvider> = match self.config.voice_mode.as_str() {
            "aliyun" => Box::new(aliyun_tts::AliyunTtsProvider::new(&self.config)),
            _ => Box::new(vllm_tts::VllmTtsProvider::new(&self.config)),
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
            _ => Box::new(vllm_asr::VllmAsrProvider::new(&self.config)),
        }
    }

    pub fn create_tts(&self) -> Box<dyn TtsProvider> {
        match self.config.voice_mode.as_str() {
            "aliyun" => Box::new(aliyun_tts::AliyunTtsProvider::new(&self.config)),
            _ => Box::new(vllm_tts::VllmTtsProvider::new(&self.config)),
        }
    }

    pub fn current_mode(&self) -> &str {
        &self.config.voice_mode
    }
}
