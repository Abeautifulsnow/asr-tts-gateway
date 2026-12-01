/// HTTP API 路由
/// GET /voice/health, POST /voice/asr, GET /voice/diagnose, GET /voice/tts
use std::sync::Arc;

use axum::{
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};

use crate::config::AppConfig;
use crate::providers::{ProviderErrorCode, ProviderFactory};

#[derive(Clone)]
struct AppState {
    factory: Arc<ProviderFactory>,
}

pub fn voice_routes(factory: Arc<ProviderFactory>) -> Router {
    let state = AppState { factory };

    Router::new()
        .route("/voice/health", get(health))
        .route("/voice/asr", post(asr))
        .route("/voice/diagnose", get(diagnose))
        .route("/voice/tts", get(tts_info))
        .with_state(state)
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let (asr_ok, asr_lat) = state.factory.get_asr().health_check().await;
    let (tts_ok, tts_lat) = state.factory.get_tts().health_check().await;
    let status = if asr_ok && tts_ok { "ok" } else { "degraded" };

    Json(serde_json::json!({
        "status": status,
        "mode": state.factory.current_mode(),
        "providers": {
            "asr": { "healthy": asr_ok, "latency": asr_lat },
            "tts": { "healthy": tts_ok, "latency": tts_lat },
        }
    }))
}

async fn asr(
    State(state): State<AppState>,
    Json(body): Json<serde_json::Value>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let audio_b64 = body["audio"].as_str().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Missing audio data" })),
        )
    })?;

    let audio = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, audio_b64)
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("Invalid base64: {e}") })),
            )
        })?;

    tracing::info!("ASR request, audio size: {} bytes", audio.len());

    match state.factory.recognize_once(&audio, "http-api").await {
        Ok(result) => Ok(Json(serde_json::json!({
            "text": result.text,
            "language": result.language,
            "emotion": result.emotion,
        }))),
        Err(e) => {
            tracing::error!("ASR error: {e}");
            let status = if e.code() == ProviderErrorCode::Busy {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            Err((
                status,
                Json(serde_json::json!({
                    "error": e.message(),
                    "code": e.code_str(),
                })),
            ))
        }
    }
}

async fn diagnose(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.factory.config();
    let (asr_sample_rate, tts_sample_rate) = audio_sample_rates(config);
    Json(serde_json::json!({
        "healthy": true,
        "config": {
            "mode": state.factory.current_mode(),
            "vllm": {
                "asrBaseUrl": config.vllm_asr_base_url,
                "ttsBaseUrl": config.vllm_tts_base_url,
                "asrModel": config.vllm_asr_model,
                "ttsModel": config.vllm_tts_model,
                "ttsVoice": config.vllm_tts_voice,
                // 前端应在 vllm 模式下只用这里的音色，避免把阿里云音色透传过来。
                "supportedVoices": config.vllm_tts_supported_voices,
                "maxConcurrent": config.vllm_max_concurrent,
            },
            "aliyun": {
                "apiKey": if config.dashscope_api_key.is_empty() { "" } else { "***" },
                "asrModel": config.aliyun_asr_model,
                "ttsModel": config.aliyun_tts_model,
                "ttsVoice": config.aliyun_tts_voice,
                // 与 session 层校验用的是同一份白名单：接口若说"不限"、实际却回退，前端就会被误导。
                "supportedVoices": config.aliyun_tts_supported_voices,
            },
            "session": {
                "maxConcurrent": config.max_concurrent_sessions,
                "idleTimeoutMs": config.session_idle_timeout_ms,
            },
            // 采样率是客户端唯一无法从别处推断的硬约束：错了就是乱码/变声。
            // 放在 diagnose 里，让客户端接入时能自检，而不是去翻 config.yaml。
            "audio": {
                "asrSampleRate": asr_sample_rate,
                "ttsSampleRate": tts_sample_rate,
            },
        },
        "timestamp": chrono::Utc::now().timestamp_millis(),
    }))
}

/// 客户端音频管线必须使用的采样率。
///
/// 抽成纯函数是为了让接口契约被单测直接盯住：这两个值过去只存在于 config.yaml，
/// 客户端只能猜 16k/24k；运维改过 `audio.*` 后，前端不会有任何提示，只会听到变声。
fn audio_sample_rates(config: &AppConfig) -> (u32, u32) {
    (config.asr_sample_rate, config.tts_sample_rate)
}

/// 当前模式生效的（默认音色，白名单）。
///
/// 抽成纯函数是为了让「接口到底返回什么」能被单测直接盯住：这段逻辑曾经和
/// session 层的校验各写一份，接口返回空集、实际却在回退默认音色，前端因此
/// 误以为可以透传任意音色（如 DashScope 的 Cherry）。
fn tts_voice_info(config: &AppConfig) -> (&str, &[String]) {
    if config.voice_mode == "aliyun" {
        (
            &config.aliyun_tts_voice,
            &config.aliyun_tts_supported_voices,
        )
    } else {
        (&config.vllm_tts_voice, &config.vllm_tts_supported_voices)
    }
}

async fn tts_info(State(state): State<AppState>) -> impl IntoResponse {
    let config = state.factory.config();
    let (default_voice, supported_voices) = tts_voice_info(config);

    Json(serde_json::json!({
        "message": "TTS is available via WebSocket (/audio namespace) and HTTP (POST /v1/audio/speech).",
        "mode": state.factory.current_mode(),
        "defaultVoice": default_voice,
        "supportedVoices": supported_voices,
        "modes": ["CustomVoice", "VoiceDesign", "Base"],
        "voices": {
            "CustomVoice": supported_voices,
            "VoiceDesign": "Natural language voice description",
            "Base": "Voice cloning with reference audio",
        },
    }))
}

/// 盯住「接口返回的白名单 == session 实际校验的白名单」。
///
/// 历史上这里对 aliyun 模式返回过空数组，前端因此以为可以透传任意音色
/// （DashScope 的 Cherry），实际每句都会被回退成默认音色。
#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> AppConfig {
        AppConfig::from_yaml_str(yaml).expect("parse config")
    }

    #[test]
    fn audio_sample_rates_default_to_provider_contracts() {
        let config = parse("");
        assert_eq!(audio_sample_rates(&config), (16_000, 24_000));
    }

    #[test]
    fn audio_sample_rates_follow_configured_values() {
        let config = parse(
            r#"
            audio:
              asr_sample_rate: 8000
              tts_sample_rate: 22050
            "#,
        );
        assert_eq!(audio_sample_rates(&config), (8_000, 22_050));
    }

    #[test]
    fn aliyun_mode_exposes_its_own_whitelist() {
        let config = parse(
            r#"
server:
  voice_mode: aliyun
vllm:
  tts_voice: ryan
  tts_supported_voices: [ryan]
"#,
        );

        let (voice, supported) = tts_voice_info(&config);
        assert_eq!(voice, "vivian");
        assert_eq!(supported.len(), 9);
        assert!(supported
            .iter()
            .any(|candidate| candidate.as_str() == voice));
    }

    #[test]
    fn vllm_mode_does_not_leak_the_aliyun_whitelist() {
        let config = parse(
            r#"
server:
  voice_mode: vllm
vllm:
  tts_supported_voices: [vivian, ryan]
aliyun:
  tts_supported_voices: [serena]
"#,
        );

        let (voice, supported) = tts_voice_info(&config);
        assert_eq!(voice, "dylan");
        assert_eq!(
            supported.to_vec(),
            vec!["vivian".to_string(), "ryan".to_string()]
        );
    }

    #[test]
    fn explicit_empty_whitelist_is_reported_as_empty() {
        let config = parse(
            r#"
server:
  voice_mode: aliyun
aliyun:
  tts_supported_voices: []
"#,
        );

        let (_, supported) = tts_voice_info(&config);
        assert!(supported.is_empty());
    }
}
