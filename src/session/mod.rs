/// Session 管理器
pub mod barge_in;
pub mod turn_taking;
pub mod types;
pub mod voice_session;

pub use types::*;
pub use voice_session::{VoiceSession, VoiceSessionConfig};

use crate::socket::AudioChunkEvent;
use dashmap::DashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::providers::ProviderFactory;
use crate::task::spawn_logged;
use socketioxide::socket::Sid;

const SESSION_CREATE_LOCK_SHARDS: usize = 64;

struct SessionCreateGuards {
    _first: OwnedMutexGuard<()>,
    _second: Option<OwnedMutexGuard<()>>,
}

fn parse_socket_id(socket_id: &str) -> Option<Sid> {
    match socket_id.parse() {
        Ok(sid) => Some(sid),
        Err(e) => {
            tracing::warn!("Invalid Socket.IO sid `{socket_id}`: {e}");
            None
        }
    }
}

fn default_tts_voice_for_mode(config: &crate::config::AppConfig) -> &str {
    match config.voice_mode.as_str() {
        "aliyun" => &config.aliyun_tts_voice,
        _ => &config.vllm_tts_voice,
    }
}

fn emit_to_socket<T: serde::Serialize>(
    io: &socketioxide::SocketIo,
    socket_id: &str,
    event: &str,
    data: &T,
) {
    if let Some(ns) = io.of("/audio") {
        if let Some(socket) = parse_socket_id(socket_id).and_then(|sid| ns.get_socket(sid)) {
            socket.emit(event, data).ok();
        }
    }
}

/// 结束 ASR 会话并触发结果发送 + 关闭事件发送。ASR 结果无论 Socket.IO 是否在线都应当持久化到 Session 中，以便后续查询。
/// 该函数会被多种 ASR 结束场景调用（本地自动结束、VAD 结束、用户手动结束等），因此需要兼顾不同场景下的 Socket.IO 可用性。
/// `send_transcription` 控制是否将最终 ASR 文本发送给前端（silence timeout 场景不发送）。
async fn finish_asr_and_emit(
    session: &Arc<Mutex<VoiceSession>>,
    io: &socketioxide::SocketIo,
    socket_id: &str,
    closed_event: &str,
    send_transcription: bool,
) {
    let (asr, sid) = {
        let mut guard = session.lock().await;
        if !guard.is_asr_session_started() {
            return;
        }
        guard.end_asr();
        (guard.asr_provider(), guard.session_id.clone())
    };

    let result = asr.end_session().await;

    // Always persist ASR result regardless of socket availability
    {
        let mut guard = session.lock().await;
        if let Ok(ref r) = result {
            guard.set_asr_result(&r.text);
        }
    }

    if let Some(ns) = io.of("/audio") {
        if let Some(socket) = parse_socket_id(socket_id).and_then(|s| ns.get_socket(s)) {
            if send_transcription {
                match &result {
                    Ok(r) => {
                        socket
                            .emit(
                                "transcription",
                                &serde_json::json!({
                                    "sessionId": sid,
                                    "text": r.text,
                                    "language": r.language,
                                    "isFinal": true,
                                }),
                            )
                            .ok();
                    }
                    Err(e) => {
                        socket
                            .emit("error", &crate::error::SocketError::from(e))
                            .ok();
                    }
                }
            }
            socket
                .emit(closed_event, &serde_json::json!({ "sessionId": sid }))
                .ok();
            return;
        }
    }
    tracing::warn!("[{sid}] {closed_event}: socket unavailable, ASR result saved locally");
}

fn create_lock_indexes(session_id: &str, socket_id: &str) -> (usize, Option<usize>) {
    let session_index = shard_index(&("session", session_id));
    let socket_index = shard_index(&("socket", socket_id));
    if session_index == socket_index {
        (session_index, None)
    } else if session_index < socket_index {
        (session_index, Some(socket_index))
    } else {
        (socket_index, Some(session_index))
    }
}

fn shard_index<T: Hash>(value: &T) -> usize {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    (hasher.finish() as usize) % SESSION_CREATE_LOCK_SHARDS
}

/// Session 管理器：管理所有活跃的语音会话
pub struct SessionManager {
    sessions: DashMap<String, Arc<Mutex<VoiceSession>>>,
    socket_sessions: DashMap<String, String>,
    create_locks: Vec<Arc<Mutex<()>>>,
    max_concurrent: usize,
    idle_timeout_ms: u64,
    factory: Arc<ProviderFactory>,
    io: socketioxide::SocketIo,
}

impl SessionManager {
    pub fn new(
        max_concurrent: usize,
        idle_timeout_ms: u64,
        factory: Arc<ProviderFactory>,
        io: socketioxide::SocketIo,
    ) -> Self {
        Self {
            sessions: DashMap::new(),
            socket_sessions: DashMap::new(),
            create_locks: (0..SESSION_CREATE_LOCK_SHARDS)
                .map(|_| Arc::new(Mutex::new(())))
                .collect(),
            max_concurrent,
            idle_timeout_ms,
            factory,
            io,
        }
    }

    /// 创建 session 并接通所有 provider 回调 → socket emit 回路
    pub async fn create_session(
        &self,
        session_id: &str,
        socket_id: &str,
        options: StartSessionOptions,
    ) -> Result<Arc<Mutex<VoiceSession>>, crate::error::AppError> {
        if parse_socket_id(socket_id).is_none() {
            return Err(crate::error::AppError::Internal(format!(
                "Invalid Socket.IO sid: {socket_id}"
            )));
        }

        let _create_guard = self.acquire_create_lock(session_id, socket_id).await;
        if let Some(session) = self
            .prepare_create_session_slot(session_id, socket_id)
            .await?
        {
            return Ok(session);
        }

        // 创建 per-session ASR + TTS provider
        let asr: Arc<dyn crate::providers::AsrProvider> = Arc::from(self.factory.create_asr());
        let tts: Arc<dyn crate::providers::TtsProvider> = Arc::from(self.factory.create_tts());

        // 创建 VoiceSession（包含 ASR + TTS）
        let config = self.factory.config();
        let session = Arc::new(Mutex::new(
            VoiceSession::new(
                session_id.to_string(),
                options,
                asr,
                tts,
                VoiceSessionConfig {
                    asr_sample_rate: config.asr_sample_rate,
                    tts_sample_rate: config.tts_sample_rate,
                    default_tts_voice: default_tts_voice_for_mode(config).to_string(),
                    stable_duration_ms: config.asr_stable_duration_ms,
                    silence_timeout_ms: config.asr_silence_timeout_ms,
                    endpoint_silence_ms: config.asr_endpoint_silence_ms,
                    max_utterance_ms: config.asr_max_utterance_ms,
                    energy_threshold: config.asr_energy_threshold,
                },
            )
            .await,
        ));

        // ── TTS 回调 → socket emit ────────────────────────────
        {
            let io = self.io.clone();
            let sid = session_id.to_string();
            let socket_id = socket_id.to_string();
            let session_for_audio = session.clone();
            let guard = session.lock().await;
            guard
                .tts_provider()
                .on_audio_chunk(Box::new(move |audio, sentence_id| {
                    let session = session_for_audio.clone();
                    spawn_logged("session_tts_audio_chunk", async move {
                        let mut guard = session.lock().await;
                        guard.on_tts_audio_chunk();
                    });
                    emit_to_socket(
                        &io,
                        &socket_id,
                        "audio_chunk",
                        &AudioChunkEvent {
                            session_id: sid.clone(),
                            sentence_id,
                            audio,
                        },
                    );
                }))
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("[{session_id}] Register TTS audio callback failed: {e}")
                });
        }
        {
            let io = self.io.clone();
            let sid = session_id.to_string();
            let socket_id = socket_id.to_string();
            let guard = session.lock().await;
            guard
                .tts_provider()
                .on_sentence_done(Box::new(move |sentence_id| {
                    emit_to_socket(
                        &io,
                        &socket_id,
                        "audio_done",
                        &serde_json::json!({
                            "sessionId": sid, "sentenceId": sentence_id
                        }),
                    );
                }))
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("[{session_id}] Register TTS sentence callback failed: {e}")
                });
        }
        {
            let io = self.io.clone();
            let sid = session_id.to_string();
            let socket_id = socket_id.to_string();
            let session_for_done = session.clone();
            let guard = session.lock().await;
            guard
                .tts_provider()
                .on_session_done(Box::new(move || {
                    let session = session_for_done.clone();
                    spawn_logged("session_tts_done", async move {
                        let mut guard = session.lock().await;
                        guard.on_tts_session_done();
                    });
                    emit_to_socket(
                        &io,
                        &socket_id,
                        "session.done",
                        &serde_json::json!({ "sessionId": sid }),
                    );
                }))
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("[{session_id}] Register TTS done callback failed: {e}")
                });
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let guard = session.lock().await;
            guard
                .tts_provider()
                .on_error(Box::new(move |err| {
                    emit_to_socket(
                        &io,
                        &socket_id,
                        "error",
                        &crate::error::SocketError::from(&err),
                    );
                }))
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("[{session_id}] Register TTS error callback failed: {e}")
                });
        }
        {
            let tts = {
                let guard = session.lock().await;
                guard.tts_provider_arc()
            };
            if let Err(e) = tts.preconnect().await {
                tracing::warn!("[{session_id}] TTS preconnect failed: {e}");
            }
        }
        {
            let asr = {
                let guard = session.lock().await;
                guard.asr_provider()
            };
            if let Err(e) = asr.preconnect().await {
                tracing::warn!("[{session_id}] ASR preconnect failed: {e}");
            }
        }

        // ── 注册 session 级回调 → socket emit ──────────────────
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let mut guard = session.lock().await;
            guard.on_transcription(Box::new(move |_sid, text, lang, is_final| {
                emit_to_socket(
                    &io,
                    &socket_id,
                    "transcription",
                    &serde_json::json!({
                        "sessionId": _sid,
                        "text": text,
                        "language": lang.unwrap_or("zh"),
                        "isFinal": is_final,
                    }),
                );
            }));
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let mut guard = session.lock().await;
            guard.on_turn_state_change(Box::new(move |_sid, state| {
                emit_to_socket(
                    &io,
                    &socket_id,
                    "turn_state",
                    &serde_json::json!({
                        "sessionId": _sid,
                        "status": state.status,
                        "currentTurn": state.current_turn,
                        "isInterrupted": state.is_interrupted,
                    }),
                );
            }));
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let mut guard = session.lock().await;
            guard.on_barge_in_detected(Box::new(move |_sid, timestamp| {
                emit_to_socket(
                    &io,
                    &socket_id,
                    "barge_in_detected",
                    &serde_json::json!({
                        "sessionId": _sid,
                        "timestamp": timestamp,
                    }),
                );
                emit_to_socket(
                    &io,
                    &socket_id,
                    "audio_stopped",
                    &serde_json::json!({
                        "sessionId": _sid,
                        "remainingSentences": 0,
                    }),
                );
            }));
        }
        {
            let session_for_barge = session.clone();
            let mut guard = session.lock().await;
            guard.on_barge_action(Box::new(move || {
                let session = session_for_barge.clone();
                spawn_logged("session_barge_action", async move {
                    let mut guard = session.lock().await;
                    if let Err(e) = guard.handle_barge_in().await {
                        tracing::warn!("Barge-in stop failed: {e}");
                    }
                });
            }));
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let mut guard = session.lock().await;
            guard.on_audio_start(Box::new(move |_sid, sentence_id| {
                emit_to_socket(
                    &io,
                    &socket_id,
                    "audio_start",
                    &serde_json::json!({
                        "sessionId": _sid,
                        "sentenceId": sentence_id,
                    }),
                );
            }));
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let mut guard = session.lock().await;
            guard.on_llm_stream(Box::new(move |_sid, text, is_complete| {
                emit_to_socket(
                    &io,
                    &socket_id,
                    "llm_stream",
                    &serde_json::json!({
                        "sessionId": _sid,
                        "text": text,
                        "isComplete": is_complete,
                    }),
                );
            }));
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let session_for_auto = session.clone();
            let mut guard = session.lock().await;
            guard.on_auto_asr_end(Box::new(move |_sid| {
                let io = io.clone();
                let socket_id = socket_id.clone();
                let session = session_for_auto.clone();
                spawn_logged("session_auto_asr_end", async move {
                    finish_asr_and_emit(&session, &io, &socket_id, "asr-auto-ended", true).await;
                });
            }));
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let session_for_silence = session.clone();
            let mut guard = session.lock().await;
            guard.on_silence_timeout(Box::new(move |_sid, reason| {
                let io = io.clone();
                let socket_id = socket_id.clone();
                let session = session_for_silence.clone();
                // 只有「全程没开口」才不回传文本。说过话（endpoint-silence / max-utterance）
                // 必须把 ASR final 交给前端，否则输入框永远收不到识别结果。
                let (closed_event, send_transcription) =
                    if reason == voice_session::SILENCE_REASON_NO_SPEECH {
                        ("asr-silence-timeout", false)
                    } else {
                        ("asr-auto-ended", true)
                    };
                spawn_logged("session_asr_silence_timeout", async move {
                    finish_asr_and_emit(
                        &session,
                        &io,
                        &socket_id,
                        closed_event,
                        send_transcription,
                    )
                    .await;
                });
            }));
        }

        // ── 注册 ASR interim 回调（桥接到 session 的稳定性检测）──
        {
            let s = session.clone();
            let guard = session.lock().await;
            guard
                .asr_provider()
                .on_interim(Box::new(move |text: String| {
                    let s = s.clone();
                    spawn_logged("session_asr_interim", async move {
                        let mut guard = s.lock().await;
                        guard.handle_asr_interim(&text);
                    });
                }))
                .await
                .unwrap_or_else(|e| tracing::warn!("Register ASR interim callback failed: {e}"));
            drop(guard);
        }

        // ── 注册 ASR error 回调 → socket emit ──
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let guard = session.lock().await;
            guard
                .asr_provider()
                .on_error(Box::new(move |err| {
                    emit_to_socket(
                        &io,
                        &socket_id,
                        "error",
                        &crate::error::SocketError::from(&err),
                    );
                }))
                .await
                .unwrap_or_else(|e| tracing::warn!("Register ASR error callback failed: {e}"));
            drop(guard);
        }

        // ── 注册 ASR closed 回调（Aliyun VAD 先于本地 auto-endpoint 结束时触发）──
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let session_for_closed = session.clone();
            let guard = session.lock().await;
            guard
                .asr_provider()
                .on_closed(Box::new(move || {
                    let io = io.clone();
                    let socket_id = socket_id.clone();
                    let session = session_for_closed.clone();
                    spawn_logged("session_asr_closed", async move {
                        finish_asr_and_emit(&session, &io, &socket_id, "asr-closed", true).await;
                    });
                }))
                .await
                .unwrap_or_else(|e| tracing::warn!("Register ASR closed callback failed: {e}"));
            drop(guard);
        }

        // ── 连接全双工内部回调（turn_manager / barge_in → 外部回调）──
        {
            let mut guard = session.lock().await;
            guard.wire_full_duplex_callbacks();
        }

        self.sessions
            .insert(session_id.to_string(), session.clone());
        self.socket_sessions
            .insert(socket_id.to_string(), session_id.to_string());
        tracing::info!("[{session_id}] Session created with all callbacks wired");
        Ok(session)
    }

    async fn prepare_create_session_slot(
        &self,
        session_id: &str,
        socket_id: &str,
    ) -> Result<Option<Arc<Mutex<VoiceSession>>>, crate::error::AppError> {
        // Caller must hold the keyed create lock for this socket/session pair. The destroy calls
        // below intentionally do not acquire create locks again.
        if let Some(existing_session_id) = self
            .socket_sessions
            .get(socket_id)
            .map(|entry| entry.value().clone())
        {
            if existing_session_id == session_id {
                if let Some(session) = self.sessions.get(session_id) {
                    tracing::info!("[{session_id}] Session already exists, reusing");
                    return Ok(Some(session.clone()));
                }
                // Session id in socket_sessions but not in sessions (orphaned), clean up.
                tracing::warn!("[{session_id}] Orphaned socket_session mapping, cleaning up");
                self.socket_sessions.remove(socket_id);
            } else {
                tracing::warn!(
                    "[{existing_session_id}] Socket already has session, destroying old one before creating [{session_id}]"
                );
                self.destroy_session(&existing_session_id).await;
            }
        }

        if self.sessions.contains_key(session_id) {
            tracing::warn!(
                "[{session_id}] Session id already exists for another socket, destroying old one"
            );
            self.destroy_session(session_id).await;
        }

        if self.sessions.len() >= self.max_concurrent {
            return Err(crate::error::AppError::SessionLimitReached(
                self.max_concurrent,
            ));
        }

        Ok(None)
    }

    async fn acquire_create_lock(&self, session_id: &str, socket_id: &str) -> SessionCreateGuards {
        let (first_index, second_index) = create_lock_indexes(session_id, socket_id);
        let first = self.create_locks[first_index].clone().lock_owned().await;
        let second = match second_index {
            Some(index) => Some(self.create_locks[index].clone().lock_owned().await),
            None => None,
        };
        SessionCreateGuards {
            _first: first,
            _second: second,
        }
    }

    pub fn get_session(&self, session_id: &str) -> Option<Arc<Mutex<VoiceSession>>> {
        self.sessions.get(session_id).map(|s| s.clone())
    }

    pub fn has_session(&self, session_id: &str) -> bool {
        self.sessions.contains_key(session_id)
    }

    pub async fn destroy_session(&self, session_id: &str) {
        if let Some((_, session)) = self.sessions.remove(session_id) {
            let guard = session.lock().await;
            guard.destroy().await;
        }
        let stale_socket_ids: Vec<String> = self
            .socket_sessions
            .iter()
            .filter(|entry| entry.value().as_str() == session_id)
            .map(|entry| entry.key().clone())
            .collect();
        for socket_id in stale_socket_ids {
            self.socket_sessions.remove(&socket_id);
        }
        tracing::info!("[{session_id}] Session destroyed");
    }

    pub async fn destroy_socket_session(&self, socket_id: &str) {
        if let Some((_, session_id)) = self.socket_sessions.remove(socket_id) {
            self.destroy_session(&session_id).await;
        }
    }

    pub fn spawn_idle_reaper(self: &Arc<Self>) {
        let sm = self.clone();
        spawn_logged("session_idle_reaper", async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(
                sm.idle_timeout_ms.max(1000),
            ));
            loop {
                interval.tick().await;
                let ids: Vec<String> = sm.sessions.iter().map(|e| e.key().clone()).collect();
                for id in ids {
                    if let Some(session) = sm.get_session(&id) {
                        let is_idle = {
                            let guard = session.lock().await;
                            guard.is_idle_for(sm.idle_timeout_ms)
                        };
                        if is_idle {
                            tracing::info!("[{id}] Session idle timeout, destroying");
                            sm.destroy_session(&id).await;
                        }
                    }
                }
            }
        });
    }

    #[allow(dead_code)]
    pub fn active_count(&self) -> usize {
        self.sessions.len()
    }

    pub async fn destroy_all(&self) {
        let ids: Vec<String> = self.sessions.iter().map(|e| e.key().clone()).collect();
        for id in ids {
            self.destroy_session(&id).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::providers::ProviderFactory;
    use crate::providers::{
        AsrProvider, AsrResult, ProviderResult, ProviderState, TtsProvider, TtsSessionConfig,
    };
    use async_trait::async_trait;
    use bytes::Bytes;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Barrier;

    struct FakeAsrProvider;

    #[async_trait]
    impl AsrProvider for FakeAsrProvider {
        async fn init(&self) -> ProviderResult<()> {
            Ok(())
        }

        async fn recognize(&self, _audio: &[u8], _session_id: &str) -> ProviderResult<AsrResult> {
            Ok(AsrResult {
                text: String::new(),
                language: Some("zh".to_string()),
                emotion: None,
            })
        }

        async fn start_session(&self, _session_id: &str) -> ProviderResult<()> {
            Ok(())
        }

        async fn send_audio(&self, _audio: Bytes) -> ProviderResult<()> {
            Ok(())
        }

        async fn end_session(&self) -> ProviderResult<AsrResult> {
            self.recognize(&[], "test").await
        }

        async fn cancel_session(&self) -> ProviderResult<()> {
            Ok(())
        }

        async fn health_check(&self) -> (bool, Option<u64>) {
            (true, Some(0))
        }

        async fn state(&self) -> ProviderState {
            ProviderState::Ready
        }

        async fn destroy(&self) -> ProviderResult<()> {
            Ok(())
        }
    }

    struct FakeTtsProvider;

    #[async_trait]
    impl TtsProvider for FakeTtsProvider {
        async fn init(&self) -> ProviderResult<()> {
            Ok(())
        }

        async fn configure(&self, _config: &TtsSessionConfig) -> ProviderResult<()> {
            Ok(())
        }

        async fn start_sentence(&self, _sentence_id: u32, _text: &str) -> ProviderResult<()> {
            Ok(())
        }

        async fn end_sentence(&self) -> ProviderResult<()> {
            Ok(())
        }

        async fn stop(&self) -> ProviderResult<()> {
            Ok(())
        }

        async fn health_check(&self) -> (bool, Option<u64>) {
            (true, Some(0))
        }

        async fn state(&self) -> ProviderState {
            ProviderState::Ready
        }

        async fn destroy(&self) -> ProviderResult<()> {
            Ok(())
        }
    }

    fn test_manager() -> Arc<SessionManager> {
        let config = AppConfig::from_yaml_str("").expect("default config");
        let factory = Arc::new(ProviderFactory::new(&config));
        let (_layer, io) = socketioxide::SocketIo::new_layer();
        Arc::new(SessionManager::new(20, 30_000, factory, io))
    }

    fn start_options() -> StartSessionOptions {
        StartSessionOptions {
            user_id: "u1".to_string(),
            voice: Some("vivian".to_string()),
            instructions: None,
            language: "Auto".to_string(),
            task_type: None,
            ref_audio: None,
            ref_text: None,
        }
    }

    async fn fake_session(session_id: &str) -> Arc<Mutex<VoiceSession>> {
        Arc::new(Mutex::new(
            VoiceSession::new(
                session_id.to_string(),
                start_options(),
                Arc::new(FakeAsrProvider),
                Arc::new(FakeTtsProvider),
                VoiceSessionConfig {
                    asr_sample_rate: 16000,
                    tts_sample_rate: 24000,
                    default_tts_voice: "vivian".to_string(),
                    stable_duration_ms: 1200,
                    silence_timeout_ms: 8000,
                    endpoint_silence_ms: 0,
                    max_utterance_ms: 0,
                    energy_threshold: 0.01,
                },
            )
            .await,
        ))
    }

    #[test]
    fn default_tts_voice_follows_active_provider_mode() {
        let config = AppConfig::from_yaml_str(
            r#"
server:
  voice_mode: aliyun
vllm:
  tts_voice: vllm-default
aliyun:
  tts_voice: aliyun-default
"#,
        )
        .expect("parse config");
        assert_eq!(default_tts_voice_for_mode(&config), "aliyun-default");

        let config = AppConfig::from_yaml_str(
            r#"
server:
  voice_mode: vllm
vllm:
  tts_voice: vllm-default
aliyun:
  tts_voice: aliyun-default
"#,
        )
        .expect("parse config");
        assert_eq!(default_tts_voice_for_mode(&config), "vllm-default");

        // Unknown voice_mode falls back to vLLM voice (matches ProviderFactory's default branch).
        let config = AppConfig::from_yaml_str(
            r#"
server:
  voice_mode: unknown
vllm:
  tts_voice: vllm-default
aliyun:
  tts_voice: aliyun-default
"#,
        )
        .expect("parse config");
        assert_eq!(default_tts_voice_for_mode(&config), "vllm-default");
    }

    async fn enter_create_critical_section(
        manager: Arc<SessionManager>,
        session_id: String,
        socket_id: String,
        barrier: Arc<Barrier>,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
    ) {
        barrier.wait().await;
        let _guard = manager.acquire_create_lock(&session_id, &socket_id).await;
        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
        max_active.fetch_max(current, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        active.fetch_sub(1, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn prepare_create_session_slot_reuses_same_socket_session() {
        let manager = test_manager();
        let session = fake_session("session-a").await;
        manager
            .sessions
            .insert("session-a".to_string(), session.clone());
        manager
            .socket_sessions
            .insert("socket-a".to_string(), "session-a".to_string());

        let reused = manager
            .prepare_create_session_slot("session-a", "socket-a")
            .await
            .expect("prepare slot")
            .expect("existing session should be reused");

        assert!(Arc::ptr_eq(&reused, &session));
        assert!(manager.has_session("session-a"));
        assert_eq!(manager.active_count(), 1);
        assert_eq!(
            manager
                .socket_sessions
                .get("socket-a")
                .map(|entry| entry.value().clone()),
            Some("session-a".to_string())
        );
    }

    #[tokio::test]
    async fn prepare_create_session_slot_removes_target_session_owned_by_other_socket() {
        let manager = test_manager();
        manager
            .sessions
            .insert("session-a".to_string(), fake_session("session-a").await);
        manager
            .socket_sessions
            .insert("socket-old".to_string(), "session-a".to_string());

        let result = manager
            .prepare_create_session_slot("session-a", "socket-new")
            .await
            .expect("prepare slot");

        assert!(result.is_none());
        assert!(!manager.has_session("session-a"));
        assert!(manager.socket_sessions.get("socket-old").is_none());
        assert_eq!(manager.active_count(), 0);
    }

    #[tokio::test]
    async fn create_lock_serializes_same_socket_id() {
        let manager = test_manager();
        let barrier = Arc::new(Barrier::new(4));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();

        for index in 0..4 {
            tasks.push(tokio::spawn(enter_create_critical_section(
                manager.clone(),
                format!("session-{index}"),
                "socket-a".to_string(),
                barrier.clone(),
                active.clone(),
                max_active.clone(),
            )));
        }

        for task in tasks {
            task.await.expect("create task should not panic");
        }

        assert_eq!(max_active.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn create_lock_serializes_same_session_id() {
        let manager = test_manager();
        let barrier = Arc::new(Barrier::new(4));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();

        for index in 0..4 {
            tasks.push(tokio::spawn(enter_create_critical_section(
                manager.clone(),
                "session-a".to_string(),
                format!("socket-{index}"),
                barrier.clone(),
                active.clone(),
                max_active.clone(),
            )));
        }

        for task in tasks {
            task.await.expect("create task should not panic");
        }

        assert_eq!(max_active.load(Ordering::SeqCst), 1);
    }
}
