//! Barge-in Detector: AI 说话时检测用户语音活动，触发打断
//!
//! 检测逻辑：
//! 1. 计算 PCM 16-bit 音频帧的 RMS 能量
//! 2. 能量超过 silence_threshold 时开始累积 speech_start_time
//! 3. 连续语音持续 >= min_speech_duration_ms 后才触发打断
//! 4. 能量回落到阈值以下时重置计时，防止短暂噪声误触发
use std::time::Instant;

pub struct BargeInConfig {
    pub enabled: bool,
    pub silence_threshold: f32,
    pub min_speech_duration_ms: u64,
    pub cooldown_ms: u64,
}

/// Default RMS energy below which a PCM frame is treated as silence by
/// [`BargeInDetector`]. Exposed so the ASR silence-timeout heuristic in
/// `voice_session` can derive its own threshold from this baseline instead of
/// hard-coding a sibling magic number.
pub const DEFAULT_SILENCE_THRESHOLD: f32 = 0.01;

impl Default for BargeInConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            silence_threshold: DEFAULT_SILENCE_THRESHOLD,
            min_speech_duration_ms: 100,
            cooldown_ms: 1000,
        }
    }
}

pub struct BargeInDetector {
    config: BargeInConfig,
    is_active: bool,
    last_barge_in_time: u64,
    speech_start_time: Option<Instant>,
    on_barge_in: Option<Box<dyn Fn() + Send + Sync>>,
}

impl BargeInDetector {
    pub fn new(config: Option<BargeInConfig>) -> Self {
        Self {
            config: config.unwrap_or_default(),
            is_active: false,
            last_barge_in_time: 0,
            speech_start_time: None,
            on_barge_in: None,
        }
    }

    pub fn process_audio(&mut self, audio: &[u8]) -> bool {
        if !self.is_active || !self.config.enabled {
            return false;
        }

        let energy = calculate_pcm_energy(audio);
        if energy > self.config.silence_threshold {
            let now = Instant::now();
            if self.speech_start_time.is_none() {
                self.speech_start_time = Some(now);
                return false;
            }
            let elapsed_ms = self.speech_start_time.unwrap().elapsed().as_millis() as u64;
            if elapsed_ms >= self.config.min_speech_duration_ms {
                return self.handle_speech_detected();
            }
            return false;
        }

        self.speech_start_time = None;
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
        self.speech_start_time = None;
        tracing::info!("Barge-in detected! Triggering interrupt...");
        if let Some(cb) = &self.on_barge_in {
            cb();
        }
        true
    }

    pub fn activate(&mut self) {
        self.is_active = true;
        self.speech_start_time = None;
    }

    pub fn deactivate(&mut self) {
        self.is_active = false;
        self.speech_start_time = None;
    }

    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.is_active = false;
        self.last_barge_in_time = 0;
        self.speech_start_time = None;
    }

    pub fn on_barge_in(&mut self, callback: Box<dyn Fn() + Send + Sync>) {
        self.on_barge_in = Some(callback);
    }
}

/// RMS energy of a little-endian PCM 16-bit buffer, normalised to [0.0, 1.0].
/// Shared between barge-in detection and ASR silence-timeout speech detection
/// so vLLM (HTTP batch) sessions can also tell whether the user is speaking.
pub fn calculate_pcm_energy(audio: &[u8]) -> f32 {
    // `as_chunks` keeps this allocation-free; a trailing odd byte is ignored,
    // which matches the previous `chunks_exact(2)` behaviour.
    let (samples, _remainder) = audio.as_chunks::<2>();
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples
        .iter()
        .map(|c| {
            let sample = i16::from_le_bytes(*c);
            (sample as f64).powi(2)
        })
        .sum();
    let rms = (sum / samples.len() as f64).sqrt();
    (rms / 32768.0).min(1.0) as f32
}

#[cfg(test)]
mod tests {
    use super::calculate_pcm_energy;

    fn pcm_bytes(sample: i16, count: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(count * 2);
        for _ in 0..count {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn empty_audio_has_zero_energy() {
        assert_eq!(calculate_pcm_energy(&[]), 0.0);
    }

    #[test]
    fn silence_has_zero_energy() {
        assert_eq!(calculate_pcm_energy(&pcm_bytes(0, 8)), 0.0);
    }

    #[test]
    fn full_scale_pcm_clips_to_one() {
        assert_eq!(calculate_pcm_energy(&pcm_bytes(i16::MIN, 16)), 1.0);
    }

    #[test]
    fn half_scale_is_half_energy() {
        let energy = calculate_pcm_energy(&pcm_bytes(i16::MAX / 2, 16));
        assert!((0.49..0.51).contains(&energy), "energy={energy}");
    }

    #[test]
    fn trailing_odd_byte_is_ignored() {
        let mut bytes = pcm_bytes(i16::MIN, 16);
        let aligned = calculate_pcm_energy(&bytes);
        bytes.push(0x7f);

        assert_eq!(calculate_pcm_energy(&bytes), aligned);
    }
}
