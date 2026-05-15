/// Session 管理器
pub mod barge_in;
pub mod turn_taking;
pub mod types;
pub mod voice_session;

pub use types::*;
pub use voice_session::VoiceSession;

use crate::socket::AudioChunkEvent;
use dashmap::DashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::providers::ProviderFactory;
use crate::task::spawn_logged;
use socketioxide::socket::Sid;

fn parse_socket_id(socket_id: &str) -> Option<Sid> {
    match socket_id.parse() {
        Ok(sid) => Some(sid),
        Err(e) => {
            tracing::warn!("Invalid Socket.IO sid `{socket_id}`: {e}");
            None
        }
    }
}

/// Session 管理器：管理所有活跃的语音会话
pub struct SessionManager {
    sessions: DashMap<String, Arc<Mutex<VoiceSession>>>,
    socket_sessions: DashMap<String, String>,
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

        if self.sessions.len() >= self.max_concurrent {
            return Err(crate::error::AppError::SessionLimitReached(
                self.max_concurrent,
            ));
        }

        if self.sessions.contains_key(session_id) {
            tracing::warn!("[{session_id}] Session exists, destroying old one");
            self.destroy_session(session_id).await;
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
                config.asr_sample_rate,
                config.tts_sample_rate,
            )
            .await,
        ));

        // ── TTS 回调 → socket emit ────────────────────────────
        {
            let io = self.io.clone();
            let sid = session_id.to_string();
            let log_sid = sid.clone();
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
                    if let Some(ns) = io.of("/audio") {
                        if let Some(socket) =
                            parse_socket_id(&socket_id).and_then(|sid| ns.get_socket(sid))
                        {
                            socket
                                .emit(
                                    "audio_chunk",
                                    &AudioChunkEvent {
                                        session_id: sid.clone(),
                                        sentence_id,
                                        audio,
                                    },
                                )
                                .ok();
                        }
                    }
                }))
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("[{log_sid}] Register TTS audio callback failed: {e}")
                });
        }
        {
            let io = self.io.clone();
            let sid = session_id.to_string();
            let log_sid = sid.clone();
            let socket_id = socket_id.to_string();
            let guard = session.lock().await;
            guard
                .tts_provider()
                .on_sentence_done(Box::new(move |sentence_id| {
                    if let Some(ns) = io.of("/audio") {
                        if let Some(socket) =
                            parse_socket_id(&socket_id).and_then(|sid| ns.get_socket(sid))
                        {
                            socket
                                .emit(
                                    "audio_done",
                                    &serde_json::json!({
                                        "sessionId": sid, "sentenceId": sentence_id
                                    }),
                                )
                                .ok();
                        }
                    }
                }))
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("[{log_sid}] Register TTS sentence callback failed: {e}")
                });
        }
        {
            let io = self.io.clone();
            let sid = session_id.to_string();
            let log_sid = sid.clone();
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
                    if let Some(ns) = io.of("/audio") {
                        if let Some(socket) =
                            parse_socket_id(&socket_id).and_then(|sid| ns.get_socket(sid))
                        {
                            socket
                                .emit(
                                    "session.done",
                                    &serde_json::json!({
                                        "sessionId": sid
                                    }),
                                )
                                .ok();
                        }
                    }
                }))
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("[{log_sid}] Register TTS done callback failed: {e}")
                });
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let guard = session.lock().await;
            guard
                .tts_provider()
                .on_error(Box::new(move |err| {
                    if let Some(ns) = io.of("/audio") {
                        if let Some(socket) =
                            parse_socket_id(&socket_id).and_then(|sid| ns.get_socket(sid))
                        {
                            socket
                                .emit("error", &crate::error::SocketError::from(&err))
                                .ok();
                        }
                    }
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
                if let Some(ns) = io.of("/audio") {
                    if let Some(socket) =
                        parse_socket_id(&socket_id).and_then(|sid| ns.get_socket(sid))
                    {
                        socket
                            .emit(
                                "transcription",
                                &serde_json::json!({
                                    "sessionId": _sid,
                                    "text": text,
                                    "language": lang.unwrap_or("zh"),
                                    "isFinal": is_final,
                                }),
                            )
                            .ok();
                    }
                }
            }));
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let mut guard = session.lock().await;
            guard.on_turn_state_change(Box::new(move |_sid, state| {
                if let Some(ns) = io.of("/audio") {
                    if let Some(socket) =
                        parse_socket_id(&socket_id).and_then(|sid| ns.get_socket(sid))
                    {
                        socket
                            .emit(
                                "turn_state",
                                &serde_json::json!({
                                    "sessionId": _sid,
                                    "status": state.status,
                                    "currentTurn": state.current_turn,
                                    "isInterrupted": state.is_interrupted,
                                }),
                            )
                            .ok();
                    }
                }
            }));
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let mut guard = session.lock().await;
            guard.on_barge_in_detected(Box::new(move |_sid, timestamp| {
                if let Some(ns) = io.of("/audio") {
                    if let Some(socket) =
                        parse_socket_id(&socket_id).and_then(|sid| ns.get_socket(sid))
                    {
                        socket
                            .emit(
                                "barge_in_detected",
                                &serde_json::json!({
                                    "sessionId": _sid,
                                    "timestamp": timestamp,
                                }),
                            )
                            .ok();
                        socket
                            .emit(
                                "audio_stopped",
                                &serde_json::json!({
                                    "sessionId": _sid,
                                    "remainingSentences": 0,
                                }),
                            )
                            .ok();
                    }
                }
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
                if let Some(ns) = io.of("/audio") {
                    if let Some(socket) =
                        parse_socket_id(&socket_id).and_then(|sid| ns.get_socket(sid))
                    {
                        socket
                            .emit(
                                "audio_start",
                                &serde_json::json!({
                                    "sessionId": _sid,
                                    "sentenceId": sentence_id,
                                }),
                            )
                            .ok();
                    }
                }
            }));
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let mut guard = session.lock().await;
            guard.on_llm_stream(Box::new(move |_sid, text, is_complete| {
                if let Some(ns) = io.of("/audio") {
                    if let Some(socket) =
                        parse_socket_id(&socket_id).and_then(|sid| ns.get_socket(sid))
                    {
                        socket
                            .emit(
                                "llm_stream",
                                &serde_json::json!({
                                    "sessionId": _sid,
                                    "text": text,
                                    "isComplete": is_complete,
                                }),
                            )
                            .ok();
                    }
                }
            }));
        }
        {
            let io = self.io.clone();
            let socket_id = socket_id.to_string();
            let session_for_auto = session.clone();
            let mut guard = session.lock().await;
            guard.on_auto_asr_end(Box::new(move |sid| {
                let io = io.clone();
                let socket_id = socket_id.clone();
                let session = session_for_auto.clone();
                let sid = sid.to_string();
                spawn_logged("session_auto_asr_end", async move {
                    let asr = {
                        let mut guard = session.lock().await;
                        if !guard.is_asr_session_started() {
                            return;
                        }
                        guard.end_asr();
                        guard.asr_provider()
                    };

                    let result = asr.end_session().await;
                    if let Some(ns) = io.of("/audio") {
                        if let Some(socket) =
                            parse_socket_id(&socket_id).and_then(|sid| ns.get_socket(sid))
                        {
                            match result {
                                Ok(result) => {
                                    socket
                                        .emit(
                                            "transcription",
                                            &serde_json::json!({
                                                "sessionId": sid,
                                                "text": result.text,
                                                "language": result.language,
                                                "isFinal": true,
                                            }),
                                        )
                                        .ok();
                                    let mut guard = session.lock().await;
                                    guard.set_asr_result(&result.text);
                                }
                                Err(e) => {
                                    socket
                                        .emit("error", &crate::error::SocketError::from(&e))
                                        .ok();
                                }
                            }
                            socket
                                .emit(
                                    "asr-auto-ended",
                                    &serde_json::json!({
                                        "sessionId": sid
                                    }),
                                )
                                .ok();
                        }
                    }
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
                    if let Some(ns) = io.of("/audio") {
                        if let Some(socket) =
                            parse_socket_id(&socket_id).and_then(|sid| ns.get_socket(sid))
                        {
                            socket
                                .emit("error", &crate::error::SocketError::from(&err))
                                .ok();
                        }
                    }
                }))
                .await
                .unwrap_or_else(|e| tracing::warn!("Register ASR error callback failed: {e}"));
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
