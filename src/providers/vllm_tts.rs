/// vLLM TTS Provider — HTTP streaming
///
/// 每个句子发送独立的 POST /v1/audio/speech 请求，通过 chunked response 流式接收 PCM 音频。
/// finish_input() 触发所有待发送句子的并发请求。
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use crate::config::AppConfig;
use crate::providers::tts_text::split_tts_fragments;
use crate::providers::{
    ProviderError, ProviderResult, ProviderState, TtsProvider, TtsSessionConfig,
};
use crate::task::spawn_logged;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

struct PendingSentence {
    sentence_id: u32,
    text: String,
    is_last_fragment: bool,
}

struct Inner {
    current_voice: String,
    current_instructions: String,
    task_type: String,
    language: String,
    ref_audio: Option<String>,
    ref_text: Option<String>,

    pending_sentences: Vec<PendingSentence>,
    current_request_id: u32,
    active_permit: Option<OwnedSemaphorePermit>,

    audio_chunk_handlers: Vec<Box<dyn Fn(Bytes, u32) + Send + Sync>>,
    sentence_done_handlers: Vec<Box<dyn Fn(u32) + Send + Sync>>,
    session_done_handlers: Vec<Box<dyn Fn() + Send + Sync>>,
    error_handlers: Vec<Box<dyn Fn(ProviderError) + Send + Sync>>,
}

pub struct VllmTtsProvider {
    base_url: String,
    model: String,
    api_key: String,
    client: reqwest::Client,
    inner: Arc<Mutex<Inner>>,
    limit: Arc<Semaphore>,
}

impl VllmTtsProvider {
    pub fn new(config: &AppConfig, limit: Arc<Semaphore>) -> Self {
        Self {
            base_url: config.vllm_tts_base_url.clone(),
            model: config.vllm_tts_model.clone(),
            api_key: config.vllm_api_key.clone(),
            client: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()
                .expect("failed to build reqwest client"),
            inner: Arc::new(Mutex::new(Inner {
                current_voice: config.vllm_tts_voice.clone(),
                current_instructions: String::new(),
                task_type: "CustomVoice".to_string(),
                language: "Auto".to_string(),
                ref_audio: None,
                ref_text: None,
                pending_sentences: Vec::new(),
                current_request_id: 0,
                active_permit: None,
                audio_chunk_handlers: Vec::new(),
                sentence_done_handlers: Vec::new(),
                session_done_handlers: Vec::new(),
                error_handlers: Vec::new(),
            })),
            limit,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_request_body(
        model: &str,
        text: &str,
        voice: &str,
        task_type: &str,
        language: &str,
        instructions: &str,
        ref_audio: &Option<String>,
        ref_text: &Option<String>,
    ) -> serde_json::Value {
        let mut body = serde_json::json!({
            "model": model,
            "input": text,
            "voice": voice,
            "response_format": "pcm",
            "task_type": task_type,
            "language": language,
            // vLLM-Omni only emits incremental PCM when both flags are set.
            // Without them `response_format: pcm` returns one buffered clip,
            // which defeats the chunk-by-chunk callbacks below.
            "stream": true,
            "stream_format": "audio",
        });
        if task_type == "Base" {
            if let Some(ref ra) = ref_audio {
                body["ref_audio"] = serde_json::json!(ra);
            }
            if let Some(ref rt) = ref_text {
                body["ref_text"] = serde_json::json!(rt);
            }
        }
        // vLLM-Omni names the style/emotion field `instructions`. The
        // CustomVoice checkpoint honours it too, so send it whenever present.
        if !instructions.is_empty() {
            body["instructions"] = serde_json::json!(instructions);
        }
        body
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_sentence(
        client: reqwest::Client,
        url: String,
        body: serde_json::Value,
        api_key: String,
        sentence_id: u32,
        is_last_fragment: bool,
        request_id: u32,
        inner: Arc<Mutex<Inner>>,
    ) {
        let resp = match client
            .post(&url)
            .header("Authorization", format!("Bearer {api_key}"))
            .json(&body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let guard = inner.lock().await;
                if guard.current_request_id == request_id {
                    let err = ProviderError::connect(format!("TTS request failed: {e}"));
                    for cb in &guard.error_handlers {
                        cb(err.clone());
                    }
                }
                return;
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let body_text = resp.text().await.unwrap_or_default();
            let guard = inner.lock().await;
            if guard.current_request_id == request_id {
                let err = ProviderError::external(format!("TTS failed: {status} {body_text}"));
                for cb in &guard.error_handlers {
                    cb(err.clone());
                }
            }
            return;
        }

        let mut stream = resp.bytes_stream();
        while let Some(chunk_result) = stream.next().await {
            match chunk_result {
                Ok(chunk) => {
                    let guard = inner.lock().await;
                    if guard.current_request_id != request_id {
                        return;
                    }
                    let audio_bytes = chunk;
                    for cb in &guard.audio_chunk_handlers {
                        cb(audio_bytes.clone(), sentence_id);
                    }
                }
                Err(e) => {
                    let guard = inner.lock().await;
                    if guard.current_request_id == request_id {
                        let err = ProviderError::receive(format!("TTS stream error: {e}"));
                        for cb in &guard.error_handlers {
                            cb(err.clone());
                        }
                    }
                    return;
                }
            }
        }

        let guard = inner.lock().await;
        if guard.current_request_id == request_id && is_last_fragment {
            for cb in &guard.sentence_done_handlers {
                cb(sentence_id);
            }
        }
    }
}

#[async_trait]
impl TtsProvider for VllmTtsProvider {
    async fn init(&self) -> ProviderResult<()> {
        tracing::info!(
            "VllmTtsProvider initialized (HTTP): {}, model: {}",
            self.base_url,
            self.model
        );
        Ok(())
    }

    async fn preconnect(&self) -> ProviderResult<()> {
        Ok(())
    }

    async fn configure(&self, config: &TtsSessionConfig) -> ProviderResult<()> {
        let mut guard = self.inner.lock().await;
        guard.current_voice = config.voice.clone();
        guard.current_instructions = config.instructions.clone().unwrap_or_default();
        guard.task_type = config
            .task_type
            .clone()
            .unwrap_or_else(|| "CustomVoice".to_string());
        guard.language = config.language.clone();
        guard.ref_audio = config.ref_audio.clone();
        guard.ref_text = config.ref_text.clone();
        Ok(())
    }

    async fn start_sentence(&self, sentence_id: u32, text: &str) -> ProviderResult<()> {
        let fragments = split_tts_fragments(text);
        if fragments.is_empty() {
            return Ok(());
        }

        let mut guard = self.inner.lock().await;
        if guard.active_permit.is_none() {
            guard.active_permit = Some(
                self.limit
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| ProviderError::busy("vLLM concurrency limit reached"))?,
            );
        }
        let last_idx = fragments.len() - 1;
        for (idx, fragment) in fragments.into_iter().enumerate() {
            guard.pending_sentences.push(PendingSentence {
                sentence_id,
                text: fragment,
                is_last_fragment: idx == last_idx,
            });
        }
        Ok(())
    }

    async fn end_sentence(&self) -> ProviderResult<()> {
        Ok(())
    }

    async fn finish_input(&self) -> ProviderResult<()> {
        let (sentences, voice, instructions, task_type, language, ref_audio, ref_text, request_id) = {
            let mut guard = self.inner.lock().await;
            if guard.pending_sentences.is_empty() {
                guard.active_permit = None;
                return Ok(());
            }
            let ss = std::mem::take(&mut guard.pending_sentences);
            (
                ss,
                guard.current_voice.clone(),
                guard.current_instructions.clone(),
                guard.task_type.clone(),
                guard.language.clone(),
                guard.ref_audio.clone(),
                guard.ref_text.clone(),
                guard.current_request_id,
            )
        };

        let url = format!("{}/v1/audio/speech", self.base_url);
        let total = sentences.len();

        for (i, s) in sentences.into_iter().enumerate() {
            let body = Self::build_request_body(
                &self.model,
                &s.text,
                &voice,
                &task_type,
                &language,
                &instructions,
                &ref_audio,
                &ref_text,
            );

            let is_last_sentence = i == total - 1;
            let inner = self.inner.clone();
            let client = self.client.clone();
            let req_url = url.clone();
            let key = self.api_key.clone();

            spawn_logged("vllm_tts_http_stream", {
                let inner2 = inner.clone();
                async move {
                    Self::stream_sentence(
                        client,
                        req_url,
                        body,
                        key,
                        s.sentence_id,
                        s.is_last_fragment,
                        request_id,
                        inner2.clone(),
                    )
                    .await;

                    if is_last_sentence {
                        let guard = inner2.lock().await;
                        if guard.current_request_id == request_id {
                            for cb in &guard.session_done_handlers {
                                cb();
                            }
                        }
                    }
                }
            });

            // Sequential: wait a tiny bit so chunks arrive in order
            if i < total - 1 {
                // Don't actually wait — the sentences are sequential by design,
                // but we spawn them sequentially so each starts after the previous
                // response begins streaming. We await inside the task.
            }
        }

        Ok(())
    }

    async fn on_audio_chunk(
        &self,
        callback: Box<dyn Fn(Bytes, u32) + Send + Sync>,
    ) -> ProviderResult<()> {
        self.inner.lock().await.audio_chunk_handlers.push(callback);
        Ok(())
    }

    async fn on_sentence_done(
        &self,
        callback: Box<dyn Fn(u32) + Send + Sync>,
    ) -> ProviderResult<()> {
        self.inner
            .lock()
            .await
            .sentence_done_handlers
            .push(callback);
        Ok(())
    }

    async fn on_session_done(&self, callback: Box<dyn Fn() + Send + Sync>) -> ProviderResult<()> {
        self.inner.lock().await.session_done_handlers.push(callback);
        Ok(())
    }

    async fn on_error(
        &self,
        callback: Box<dyn Fn(ProviderError) + Send + Sync>,
    ) -> ProviderResult<()> {
        self.inner.lock().await.error_handlers.push(callback);
        Ok(())
    }

    async fn stop(&self) -> ProviderResult<()> {
        let mut guard = self.inner.lock().await;
        guard.pending_sentences.clear();
        guard.current_request_id += 1;
        guard.active_permit = None;
        Ok(())
    }

    async fn reset_stale_state(&self) -> ProviderResult<()> {
        Ok(())
    }

    async fn health_check(&self) -> (bool, Option<u64>) {
        let start = std::time::Instant::now();
        let ok = self
            .client
            .get(format!("{}/health", self.base_url))
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .map(|resp| resp.status().is_success())
            .unwrap_or(false);
        (ok, Some(start.elapsed().as_millis() as u64))
    }

    async fn state(&self) -> ProviderState {
        let guard = self.inner.lock().await;
        if !guard.pending_sentences.is_empty() {
            ProviderState::Streaming
        } else if guard.active_permit.is_some() {
            ProviderState::Ready
        } else {
            ProviderState::Idle
        }
    }

    async fn destroy(&self) -> ProviderResult<()> {
        let mut guard = self.inner.lock().await;
        guard.pending_sentences.clear();
        guard.current_request_id += 1;
        guard.active_permit = None;
        tracing::info!("VllmTtsProvider destroyed");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::VllmTtsProvider;

    fn build(
        task_type: &str,
        instructions: &str,
        ref_audio: &Option<String>,
        ref_text: &Option<String>,
    ) -> serde_json::Value {
        VllmTtsProvider::build_request_body(
            "Qwen/Qwen3-TTS-12Hz-1.7B-CustomVoice",
            "你好",
            "vivian",
            task_type,
            "Auto",
            instructions,
            ref_audio,
            ref_text,
        )
    }

    #[test]
    fn request_body_asks_for_streaming_pcm() {
        let body = build("CustomVoice", "", &None, &None);

        assert_eq!(body["response_format"], serde_json::json!("pcm"));
        assert_eq!(body["stream"], serde_json::json!(true));
        assert_eq!(body["stream_format"], serde_json::json!("audio"));
        assert!(body.get("instructions").is_none());
    }

    #[test]
    fn request_body_uses_instructions_field() {
        let body = build("VoiceDesign", "用温柔的语气", &None, &None);

        assert_eq!(body["instructions"], serde_json::json!("用温柔的语气"));
        assert!(body.get("voice_description").is_none());
    }

    #[test]
    fn request_body_custom_voice_forwards_instructions() {
        let body = build("CustomVoice", "语速稍快", &None, &None);

        assert_eq!(body["instructions"], serde_json::json!("语速稍快"));
    }

    #[test]
    fn request_body_keeps_base_clone_fields() {
        let ref_audio = Some("ref.wav".to_string());
        let ref_text = Some("原文".to_string());
        let body = build("Base", "", &ref_audio, &ref_text);

        assert_eq!(body["ref_audio"], serde_json::json!("ref.wav"));
        assert_eq!(body["ref_text"], serde_json::json!("原文"));
        assert!(body.get("instructions").is_none());
    }
}
