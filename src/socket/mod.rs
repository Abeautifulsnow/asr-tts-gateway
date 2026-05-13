/// Socket.IO 事件和数据结构
pub mod audio;

use bytes::Bytes;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub struct SessionIdPayload {
    #[serde(rename = "sessionId")]
    pub session_id: String,
}

#[derive(Debug, Deserialize)]
pub struct SynthesizePayload {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub text: String,
    #[serde(rename = "sentenceId")]
    pub sentence_id: u32,
}

#[derive(Debug, Deserialize)]
pub struct TtsTextChunkPayload {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct TtsSpeakTextPayload {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub text: String,
}

#[derive(Serialize)]
pub struct ErrorEvent {
    pub code: String,
    pub message: String,
}

#[derive(Serialize)]
pub struct SessionStartedEvent {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "fullDuplexAvailable")]
    pub full_duplex_available: bool,
    #[serde(rename = "fullDuplexEnabled")]
    pub full_duplex_enabled: bool,
    pub capabilities: Capabilities,
}

#[derive(Serialize)]
pub struct Capabilities {
    #[serde(rename = "bargeIn")]
    pub barge_in: bool,
    #[serde(rename = "turnTaking")]
    pub turn_taking: bool,
    #[serde(rename = "latencyTracking")]
    pub latency_tracking: bool,
}

/// TTS 音频块事件 — Bytes 字段会被 socketioxide 自动作为二进制附件发送
#[derive(Serialize)]
pub struct AudioChunkEvent {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "sentenceId")]
    pub sentence_id: u32,
    pub audio: Bytes,
}
