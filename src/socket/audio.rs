/// /audio Socket.IO namespace handler
///
/// 完整数据流回路：
///   客户端 → socket event → Session → Provider → socket emit → 客户端
use std::sync::Arc;

use socketioxide::extract::{Data, SocketRef};

use crate::session::{SessionManager, StartSessionOptions, VoiceSession};
use tokio::sync::Mutex;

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

                    // 会话可能已被空闲回收（idle timeout）。这里用上次 session.start 的参数
                    // 原地重建，让前端「点麦即恢复」，而不是看着正常、底下根本没连接。
                    let session = match sm.get_session(sid_str) {
                        Some(session) => Some(session),
                        None => {
                            tracing::warn!(
                                "[{sid_str}] asr-start for unknown session; attempting to revive from cached start params"
                            );
                            match sm.revive_session(sid_str, &socket.id.to_string()).await {
                                Ok(session) => session,
                                Err(e) => {
                                    tracing::error!("[{sid_str}] Session revive failed: {e}");
                                    emit_error(&socket, "SESSION_START_ERROR", &e.to_string());
                                    return;
                                }
                            }
                        }
                    };

                    let Some(session) = session else {
                        // 没有可用快照（例如服务重启过）：只能请前端重发 session.start。
                        tracing::warn!(
                            "[{sid_str}] asr-start for unknown session and no cached start params"
                        );
                        emit_error(&socket, "SESSION_NOT_FOUND", "Session not found");
                        return;
                    };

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

                    // 重建窗口（两次 provider WS 握手，约 0.5s）内暂存的音频，
                    // 在 ASR 会话就绪后按原顺序补发，避免开头丢字。
                    let pending = sm.take_pending_audio(sid_str);
                    if !pending.is_empty() {
                        tracing::info!(
                            "[{sid_str}] Flushing {} bytes buffered while the session was being revived",
                            pending.len()
                        );
                        {
                            let mut s = session.lock().await;
                            s.append_audio(&pending);
                        }
                        if let Err(e) = asr.send_audio(pending.into()).await {
                            tracing::error!("[{sid_str}] ASR send_audio (buffered) error: {e}");
                        }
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
                    } else {
                        // 这里过去完全静默：音频被丢掉且无日志/事件，前端表现就是
                        // 「说话没反应」。若会话正在被复活，先暂存，等 asr-ready 前补发；
                        // 否则确实只能丢弃。高频路径，限流记一条 warn 供定位。
                        let buffered = sm.buffer_pending_audio(&sid_str, &audio);
                        warn_missing_session(
                            &sid_str,
                            "asr-audio",
                            if buffered {
                                "buffered until the session revival completes"
                            } else {
                                "dropped"
                            },
                        );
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
            None => {
                tracing::warn!("[{sid_str}] asr-end for unknown session (expired or destroyed)");
                emit_error(socket, "SESSION_NOT_FOUND", "Session not found");
            }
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
                    let Some(session) =
                        resolve_session(&socket, &sm, &payload.session_id, "synthesize").await
                    else {
                        return;
                    };
                    let mut s = session.lock().await;
                    // Session.synthesize 内部调用 tts_provider.start_sentence
                    // TTS provider 的 on_audio_chunk 回调会自动 emit audio_chunk
                    // on_sentence_done 回调会自动 emit audio_done
                    if let Err(e) = s.synthesize(&payload.text, payload.sentence_id).await {
                        tracing::error!("[{}] TTS synthesize error: {e}", payload.session_id);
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
                        // 会话已不在：播放本来就已停止，幂等返回 audio_stopped，
                        // 避免前端因为一个错误事件卡在“正在播放”状态。
                        tracing::warn!(
                            "[{sid_str}] stop-synthesis for unknown session; nothing to stop"
                        );
                        socket
                            .emit(
                                "audio_stopped",
                                &serde_json::json!({
                                    "sessionId": sid_str,
                                    "remainingSentences": 0,
                                }),
                            )
                            .ok();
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
                    let Some(session) =
                        resolve_session(&socket, &sm, &payload.session_id, "tts-text-chunk").await
                    else {
                        return;
                    };
                    let mut s = session.lock().await;
                    // feed_text_chunk 内部会自动按句子边界切分并触发 TTS
                    if let Err(e) = s.feed_text_chunk(&payload.text).await {
                        tracing::error!("[{}] TTS text chunk error: {e}", payload.session_id);
                        emit_provider_error(&socket, &e);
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
                    let Some(session) =
                        resolve_session(&socket, &sm, sid_str, "tts-text-end").await
                    else {
                        return;
                    };
                    let mut s = session.lock().await;
                    if let Err(e) = s.flush_text().await {
                        tracing::error!("[{sid_str}] TTS text flush error: {e}");
                        emit_provider_error(&socket, &e);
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
                    let Some(session) =
                        resolve_session(&socket, &sm, &payload.session_id, "tts-speak-text").await
                    else {
                        return;
                    };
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
                        tracing::error!("[{}] TTS speak text error: {e}", payload.session_id);
                        emit_provider_error(&socket, &e);
                        return;
                    }
                    tracing::info!(
                        "[{}] SpeakText: len={}",
                        payload.session_id,
                        payload.text.len()
                    );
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
                            {
                                let mut s = session.lock().await;
                                s.enable_full_duplex();
                            }
                            // 快照同步：复活后仍能恢复全双工（话轮/打断）行为。
                            sm.remember_full_duplex(sid_str);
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

/// `asr-audio` 每秒约 50 帧；会话不存在时不能每帧打日志。
/// 进程级限流到 1 次/秒：足以暴露问题，又不会刷屏。
const MISSING_SESSION_WARN_INTERVAL_MS: u64 = 1_000;

fn should_warn_missing_session(last_warn_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(last_warn_ms) >= MISSING_SESSION_WARN_INTERVAL_MS
}

fn warn_missing_session(session_id: &str, event: &str, detail: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};

    static LAST_WARN_MS: AtomicU64 = AtomicU64::new(0);

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    let last_ms = LAST_WARN_MS.load(Ordering::Relaxed);
    if !should_warn_missing_session(last_ms, now_ms) {
        return;
    }
    if LAST_WARN_MS
        .compare_exchange(last_ms, now_ms, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        tracing::warn!(
            "[{session_id}] {event} for unknown session (expired or destroyed); {detail}"
        );
    }
}

/// 会话可能已被空闲回收（idle timeout）。凡是「按 sessionId 发起动作」的事件，
/// 都先用启动快照原地重建，让前端点播放/点麦都能自愈，而不是收到一个它未必
/// 处理的 SESSION_NOT_FOUND。
async fn resolve_session(
    socket: &SocketRef,
    sm: &SessionManager,
    session_id: &str,
    event: &str,
) -> Option<Arc<Mutex<VoiceSession>>> {
    if let Some(session) = sm.get_session(session_id) {
        return Some(session);
    }

    tracing::warn!(
        "[{session_id}] {event} for unknown session; attempting to revive from cached start params"
    );
    match sm.revive_session(session_id, &socket.id.to_string()).await {
        Ok(Some(session)) => {
            tracing::info!("[{session_id}] Session revived for {event}");
            Some(session)
        }
        Ok(None) => {
            // 没有可用快照（例如服务重启过）：只能请前端重发 session.start。
            tracing::warn!("[{session_id}] {event} for unknown session and no cached start params");
            emit_error(socket, "SESSION_NOT_FOUND", "Session not found");
            None
        }
        Err(e) => {
            tracing::error!("[{session_id}] Session revive failed for {event}: {e}");
            emit_error(socket, "SESSION_START_ERROR", &e.to_string());
            None
        }
    }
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

    #[test]
    fn missing_session_warn_is_rate_limited() {
        assert!(super::should_warn_missing_session(0, 1_000));
        assert!(!super::should_warn_missing_session(10_000, 10_500));
        assert!(super::should_warn_missing_session(10_000, 11_000));
        // 时钟回拨（now < last）不应 panic，也不应重复打日志。
        assert!(!super::should_warn_missing_session(10_000, 9_000));
    }
}
