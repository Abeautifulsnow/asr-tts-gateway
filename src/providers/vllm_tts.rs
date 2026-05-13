/// vLLM TTS Provider
/// 使用 vLLM Omni WebSocket 流式 API
///
/// 设计要点（与原 TS 版一致）：
/// - 持久 WebSocket 连接：逐句发送 input.text，不在每句后发 input.done
/// - input.done 仅在 stop() 时发送，使整轮对话在同一 TTS session 内完成
/// - 通过 sentence_id_map 将 vLLM 的 sentence_index 映射回调用方的 sentenceId
/// - 延迟批量提交：首句 50ms 窗口，后续 150ms，保证语气一致性
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::Mutex;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use crate::config::AppConfig;
use crate::providers::{TtsProvider, TtsSessionConfig};
use crate::task::spawn_logged;

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type WsSink = futures_util::stream::SplitSink<WsStream, Message>;
type WsRead = futures_util::stream::SplitStream<WsStream>;

struct PendingSentence {
    sentence_id: u32,
    text: String,
}

struct Inner {
    ws: Option<WsSink>,
    is_connected: bool,
    is_connecting: bool,
    current_voice: String,
    current_instructions: String,
    task_type: String,
    language: String,
    ref_audio: Option<String>,
    ref_text: Option<String>,

    // sentence index 映射：vLLM 返回的 sentence_index → 调用方的 sentence_id
    sentence_id_map: Vec<u32>,
    current_sentence_index: usize,
    pending_sentences: Vec<PendingSentence>,
    input_done_sent: bool,
    // 请求追踪：stop() 后递增，过滤旧请求的音频
    current_request_id: u32,
    // 批量发送定时器
    batch_timer: Option<tokio::task::JoinHandle<()>>,
    is_first_batch: bool,

    // 回调
    audio_chunk_handlers: Vec<Box<dyn Fn(Bytes, u32) + Send + Sync>>,
    sentence_done_handlers: Vec<Box<dyn Fn(u32) + Send + Sync>>,
    session_done_handlers: Vec<Box<dyn Fn() + Send + Sync>>,
}

pub struct VllmTtsProvider {
    base_url: String,
    model: String,
    inner: Arc<Mutex<Inner>>,
}

// 批量窗口常量
const BATCH_DELAY_FIRST_MS: u64 = 50;
const BATCH_DELAY_FOLLOW_MS: u64 = 150;

impl VllmTtsProvider {
    pub fn new(config: &AppConfig) -> Self {
        let ws_url = if config.vllm_ws_base_url.is_empty() {
            config.vllm_base_url.replace("http", "ws") + &config.vllm_ws_path
        } else {
            config.vllm_ws_base_url.clone() + &config.vllm_ws_path
        };
        Self {
            base_url: ws_url,
            model: config.vllm_tts_model.clone(),
            inner: Arc::new(Mutex::new(Inner {
                ws: None,
                is_connected: false,
                is_connecting: false,
                current_voice: "vivian".to_string(),
                current_instructions: String::new(),
                task_type: "CustomVoice".to_string(),
                language: "Auto".to_string(),
                ref_audio: None,
                ref_text: None,
                sentence_id_map: Vec::new(),
                current_sentence_index: 0,
                pending_sentences: Vec::new(),
                input_done_sent: false,
                current_request_id: 0,
                batch_timer: None,
                is_first_batch: true,
                audio_chunk_handlers: Vec::new(),
                sentence_done_handlers: Vec::new(),
                session_done_handlers: Vec::new(),
            })),
        }
    }

    async fn ensure_connected(
        inner: &Arc<Mutex<Inner>>,
        base_url: &str,
        model: &str,
    ) -> Result<(), String> {
        loop {
            let mut guard = inner.lock().await;
            if guard.is_connected && guard.ws.is_some() {
                return Ok(());
            }
            if !guard.is_connecting {
                guard.is_connecting = true;
                break;
            }
            drop(guard);
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        }

        let url = format!("{base_url}?model={model}");
        let (ws, _) = match connect_async(&url).await {
            Ok(ws) => ws,
            Err(e) => {
                let mut guard = inner.lock().await;
                guard.is_connecting = false;
                return Err(format!("vLLM TTS connect failed: {e}"));
            }
        };
        let (ws_write, ws_read) = ws.split();

        // 发送 session.config
        let config_msg = {
            let guard = inner.lock().await;
            let mut config_msg = serde_json::json!({
                "type": "session.config",
                "voice": guard.current_voice,
                "task_type": guard.task_type,
                "language": guard.language,
                "split_granularity": "sentence",
                "stream_audio": true,
                "response_format": "pcm"
            });
            // Base 模式下传递参考音频用于声音克隆
            if guard.task_type == "Base" {
                if let Some(ref ref_audio) = guard.ref_audio {
                    config_msg["ref_audio"] = serde_json::json!(ref_audio);
                }
                if let Some(ref ref_text) = guard.ref_text {
                    config_msg["ref_text"] = serde_json::json!(ref_text);
                }
            }
            // VoiceDesign 模式下 instructions 作为语音描述
            if guard.task_type == "VoiceDesign" && !guard.current_instructions.is_empty() {
                config_msg["voice_description"] = serde_json::json!(guard.current_instructions);
            }
            config_msg
        };

        let mut ws_write = ws_write;
        if let Err(e) = ws_write
            .send(Message::Text(config_msg.to_string().into()))
            .await
        {
            let mut guard = inner.lock().await;
            guard.is_connecting = false;
            return Err(e.to_string());
        }

        let conn_id = {
            let mut guard = inner.lock().await;
            guard.ws = Some(ws_write);
            guard.is_connected = true;
            guard.is_connecting = false;
            guard.input_done_sent = false;
            guard.current_request_id
        };

        tracing::info!("vLLM TTS WebSocket connected");
        Self::spawn_message_loop(inner.clone(), ws_read, conn_id);
        Ok(())
    }

    /// 将 pending sentences 批量发送到 WebSocket
    async fn flush_pending(inner: &Arc<Mutex<Inner>>) -> Result<(), String> {
        let mut guard = inner.lock().await;

        if guard.ws.is_none() || !guard.is_connected || guard.input_done_sent {
            return Ok(());
        }
        if guard.pending_sentences.is_empty() {
            return Ok(());
        }

        // 取出所有待发送句子
        let batch: Vec<_> = guard.pending_sentences.drain(..).collect();

        for s in &batch {
            guard.sentence_id_map.push(s.sentence_id);
            let msg = serde_json::json!({
                "type": "input.text",
                "text": s.text
            });
            if let Some(ws) = guard.ws.as_mut() {
                ws.send(Message::Text(msg.to_string().into()))
                    .await
                    .map_err(|e| e.to_string())?;
            }
            tracing::debug!(
                "vLLM TTS: sent sentence {}: \"{}\"",
                s.sentence_id,
                &s.text[..s.text.len().min(40)]
            );
        }

        guard.is_first_batch = false;
        Ok(())
    }

    /// 启动消息接收循环（在后台任务中运行）
    fn spawn_message_loop(inner: Arc<Mutex<Inner>>, mut ws_read: WsRead, conn_id: u32) {
        spawn_logged("vllm_tts_reader", async move {
            loop {
                let msg = ws_read.next().await;

                match msg {
                    Some(Ok(Message::Text(text))) => {
                        Self::handle_text_message(&inner, &text, conn_id).await;
                    }
                    Some(Ok(Message::Binary(data))) => {
                        // 二进制音频数据
                        let guard = inner.lock().await;
                        if guard.current_request_id != conn_id {
                            continue;
                        }
                        let sentence_id = guard
                            .sentence_id_map
                            .get(guard.current_sentence_index)
                            .copied()
                            .unwrap_or(guard.current_sentence_index as u32);
                        for cb in &guard.audio_chunk_handlers {
                            cb(Bytes::copy_from_slice(&data), sentence_id);
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        tracing::debug!("[conn {conn_id}] vLLM TTS WebSocket closed");
                        let mut guard = inner.lock().await;
                        if guard.current_request_id == conn_id {
                            guard.ws = None;
                            guard.is_connected = false;
                        }
                        break;
                    }
                    Some(Err(e)) => {
                        tracing::error!("[conn {conn_id}] vLLM TTS WS error: {e}");
                        let mut guard = inner.lock().await;
                        if guard.current_request_id == conn_id {
                            guard.ws = None;
                            guard.is_connected = false;
                        }
                        break;
                    }
                    None => {
                        // 连接断开
                        let mut guard = inner.lock().await;
                        if guard.current_request_id == conn_id {
                            guard.ws = None;
                            guard.is_connected = false;
                        }
                        break;
                    }
                    _ => {}
                }
            }
        });
    }

    async fn handle_text_message(inner: &Arc<Mutex<Inner>>, text: &str, conn_id: u32) {
        let event: serde_json::Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(_) => return,
        };

        let event_type = event["type"].as_str().unwrap_or("");
        tracing::debug!("[conn {conn_id}] vLLM TTS event: {event_type}");

        match event_type {
            "audio.start" => {
                let idx = event["sentence_index"].as_u64().unwrap_or(0) as usize;
                let mut guard = inner.lock().await;
                if guard.current_request_id != conn_id {
                    return;
                }
                guard.current_sentence_index = idx;
            }
            "audio.done" => {
                let idx = event["sentence_index"].as_u64().unwrap_or(0) as usize;
                let guard = inner.lock().await;
                if guard.current_request_id != conn_id {
                    return;
                }
                let sentence_id = guard
                    .sentence_id_map
                    .get(idx)
                    .copied()
                    .unwrap_or(idx as u32);
                for cb in &guard.sentence_done_handlers {
                    cb(sentence_id);
                }
            }
            "session.done" => {
                let mut guard = inner.lock().await;
                if guard.current_request_id != conn_id {
                    return;
                }
                guard.sentence_id_map.clear();
                guard.current_sentence_index = 0;
                for cb in &guard.session_done_handlers {
                    cb();
                }
                guard.ws = None;
                guard.is_connected = false;
            }
            "error" => {
                let msg = event["error"].as_str().unwrap_or("Unknown vLLM TTS error");
                tracing::error!("[conn {conn_id}] vLLM TTS error: {msg}");
            }
            _ => {}
        }
    }
}

#[async_trait]
impl TtsProvider for VllmTtsProvider {
    async fn init(&self) -> Result<(), String> {
        tracing::info!(
            "VllmTtsProvider initialized: {}, model: {}",
            self.base_url,
            self.model
        );
        Ok(())
    }

    async fn preconnect(&self) {
        if let Err(e) = Self::ensure_connected(&self.inner, &self.base_url, &self.model).await {
            tracing::warn!("vLLM TTS preconnect failed: {e}");
        }
    }

    async fn configure(&self, config: &TtsSessionConfig) {
        let voice = config.voice.clone();
        let instructions = config.instructions.clone().unwrap_or_default();
        let task_type = config
            .task_type
            .clone()
            .unwrap_or_else(|| "CustomVoice".to_string());
        let language = config.language.clone();
        let ref_audio = config.ref_audio.clone();
        let ref_text = config.ref_text.clone();
        let mut guard = self.inner.lock().await;
        let changed = guard.current_voice != voice
            || guard.current_instructions != instructions
            || guard.task_type != task_type
            || guard.language != language;
        guard.current_voice = voice;
        guard.current_instructions = instructions;
        guard.task_type = task_type;
        guard.language = language;
        guard.ref_audio = ref_audio;
        guard.ref_text = ref_text;
        if changed && guard.ws.is_some() {
            tracing::debug!("TTS config changed, closing vLLM TTS connection");
            guard.ws = None;
            guard.is_connected = false;
            guard.input_done_sent = false;
            guard.current_request_id += 1;
        }
    }

    fn start_sentence(&self, sentence_id: u32, text: &str) {
        let inner = self.inner.clone();
        let base_url = self.base_url.clone();
        let model = self.model.clone();
        let text = text.to_string();

        spawn_logged("vllm_tts_start_sentence", async move {
            // 如果之前发过 input.done，需要重连
            {
                let guard = inner.lock().await;
                if guard.input_done_sent {
                    drop(guard);
                    let mut guard = inner.lock().await;
                    guard.ws = None;
                    guard.is_connected = false;
                    guard.input_done_sent = false;
                }
            }

            // 加入待发送队列
            {
                let mut guard = inner.lock().await;
                guard
                    .pending_sentences
                    .push(PendingSentence { sentence_id, text });
            }

            // 确保已连接
            if let Err(e) = Self::ensure_connected(&inner, &base_url, &model).await {
                tracing::error!("vLLM TTS ensure_connected failed: {e}");
                return;
            }

            // 延迟批量发送，并保存 handle 以便 stop/destroy 取消
            let mut guard = inner.lock().await;
            if let Some(timer) = guard.batch_timer.take() {
                timer.abort();
            }
            let delay = if guard.is_first_batch {
                BATCH_DELAY_FIRST_MS
            } else {
                BATCH_DELAY_FOLLOW_MS
            };
            let flush_inner = inner.clone();
            guard.batch_timer = Some(spawn_logged("vllm_tts_batch_flush", async move {
                tokio::time::sleep(tokio::time::Duration::from_millis(delay)).await;
                if let Err(e) = Self::flush_pending(&flush_inner).await {
                    tracing::error!("vLLM TTS flush failed: {e}");
                }
            }));
        });
    }

    fn end_sentence(&self) {
        // 批量模式下由定时器触发统一发送，此处无需操作
    }

    async fn on_audio_chunk(&self, callback: Box<dyn Fn(Bytes, u32) + Send + Sync>) {
        let mut guard = self.inner.lock().await;
        guard.audio_chunk_handlers.push(callback);
    }

    async fn on_sentence_done(&self, callback: Box<dyn Fn(u32) + Send + Sync>) {
        let mut guard = self.inner.lock().await;
        guard.sentence_done_handlers.push(callback);
    }

    async fn on_session_done(&self, callback: Box<dyn Fn() + Send + Sync>) {
        let mut guard = self.inner.lock().await;
        guard.session_done_handlers.push(callback);
    }

    fn stop(&self) {
        let inner = self.inner.clone();
        spawn_logged("vllm_tts_stop", async move {
            let mut guard = inner.lock().await;

            // 取消待发送的批量定时器
            if let Some(timer) = guard.batch_timer.take() {
                timer.abort();
            }

            guard.pending_sentences.clear();
            guard.sentence_id_map.clear();
            guard.current_sentence_index = 0;
            guard.is_first_batch = true;
            guard.current_request_id += 1;

            if guard.ws.is_some() && !guard.input_done_sent {
                guard.input_done_sent = true;
                if let Some(ws) = guard.ws.as_mut() {
                    let msg = serde_json::json!({ "type": "input.done" });
                    ws.send(Message::Text(msg.to_string().into())).await.ok();
                    tracing::debug!("vLLM TTS: sent input.done");
                }
            } else {
                // 直接关闭连接，彻底切断旧音频流
                guard.ws = None;
                guard.is_connected = false;
            }
        });
    }

    fn reset_stale_state(&self) {
        // stop() 已通过 input_done_sent 管理，此处无需额外操作
    }

    async fn health_check(&self) -> (bool, Option<u64>) {
        // 检查 vLLM HTTP 健康端点（与 ASR 同一服务）
        let http_url = self
            .base_url
            .replace("ws://", "http://")
            .replace("wss://", "https://");
        // base_url 形如 ws://host:port/v1/audio/speech/stream，取 host:port 部分
        let health_url = if let Some(idx) = http_url.find("/v1/") {
            format!("{}/health", &http_url[..idx])
        } else {
            format!("{}/health", http_url)
        };
        let start = std::time::Instant::now();
        let client = reqwest::Client::new();
        let ok = client
            .get(&health_url)
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .map(|resp| resp.status().is_success())
            .unwrap_or(false);
        (ok, Some(start.elapsed().as_millis() as u64))
    }

    async fn destroy(&self) {
        let mut guard = self.inner.lock().await;
        if let Some(timer) = guard.batch_timer.take() {
            timer.abort();
        }
        guard.ws = None;
        guard.is_connected = false;
        guard.is_connecting = false;
        guard.pending_sentences.clear();
        guard.sentence_id_map.clear();
        tracing::info!("VllmTtsProvider destroyed");
    }
}
