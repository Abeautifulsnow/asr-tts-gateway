use async_trait::async_trait;
use bytes::Bytes;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore};

use crate::config::AppConfig;
use crate::providers::{AsrProvider, AsrResult, ProviderError, ProviderResult, ProviderState};

pub struct VllmAsrProvider {
    base_url: String,
    model: String,
    api_key: String,
    client: reqwest::Client,
    sample_rate: Mutex<u32>,
    stream_state: Mutex<StreamState>,
    state: Mutex<ProviderState>,
    limit: Arc<Semaphore>,
}

#[derive(Default)]
struct StreamState {
    session_id: Option<String>,
    audio_buffer: Vec<u8>,
}

/// Wrap raw 16-bit mono PCM bytes in a minimal WAV header.
fn pcm_to_wav(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
    let block_align = channels * bits_per_sample / 8;
    let data_size = pcm.len() as u32;
    let riff_size = 36 + data_size;

    let mut buf = Vec::with_capacity(44 + pcm.len());
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    // fmt sub-chunk
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes()); // sub-chunk size
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits_per_sample.to_le_bytes());
    // data sub-chunk
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_size.to_le_bytes());
    buf.extend_from_slice(pcm);
    buf
}

impl VllmAsrProvider {
    pub fn new(config: &AppConfig, limit: Arc<Semaphore>) -> Self {
        Self {
            base_url: config.vllm_asr_base_url.clone(),
            model: config.vllm_asr_model.clone(),
            api_key: config.vllm_api_key.clone(),
            client: reqwest::Client::builder()
                // 推理耗时随音频长度、硬件和首次加载模型而变，不做硬编码。
                // 下限 1s：配置误写 0 时不应退化为立即超时。
                .timeout(Duration::from_secs(config.vllm_asr_timeout_seconds.max(1)))
                .build()
                .expect("failed to build reqwest client"),
            sample_rate: Mutex::new(config.asr_sample_rate),
            stream_state: Mutex::new(StreamState::default()),
            state: Mutex::new(ProviderState::Idle),
            limit,
        }
    }
}

#[async_trait]
impl AsrProvider for VllmAsrProvider {
    async fn init(&self) -> ProviderResult<()> {
        tracing::info!(
            "VllmAsrProvider initialized: {}, model: {}",
            self.base_url,
            self.model
        );
        *self.state.lock().await = ProviderState::Ready;
        Ok(())
    }

    async fn configure(&self, config: &crate::providers::AsrSessionConfig) -> ProviderResult<()> {
        *self.sample_rate.lock().await = config.sample_rate;
        Ok(())
    }

    async fn recognize(&self, audio: &[u8], session_id: &str) -> ProviderResult<AsrResult> {
        tracing::debug!("[{session_id}] ASR recognize, audio: {} bytes", audio.len());
        let _permit = self
            .limit
            .clone()
            .try_acquire_owned()
            .map_err(|_| ProviderError::busy("vLLM concurrency limit reached"))?;
        *self.state.lock().await = ProviderState::Streaming;

        let sr = *self.sample_rate.lock().await;
        let wav = pcm_to_wav(audio, sr);

        let form = reqwest::multipart::Form::new()
            .part(
                "file",
                reqwest::multipart::Part::bytes(wav)
                    .file_name("audio.wav")
                    .mime_str("audio/wav")
                    .unwrap(),
            )
            .text("model", self.model.clone());

        let url = format!("{}/v1/audio/transcriptions", self.base_url);
        let resp = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .multipart(form)
            .send()
            .await
            .map_err(|e| {
                let err = ProviderError::connect(format!("ASR request failed: {e}"));
                err
            })?;

        if !resp.status().is_success() {
            let s = resp.status();
            let b = resp.text().await.unwrap_or_default();
            *self.state.lock().await = ProviderState::Failed;
            return Err(ProviderError::external(format!("ASR failed: {s} {b}")));
        }

        let text_str = resp
            .text()
            .await
            .map_err(|e| ProviderError::receive(e.to_string()))?;
        let v: serde_json::Value =
            serde_json::from_str(&text_str).map_err(|e: serde_json::Error| {
                ProviderError::receive(format!("Invalid ASR response JSON: {e}"))
            })?;

        let text = v["text"].as_str().unwrap_or("").to_string();
        let lang = v["language"].as_str().map(|s: &str| s.to_string());
        tracing::info!("[{session_id}] ASR result: \"{text}\"");
        *self.state.lock().await = ProviderState::Ready;
        Ok(AsrResult {
            text,
            language: lang,
            emotion: None,
        })
    }

    async fn start_session(&self, session_id: &str) -> ProviderResult<()> {
        let mut state = self.stream_state.lock().await;
        state.session_id = Some(session_id.to_string());
        state.audio_buffer.clear();
        *self.state.lock().await = ProviderState::Streaming;
        Ok(())
    }

    async fn send_audio(&self, audio: Bytes) -> ProviderResult<()> {
        let mut state = self.stream_state.lock().await;
        if state.session_id.is_some() {
            state.audio_buffer.extend_from_slice(&audio);
            Ok(())
        } else {
            Err(ProviderError::invalid_state(
                "Cannot send ASR audio before start_session",
            ))
        }
    }

    async fn end_session(&self) -> ProviderResult<AsrResult> {
        let (session_id, audio) = {
            let mut state = self.stream_state.lock().await;
            let session_id = state
                .session_id
                .take()
                .unwrap_or_else(|| "streaming".to_string());
            let audio = std::mem::take(&mut state.audio_buffer);
            (session_id, audio)
        };

        if audio.is_empty() {
            *self.state.lock().await = ProviderState::Ready;
            return Ok(AsrResult {
                text: String::new(),
                language: Some("zh".into()),
                emotion: None,
            });
        }

        self.recognize(&audio, &session_id).await
    }

    async fn cancel_session(&self) -> ProviderResult<()> {
        let mut state = self.stream_state.lock().await;
        state.session_id = None;
        state.audio_buffer.clear();
        *self.state.lock().await = ProviderState::Stopped;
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
        *self.state.lock().await
    }

    async fn destroy(&self) -> ProviderResult<()> {
        self.cancel_session().await?;
        tracing::info!("VllmAsrProvider destroyed");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::pcm_to_wav;

    #[test]
    fn wav_header_has_correct_structure() {
        let pcm = vec![0u8; 320]; // 10ms of 16kHz 16-bit mono
        let wav = pcm_to_wav(&pcm, 16000);

        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
        // Total: 44 header + 320 data
        assert_eq!(wav.len(), 44 + 320);
        // RIFF size = file_size - 8
        let riff_size = u32::from_le_bytes(wav[4..8].try_into().unwrap());
        assert_eq!(riff_size, (44 + 320 - 8) as u32);
        // data chunk size
        let data_size = u32::from_le_bytes(wav[40..44].try_into().unwrap());
        assert_eq!(data_size, 320);
        // sample rate
        let sr = u32::from_le_bytes(wav[24..28].try_into().unwrap());
        assert_eq!(sr, 16000);
    }
}
