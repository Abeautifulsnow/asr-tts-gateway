use async_trait::async_trait;
use bytes::Bytes;
use std::time::Duration;
use tokio::sync::Mutex;

use crate::config::AppConfig;
use crate::providers::{AsrProvider, AsrResult};

pub struct VllmAsrProvider {
    base_url: String,
    model: String,
    client: reqwest::Client,
    stream_state: Mutex<StreamState>,
}

#[derive(Default)]
struct StreamState {
    session_id: Option<String>,
    audio_buffer: Vec<u8>,
}

impl VllmAsrProvider {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            base_url: config.vllm_base_url.clone(),
            model: config.vllm_asr_model.clone(),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .expect("failed to build reqwest client"),
            stream_state: Mutex::new(StreamState::default()),
        }
    }
}

#[async_trait]
impl AsrProvider for VllmAsrProvider {
    async fn init(&self) -> Result<(), String> {
        tracing::info!(
            "VllmAsrProvider initialized: {}, model: {}",
            self.base_url,
            self.model
        );
        Ok(())
    }

    async fn recognize(&self, audio: &[u8], session_id: &str) -> Result<AsrResult, String> {
        tracing::debug!("[{session_id}] ASR recognize, audio: {} bytes", audio.len());

        let form = reqwest::multipart::Form::new()
            .part(
                "file",
                reqwest::multipart::Part::bytes(audio.to_vec())
                    .file_name("audio.pcm")
                    .mime_str("audio/pcm")
                    .unwrap(),
            )
            .text("model", self.model.clone());

        let url = format!("{}/v1/audio/transcriptions", self.base_url);
        let resp = self
            .client
            .post(&url)
            .header("Authorization", "Bearer EMPTY")
            .multipart(form)
            .send()
            .await
            .map_err(|e| format!("ASR request failed: {e}"))?;

        if !resp.status().is_success() {
            let s = resp.status();
            let b = resp.text().await.unwrap_or_default();
            return Err(format!("ASR failed: {s} {b}"));
        }

        let text_str = resp.text().await.map_err(|e| e.to_string())?;
        let v: serde_json::Value =
            serde_json::from_str(&text_str).map_err(|e: serde_json::Error| e.to_string())?;

        let text = v["text"].as_str().unwrap_or("").to_string();
        let lang = v["language"].as_str().map(|s: &str| s.to_string());
        tracing::info!("[{session_id}] ASR result: \"{text}\"");
        Ok(AsrResult {
            text,
            language: lang,
            emotion: None,
        })
    }

    async fn start_session(&self, session_id: &str) -> Result<(), String> {
        let mut state = self.stream_state.lock().await;
        state.session_id = Some(session_id.to_string());
        state.audio_buffer.clear();
        Ok(())
    }

    async fn send_audio(&self, audio: Bytes) -> Result<(), String> {
        let mut state = self.stream_state.lock().await;
        if state.session_id.is_some() {
            state.audio_buffer.extend_from_slice(&audio);
        }
        Ok(())
    }

    async fn end_session(&self) -> Result<AsrResult, String> {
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
            return Ok(AsrResult {
                text: String::new(),
                language: Some("zh".into()),
                emotion: None,
            });
        }

        self.recognize(&audio, &session_id).await
    }

    async fn cancel_session(&self) {
        let mut state = self.stream_state.lock().await;
        state.session_id = None;
        state.audio_buffer.clear();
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

    async fn destroy(&self) {
        tracing::info!("VllmAsrProvider destroyed");
    }
}
