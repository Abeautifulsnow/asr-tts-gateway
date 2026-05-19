/// Aliyun ASR Provider — 流式 WebSocket 语音识别
///
/// 架构：WebSocket 拆分为读写两端
/// - 写端：send_audio() 直接写入 base64 音频
/// - 读端：后台 task 持续接收消息，分发 interim/final 结果
/// - end_session() 发送 session.finish 后等待 final 结果
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Mutex, Notify};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::config::AppConfig;
use crate::providers::{
    AsrProvider, AsrResult, AsrSessionConfig, ProviderError, ProviderResult, ProviderState,
};
use crate::task::spawn_logged;

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type WsSink = futures_util::stream::SplitSink<WsStream, Message>;
type WsRead = futures_util::stream::SplitStream<WsStream>;

type InterimCallback = Arc<Mutex<Option<Box<dyn Fn(String) + Send + Sync>>>>;
type ErrorCallback = Arc<Mutex<Option<Box<dyn Fn(ProviderError) + Send + Sync>>>>;
type ClosedCallback = Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>;

struct ReaderTaskArgs {
    ws_read: WsRead,
    final_result: Arc<Mutex<Option<AsrResult>>>,
    terminal_error: Arc<Mutex<Option<ProviderError>>>,
    final_notify: Arc<Notify>,
    interim_cb: InterimCallback,
    error_cb: ErrorCallback,
    closed_cb: ClosedCallback,
    stop_rx: tokio::sync::oneshot::Receiver<()>,
}

struct Inner {
    ws_write: Option<WsSink>,
    is_ready: bool,
    interim_callback: InterimCallback,
    error_callback: ErrorCallback,
    closed_callback: ClosedCallback,
    // 后台读取 task 存储 final 结果
    final_result: Arc<Mutex<Option<AsrResult>>>,
    terminal_error: Arc<Mutex<Option<ProviderError>>>,
    final_notify: Arc<Notify>,
    // 停止信号
    stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

pub struct AliyunAsrProvider {
    api_key: String,
    model: String,
    base_url: String,
    language: Mutex<String>,
    sample_rate: Mutex<u32>,
    silence_duration_ms: u64,
    inner: Mutex<Inner>,
}

impl AliyunAsrProvider {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            api_key: config.dashscope_api_key.clone(),
            model: config.aliyun_asr_model.clone(),
            base_url: config.aliyun_asr_url.clone(),
            language: Mutex::new("zh".to_string()),
            sample_rate: Mutex::new(16000),
            silence_duration_ms: config.aliyun_asr_silence_duration_ms,
            inner: Mutex::new(Inner {
                ws_write: None,
                is_ready: false,
                interim_callback: Arc::new(Mutex::new(None)),
                error_callback: Arc::new(Mutex::new(None)),
                closed_callback: Arc::new(Mutex::new(None)),
                final_result: Arc::new(Mutex::new(None)),
                terminal_error: Arc::new(Mutex::new(None)),
                final_notify: Arc::new(Notify::new()),
                stop_tx: None,
            }),
        }
    }

    async fn connect(&self) -> ProviderResult<()> {
        {
            let inner = self.inner.lock().await;
            if inner.is_ready && inner.ws_write.is_some() {
                return Ok(());
            }
        }

        let url = format!("{}?model={}", self.base_url, self.model);
        let api_key = self.api_key.clone();

        let mut request = url
            .into_client_request()
            .map_err(|e| ProviderError::config(format!("ASR request build failed: {e}")))?;
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {api_key}").parse().unwrap(),
        );
        request
            .headers_mut()
            .insert("OpenAI-Beta", "realtime=v1".parse().unwrap());

        let (ws, _) = connect_async(request)
            .await
            .map_err(|e| ProviderError::connect(format!("ASR connect failed: {e}")))?;

        // 拆分读写两端
        let (ws_write, ws_read) = ws.split();

        let mut inner = self.inner.lock().await;
        inner.ws_write = Some(ws_write);
        inner.is_ready = true;

        // 重置 final 结果
        {
            let mut final_result = inner.final_result.lock().await;
            *final_result = None;
        }
        {
            let mut terminal_error = inner.terminal_error.lock().await;
            *terminal_error = None;
        }

        // 发送 session config
        let lang = self.language.lock().await.clone();
        let sr = *self.sample_rate.lock().await;
        let config = serde_json::json!({
            "type": "session.update",
            "session": {
                "modalities": ["text"],
                "input_audio_format": "pcm",
                "sample_rate": sr,
                "input_audio_transcription": { "model": self.model, "language": lang },
                "turn_detection": { "type": "server_vad", "threshold": 0.5, "silence_duration_ms": self.silence_duration_ms }
            }
        });

        if let Some(ws) = inner.ws_write.as_mut() {
            ws.send(Message::Text(config.to_string().into()))
                .await
                .map_err(|e| ProviderError::send(e.to_string()))?;
        }

        // 启动后台读取 task
        let final_result = inner.final_result.clone();
        let terminal_error = inner.terminal_error.clone();
        let final_notify = inner.final_notify.clone();
        let interim_cb = inner.interim_callback.clone();
        let error_cb = inner.error_callback.clone();
        let closed_cb = inner.closed_callback.clone();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        inner.stop_tx = Some(stop_tx);

        Self::spawn_reader_task(ReaderTaskArgs {
            ws_read,
            final_result,
            terminal_error,
            final_notify,
            interim_cb,
            error_cb,
            closed_cb,
            stop_rx,
        });

        tracing::info!("Aliyun ASR WebSocket connected");
        Ok(())
    }

    /// 后台消息读取 task：接收 interim/final 结果
    fn spawn_reader_task(args: ReaderTaskArgs) {
        let ReaderTaskArgs {
            mut ws_read,
            final_result,
            terminal_error,
            final_notify,
            interim_cb,
            error_cb,
            closed_cb,
            mut stop_rx,
        } = args;

        spawn_logged("aliyun_asr_reader", async move {
            loop {
                let msg = tokio::select! {
                    _ = &mut stop_rx => {
                        tracing::debug!("ASR reader task stopped by signal");
                        break;
                    }
                    msg = ws_read.next() => msg,
                };

                match msg {
                    Some(Ok(Message::Text(text))) => {
                        let event: serde_json::Value = match serde_json::from_str(&text) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };

                        match event["type"].as_str().unwrap_or("") {
                            "conversation.item.input_audio_transcription.text" => {
                                let interim = event["transcript"]
                                    .as_str()
                                    .or_else(|| event["text"].as_str())
                                    .unwrap_or("")
                                    .to_string();
                                tracing::debug!("ASR interim: \"{interim}\"");
                                // 调用 interim 回调
                                let cb_guard = interim_cb.lock().await;
                                if let Some(cb) = cb_guard.as_ref() {
                                    cb(interim);
                                }
                            }
                            "conversation.item.input_audio_transcription.completed" => {
                                let transcript = event["transcript"]
                                    .as_str()
                                    .or_else(|| event["content"].as_str())
                                    .unwrap_or("")
                                    .to_string();
                                tracing::info!("ASR final: \"{transcript}\"");

                                let result = AsrResult {
                                    text: transcript,
                                    language: Some("zh".into()),
                                    emotion: None,
                                };
                                let mut fr = final_result.lock().await;
                                *fr = Some(result);
                                final_notify.notify_one();
                                break;
                            }
                            "session.finished" => {
                                // 按协议：无语音时可能仅返回 session.finished，不会有 completed。
                                final_notify.notify_one();
                                break;
                            }
                            "error" => {
                                let msg = event["error"]["message"]
                                    .as_str()
                                    .unwrap_or("Unknown ASR error");
                                tracing::error!("ASR error: {msg}");
                                let mut te = terminal_error.lock().await;
                                *te = Some(ProviderError::external(msg.to_string()));
                                let cb_guard = error_cb.lock().await;
                                if let Some(cb) = cb_guard.as_ref() {
                                    cb(ProviderError::external(msg.to_string()));
                                }
                                final_notify.notify_one();
                                break;
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        tracing::debug!("ASR WebSocket closed by server");
                        let mut te = terminal_error.lock().await;
                        if te.is_none() {
                            *te = Some(ProviderError::receive("ASR WebSocket closed by server"));
                        }
                        final_notify.notify_one();
                        break;
                    }
                    Some(Err(e)) => {
                        tracing::error!("ASR WebSocket error: {e}");
                        let mut te = terminal_error.lock().await;
                        *te = Some(ProviderError::receive(format!("ASR WebSocket error: {e}")));
                        final_notify.notify_one();
                        break;
                    }
                    None => {
                        tracing::debug!("ASR WebSocket stream ended");
                        let mut te = terminal_error.lock().await;
                        if te.is_none() {
                            *te = Some(ProviderError::receive("ASR WebSocket stream ended"));
                        }
                        final_notify.notify_one();
                        break;
                    }
                    _ => {}
                }
            }
            let cb_guard = closed_cb.lock().await;
            if let Some(cb) = cb_guard.as_ref() {
                cb();
            }
        });
    }
}

#[async_trait]
impl AsrProvider for AliyunAsrProvider {
    async fn init(&self) -> ProviderResult<()> {
        tracing::info!("AliyunAsrProvider initialized");
        Ok(())
    }

    async fn configure(&self, config: &AsrSessionConfig) -> ProviderResult<()> {
        let mut lang = self.language.lock().await;
        *lang = if config.language.is_empty() || config.language == "Auto" {
            "zh".to_string()
        } else {
            config.language.clone()
        };
        drop(lang);

        let mut sr = self.sample_rate.lock().await;
        if config.sample_rate > 0 {
            *sr = config.sample_rate;
        }
        Ok(())
    }

    async fn preconnect(&self) -> ProviderResult<()> {
        self.connect().await
    }

    async fn recognize(&self, audio: &[u8], session_id: &str) -> ProviderResult<AsrResult> {
        self.start_session(session_id).await?;
        self.send_audio(Bytes::copy_from_slice(audio)).await?;
        self.end_session().await
    }

    async fn start_session(&self, session_id: &str) -> ProviderResult<()> {
        self.connect().await?;
        tracing::debug!("[{session_id}] ASR streaming session started");
        Ok(())
    }

    async fn send_audio(&self, audio: Bytes) -> ProviderResult<()> {
        let mut inner = self.inner.lock().await;
        if let Some(ws) = inner.ws_write.as_mut() {
            let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &audio);
            let msg = serde_json::json!({
                "type": "input_audio_buffer.append",
                "audio": b64
            });
            ws.send(Message::Text(msg.to_string().into()))
                .await
                .map_err(|e| ProviderError::send(e.to_string()))?;
            Ok(())
        } else {
            Err(ProviderError::invalid_state(
                "Cannot send ASR audio before connection is ready",
            ))
        }
    }

    async fn end_session(&self) -> ProviderResult<AsrResult> {
        // 发送 session.finish
        {
            let mut inner = self.inner.lock().await;
            if let Some(ws) = inner.ws_write.as_mut() {
                let msg = serde_json::json!({ "type": "session.finish" });
                ws.send(Message::Text(msg.to_string().into()))
                    .await
                    .map_err(|e| ProviderError::send(e.to_string()))?;
            }
        }

        // 等待后台 task 写入 final 结果
        let (final_result, terminal_error, final_notify) = {
            let inner = self.inner.lock().await;
            (
                inner.final_result.clone(),
                inner.terminal_error.clone(),
                inner.final_notify.clone(),
            )
        };

        let timeout = tokio::time::Duration::from_secs(15);
        let wait = tokio::time::timeout(timeout, final_notify.notified()).await;

        let result = final_result.lock().await.take();
        let err = terminal_error.lock().await.take();
        let mut inner = self.inner.lock().await;
        inner.ws_write = None;
        inner.is_ready = false;
        match (wait, result, err) {
            (_, Some(r), _) => Ok(r),
            (_, None, Some(e)) => Err(e),
            (Err(_), None, None) => Err(ProviderError::timeout(
                "ASR timeout: no final result received",
            )),
            (Ok(_), None, None) => Ok(AsrResult {
                text: String::new(),
                language: Some("zh".to_string()),
                emotion: None,
            }),
        }
    }

    async fn cancel_session(&self) -> ProviderResult<()> {
        let mut inner = self.inner.lock().await;
        if let Some(stop_tx) = inner.stop_tx.take() {
            let _ = stop_tx.send(());
        }
        inner.ws_write = None;
        inner.is_ready = false;
        Ok(())
    }

    async fn on_interim(&self, callback: Box<dyn Fn(String) + Send + Sync>) -> ProviderResult<()> {
        let cb = {
            let inner = self.inner.lock().await;
            inner.interim_callback.clone()
        };
        let mut guard = cb.lock().await;
        *guard = Some(callback);
        Ok(())
    }

    async fn on_error(
        &self,
        callback: Box<dyn Fn(ProviderError) + Send + Sync>,
    ) -> ProviderResult<()> {
        let cb = {
            let inner = self.inner.lock().await;
            inner.error_callback.clone()
        };
        let mut guard = cb.lock().await;
        *guard = Some(callback);
        Ok(())
    }

    async fn on_closed(&self, callback: Box<dyn Fn() + Send + Sync>) -> ProviderResult<()> {
        let cb = {
            let inner = self.inner.lock().await;
            inner.closed_callback.clone()
        };
        let mut guard = cb.lock().await;
        *guard = Some(callback);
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
                request
                    .headers_mut()
                    .insert("OpenAI-Beta", "realtime=v1".parse().unwrap());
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
                                tracing::debug!("Aliyun ASR health check close frame failed: {e}")
                            }
                            Err(_) => tracing::debug!("Aliyun ASR health check close timed out"),
                        }
                        true
                    }
                    Ok(Err(e)) => {
                        tracing::debug!("Aliyun ASR health check connect failed: {e}");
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
        let inner = self.inner.lock().await;
        if inner.is_ready && inner.ws_write.is_some() {
            ProviderState::Ready
        } else {
            ProviderState::Idle
        }
    }

    async fn destroy(&self) -> ProviderResult<()> {
        let mut inner = self.inner.lock().await;
        inner.ws_write = None;
        inner.is_ready = false;
        if let Some(stop_tx) = inner.stop_tx.take() {
            let _ = stop_tx.send(());
        }
        tracing::info!("AliyunAsrProvider destroyed");
        Ok(())
    }
}
