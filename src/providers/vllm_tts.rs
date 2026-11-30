/// vLLM TTS Provider — HTTP streaming
///
/// 每个句子发送独立的 POST /v1/audio/speech 请求，通过 chunked response 流式接收 PCM 音频。
/// finish_input() 触发所有待发送句子的并发请求。
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use crate::config::AppConfig;
use crate::providers::tts_guard::AudioDurationGuard;
use crate::providers::tts_text::split_tts_fragments;
use crate::providers::{
    ProviderError, ProviderResult, ProviderState, TtsProvider, TtsSessionConfig,
};
use crate::task::spawn_logged;

// 请求整体超时由 `vllm.tts_timeout_seconds` 控制，避免硬编码。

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

/// 短句也要够用的生成长度下限（12Hz codec 下约 2 秒音频）。
const MIN_TTS_MAX_NEW_TOKENS: u32 = 24;

/// 会话没带 instructions 时退回默认朗读约束；两边都空就不发送 instructions。
fn effective_instructions(session: Option<&str>, default: &str) -> String {
    match session.map(str::trim).filter(|value| !value.is_empty()) {
        Some(session) => session.to_string(),
        None => default.trim().to_string(),
    }
}

pub struct VllmTtsProvider {
    base_url: String,
    model: String,
    api_key: String,
    /// 采样种子。固定后同一句同音色的音频完全可复现；负数 = 不发送。
    tts_seed: i64,
    /// 每字允许生成的 codec token 数；0 = 不发送 max_new_tokens。
    max_new_tokens_per_char: f64,
    /// 会话没带 instructions 时使用的默认朗读约束（空串 = 不发送）。
    default_instructions: String,
    /// 输出采样率与时长护栏倍数（护栏只打 warn，不打断）。
    sample_rate: u32,
    duration_guard_ratio: f64,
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
            tts_seed: config.vllm_tts_seed,
            max_new_tokens_per_char: config.vllm_tts_max_new_tokens_per_char,
            default_instructions: config.vllm_tts_default_instructions.clone(),
            sample_rate: config.tts_sample_rate,
            duration_guard_ratio: config.tts_duration_guard_ratio,
            client: reqwest::Client::builder()
                // 下限 1s：配置误写 0 时不应退化为立即超时。
                .timeout(Duration::from_secs(config.vllm_tts_timeout_seconds.max(1)))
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

    /// 按句长估算允许生成的最大 codec token 数。
    ///
    /// Qwen3-TTS 是 12Hz codec（12 token/秒音频），实测约 3 token/字；配置里给 6
    /// 就是 2 倍余量。换模型/换 codec 时只改配置，不动代码。
    fn max_new_tokens_for(text: &str, per_char: f64) -> Option<u32> {
        if per_char <= 0.0 {
            return None;
        }
        let chars = text
            .chars()
            .filter(|ch| ch.is_alphanumeric())
            .count()
            .max(1);
        let raw = (chars as f64 * per_char).ceil();
        Some((raw as u32).max(MIN_TTS_MAX_NEW_TOKENS))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_request_body(
        model: &str,
        text: &str,
        voice: &str,
        seed: i64,
        max_new_tokens: Option<u32>,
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
        // 固定种子：不传时 vLLM 每次采样都不同，同一句会得到时长、语气甚至音色
        // 都不同的音频，偶尔还会凭空多出笑声；固定后同一输入可完全复现。
        // 负数表示显式关闭（例如需要多样化的朗读风格时）。
        if seed >= 0 {
            body["seed"] = serde_json::json!(seed);
        }
        // 兜底封顶：种子只能让「跑飞」变成「可复现地跑飞」，
        // 这里按句长给出上限，模型失控时在合理处干净截断。
        if let Some(max_new_tokens) = max_new_tokens {
            body["max_new_tokens"] = serde_json::json!(max_new_tokens);
        }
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

    /// 统一错误上报：只在当前请求仍然有效时通知调用方。
    async fn report_error(inner: &Arc<Mutex<Inner>>, request_id: u32, err: ProviderError) {
        let guard = inner.lock().await;
        if guard.current_request_id != request_id {
            return;
        }
        for cb in &guard.error_handlers {
            cb(err.clone());
        }
    }

    /// 200 响应也可能是 JSON/text 错误体，不能直接当 PCM 播放。
    fn is_non_audio_response(content_type: &str) -> bool {
        let normalized = content_type.to_ascii_lowercase();
        normalized.contains("json") || normalized.starts_with("text/")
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
        mut duration_guard: Option<AudioDurationGuard>,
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
                Self::report_error(
                    &inner,
                    request_id,
                    ProviderError::connect(format!("TTS request failed: {e}")),
                )
                .await;
                return;
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let body_text = resp.text().await.unwrap_or_default();
            Self::report_error(
                &inner,
                request_id,
                ProviderError::external(format!("TTS failed: {status} {body_text}")),
            )
            .await;
            return;
        }

        // 200 也可能是错误体（模型名不匹配、参数不支持）。
        // 不校验就会把 JSON 当成 PCM 直接播成噪音。
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        if Self::is_non_audio_response(&content_type) {
            let body_text = resp.text().await.unwrap_or_default();
            let preview: String = body_text.chars().take(500).collect();
            Self::report_error(
                &inner,
                request_id,
                ProviderError::external(format!(
                    "TTS 返回非音频响应（Content-Type: {content_type}）: {preview}"
                )),
            )
            .await;
            return;
        }

        let mut stream = resp.bytes_stream();
        // 保留跨 chunk 的半个样本，保证交给前端的块长度恒为偶数。
        let mut pending = BytesMut::new();
        while let Some(chunk_result) = stream.next().await {
            match chunk_result {
                Ok(chunk) => {
                    let state = inner.lock().await;
                    if state.current_request_id != request_id {
                        return;
                    }
                    if let Some(audio_bytes) = take_aligned_pcm(&mut pending, &chunk) {
                        // 只告警不断流：误报只是一条日志，漏报才是用户听到的长怪声。
                        if let Some(guard) = duration_guard.as_mut() {
                            if guard.observe(audio_bytes.len()) {
                                tracing::warn!(
                                    "[sentence {sentence_id}] TTS audio {:.1}s exceeds guard {:.1}s for {} chars; model may have rambled",
                                    guard.seconds(),
                                    guard.limit_seconds(),
                                    guard.chars()
                                );
                            }
                        }
                        for cb in &state.audio_chunk_handlers {
                            cb(audio_bytes.clone(), sentence_id);
                        }
                    }
                }
                Err(e) => {
                    Self::report_error(
                        &inner,
                        request_id,
                        ProviderError::receive(format!("TTS stream error: {e}")),
                    )
                    .await;
                    return;
                }
            }
        }

        // 流结束时残留的 1 个字节配不成一个 16-bit 样本，只能丢弃；
        // 分句边界上必须清空，否则会错位到下一句。
        if !pending.is_empty() {
            tracing::debug!(
                "[sentence {sentence_id}] dropping {} trailing byte(s) that cannot form a 16-bit sample",
                pending.len()
            );
        }

        let guard = inner.lock().await;
        if guard.current_request_id == request_id && is_last_fragment {
            for cb in &guard.sentence_done_handlers {
                cb(sentence_id);
            }
        }
    }
}

/// 把任意长度的 PCM 分片拼成 16-bit 对齐的块。
///
/// HTTP 流的分片边界不保证落在采样边界上：直接把奇数字节交给前端会让
/// `new Int16Array(buf)` 抛 RangeError，或者在累积解码时让后续样本整体
/// 错位半个样本。这里保留最后 1 个字节等下一片补齐，返回值长度恒为偶数。
fn take_aligned_pcm(pending: &mut BytesMut, chunk: &[u8]) -> Option<Bytes> {
    pending.extend_from_slice(chunk);
    let aligned = pending.len() - pending.len() % 2;
    if aligned == 0 {
        return None;
    }
    Some(pending.split_to(aligned).freeze())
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
        guard.current_instructions =
            effective_instructions(config.instructions.as_deref(), &self.default_instructions);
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
        let model = self.model.clone();
        let api_key = self.api_key.clone();
        let client = self.client.clone();
        let seed = self.tts_seed;
        let max_new_tokens_per_char = self.max_new_tokens_per_char;
        let sample_rate = self.sample_rate;
        let duration_guard_ratio = self.duration_guard_ratio;

        // 逐句串行合成。vLLM-Omni 的流式 PCM 没有句间对齐信息，
        // 并发发送会让 chunk 交错到达，前端无法还原正确顺序；
        // 同一句拆出的多个 fragment 也会互相穿插。
        spawn_logged("vllm_tts_http_stream", {
            let inner = self.inner.clone();
            async move {
                for (i, sentence) in sentences.into_iter().enumerate() {
                    // barge-in / 新请求到来时立刻放弃剩余句子。
                    {
                        let guard = inner.lock().await;
                        if guard.current_request_id != request_id {
                            return;
                        }
                    }

                    let max_new_tokens =
                        Self::max_new_tokens_for(&sentence.text, max_new_tokens_per_char);
                    let duration_guard =
                        AudioDurationGuard::new(&sentence.text, sample_rate, duration_guard_ratio);
                    let body = Self::build_request_body(
                        &model,
                        &sentence.text,
                        &voice,
                        seed,
                        max_new_tokens,
                        &task_type,
                        &language,
                        &instructions,
                        &ref_audio,
                        &ref_text,
                    );

                    Self::stream_sentence(
                        client.clone(),
                        url.clone(),
                        body,
                        api_key.clone(),
                        sentence.sentence_id,
                        sentence.is_last_fragment,
                        request_id,
                        inner.clone(),
                        duration_guard,
                    )
                    .await;

                    if i + 1 == total {
                        let mut guard = inner.lock().await;
                        if guard.current_request_id == request_id {
                            // 整批合成结束，归还并发额度。
                            guard.active_permit = None;
                            for cb in &guard.session_done_handlers {
                                cb();
                            }
                        }
                    }
                }
            }
        });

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
    use super::effective_instructions;
    use super::take_aligned_pcm;
    use super::VllmTtsProvider;
    use super::MIN_TTS_MAX_NEW_TOKENS;
    use bytes::{Bytes, BytesMut};

    #[test]
    fn aligned_pcm_passes_even_chunks_intact() {
        let mut pending = BytesMut::new();
        let out = take_aligned_pcm(&mut pending, &[1, 2, 3, 4]).expect("aligned chunk");

        assert_eq!(out, Bytes::from_static(&[1, 2, 3, 4]));
        assert!(pending.is_empty());
    }

    #[test]
    fn odd_chunk_holds_trailing_byte_for_next_chunk() {
        let mut pending = BytesMut::new();

        let first = take_aligned_pcm(&mut pending, &[1, 2, 3]).expect("even prefix");
        assert_eq!(first, Bytes::from_static(&[1, 2]));
        assert_eq!(pending.as_ref(), &[3]);

        let second = take_aligned_pcm(&mut pending, &[4, 5]).expect("aligned after merge");
        assert_eq!(second, Bytes::from_static(&[3, 4]));
        assert_eq!(pending.as_ref(), &[5]);
    }

    #[test]
    fn single_byte_chunks_never_emit_half_a_sample() {
        let mut pending = BytesMut::new();

        assert!(take_aligned_pcm(&mut pending, &[0x11]).is_none());
        assert_eq!(pending.as_ref(), &[0x11]);

        let out = take_aligned_pcm(&mut pending, &[0x22]).expect("now aligned");
        assert_eq!(out, Bytes::from_static(&[0x11, 0x22]));
        assert!(pending.is_empty());
    }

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
            42,
            Some(96),
            task_type,
            "Auto",
            instructions,
            ref_audio,
            ref_text,
        )
    }

    #[test]
    fn non_audio_response_detection() {
        assert!(VllmTtsProvider::is_non_audio_response("application/json"));
        assert!(VllmTtsProvider::is_non_audio_response(
            "application/json; charset=utf-8"
        ));
        assert!(VllmTtsProvider::is_non_audio_response("Application/JSON"));
        assert!(VllmTtsProvider::is_non_audio_response("text/plain"));

        assert!(!VllmTtsProvider::is_non_audio_response("audio/pcm"));
        assert!(!VllmTtsProvider::is_non_audio_response(
            "application/octet-stream"
        ));
        assert!(!VllmTtsProvider::is_non_audio_response(""));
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
    fn request_body_pins_the_sampling_seed() {
        let body = build("CustomVoice", "", &None, &None);
        assert_eq!(body["seed"], serde_json::json!(42));
    }

    #[test]
    fn default_instructions_fill_in_only_when_session_has_none() {
        assert_eq!(
            effective_instructions(Some("温柔一点"), "默认约束"),
            "温柔一点"
        );
        assert_eq!(effective_instructions(Some("   "), "默认约束"), "默认约束");
        assert_eq!(effective_instructions(None, "默认约束"), "默认约束");
        // 默认值配成空串时，不发送 instructions。
        assert_eq!(effective_instructions(None, "  "), "");
    }

    #[test]
    fn request_body_carries_the_generation_cap() {
        let body = build("CustomVoice", "", &None, &None);
        assert_eq!(body["max_new_tokens"], serde_json::json!(96));
    }

    #[test]
    fn max_new_tokens_scales_with_readable_chars() {
        let text = "第一点，需要确认服务器状态。";
        let chars = text.chars().filter(|c| c.is_alphanumeric()).count() as f64;
        assert_eq!(
            VllmTtsProvider::max_new_tokens_for(text, 6.0),
            Some((chars * 6.0).ceil() as u32)
        );
        // 极短句也要有下限，否则一句话只能生成几个 token。
        assert_eq!(
            VllmTtsProvider::max_new_tokens_for("好", 6.0),
            Some(MIN_TTS_MAX_NEW_TOKENS)
        );
        // 0 = 关闭封顶。
        assert_eq!(VllmTtsProvider::max_new_tokens_for("你好", 0.0), None);
    }

    #[test]
    fn negative_seed_is_omitted_to_restore_random_sampling() {
        let body = VllmTtsProvider::build_request_body(
            "Qwen/Qwen3-TTS-12Hz-1.7B-CustomVoice",
            "你好",
            "vivian",
            -1,
            None,
            "CustomVoice",
            "Auto",
            "",
            &None,
            &None,
        );
        assert!(body.get("seed").is_none());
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
