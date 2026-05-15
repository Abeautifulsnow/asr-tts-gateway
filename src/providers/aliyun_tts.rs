/// 阿里云 TTS Provider
/// 连接 wss://dashscope.aliyuncs.com/api-ws/v1/realtime (commit 模式)
///
/// 批量发送策略：首句延迟 50ms，后续 150ms，积累多句后一次性 commit，
/// 与 Node.js 版保持一致的语气连贯性
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::Mutex;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::config::AppConfig;
use crate::providers::tts_text::split_tts_fragments;
use crate::providers::{
    ProviderError, ProviderResult, ProviderState, TtsProvider, TtsSessionConfig,
};
use crate::task::spawn_logged;

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type WsSink = futures_util::stream::SplitSink<WsStream, Message>;
type WsRead = futures_util::stream::SplitStream<WsStream>;

struct PendingSentence {
    sentence_id: u32,
    text: String,
    is_last_fragment: bool,
}

struct Inner {
    ws: Option<WsSink>,
    is_ready: bool,
    is_sending: bool,
    current_voice: String,
    current_instructions: String,
    sample_rate: u32,
    active_sentence_id: Option<u32>,
    active_sentence_is_last_fragment: bool,
    active_sentence_done_emitted: bool,
    sentence_queue: Vec<PendingSentence>,
    current_batch: Vec<u32>,
    is_first_batch: bool,
    batch_timer: Option<tokio::task::JoinHandle<()>>,
    current_request_id: u32,
    active_timer_request_id: Option<u32>,
    // 回调
    audio_chunk_handlers: Vec<Box<dyn Fn(Bytes, u32) + Send + Sync>>,
    sentence_done_handlers: Vec<Box<dyn Fn(u32) + Send + Sync>>,
    session_done_handlers: Vec<Box<dyn Fn() + Send + Sync>>,
    error_handlers: Vec<Box<dyn Fn(ProviderError) + Send + Sync>>,
}

pub struct AliyunTtsProvider {
    api_key: String,
    model: String,
    base_url: String,
    inner: Arc<Mutex<Inner>>,
}

const BATCH_DELAY_FIRST_MS: u64 = 50;
const BATCH_DELAY_FOLLOW_MS: u64 = 150;

impl AliyunTtsProvider {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            api_key: config.dashscope_api_key.clone(),
            model: config.aliyun_tts_model.clone(),
            base_url: config.aliyun_tts_url.clone(),
            inner: Arc::new(Mutex::new(Inner {
                ws: None,
                is_ready: false,
                is_sending: false,
                current_voice: "Cherry".to_string(),
                current_instructions: String::new(),
                sample_rate: 24000,
                active_sentence_id: None,
                active_sentence_is_last_fragment: false,
                active_sentence_done_emitted: false,
                sentence_queue: Vec::new(),
                current_batch: Vec::new(),
                is_first_batch: true,
                batch_timer: None,
                current_request_id: 0,
                active_timer_request_id: None,
                audio_chunk_handlers: Vec::new(),
                sentence_done_handlers: Vec::new(),
                session_done_handlers: Vec::new(),
                error_handlers: Vec::new(),
            })),
        }
    }

    async fn do_connect(&self, inner: &mut Inner) -> ProviderResult<()> {
        Self::ensure_connected(
            inner,
            &self.base_url,
            &self.api_key,
            &self.model,
            &self.inner,
        )
        .await
    }

    /// 静态连接方法，可在 do_connect 和 schedule_batch_flush 中复用
    async fn ensure_connected(
        inner: &mut Inner,
        base_url: &str,
        api_key: &str,
        model: &str,
        inner_arc: &Arc<Mutex<Inner>>,
    ) -> ProviderResult<()> {
        if inner.is_ready && inner.ws.is_some() {
            return Ok(());
        }

        let url = format!("{base_url}?model={model}");
        let mut request = url
            .into_client_request()
            .map_err(|e| ProviderError::config(e.to_string()))?;
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {api_key}").parse().unwrap(),
        );

        let (ws, _) = connect_async(request)
            .await
            .map_err(|e| ProviderError::connect(format!("TTS connect failed: {e}")))?;
        let (ws_write, ws_read) = ws.split();

        inner.ws = Some(ws_write);
        inner.is_ready = true;

        let config = serde_json::json!({
            "type": "session.update",
            "session": {
                "mode": "commit",
                "voice": inner.current_voice,
                "response_format": "pcm",
                "sample_rate": inner.sample_rate,
                "instructions": if inner.current_instructions.is_empty() { None } else { Some(&inner.current_instructions) }
            }
        });

        if let Some(ws) = inner.ws.as_mut() {
            ws.send(Message::Text(config.to_string().into()))
                .await
                .map_err(|e| ProviderError::send(e.to_string()))?;
        }

        let conn_id = inner.current_request_id;
        tracing::info!("Aliyun TTS WebSocket connected");
        Self::spawn_message_loop(inner_arc.clone(), ws_read, conn_id);
        Ok(())
    }

    async fn flush_batch(inner: &Arc<Mutex<Inner>>) -> ProviderResult<()> {
        let mut guard = inner.lock().await;
        if guard.ws.is_none() || !guard.is_ready || guard.is_sending {
            return Ok(());
        }

        if guard.sentence_queue.is_empty() {
            return Ok(());
        }

        // Aliyun commit mode does not expose reliable per-sentence boundaries for
        // multi-sentence batches. Send one sentence at a time to keep sentenceId exact.
        let sentence = guard.sentence_queue.remove(0);
        guard.current_batch = vec![sentence.sentence_id];
        guard.active_sentence_id = Some(sentence.sentence_id);
        guard.active_sentence_is_last_fragment = sentence.is_last_fragment;
        guard.active_sentence_done_emitted = false;
        guard.is_sending = true;
        guard.is_first_batch = false;

        let msg = serde_json::json!({ "type": "input_text_buffer.append", "text": sentence.text });
        let commit = serde_json::json!({ "type": "input_text_buffer.commit" });

        if let Some(ws) = guard.ws.as_mut() {
            ws.send(Message::Text(msg.to_string().into()))
                .await
                .map_err(|e| ProviderError::send(e.to_string()))?;
            ws.send(Message::Text(commit.to_string().into()))
                .await
                .map_err(|e| ProviderError::send(e.to_string()))?;
            tracing::debug!("Committed TTS sentence {}", sentence.sentence_id);
        }

        Ok(())
    }

    /// 启动批量发送定时器（延迟后一次性 commit）
    fn schedule_batch_flush(
        inner: Arc<Mutex<Inner>>,
        base_url: String,
        api_key: String,
        model: String,
        request_id: u32,
    ) -> tokio::task::JoinHandle<()> {
        spawn_logged("aliyun_tts_batch_flush", async move {
            let delay_ms = {
                let guard = inner.lock().await;
                if guard.current_request_id != request_id {
                    return;
                }
                if guard.is_first_batch {
                    BATCH_DELAY_FIRST_MS
                } else {
                    BATCH_DELAY_FOLLOW_MS
                }
            };
            tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;

            // 确保连接已建立（复用 ensure_connected）
            {
                let mut guard = inner.lock().await;
                if guard.current_request_id != request_id {
                    return;
                }
                if let Err(e) =
                    Self::ensure_connected(&mut guard, &base_url, &api_key, &model, &inner).await
                {
                    tracing::error!("TTS reconnect failed: {e}");
                    for cb in &guard.error_handlers {
                        cb(e.clone());
                    }
                    return;
                }
            }
            {
                let guard = inner.lock().await;
                if guard.current_request_id != request_id {
                    return;
                }
            }
            if let Err(e) = Self::flush_batch(&inner).await {
                tracing::error!("TTS flush failed: {e}");
                let guard = inner.lock().await;
                for cb in &guard.error_handlers {
                    cb(e.clone());
                }
            }
            let mut guard = inner.lock().await;
            if guard.active_timer_request_id == Some(request_id) {
                guard.active_timer_request_id = None;
            }
        })
    }

    /// 后台消息接收循环
    fn spawn_message_loop(inner: Arc<Mutex<Inner>>, mut ws_read: WsRead, conn_id: u32) {
        spawn_logged("aliyun_tts_reader", async move {
            loop {
                let msg = ws_read.next().await;

                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let event: serde_json::Value = match serde_json::from_str(&text) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };
                        let event_type = event["type"].as_str().unwrap_or("");
                        tracing::debug!("Aliyun TTS event: {event_type}");

                        match event_type {
                            "response.audio.delta" => {
                                let audio_b64 = event["delta"].as_str().unwrap_or("");
                                let audio_bytes = Bytes::from(
                                    base64::Engine::decode(
                                        &base64::engine::general_purpose::STANDARD,
                                        audio_b64,
                                    )
                                    .unwrap_or_default(),
                                );
                                let guard = inner.lock().await;
                                if guard.current_request_id != conn_id {
                                    continue;
                                }
                                let sid = guard.active_sentence_id.unwrap_or(0);
                                for cb in &guard.audio_chunk_handlers {
                                    cb(audio_bytes.clone(), sid);
                                }
                            }
                            "response.audio.done" => {
                                let mut guard = inner.lock().await;
                                if guard.current_request_id != conn_id {
                                    continue;
                                }
                                let sid = guard.active_sentence_id.unwrap_or(0);
                                if guard.active_sentence_is_last_fragment
                                    && !guard.active_sentence_done_emitted
                                {
                                    guard.active_sentence_done_emitted = true;
                                    for cb in &guard.sentence_done_handlers {
                                        cb(sid);
                                    }
                                }
                            }
                            "response.done" => {
                                let mut guard = inner.lock().await;
                                if guard.current_request_id != conn_id {
                                    continue;
                                }
                                if guard.active_sentence_is_last_fragment
                                    && !guard.active_sentence_done_emitted
                                {
                                    let sid = guard.active_sentence_id.unwrap_or(0);
                                    guard.active_sentence_done_emitted = true;
                                    for cb in &guard.sentence_done_handlers {
                                        cb(sid);
                                    }
                                }
                                guard.is_sending = false;
                                guard.active_sentence_id = None;
                                guard.active_sentence_is_last_fragment = false;
                                guard.active_sentence_done_emitted = false;
                                guard.current_batch.clear();
                                // 如果还有排队的句子，立即 flush
                                if !guard.sentence_queue.is_empty() {
                                    drop(guard);
                                    let _ = Self::flush_batch(&inner).await;
                                }
                            }
                            "session.finished" => {
                                let mut guard = inner.lock().await;
                                if guard.current_request_id != conn_id {
                                    break;
                                }
                                guard.is_sending = false;
                                guard.is_ready = false;
                                guard.ws = None;
                                guard.active_sentence_id = None;
                                guard.active_sentence_is_last_fragment = false;
                                guard.active_sentence_done_emitted = false;
                                for cb in &guard.session_done_handlers {
                                    cb();
                                }
                            }
                            "error" => {
                                let msg = event["error"]["message"]
                                    .as_str()
                                    .unwrap_or("Unknown TTS error");
                                tracing::error!("Aliyun TTS error: {msg}");
                                let mut guard = inner.lock().await;
                                if guard.current_request_id != conn_id {
                                    break;
                                }
                                guard.is_sending = false;
                                guard.ws = None;
                                guard.is_ready = false;
                                guard.active_sentence_id = None;
                                guard.active_sentence_is_last_fragment = false;
                                guard.active_sentence_done_emitted = false;
                                let err = ProviderError::external(msg.to_string());
                                for cb in &guard.error_handlers {
                                    cb(err.clone());
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Binary(data))) => {
                        let guard = inner.lock().await;
                        if guard.current_request_id != conn_id {
                            continue;
                        }
                        let sid = guard.active_sentence_id.unwrap_or(0);
                        for cb in &guard.audio_chunk_handlers {
                            cb(Bytes::copy_from_slice(&data), sid);
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        tracing::debug!("Aliyun TTS WebSocket closed");
                        let mut guard = inner.lock().await;
                        if guard.current_request_id == conn_id {
                            guard.ws = None;
                            guard.is_ready = false;
                            guard.is_sending = false;
                            guard.active_sentence_id = None;
                            guard.active_sentence_is_last_fragment = false;
                            guard.active_sentence_done_emitted = false;
                        }
                        break;
                    }
                    Some(Err(e)) => {
                        tracing::error!("Aliyun TTS WS error: {e}");
                        let mut guard = inner.lock().await;
                        if guard.current_request_id == conn_id {
                            guard.ws = None;
                            guard.is_ready = false;
                            guard.is_sending = false;
                            guard.active_sentence_id = None;
                            guard.active_sentence_is_last_fragment = false;
                            guard.active_sentence_done_emitted = false;
                            let err = ProviderError::receive(format!("Aliyun TTS WS error: {e}"));
                            for cb in &guard.error_handlers {
                                cb(err.clone());
                            }
                        }
                        break;
                    }
                    _ => {}
                }
            }
        });
    }
}

#[async_trait]
impl TtsProvider for AliyunTtsProvider {
    async fn init(&self) -> ProviderResult<()> {
        tracing::info!(
            "AliyunTtsProvider initialized: {}, model: {}",
            self.base_url,
            self.model
        );
        Ok(())
    }

    async fn preconnect(&self) -> ProviderResult<()> {
        let mut inner = self.inner.lock().await;
        self.do_connect(&mut inner).await
    }

    async fn configure(&self, config: &TtsSessionConfig) -> ProviderResult<()> {
        let voice = config.voice.clone();
        let instructions = config.instructions.clone().unwrap_or_default();
        let sample_rate = if config.sample_rate > 0 {
            config.sample_rate
        } else {
            24000
        };
        let mut guard = self.inner.lock().await;
        let changed = guard.current_voice != voice
            || guard.current_instructions != instructions
            || guard.sample_rate != sample_rate;
        guard.current_voice = voice;
        guard.current_instructions = instructions;
        guard.sample_rate = sample_rate;
        if changed && guard.ws.is_some() {
            tracing::debug!("TTS config changed, closing TTS connection");
            guard.current_request_id += 1;
            guard.ws = None;
            guard.is_ready = false;
            guard.is_sending = false;
            guard.active_sentence_id = None;
            guard.active_sentence_is_last_fragment = false;
            guard.active_sentence_done_emitted = false;
        }
        Ok(())
    }

    async fn start_sentence(&self, sentence_id: u32, text: &str) -> ProviderResult<()> {
        let inner = self.inner.clone();
        let base_url = self.base_url.clone();
        let api_key = self.api_key.clone();
        let model = self.model.clone();
        let fragments = split_tts_fragments(text);
        if fragments.is_empty() {
            return Ok(());
        }

        let request_id = {
            let mut guard = inner.lock().await;
            // 仅在 TTS 完全空闲（无活跃连接、无发送中、无排队）时递增 request_id，
            // 使得同一批次的多个 fragment 共享同一 request_id，
            // 避免 batch flush 定时器因 request_id 不匹配而提前退出。
            if guard.active_timer_request_id.is_none()
                && guard.ws.is_none()
                && !guard.is_ready
                && !guard.is_sending
                && guard.sentence_queue.is_empty()
            {
                guard.current_request_id += 1;
            }
            guard.current_request_id
        };

        // 取消旧的定时器
        {
            let mut guard = inner.lock().await;
            if let Some(timer) = guard.batch_timer.take() {
                timer.abort();
            }
            guard.active_timer_request_id = Some(request_id);
            let last_idx = fragments.len() - 1;
            for (idx, fragment) in fragments.into_iter().enumerate() {
                guard.sentence_queue.push(PendingSentence {
                    sentence_id,
                    text: fragment,
                    is_last_fragment: idx == last_idx,
                });
            }
        }

        // 启动延迟批量定时器
        let handle =
            Self::schedule_batch_flush(inner.clone(), base_url, api_key, model, request_id);
        let mut guard = inner.lock().await;
        guard.batch_timer = Some(handle);
        guard.active_timer_request_id = Some(request_id);
        Ok(())
    }

    async fn end_sentence(&self) -> ProviderResult<()> {
        // 批量模式下由定时器触发统一发送，此处无需操作
        Ok(())
    }

    async fn on_audio_chunk(
        &self,
        callback: Box<dyn Fn(Bytes, u32) + Send + Sync>,
    ) -> ProviderResult<()> {
        let mut guard = self.inner.lock().await;
        guard.audio_chunk_handlers.push(callback);
        Ok(())
    }

    async fn on_sentence_done(
        &self,
        callback: Box<dyn Fn(u32) + Send + Sync>,
    ) -> ProviderResult<()> {
        let mut guard = self.inner.lock().await;
        guard.sentence_done_handlers.push(callback);
        Ok(())
    }

    async fn on_session_done(&self, callback: Box<dyn Fn() + Send + Sync>) -> ProviderResult<()> {
        let mut guard = self.inner.lock().await;
        guard.session_done_handlers.push(callback);
        Ok(())
    }

    async fn on_error(
        &self,
        callback: Box<dyn Fn(ProviderError) + Send + Sync>,
    ) -> ProviderResult<()> {
        let mut guard = self.inner.lock().await;
        guard.error_handlers.push(callback);
        Ok(())
    }

    async fn stop(&self) -> ProviderResult<()> {
        let mut guard = self.inner.lock().await;
        if let Some(timer) = guard.batch_timer.take() {
            timer.abort();
        }
        guard.active_timer_request_id = None;
        guard.sentence_queue.clear();
        guard.current_batch.clear();
        guard.active_sentence_id = None;
        guard.active_sentence_is_last_fragment = false;
        guard.active_sentence_done_emitted = false;
        guard.is_sending = false;
        guard.is_first_batch = true;
        guard.current_request_id += 1;
        if guard.ws.is_some() {
            tracing::debug!("Stop: closing TTS WebSocket");
            guard.ws = None;
            guard.is_ready = false;
        }
        // 触发 session_done 回调，确保 VoiceSession 状态回到 idle
        for cb in &guard.session_done_handlers {
            cb();
        }
        Ok(())
    }

    async fn reset_stale_state(&self) -> ProviderResult<()> {
        Ok(())
    }

    async fn health_check(&self) -> (bool, Option<u64>) {
        if self.api_key.is_empty() {
            return (false, None);
        }
        let start = std::time::Instant::now();
        let url = format!("{}?model={}", self.base_url, self.model);
        let ok = match url.into_client_request() {
            Ok(mut request) => {
                request.headers_mut().insert(
                    "Authorization",
                    format!("Bearer {}", self.api_key).parse().unwrap(),
                );
                match tokio::time::timeout(Duration::from_secs(3), connect_async(request)).await {
                    Ok(Ok((mut ws, _))) => {
                        match tokio::time::timeout(
                            Duration::from_secs(1),
                            ws.send(Message::Close(None)),
                        )
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => {
                                tracing::debug!("Aliyun TTS health check close frame failed: {e}")
                            }
                            Err(_) => tracing::debug!("Aliyun TTS health check close timed out"),
                        }
                        true
                    }
                    Ok(Err(e)) => {
                        tracing::debug!("Aliyun TTS health check connect failed: {e}");
                        false
                    }
                    Err(_) => false,
                }
            }
            Err(_) => false,
        };
        (ok, Some(start.elapsed().as_millis() as u64))
    }

    async fn state(&self) -> ProviderState {
        let guard = self.inner.lock().await;
        if guard.is_sending {
            ProviderState::Streaming
        } else if guard.is_ready {
            ProviderState::Ready
        } else {
            ProviderState::Idle
        }
    }

    async fn destroy(&self) -> ProviderResult<()> {
        let mut guard = self.inner.lock().await;
        if let Some(timer) = guard.batch_timer.take() {
            timer.abort();
        }
        guard.active_timer_request_id = None;
        guard.ws = None;
        guard.is_ready = false;
        guard.is_sending = false;
        guard.sentence_queue.clear();
        guard.current_batch.clear();
        guard.active_sentence_id = None;
        guard.active_sentence_is_last_fragment = false;
        guard.active_sentence_done_emitted = false;
        guard.current_request_id += 1;
        tracing::info!("AliyunTtsProvider destroyed");
        Ok(())
    }
}
