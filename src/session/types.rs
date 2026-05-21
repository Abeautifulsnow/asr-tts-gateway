//! Session 相关核心类型
pub type SessionStatus = &'static str;

pub const IDLE: SessionStatus = "idle";
pub const LISTENING: SessionStatus = "listening";
pub const PROCESSING: SessionStatus = "processing";
pub const SPEAKING: SessionStatus = "speaking";

/// 会话开始选项 — 与前端 Socket.IO payload 完全对齐
#[derive(Debug, Clone, serde::Deserialize)]
pub struct StartSessionOptions {
    #[serde(rename = "userId", default = "default_user_id")]
    pub user_id: String,
    /// Optional frontend voice override. Missing/blank values use the active provider's configured default voice.
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(rename = "taskType", default)]
    pub task_type: Option<String>,
    #[serde(rename = "refAudio", default)]
    pub ref_audio: Option<String>,
    #[serde(rename = "refText", default)]
    pub ref_text: Option<String>,
}

fn default_user_id() -> String {
    "anonymous".to_string()
}

fn default_language() -> String {
    "Auto".to_string()
}

/// 话轮状态
#[derive(Debug, Clone, serde::Serialize)]
pub struct TurnState {
    pub status: String,
    #[serde(rename = "currentTurn")]
    pub current_turn: Option<String>,
    #[serde(rename = "isInterrupted")]
    pub is_interrupted: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TurnTakingMetrics {
    #[serde(rename = "totalTurns")]
    pub total_turns: u32,
    #[serde(rename = "interruptCount")]
    pub interrupt_count: u32,
    #[serde(rename = "avgUserTurnDuration")]
    pub avg_user_turn_duration: u64,
    #[serde(rename = "avgAiTurnDuration")]
    pub avg_ai_turn_duration: u64,
}

/// 延迟指标
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct LatencyMetrics {
    #[serde(rename = "asrLatencyMs")]
    pub asr_latency_ms: u64,
    #[serde(rename = "llmFirstTokenLatencyMs")]
    pub llm_first_token_latency_ms: u64,
    #[serde(rename = "ttsFirstChunkLatencyMs")]
    pub tts_first_chunk_latency_ms: u64,
    #[serde(rename = "totalResponseLatencyMs")]
    pub total_response_latency_ms: u64,
}
