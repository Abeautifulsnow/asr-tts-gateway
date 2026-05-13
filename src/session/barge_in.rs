//! Barge-in Detector: AI 说话时检测用户语音活动，触发打断
pub struct BargeInConfig {
    pub enabled: bool,
    pub silence_threshold: f32,
    pub min_speech_duration_ms: u64,
    pub cooldown_ms: u64,
}

impl Default for BargeInConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            silence_threshold: 0.01,
            min_speech_duration_ms: 100,
            cooldown_ms: 1000,
        }
    }
}

pub struct BargeInDetector {
    config: BargeInConfig,
    is_active: bool,
    last_barge_in_time: u64,
    on_barge_in: Option<Box<dyn Fn() + Send + Sync>>,
}

impl BargeInDetector {
    pub fn new(config: Option<BargeInConfig>) -> Self {
        Self {
            config: config.unwrap_or_default(),
            is_active: false,
            last_barge_in_time: 0,
            on_barge_in: None,
        }
    }

    pub fn process_audio(&mut self, audio: &[u8]) -> bool {
        if !self.is_active || !self.config.enabled {
            return false;
        }

        let energy = self.calculate_energy(audio);
        if energy > self.config.silence_threshold {
            return self.handle_speech_detected();
        }
        false
    }

    fn handle_speech_detected(&mut self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        if now - self.last_barge_in_time < self.config.cooldown_ms {
            return false;
        }

        self.last_barge_in_time = now;
        tracing::info!("Barge-in detected! Triggering interrupt...");
        if let Some(cb) = &self.on_barge_in {
            cb();
        }
        true
    }

    fn calculate_energy(&self, audio: &[u8]) -> f32 {
        if audio.is_empty() {
            return 0.0;
        }
        // PCM 16-bit → samples
        let samples: Vec<i16> = audio
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();

        if samples.is_empty() {
            return 0.0;
        }

        let sum: f64 = samples.iter().map(|&s| (s as f64).powi(2)).sum();
        let rms = (sum / samples.len() as f64).sqrt();
        (rms / 32768.0).min(1.0) as f32
    }

    pub fn activate(&mut self) {
        self.is_active = true;
    }

    pub fn deactivate(&mut self) {
        self.is_active = false;
    }

    pub fn reset(&mut self) {
        self.is_active = false;
        self.last_barge_in_time = 0;
    }

    pub fn on_barge_in(&mut self, callback: Box<dyn Fn() + Send + Sync>) {
        self.on_barge_in = Some(callback);
    }
}
