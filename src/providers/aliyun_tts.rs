/// 阿里云 TTS Provider
/// 连接 wss://dashscope.aliyuncs.com/api-ws/v1/realtime (commit 模式)
///
/// 发送策略：首句延迟 50ms，后续 150ms，每次提交一个 sentence 以保持 sentenceId 准确；
/// 输入结束后发送 session.finish，让 DashScope 主动结束 realtime session。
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
use crate::providers::tts_guard::AudioDurationGuard;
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
    retries: u32,
}

struct ConnectSnapshot {
    request_id: u32,
    config_generation: u64,
    voice: String,
    instructions: String,
    language: String,
    sample_rate: u32,
    update_event_id: String,
}

struct Inner {
    ws: Option<WsSink>,
    /// Socket 已建立。
    is_ready: bool,
    /// 服务端已确认 `session.update`（收到 `session.updated`）。
    /// 只有 session 就绪后才允许提交文本，否则 DashScope 会静默丢弃。
    session_ready: bool,
    is_sending: bool,
    /// 客户端事件序号，用于生成唯一 `event_id`。
    event_seq: u64,
    /// commit 发送失败后的连续重试次数，提交成功后清零。
    flush_retry_count: u32,
    current_voice: String,
    current_instructions: String,
    /// 会话语言；映射后作为 `language_type` 下发（认不出就省略）。
    current_language: String,
    sample_rate: u32,
    /// 时长护栏倍数（0 = 关闭）与当前句子的护栏状态（只 warn，不打断）。
    duration_guard_ratio: f64,
    duration_guard: Option<AudioDurationGuard>,
    config_generation: u64,
    active_sentence_id: Option<u32>,
    active_sentence_text: Option<String>,
    active_sentence_is_last_fragment: bool,
    active_sentence_done_emitted: bool,
    active_sentence_retries: u32,
    sentence_queue: Vec<PendingSentence>,
    current_batch: Vec<u32>,
    is_first_batch: bool,
    response_activity_timeout: Duration,
    base_url: String,
    api_key: String,
    model: String,
    finish_requested: bool,
    finish_sent: bool,
    batch_timer: Option<tokio::task::JoinHandle<()>>,
    response_watchdog: Option<tokio::task::JoinHandle<()>>,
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
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SENTENCE_RETRIES: u32 = 1;
/// 等待 `session.updated` 的上限。超时后强制视为就绪并 flush，
/// 最坏情况退化到「不等确认」的旧行为，不会永久卡住。
const SESSION_READY_FALLBACK: Duration = Duration::from_millis(300);
/// commit 发送失败的链式重试上限（含首次失败）。
const MAX_FLUSH_RETRIES: u32 = 3;
/// 重试前的等待时间，给对端关闭或网络恢复留出窗口。
const FLUSH_RETRY_DELAY: Duration = Duration::from_millis(150);

impl AliyunTtsProvider {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            api_key: config.dashscope_api_key.clone(),
            model: config.aliyun_tts_model.clone(),
            base_url: config.aliyun_tts_url.clone(),
            inner: Arc::new(Mutex::new(Inner {
                ws: None,
                is_ready: false,
                session_ready: false,
                is_sending: false,
                event_seq: 0,
                flush_retry_count: 0,
                current_voice: config.aliyun_tts_voice.clone(),
                current_instructions: String::new(),
                current_language: String::new(),
                sample_rate: 24000,
                duration_guard_ratio: config.tts_duration_guard_ratio,
                duration_guard: None,
                config_generation: 0,
                active_sentence_id: None,
                active_sentence_text: None,
                active_sentence_is_last_fragment: false,
                active_sentence_done_emitted: false,
                active_sentence_retries: 0,
                sentence_queue: Vec::new(),
                current_batch: Vec::new(),
                is_first_batch: true,
                response_activity_timeout: Duration::from_millis(
                    config.aliyun_tts_response_activity_timeout_ms,
                ),
                base_url: config.aliyun_tts_url.clone(),
                api_key: config.dashscope_api_key.clone(),
                model: config.aliyun_tts_model.clone(),
                finish_requested: false,
                finish_sent: false,
                batch_timer: None,
                response_watchdog: None,
                current_request_id: 0,
                active_timer_request_id: None,
                audio_chunk_handlers: Vec::new(),
                sentence_done_handlers: Vec::new(),
                session_done_handlers: Vec::new(),
                error_handlers: Vec::new(),
            })),
        }
    }

    /// DashScope realtime 要求客户端事件携带唯一 `event_id`。
    /// 缺失时会出现 COMMON_ERROR，或返回 `response.done` 但没有任何 `audio.delta`。
    /// 把会话语言映射成 DashScope 的 `language_type`。
    ///
    /// 协议只接受固定枚举，传未知值会直接报错；因此这里做白名单映射，
    /// 认不出来（包括 `Auto`）就省略该字段，交给服务端默认值，
    /// 不会因为前端换了个语言写法而导致每句 TTS 都 400。
    fn language_type_for(raw: &str) -> Option<&'static str> {
        let normalized = raw.trim().to_ascii_lowercase();
        Some(match normalized.as_str() {
            "zh" | "zh-cn" | "zh_cn" | "chinese" => "Chinese",
            "en" | "en-us" | "english" => "English",
            "ja" | "ja-jp" | "japanese" => "Japanese",
            "ko" | "ko-kr" | "korean" => "Korean",
            "de" | "german" => "German",
            "fr" | "french" => "French",
            "es" | "spanish" => "Spanish",
            "it" | "italian" => "Italian",
            "pt" | "portuguese" => "Portuguese",
            "ru" | "russian" => "Russian",
            _ => return None,
        })
    }

    fn next_event_id(inner: &mut Inner) -> String {
        inner.event_seq = inner.event_seq.wrapping_add(1);
        format!("evt_{}", inner.event_seq)
    }

    /// 是否允许提交下一句：连接已建立、`session.update` 已确认、当前没有在途句子。
    /// 抽成不依赖 `ws` 的纯函数，便于用布尔组合单测。
    fn can_commit_sentence(guard: &Inner) -> bool {
        guard.is_ready && guard.session_ready && !guard.is_sending
    }

    /// 发送失败后恢复队列：句子回到队首，连接状态全部复位。
    /// 不这么做，`is_sending` 会永久为 true，后续 flush 全被挡住。
    fn restore_sentence_after_send_failure(guard: &mut Inner, sentence: PendingSentence) {
        guard.sentence_queue.insert(0, sentence);
        guard.is_sending = false;
        guard.ws = None;
        guard.is_ready = false;
        guard.session_ready = false;
        guard.current_batch.clear();
        Self::clear_active_sentence(guard);
    }

    /// 把队首句子提升为当前活跃句子。
    fn begin_commit(guard: &mut Inner, sentence: &PendingSentence) {
        guard.current_batch = vec![sentence.sentence_id];
        guard.active_sentence_id = Some(sentence.sentence_id);
        guard.active_sentence_text = Some(sentence.text.clone());
        guard.duration_guard = AudioDurationGuard::new(
            &sentence.text,
            guard.sample_rate,
            guard.duration_guard_ratio,
        );
        guard.active_sentence_is_last_fragment = sentence.is_last_fragment;
        guard.active_sentence_done_emitted = false;
        guard.active_sentence_retries = sentence.retries;
        guard.is_sending = true;
        guard.is_first_batch = false;
    }

    /// 记录一次 commit 发送失败。返回仍可重试的轮次，超过上限返回 `None`。
    fn note_commit_send_failure(guard: &mut Inner) -> Option<u32> {
        guard.flush_retry_count = guard.flush_retry_count.saturating_add(1);
        let retries = guard.flush_retry_count;
        (retries < MAX_FLUSH_RETRIES).then_some(retries)
    }

    /// 为刚提交的句子挂上无响应超时看门狗。
    fn arm_response_watchdog(inner: &Arc<Mutex<Inner>>, guard: &mut Inner, sentence_id: u32) {
        let timeout = guard.response_activity_timeout;
        Self::cancel_response_watchdog(guard);
        guard.response_watchdog = Some(Self::schedule_response_watchdog(
            inner.clone(),
            guard.current_request_id,
            sentence_id,
            timeout,
            guard.base_url.clone(),
            guard.api_key.clone(),
            guard.model.clone(),
        ));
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
        inner.session_ready = false;

        let event_id = Self::next_event_id(inner);
        // 空 instructions 时整个 key 必须省略；
        // 传 null 会被 DashScope 回显成字符串 "null"。
        let mut session = serde_json::json!({
            "mode": "commit",
            "voice": inner.current_voice.clone(),
            "response_format": "pcm",
            "sample_rate": inner.sample_rate,
        });
        if !inner.current_instructions.is_empty() {
            session["instructions"] = serde_json::json!(inner.current_instructions);
        }
        if let Some(language_type) = Self::language_type_for(&inner.current_language) {
            session["language_type"] = serde_json::json!(language_type);
        }
        let config = serde_json::json!({
            "type": "session.update",
            "event_id": event_id,
            "session": session,
        });

        let send_result = if let Some(ws) = inner.ws.as_mut() {
            ws.send(Message::Text(config.to_string().into()))
                .await
                .map_err(|e| e.to_string())
        } else {
            Ok(())
        };
        if let Err(e) = send_result {
            // 回滚半建立状态：否则下一次 ensure_connected 会走快路径，
            // 把这条没有 reader、也没有就绪兜底的连接当成可用连接，
            // flush 会被 session_ready 守卫永久挡住且不留任何日志。
            inner.ws = None;
            inner.is_ready = false;
            inner.session_ready = false;
            return Err(ProviderError::send(e));
        }

        let conn_id = inner.current_request_id;
        tracing::info!("Aliyun TTS WebSocket connected");
        Self::spawn_message_loop(inner_arc.clone(), ws_read, conn_id);
        Self::spawn_session_ready_fallback(inner_arc.clone(), conn_id);
        Ok(())
    }

    async fn connect_current_request(
        inner: &Arc<Mutex<Inner>>,
        base_url: &str,
        api_key: &str,
        model: &str,
    ) -> ProviderResult<bool> {
        let snapshot = {
            let mut guard = inner.lock().await;
            if guard.is_ready && guard.ws.is_some() {
                return Ok(true);
            }
            ConnectSnapshot {
                request_id: guard.current_request_id,
                config_generation: guard.config_generation,
                voice: guard.current_voice.clone(),
                instructions: guard.current_instructions.clone(),
                language: guard.current_language.clone(),
                sample_rate: guard.sample_rate,
                update_event_id: Self::next_event_id(&mut guard),
            }
        };

        let url = format!("{base_url}?model={model}");
        let mut request = url
            .into_client_request()
            .map_err(|e| ProviderError::config(e.to_string()))?;
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {api_key}").parse().unwrap(),
        );

        let (ws, _) = match tokio::time::timeout(CONNECT_TIMEOUT, connect_async(request)).await {
            Ok(Ok(ws)) => ws,
            Ok(Err(e)) => {
                return Err(ProviderError::connect(format!("TTS connect failed: {e}")));
            }
            Err(_) => return Err(ProviderError::timeout("Aliyun TTS connect timed out")),
        };
        let (mut ws_write, ws_read) = ws.split();

        let mut session = serde_json::json!({
            "mode": "commit",
            "voice": snapshot.voice.clone(),
            "response_format": "pcm",
            "sample_rate": snapshot.sample_rate,
        });
        if !snapshot.instructions.is_empty() {
            session["instructions"] = serde_json::json!(snapshot.instructions);
        }
        if let Some(language_type) = Self::language_type_for(&snapshot.language) {
            session["language_type"] = serde_json::json!(language_type);
        }
        let config = serde_json::json!({
            "type": "session.update",
            "event_id": snapshot.update_event_id,
            "session": session,
        });
        ws_write
            .send(Message::Text(config.to_string().into()))
            .await
            .map_err(|e| ProviderError::send(e.to_string()))?;

        let mut guard = inner.lock().await;
        if guard.current_request_id != snapshot.request_id {
            drop(guard);
            Self::close_discarded_connection(ws_write, "request changed").await;
            return Ok(false);
        }
        if guard.config_generation != snapshot.config_generation
            || guard.current_voice != snapshot.voice
            || guard.current_instructions != snapshot.instructions
            || guard.current_language != snapshot.language
            || guard.sample_rate != snapshot.sample_rate
        {
            drop(guard);
            Self::close_discarded_connection(ws_write, "configuration changed").await;
            return Ok(false);
        }
        if guard.is_ready && guard.ws.is_some() {
            drop(guard);
            Self::close_discarded_connection(ws_write, "connection already established").await;
            return Ok(true);
        }
        guard.ws = Some(ws_write);
        guard.is_ready = true;
        guard.session_ready = false;
        tracing::info!("Aliyun TTS WebSocket connected");
        let conn_id = snapshot.request_id;
        Self::spawn_message_loop(inner.clone(), ws_read, conn_id);
        Self::spawn_session_ready_fallback(inner.clone(), conn_id);
        Ok(true)
    }

    async fn close_discarded_connection(mut ws: WsSink, reason: &'static str) {
        tracing::debug!("Discarding Aliyun TTS WebSocket after connect: {reason}");
        match tokio::time::timeout(Duration::from_secs(1), ws.send(Message::Close(None))).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::debug!("Aliyun TTS discarded WebSocket close failed: {e}"),
            Err(_) => tracing::debug!("Aliyun TTS discarded WebSocket close timed out"),
        }
    }

    async fn flush_batch(inner: &Arc<Mutex<Inner>>) -> ProviderResult<()> {
        let mut guard = inner.lock().await;
        if guard.finish_sent {
            if !guard.sentence_queue.is_empty() {
                tracing::warn!(
                    "Aliyun TTS flush skipped after session.finish with {} queued sentences",
                    guard.sentence_queue.len()
                );
            }
            return Ok(());
        }
        if guard.ws.is_none()
            || !Self::can_commit_sentence(&guard)
            || guard.sentence_queue.is_empty()
        {
            return Ok(());
        }

        // Aliyun commit mode does not expose reliable per-sentence boundaries for
        // multi-sentence batches. Send one sentence at a time to keep sentenceId exact.
        let sentence = guard.sentence_queue.remove(0);
        Self::begin_commit(&mut guard, &sentence);

        let append_event_id = Self::next_event_id(&mut guard);
        let commit_event_id = Self::next_event_id(&mut guard);
        let msg = serde_json::json!({
            "type": "input_text_buffer.append",
            "event_id": append_event_id,
            "text": sentence.text
        });
        let commit = serde_json::json!({
            "type": "input_text_buffer.commit",
            "event_id": commit_event_id
        });

        let send_result = if let Some(ws) = guard.ws.as_mut() {
            match ws.send(Message::Text(msg.to_string().into())).await {
                Ok(()) => ws
                    .send(Message::Text(commit.to_string().into()))
                    .await
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            }
        } else {
            Ok(())
        };

        if let Err(e) = send_result {
            Self::restore_sentence_after_send_failure(&mut guard, sentence);
            let retry_round = Self::note_commit_send_failure(&mut guard);
            let conn_id = guard.current_request_id;
            drop(guard);

            // 没人再调 flush 的话，回滚后的句子会一直悬在队列里，
            // 直到下一次 synthesize 才随新句一起发出。这里主动安排重试。
            match retry_round {
                Some(retries) => {
                    tracing::warn!(
                        retries,
                        "Aliyun TTS commit send failed, retrying after reconnect: {e}"
                    );
                    Self::schedule_flush_retry(inner.clone(), conn_id);
                }
                None => tracing::error!(
                    retries = MAX_FLUSH_RETRIES,
                    "Aliyun TTS commit send failed, giving up after max retries: {e}"
                ),
            }
            return Err(ProviderError::send(e));
        }

        tracing::debug!(
            "Committed TTS sentence {}: {:?}",
            sentence.sentence_id,
            sentence.text
        );
        guard.flush_retry_count = 0;
        Self::arm_response_watchdog(inner, &mut guard, sentence.sentence_id);

        Ok(())
    }

    async fn send_session_finish_locked(guard: &mut Inner) -> ProviderResult<bool> {
        if guard.finish_sent || guard.ws.is_none() || !guard.is_ready {
            return Ok(false);
        }

        let event_id = Self::next_event_id(guard);
        let msg = serde_json::json!({ "type": "session.finish", "event_id": event_id });
        if let Some(ws) = guard.ws.as_mut() {
            ws.send(Message::Text(msg.to_string().into()))
                .await
                .map_err(|e| ProviderError::send(e.to_string()))?;
        }
        guard.finish_requested = false;
        guard.finish_sent = true;
        guard.active_timer_request_id = None;
        guard.is_first_batch = true;
        tracing::debug!("Sent Aliyun TTS session.finish");
        Ok(true)
    }

    fn clear_active_sentence(guard: &mut Inner) {
        guard.active_sentence_id = None;
        guard.active_sentence_text = None;
        guard.duration_guard = None;
        guard.active_sentence_is_last_fragment = false;
        guard.active_sentence_done_emitted = false;
        guard.active_sentence_retries = 0;
    }

    fn cancel_response_watchdog(guard: &mut Inner) {
        if let Some(watchdog) = guard.response_watchdog.take() {
            watchdog.abort();
        }
    }

    fn reset_connection_state(guard: &mut Inner, clear_queue: bool) {
        guard.ws = None;
        guard.is_ready = false;
        guard.session_ready = false;
        guard.is_sending = false;
        Self::clear_active_sentence(guard);
        if clear_queue {
            guard.sentence_queue.clear();
            guard.current_batch.clear();
        }
        guard.finish_requested = false;
        guard.finish_sent = false;
        guard.active_timer_request_id = None;
        Self::cancel_response_watchdog(guard);
    }

    fn fail_current_session_locked(guard: &mut Inner, err: ProviderError) {
        Self::reset_connection_state(guard, true);
        for cb in &guard.error_handlers {
            cb(err.clone());
        }
        for cb in &guard.session_done_handlers {
            cb();
        }
        guard.current_request_id += 1;
    }

    fn refresh_response_watchdog(guard: &mut Inner, inner: Arc<Mutex<Inner>>, conn_id: u32) {
        if let Some(sentence_id) = guard.active_sentence_id {
            let timeout = guard.response_activity_timeout;
            Self::cancel_response_watchdog(guard);
            guard.response_watchdog = Some(Self::schedule_response_watchdog(
                inner,
                conn_id,
                sentence_id,
                timeout,
                guard.base_url.clone(),
                guard.api_key.clone(),
                guard.model.clone(),
            ));
        }
    }

    fn handle_response_timeout_locked(
        guard: &mut Inner,
        request_id: u32,
        sentence_id: u32,
    ) -> bool {
        if guard.current_request_id != request_id
            || !guard.is_sending
            || guard.active_sentence_id != Some(sentence_id)
        {
            return false;
        }

        let retries = guard.active_sentence_retries;
        let will_retry = retries < MAX_SENTENCE_RETRIES;
        let queued = guard.sentence_queue.len();

        if will_retry {
            tracing::warn!(
                sentence_id,
                retries = retries + 1,
                queued_sentences = queued,
                timeout_ms = guard.response_activity_timeout.as_millis() as u64,
                "Aliyun TTS response inactivity timeout, retrying sentence"
            );
            // Re-insert the sentence at the front of the queue for retry.
            if let Some(text) = guard.active_sentence_text.take() {
                guard.sentence_queue.insert(
                    0,
                    PendingSentence {
                        sentence_id,
                        text,
                        is_last_fragment: guard.active_sentence_is_last_fragment,
                        retries: retries + 1,
                    },
                );
            }
        } else {
            tracing::warn!(
                sentence_id,
                retries,
                queued_sentences = queued,
                timeout_ms = guard.response_activity_timeout.as_millis() as u64,
                "Aliyun TTS response inactivity timeout, skipping sentence after max retries"
            );
            if guard.active_sentence_is_last_fragment && !guard.active_sentence_done_emitted {
                guard.active_sentence_done_emitted = true;
                for cb in &guard.sentence_done_handlers {
                    cb(sentence_id);
                }
            }
        }

        guard.response_watchdog = None;
        guard.is_sending = false;
        Self::clear_active_sentence(guard);
        guard.current_batch.clear();
        // Drop the stale connection so the next flush reconnects on a fresh WebSocket.
        guard.ws = None;
        guard.is_ready = false;
        guard.session_ready = false;
        true
    }

    fn schedule_response_watchdog(
        inner: Arc<Mutex<Inner>>,
        request_id: u32,
        sentence_id: u32,
        timeout: Duration,
        base_url: String,
        api_key: String,
        model: String,
    ) -> tokio::task::JoinHandle<()> {
        spawn_logged("aliyun_tts_response_watchdog", async move {
            tokio::time::sleep(timeout).await;

            let should_flush = {
                let mut guard = inner.lock().await;
                if !Self::handle_response_timeout_locked(&mut guard, request_id, sentence_id) {
                    return;
                }
                if !guard.sentence_queue.is_empty() {
                    true
                } else if guard.finish_requested {
                    if let Err(e) = Self::send_session_finish_locked(&mut guard).await {
                        tracing::error!("Aliyun TTS session.finish failed after skip: {e}");
                        Self::fail_current_session_locked(&mut guard, e);
                    }
                    false
                } else {
                    false
                }
            };

            if should_flush {
                {
                    let mut guard = inner.lock().await;
                    if guard.current_request_id != request_id {
                        return;
                    }
                    if let Err(e) =
                        Self::ensure_connected(&mut guard, &base_url, &api_key, &model, &inner)
                            .await
                    {
                        tracing::error!("TTS reconnect after timeout failed: {e}");
                        Self::fail_current_session_locked(&mut guard, e);
                        return;
                    }
                }
                let _ = Self::flush_batch(&inner).await;
            }
        })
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

    /// 兜底：服务端若在 `SESSION_READY_FALLBACK` 内没回 `session.updated`，
    /// 强制视为就绪并继续，避免整条链路永久卡在守卫上。
    fn spawn_session_ready_fallback(inner: Arc<Mutex<Inner>>, conn_id: u32) {
        spawn_logged("aliyun_tts_session_ready_fallback", async move {
            tokio::time::sleep(SESSION_READY_FALLBACK).await;
            let mut guard = inner.lock().await;
            if guard.current_request_id != conn_id || guard.session_ready {
                return;
            }
            tracing::warn!(
                "Aliyun TTS did not receive session.updated within {}ms; forcing session ready",
                SESSION_READY_FALLBACK.as_millis()
            );
            guard.session_ready = true;
            drop(guard);
            let _ = Self::flush_batch(&inner).await;
        });
    }

    /// commit 发送失败后安排一次重连重试。重试由 `flush_batch` 的失败分支串联，
    /// 上限由 `MAX_FLUSH_RETRIES` 控制。
    fn schedule_flush_retry(inner: Arc<Mutex<Inner>>, conn_id: u32) {
        spawn_logged("aliyun_tts_flush_retry", async move {
            tokio::time::sleep(FLUSH_RETRY_DELAY).await;

            let (needs_reconnect, base_url, api_key, model) = {
                let guard = inner.lock().await;
                if guard.current_request_id != conn_id || guard.sentence_queue.is_empty() {
                    return;
                }
                (
                    guard.ws.is_none() || !guard.is_ready || !guard.session_ready,
                    guard.base_url.clone(),
                    guard.api_key.clone(),
                    guard.model.clone(),
                )
            };

            if needs_reconnect {
                let mut guard = inner.lock().await;
                if guard.current_request_id != conn_id {
                    return;
                }
                if let Err(e) =
                    Self::ensure_connected(&mut guard, &base_url, &api_key, &model, &inner).await
                {
                    tracing::warn!("Aliyun TTS flush retry reconnect failed: {e}");
                    return;
                }
            }

            if let Err(e) = Self::flush_batch(&inner).await {
                tracing::warn!("Aliyun TTS flush retry failed: {e}");
            }
        });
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
                        if event_type.is_empty() {
                            // DashScope 的错误帧不一定带 type，直接丢掉会让真正的原因永远不可见。
                            let preview: String = text.chars().take(600).collect();
                            tracing::warn!("Aliyun TTS 无法识别的事件: {preview}");
                        }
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
                                let mut guard = inner.lock().await;
                                if guard.current_request_id != conn_id {
                                    continue;
                                }
                                Self::refresh_response_watchdog(&mut guard, inner.clone(), conn_id);
                                let sid = guard.active_sentence_id.unwrap_or(0);
                                // 只告警不断流：误报只是一条日志。
                                if let Some(dg) = guard.duration_guard.as_mut() {
                                    if dg.observe(audio_bytes.len()) {
                                        tracing::warn!(
                                            "[sentence {sid}] Aliyun TTS audio {:.1}s exceeds guard {:.1}s for {} chars",
                                            dg.seconds(),
                                            dg.limit_seconds(),
                                            dg.chars()
                                        );
                                    }
                                }
                                for cb in &guard.audio_chunk_handlers {
                                    cb(audio_bytes.clone(), sid);
                                }
                            }
                            "response.audio.done" => {
                                let mut guard = inner.lock().await;
                                if guard.current_request_id != conn_id {
                                    continue;
                                }
                                Self::refresh_response_watchdog(&mut guard, inner.clone(), conn_id);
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
                                Self::cancel_response_watchdog(&mut guard);
                                Self::clear_active_sentence(&mut guard);
                                guard.current_batch.clear();
                                // 如果还有排队的句子，立即 flush
                                if !guard.sentence_queue.is_empty() {
                                    drop(guard);
                                    let _ = Self::flush_batch(&inner).await;
                                } else if guard.finish_requested {
                                    if let Err(e) =
                                        Self::send_session_finish_locked(&mut guard).await
                                    {
                                        tracing::error!("Aliyun TTS session.finish failed: {e}");
                                        Self::fail_current_session_locked(&mut guard, e);
                                        break;
                                    }
                                }
                            }
                            "session.updated" => {
                                let mut guard = inner.lock().await;
                                if guard.current_request_id != conn_id {
                                    continue;
                                }
                                if !guard.session_ready {
                                    guard.session_ready = true;
                                    drop(guard);
                                    let _ = Self::flush_batch(&inner).await;
                                }
                            }
                            "session.finished" => {
                                let mut guard = inner.lock().await;
                                if guard.current_request_id != conn_id {
                                    break;
                                }
                                Self::reset_connection_state(&mut guard, true);
                                for cb in &guard.session_done_handlers {
                                    cb();
                                }
                                guard.current_request_id += 1;
                            }
                            "error" => {
                                let msg = event["error"]["message"]
                                    .as_str()
                                    .unwrap_or("Unknown TTS error");
                                let mut guard = inner.lock().await;
                                if guard.current_request_id != conn_id {
                                    tracing::debug!("Aliyun TTS error on stale conn: {msg}");
                                    break;
                                }
                                tracing::error!("Aliyun TTS error: {msg}");
                                let err = if msg.to_ascii_lowercase().contains("timeout") {
                                    ProviderError::timeout(msg.to_string())
                                } else {
                                    ProviderError::external(msg.to_string())
                                };
                                Self::fail_current_session_locked(&mut guard, err);
                                break;
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Binary(data))) => {
                        let mut guard = inner.lock().await;
                        if guard.current_request_id != conn_id {
                            continue;
                        }
                        Self::refresh_response_watchdog(&mut guard, inner.clone(), conn_id);
                        let sid = guard.active_sentence_id.unwrap_or(0);
                        for cb in &guard.audio_chunk_handlers {
                            cb(Bytes::copy_from_slice(&data), sid);
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        let mut guard = inner.lock().await;
                        if guard.current_request_id == conn_id {
                            tracing::warn!("Aliyun TTS WebSocket closed unexpectedly");
                            let had_pending = !guard.sentence_queue.is_empty() || guard.is_sending;
                            if had_pending {
                                let err = ProviderError::receive(
                                    "Aliyun TTS WebSocket closed unexpectedly".to_string(),
                                );
                                Self::fail_current_session_locked(&mut guard, err);
                            } else {
                                Self::reset_connection_state(&mut guard, true);
                                for cb in &guard.session_done_handlers {
                                    cb();
                                }
                                guard.current_request_id += 1;
                            }
                        } else {
                            tracing::debug!("Aliyun TTS WebSocket closed (stale conn_id)");
                        }
                        break;
                    }
                    Some(Err(e)) => {
                        tracing::error!("Aliyun TTS WS error: {e}");
                        let mut guard = inner.lock().await;
                        if guard.current_request_id == conn_id {
                            let err = ProviderError::receive(format!("Aliyun TTS WS error: {e}"));
                            Self::fail_current_session_locked(&mut guard, err);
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
        let language = config.language.clone();
        let sample_rate = if config.sample_rate > 0 {
            config.sample_rate
        } else {
            24000
        };
        let mut guard = self.inner.lock().await;
        let changed = guard.current_voice != voice
            || guard.current_instructions != instructions
            || guard.current_language != language
            || guard.sample_rate != sample_rate;
        guard.current_voice = voice;
        guard.current_instructions = instructions;
        guard.current_language = language;
        guard.sample_rate = sample_rate;
        if changed {
            guard.config_generation = guard.config_generation.wrapping_add(1);
            if guard.ws.is_some() {
                tracing::debug!("TTS config changed, closing TTS connection");
                guard.current_request_id += 1;
                Self::reset_connection_state(&mut guard, false);
            }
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
            if guard.finish_sent {
                guard.current_request_id += 1;
                Self::reset_connection_state(&mut guard, false);
            }
            guard.finish_requested = false;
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
                    retries: 0,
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

    async fn finish_input(&self) -> ProviderResult<()> {
        let needs_connect = {
            let mut guard = self.inner.lock().await;
            if let Some(timer) = guard.batch_timer.take() {
                timer.abort();
            }
            guard.active_timer_request_id = None;

            let has_work = guard.is_sending || !guard.sentence_queue.is_empty();
            if !has_work && guard.ws.is_none() {
                guard.finish_requested = false;
                guard.finish_sent = false;
                return Ok(());
            }

            guard.finish_requested = true;
            has_work && (guard.ws.is_none() || !guard.is_ready)
        };

        if needs_connect
            && !Self::connect_current_request(
                &self.inner,
                &self.base_url,
                &self.api_key,
                &self.model,
            )
            .await?
        {
            return Ok(());
        }

        let should_flush = {
            let mut guard = self.inner.lock().await;
            if guard.finish_sent {
                return Ok(());
            }
            if !guard.finish_requested {
                return Ok(());
            }
            if guard.ws.is_none() || !guard.is_ready || !guard.session_ready {
                return Ok(());
            }
            if !guard.is_sending && !guard.sentence_queue.is_empty() {
                true
            } else {
                if !guard.is_sending && guard.sentence_queue.is_empty() {
                    Self::send_session_finish_locked(&mut guard).await?;
                }
                false
            }
        };

        if should_flush {
            Self::flush_batch(&self.inner).await?;
        }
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
        Self::cancel_response_watchdog(&mut guard);
        guard.active_timer_request_id = None;
        guard.sentence_queue.clear();
        guard.current_batch.clear();
        Self::clear_active_sentence(&mut guard);
        guard.is_sending = false;
        guard.is_first_batch = true;
        guard.finish_requested = false;
        guard.finish_sent = false;
        guard.current_request_id += 1;
        if guard.ws.is_some() {
            tracing::debug!("Stop: closing TTS WebSocket");
            Self::reset_connection_state(&mut guard, false);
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
        guard.sentence_queue.clear();
        guard.current_batch.clear();
        Self::reset_connection_state(&mut guard, false);
        guard.current_request_id += 1;
        tracing::info!("AliyunTtsProvider destroyed");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_inner() -> Inner {
        Inner {
            ws: None,
            is_ready: true,
            session_ready: true,
            is_sending: true,
            event_seq: 0,
            flush_retry_count: 0,
            current_voice: "Cherry".to_string(),
            current_instructions: String::new(),
            current_language: String::new(),
            sample_rate: 24000,
            duration_guard_ratio: 0.0,
            duration_guard: None,
            config_generation: 0,
            active_sentence_id: Some(42),
            active_sentence_text: Some("hello".to_string()),
            active_sentence_is_last_fragment: true,
            active_sentence_done_emitted: false,
            active_sentence_retries: 0,
            sentence_queue: vec![PendingSentence {
                sentence_id: 43,
                text: "next".to_string(),
                is_last_fragment: true,
                retries: 0,
            }],
            current_batch: vec![42],
            is_first_batch: false,
            response_activity_timeout: Duration::from_millis(15_000),
            base_url: "wss://test.example.com".to_string(),
            api_key: String::new(),
            model: "test-model".to_string(),
            finish_requested: true,
            finish_sent: false,
            batch_timer: None,
            response_watchdog: None,
            current_request_id: 7,
            active_timer_request_id: Some(7),
            audio_chunk_handlers: Vec::new(),
            sentence_done_handlers: Vec::new(),
            session_done_handlers: Vec::new(),
            error_handlers: Vec::new(),
        }
    }

    #[test]
    fn language_type_maps_known_values_only() {
        assert_eq!(AliyunTtsProvider::language_type_for("zh"), Some("Chinese"));
        assert_eq!(
            AliyunTtsProvider::language_type_for("Chinese"),
            Some("Chinese")
        );
        assert_eq!(
            AliyunTtsProvider::language_type_for("en-US"),
            Some("English")
        );
        // Auto / 未知写法一律省略，不让服务端因为枚举不合法报错。
        assert_eq!(AliyunTtsProvider::language_type_for("Auto"), None);
        assert_eq!(AliyunTtsProvider::language_type_for("klingon"), None);
        assert_eq!(AliyunTtsProvider::language_type_for(""), None);
    }

    #[test]
    fn next_event_id_increments_and_stays_unique() {
        let mut inner = test_inner();

        let first = AliyunTtsProvider::next_event_id(&mut inner);
        let second = AliyunTtsProvider::next_event_id(&mut inner);

        assert_ne!(first, second);
        assert_eq!(inner.event_seq, 2);
    }

    #[test]
    fn can_commit_sentence_requires_ready_session_and_idle_link() {
        let mut inner = test_inner();
        inner.is_sending = false;
        assert!(AliyunTtsProvider::can_commit_sentence(&inner));

        inner.session_ready = false;
        assert!(!AliyunTtsProvider::can_commit_sentence(&inner));

        inner.session_ready = true;
        inner.is_sending = true;
        assert!(!AliyunTtsProvider::can_commit_sentence(&inner));

        inner.is_sending = false;
        inner.is_ready = false;
        assert!(!AliyunTtsProvider::can_commit_sentence(&inner));
    }

    #[test]
    fn send_failure_restores_sentence_and_resets_link_state() {
        let mut inner = test_inner();
        inner.sentence_queue.clear();
        inner.is_ready = true;
        inner.session_ready = true;
        inner.is_sending = true;

        let sentence = PendingSentence {
            sentence_id: 99,
            text: "retry me".to_string(),
            is_last_fragment: true,
            retries: 1,
        };

        AliyunTtsProvider::restore_sentence_after_send_failure(&mut inner, sentence);

        assert_eq!(inner.sentence_queue.len(), 1);
        assert_eq!(inner.sentence_queue[0].sentence_id, 99);
        assert_eq!(inner.sentence_queue[0].text, "retry me");
        assert_eq!(inner.sentence_queue[0].retries, 1);
        assert!(!inner.is_sending);
        assert!(!inner.is_ready);
        assert!(!inner.session_ready);
        assert!(inner.ws.is_none());
        assert!(inner.active_sentence_id.is_none());
    }

    #[test]
    fn response_inactivity_timeout_requeues_sentence_on_first_attempt() {
        let done = Arc::new(AtomicUsize::new(0));
        let mut inner = test_inner();

        {
            let done = done.clone();
            inner.sentence_done_handlers.push(Box::new(move |_| {
                done.fetch_add(1, Ordering::SeqCst);
            }));
        }

        assert!(AliyunTtsProvider::handle_response_timeout_locked(
            &mut inner, 7, 42
        ));

        assert!(!inner.is_ready);
        assert!(!inner.is_sending);
        assert_eq!(inner.active_sentence_id, None);
        // Sentence re-queued at front + original "next" sentence
        assert_eq!(inner.sentence_queue.len(), 2);
        assert_eq!(inner.sentence_queue[0].sentence_id, 42);
        assert_eq!(inner.sentence_queue[0].retries, 1);
        assert_eq!(inner.sentence_queue[0].text, "hello");
        assert_eq!(inner.sentence_queue[1].sentence_id, 43);
        assert!(inner.current_batch.is_empty());
        // No done callback on retry
        assert_eq!(done.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn response_inactivity_timeout_skips_sentence_after_max_retries() {
        let done = Arc::new(AtomicUsize::new(0));
        let mut inner = test_inner();
        inner.active_sentence_retries = MAX_SENTENCE_RETRIES;

        {
            let done = done.clone();
            inner.sentence_done_handlers.push(Box::new(move |_| {
                done.fetch_add(1, Ordering::SeqCst);
            }));
        }

        assert!(AliyunTtsProvider::handle_response_timeout_locked(
            &mut inner, 7, 42
        ));

        assert!(!inner.is_ready);
        assert!(!inner.is_sending);
        assert_eq!(inner.active_sentence_id, None);
        // Sentence NOT re-queued, only original "next" remains
        assert_eq!(inner.sentence_queue.len(), 1);
        assert_eq!(inner.sentence_queue[0].sentence_id, 43);
        assert!(inner.current_batch.is_empty());
        // Done callback fired for last_fragment skip
        assert_eq!(done.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn response_inactivity_timeout_ignores_stale_or_completed_sentence() {
        let mut inner = test_inner();
        assert!(!AliyunTtsProvider::handle_response_timeout_locked(
            &mut inner, 6, 42
        ));
        assert_eq!(inner.current_request_id, 7);
        assert!(inner.is_sending);

        inner.is_sending = false;
        assert!(!AliyunTtsProvider::handle_response_timeout_locked(
            &mut inner, 7, 42
        ));
        assert_eq!(inner.current_request_id, 7);
    }
}
