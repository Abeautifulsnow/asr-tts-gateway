/// 应用配置，从环境变量加载

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub port: u16,
    pub voice_mode: String,
    pub allowed_origins: String,

    // vLLM
    pub vllm_base_url: String,
    pub vllm_asr_model: String,
    pub vllm_tts_model: String,
    pub vllm_max_concurrent: usize,
    pub vllm_ws_base_url: String,
    pub vllm_ws_path: String,

    // 阿里云
    pub dashscope_api_key: String,
    pub aliyun_asr_model: String,
    pub aliyun_tts_model: String,
    pub aliyun_asr_url: String,
    pub aliyun_tts_url: String,

    // Session
    pub max_concurrent_sessions: usize,
    pub session_idle_timeout_ms: u64,

    // Audio
    pub asr_sample_rate: u32,
    pub tts_sample_rate: u32,
}

impl AppConfig {
    pub fn from_env() -> Self {
        dotenvy::dotenv().ok();

        Self {
            port: env_or("PORT", 9999),
            voice_mode: env_or("VOICE_MODE", "vllm".to_string()),
            allowed_origins: env_or("ALLOWED_ORIGINS", "http://localhost:3000".to_string()),

            vllm_base_url: env_or("VLLM_BASE_URL", "http://localhost:8000".to_string()),
            vllm_asr_model: env_or("VLLM_ASR_MODEL", "Qwen/Qwen3-ASR-1.7B".to_string()),
            vllm_tts_model: env_or(
                "VLLM_TTS_MODEL",
                "Qwen/Qwen3-TTS-12Hz-1.7B-CustomVoice".to_string(),
            ),
            vllm_max_concurrent: env_or("VLLM_MAX_CONCURRENT", 50),
            vllm_ws_base_url: env_or("VLLM_WS_BASE_URL", String::new()),
            vllm_ws_path: env_or("VLLM_WS_PATH", "/v1/audio/speech/stream".to_string()),

            dashscope_api_key: env_or("DASHSCOPE_API_KEY", String::new()),
            aliyun_asr_model: env_or("ALIYUN_ASR_MODEL", "qwen3-asr-flash-realtime".to_string()),
            aliyun_tts_model: env_or(
                "ALIYUN_TTS_MODEL",
                "qwen3-tts-instruct-flash-realtime".to_string(),
            ),
            aliyun_asr_url: env_or(
                "ALIYUN_ASR_URL",
                "wss://dashscope.aliyuncs.com/api-ws/v1/realtime".to_string(),
            ),
            aliyun_tts_url: env_or(
                "ALIYUN_TTS_URL",
                "wss://dashscope.aliyuncs.com/api-ws/v1/realtime".to_string(),
            ),

            max_concurrent_sessions: env_or("MAX_CONCURRENT_SESSIONS", 50),
            session_idle_timeout_ms: env_or("SESSION_IDLE_TIMEOUT_MS", 30000),

            asr_sample_rate: env_or("ASR_SAMPLE_RATE", 16000),
            tts_sample_rate: env_or("TTS_SAMPLE_RATE", 24000),
        }
    }
}

fn env_or<T: std::str::FromStr + std::fmt::Display>(key: &str, default: T) -> T {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            tracing::debug!("Using default for {key}: {default}");
            default
        })
}
