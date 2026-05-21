/// /audio Socket.IO namespace handler
///
/// 完整数据流回路：
///   客户端 → socket event → Session → Provider → socket emit → 客户端
use std::sync::Arc;

use socketioxide::extract::{Data, SocketRef};

use crate::session::{SessionManager, StartSessionOptions};

use super::*;

/// 入口：每个新连接执行一次，注册该 socket 的所有事件 handler
pub async fn handle_connection(socket: SocketRef, session_mgr: Arc<SessionManager>) {
    let sid = socket.id.to_string();
    tracing::info!("[{sid}] Client connected to /audio");

    // ── session.start ──────────────────────────────────────────────
    {
        let sm = session_mgr.clone();
        let conn_socket_id = sid.clone();
        socket.on(
            "session.start",
            move |socket: SocketRef, Data(data): Data<serde_json::Value>| {
                let sm = sm.clone();
                let conn_socket_id = conn_socket_id.clone();
                async move {
                    tracing::debug!("[{conn_socket_id}] session.start params: {data}");
                    let session_id = data
                        .get("sessionId")
                        .and_then(|v| v.as_str())
                        .filter(|v| !v.is_empty())
                        .unwrap_or(&conn_socket_id)
                        .to_string();

                    let opts: StartSessionOptions = match serde_json::from_value(data) {
                        Ok(p) => p,
                        Err(e) => {
                            emit_error(&socket, "INVALID_PAYLOAD", &e.to_string());
                            return;
                        }
                    };

                    match sm.create_session(&session_id, &conn_socket_id, opts).await {
                        Ok(_) => {
                            socket
                                .emit(
                                    "session.started",
                                    &SessionStartedEvent {
                                        session_id: session_id.clone(),
                                        full_duplex_available: true,
                                        full_duplex_enabled: false,
                                        capabilities: Capabilities {
                                            barge_in: true,
                                            turn_taking: true,
                                            latency_tracking: true,
                                        },
                                    },
                                )
                                .ok();
                            tracing::info!("[{session_id}] Session started");
                        }
                        Err(e) => {
                            emit_error(&socket, "SESSION_START_ERROR", &e.to_string());
                        }
                    }
                }
            },
        );
    }

    // ── session.end ────────────────────────────────────────────────
    {
        let sm = session_mgr.clone();
        socket.on(
            "session.end",
            move |socket: SocketRef, Data(data): Data<serde_json::Value>| {
                let sm = sm.clone();
                async move {
                    let sid_str = data["sessionId"].as_str().unwrap_or("");
                    if sm.has_session(sid_str) {
                        sm.destroy_session(sid_str).await;
                        socket
                            .emit("session.ended", &serde_json::json!({"sessionId": sid_str}))
                            .ok();
                    } else {
                        emit_error(&socket, "SESSION_NOT_FOUND", "Session not found");
                    }
                }
            },
        );
    }

    // ── asr-start（启动流式识别会话）────────────────────────────────
    {
        let sm = session_mgr.clone();
        socket.on(
            "asr-start",
            move |socket: SocketRef, Data(data): Data<serde_json::Value>| {
                let sm = sm.clone();
                async move {
                    let sid_str = data["sessionId"].as_str().unwrap_or("");
                    match sm.get_session(sid_str) {
                        Some(session) => {
                            let asr = {
                                let mut s = session.lock().await;
                                s.start_asr();
                                s.asr_provider()
                            };

                            if let Err(e) = asr.start_session(sid_str).await {
                                tracing::error!("[{sid_str}] ASR start_session error: {e}");
                                emit_provider_error(&socket, &e);
                                return;
                            }

                            {
                                let mut s = session.lock().await;
                                s.set_asr_session_started();
                            }

                            socket
                                .emit(
                                    "asr-ready",
                                    &serde_json::json!({
                                        "sessionId": sid_str, "mode": "batch"
                                    }),
                                )
                                .ok();
                            tracing::debug!("[{sid_str}] ASR streaming session started");
                        }
                        None => emit_error(&socket, "SESSION_NOT_FOUND", "Session not found"),
                    }
                }
            },
        );
    }

    // ── asr-audio（音频数据 → ASR provider 流式发送）─────────────────
    // Socket.IO binary event: 前端发送 socket.emit('asr-audio', { sessionId }, audioBuffer)
    // socketioxide 将 JSON + binary 组合为 tuple: (serde_json::Value, bytes::Bytes)
    {
        let sm = session_mgr.clone();
        socket.on(
            "asr-audio",
            move |_socket: SocketRef, Data(payload): Data<AsrAudioPayload>| {
                let sm = sm.clone();
                async move {
                    let (sid_str, audio) = match payload.into_parts() {
                        Some(parts) => parts,
                        None => return,
                    };
                    if audio.is_empty() {
                        return;
                    }

                    if let Some(session) = sm.get_session(&sid_str) {
                        let (asr, should_send_to_asr) = {
                            let mut s = session.lock().await;
                            s.append_audio(&audio);
                            (s.asr_provider(), s.is_asr_session_started())
                        };

                        if should_send_to_asr {
                            if let Err(e) = asr.send_audio(audio).await {
                                tracing::error!("[{sid_str}] ASR send_audio error: {e}");
                            }
                        }
                    }
                }
            },
        );
    }

    // ── asr-end（结束识别 → 获取最终文本 → 发送 transcription）──────
    {
        let sm = session_mgr.clone();
        socket.on(
            "asr-end",
            move |socket: SocketRef, Data(data): Data<serde_json::Value>| {
                let sm = sm.clone();
                async move {
                    let sid_str = data["sessionId"].as_str().unwrap_or("");
                    finish_asr_for_session(&socket, &sm, sid_str).await;
                }
            },
        );
    }

    async fn finish_asr_for_session(socket: &SocketRef, sm: &SessionManager, sid_str: &str) {
        match sm.get_session(sid_str) {
            Some(session) => {
                let (audio, asr, asr_started) = {
                    let mut s = session.lock().await;
                    let started = s.is_asr_session_started();
                    s.end_asr();
                    let audio = s.take_asr_audio();
                    let asr = s.asr_provider();
                    (audio, asr, started)
                };

                let result = if asr_started {
                    asr.end_session().await
                } else if !audio.is_empty() {
                    asr.recognize(&audio, sid_str).await
                } else {
                    Ok(crate::providers::AsrResult {
                        text: String::new(),
                        language: Some("zh".to_string()),
                        emotion: None,
                    })
                };

                match result {
                    Ok(result) => {
                        socket
                            .emit(
                                "transcription",
                                &serde_json::json!({
                                    "sessionId": sid_str,
                                    "text": result.text,
                                    "language": result.language,
                                    "isFinal": true,
                                }),
                            )
                            .ok();
                        let mut s = session.lock().await;
                        s.set_asr_result(&result.text);
                    }
                    Err(e) => {
                        tracing::error!("[{sid_str}] ASR final error: {e}");
                        emit_provider_error(socket, &e);
                    }
                }

                socket
                    .emit(
                        "asr-closed",
                        &serde_json::json!({
                            "sessionId": sid_str
                        }),
                    )
                    .ok();
            }
            None => emit_error(socket, "SESSION_NOT_FOUND", "Session not found"),
        }
    }

    // ── synthesize（合成单句 → TTS provider → 音频回调自动 emit）───
    {
        let sm = session_mgr.clone();
        socket.on(
            "synthesize",
            move |socket: SocketRef, Data(data): Data<serde_json::Value>| {
                let sm = sm.clone();
                async move {
                    let payload: SynthesizePayload = match serde_json::from_value(data) {
                        Ok(p) => p,
                        Err(e) => {
                            emit_error(&socket, "INVALID_PAYLOAD", &e.to_string());
                            return;
                        }
                    };
                    match sm.get_session(&payload.session_id) {
                        Some(session) => {
                            let mut s = session.lock().await;
                            // Session.synthesize 内部调用 tts_provider.start_sentence
                            // TTS provider 的 on_audio_chunk 回调会自动 emit audio_chunk
                            // on_sentence_done 回调会自动 emit audio_done
                            if let Err(e) = s.synthesize(&payload.text, payload.sentence_id).await {
                                tracing::error!(
                                    "[{}] TTS synthesize error: {e}",
                                    payload.session_id
                                );
                                emit_provider_error(&socket, &e);
                                return;
                            }
                            tracing::debug!(
                                "[{}] Synthesize sentence {}: \"{}\"",
                                payload.session_id,
                                payload.sentence_id,
                                &payload.text[..payload.text.len().min(30)]
                            );
                        }
                        None => emit_error(&socket, "SESSION_NOT_FOUND", "Session not found"),
                    }
                }
            },
        );
    }

    // ── stop-synthesis ─────────────────────────────────────────────
    {
        let sm = session_mgr.clone();
        socket.on(
            "stop-synthesis",
            move |socket: SocketRef, Data(data): Data<serde_json::Value>| {
                let sm = sm.clone();
                async move {
                    let sid_str = data["sessionId"].as_str().unwrap_or("");
                    if let Some(session) = sm.get_session(sid_str) {
                        let mut s = session.lock().await;
                        if let Err(e) = s.stop_synthesis().await {
                            tracing::error!("[{sid_str}] Synthesis stop error: {e}");
                            emit_provider_error(&socket, &e);
                            return;
                        }
                        socket
                            .emit(
                                "audio_stopped",
                                &serde_json::json!({
                                    "sessionId": sid_str,
                                    "remainingSentences": 0,
                                }),
                            )
                            .ok();
                        tracing::debug!("[{sid_str}] Synthesis stopped");
                    } else {
                        emit_error(&socket, "SESSION_NOT_FOUND", "Session not found");
                    }
                }
            },
        );
    }

    // ── tts-text-chunk（流式文本 → 句子分割 → TTS）─────────────────
    {
        let sm = session_mgr.clone();
        socket.on(
            "tts-text-chunk",
            move |socket: SocketRef, Data(data): Data<serde_json::Value>| {
                let sm = sm.clone();
                async move {
                    let payload: TtsTextChunkPayload = match serde_json::from_value(data) {
                        Ok(p) => p,
                        Err(e) => {
                            emit_error(&socket, "INVALID_PAYLOAD", &e.to_string());
                            return;
                        }
                    };
                    match sm.get_session(&payload.session_id) {
                        Some(session) => {
                            let mut s = session.lock().await;
                            // feed_text_chunk 内部会自动按句子边界切分并触发 TTS
                            if let Err(e) = s.feed_text_chunk(&payload.text).await {
                                tracing::error!(
                                    "[{}] TTS text chunk error: {e}",
                                    payload.session_id
                                );
                                emit_provider_error(&socket, &e);
                            }
                        }
                        None => emit_error(&socket, "SESSION_NOT_FOUND", "Session not found"),
                    }
                }
            },
        );
    }

    // ── tts-text-end（文本流结束 → 冲刷剩余）───────────────────────
    {
        let sm = session_mgr.clone();
        socket.on(
            "tts-text-end",
            move |socket: SocketRef, Data(data): Data<serde_json::Value>| {
                let sm = sm.clone();
                async move {
                    let sid_str = data["sessionId"].as_str().unwrap_or("");
                    match sm.get_session(sid_str) {
                        Some(session) => {
                            let mut s = session.lock().await;
                            if let Err(e) = s.flush_text().await {
                                tracing::error!("[{sid_str}] TTS text flush error: {e}");
                                emit_provider_error(&socket, &e);
                            }
                        }
                        None => emit_error(&socket, "SESSION_NOT_FOUND", "Session not found"),
                    }
                }
            },
        );
    }

    // ── tts-speak-text（朗读完整文本）──────────────────────────────
    {
        let sm = session_mgr.clone();
        socket.on(
            "tts-speak-text",
            move |socket: SocketRef, Data(data): Data<serde_json::Value>| {
                let sm = sm.clone();
                async move {
                    let payload: TtsSpeakTextPayload = match serde_json::from_value(data) {
                        Ok(p) => p,
                        Err(e) => {
                            emit_error(&socket, "INVALID_PAYLOAD", &e.to_string());
                            return;
                        }
                    };
                    match sm.get_session(&payload.session_id) {
                        Some(session) => {
                            socket
                                .emit(
                                    "audio_stopped",
                                    &serde_json::json!({
                                        "sessionId": payload.session_id,
                                        "remainingSentences": 0,
                                    }),
                                )
                                .ok();
                            let mut s = session.lock().await;
                            if let Err(e) = s.speak_full_text(&payload.text).await {
                                tracing::error!(
                                    "[{}] TTS speak text error: {e}",
                                    payload.session_id
                                );
                                emit_provider_error(&socket, &e);
                                return;
                            }
                            tracing::info!(
                                "[{}] SpeakText: len={}",
                                payload.session_id,
                                payload.text.len()
                            );
                        }
                        None => emit_error(&socket, "SESSION_NOT_FOUND", "Session not found"),
                    }
                }
            },
        );
    }

    // ── full-duplex.enable ─────────────────────────────────────────
    {
        let sm = session_mgr.clone();
        socket.on(
            "full-duplex.enable",
            move |socket: SocketRef, Data(data): Data<serde_json::Value>| {
                let sm = sm.clone();
                async move {
                    let sid_str = data["sessionId"].as_str().unwrap_or("");
                    match sm.get_session(sid_str) {
                        Some(session) => {
                            let mut s = session.lock().await;
                            s.enable_full_duplex();
                            socket
                                .emit(
                                    "full-duplex.enabled",
                                    &serde_json::json!({
                                        "sessionId": sid_str
                                    }),
                                )
                                .ok();
                        }
                        None => emit_error(&socket, "SESSION_NOT_FOUND", "Session not found"),
                    }
                }
            },
        );
    }

    // ── session.metrics ────────────────────────────────────────────
    {
        let sm = session_mgr.clone();
        socket.on(
            "session.metrics",
            move |socket: SocketRef, Data(data): Data<serde_json::Value>| {
                let sm = sm.clone();
                async move {
                    let sid_str = data["sessionId"].as_str().unwrap_or("");
                    match sm.get_session(sid_str) {
                        Some(session) => {
                            let s = session.lock().await;
                            let state = s.get_turn_state();
                            socket
                                .emit(
                                    "session.metrics",
                                    &serde_json::json!({
                                        "sessionId": sid_str,
                                        "latency": s.get_latency(),
                                        "turnTaking": s.get_turn_metrics(),
                                        "state": state,
                                    }),
                                )
                                .ok();
                        }
                        None => emit_error(&socket, "SESSION_NOT_FOUND", "Session not found"),
                    }
                }
            },
        );
    }

    // ── disconnect ─────────────────────────────────────────────────
    {
        let sm = session_mgr.clone();
        let conn_sid = sid.clone();
        socket.on_disconnect(
            move |_socket: SocketRef, reason: socketioxide::socket::DisconnectReason| {
                let sm = sm.clone();
                let conn_sid = conn_sid.clone();
                async move {
                    tracing::info!("[{conn_sid}] Client disconnected: {reason:?}");
                    sm.destroy_socket_session(&conn_sid).await;
                }
            },
        );
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
enum AsrAudioPayload {
    BinaryTuple(serde_json::Value, bytes::Bytes),
    ObjectBytes {
        #[serde(rename = "sessionId")]
        session_id: String,
        audio: bytes::Bytes,
    },
    ObjectValue {
        #[serde(rename = "sessionId")]
        session_id: String,
        audio: serde_json::Value,
    },
}

impl AsrAudioPayload {
    fn into_parts(self) -> Option<(String, bytes::Bytes)> {
        match self {
            Self::BinaryTuple(data, audio) => data["sessionId"]
                .as_str()
                .map(|sid| (sid.to_string(), audio)),
            Self::ObjectBytes { session_id, audio } => Some((session_id, audio)),
            Self::ObjectValue { session_id, audio } => {
                decode_audio_value(&audio).map(|audio| (session_id, audio))
            }
        }
    }
}

pub(crate) fn decode_audio_value(value: &serde_json::Value) -> Option<bytes::Bytes> {
    if let Some(s) = value.as_str() {
        return base64::Engine::decode(&base64::engine::general_purpose::STANDARD, s)
            .ok()
            .map(bytes::Bytes::from);
    }

    if let Some(arr) = value.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            out.push(item.as_u64()? as u8);
        }
        return Some(bytes::Bytes::from(out));
    }

    if let Some(obj) = value.as_object() {
        if let Some(data) = obj.get("data") {
            return decode_audio_value(data);
        }
        if let Some(buffer) = obj.get("buffer") {
            return decode_audio_value(buffer);
        }
    }

    None
}

fn emit_error(socket: &SocketRef, code: &str, message: &str) {
    socket
        .emit("error", &crate::error::SocketError::new(code, message))
        .ok();
}

fn emit_provider_error(socket: &SocketRef, err: &crate::providers::ProviderError) {
    socket
        .emit("error", &crate::error::SocketError::from(err))
        .ok();
}

#[cfg(test)]
mod tests {
    use super::decode_audio_value;

    #[test]
    fn decodes_base64_audio_value() {
        let value = serde_json::json!("AQID");
        let audio = decode_audio_value(&value).expect("base64 audio");
        assert_eq!(&audio[..], &[1, 2, 3]);
    }

    #[test]
    fn decodes_nested_array_audio_value() {
        let value = serde_json::json!({ "data": [0, 127, 255] });
        let audio = decode_audio_value(&value).expect("array audio");
        assert_eq!(&audio[..], &[0, 127, 255]);
    }

    #[test]
    fn rejects_invalid_audio_value() {
        assert!(decode_audio_value(&serde_json::json!({ "audio": true })).is_none());
    }
}
