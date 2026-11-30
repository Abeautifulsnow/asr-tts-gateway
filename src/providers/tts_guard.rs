//! TTS 音频时长护栏。
//!
//! 只做观测与告警，不介入播放：误报的代价是一条日志，而漏报的代价是用户听到
//! 一段莫名其妙的长时间怪声。阈值按「字数 / 正常语速」估算，比例可配置。

/// 中文正常朗读语速（字/秒），用于估算一句话的期望时长。
///
/// 这是经验值，只影响告警灵敏度，不影响音频本身；不同语种/语速会有偏差，
/// 所以阈值上还额外留了 1 秒余量，并在配置里提供倍数调节。
pub const CHARS_PER_SECOND: f64 = 4.5;

/// 单句音频时长护栏。
#[derive(Debug)]
pub struct AudioDurationGuard {
    chars: usize,
    bytes_per_second: f64,
    limit_seconds: f64,
    seen_bytes: u64,
    tripped: bool,
}

impl AudioDurationGuard {
    /// `ratio <= 0` 或采样率为 0 时返回 `None`，表示关闭护栏。
    pub fn new(text: &str, sample_rate: u32, ratio: f64) -> Option<Self> {
        if ratio <= 0.0 || sample_rate == 0 {
            return None;
        }
        let chars = text.chars().filter(|ch| ch.is_alphanumeric()).count();
        if chars == 0 {
            return None;
        }
        let expected_seconds = chars as f64 / CHARS_PER_SECOND;
        Some(Self {
            chars,
            // 16-bit 单声道 PCM
            bytes_per_second: sample_rate as f64 * 2.0,
            limit_seconds: expected_seconds * ratio + 1.0,
            seen_bytes: 0,
            tripped: false,
        })
    }

    /// 喂入一段音频字节；返回 `true` 表示刚刚越线（同一句只报一次）。
    pub fn observe(&mut self, bytes: usize) -> bool {
        if self.tripped {
            return false;
        }
        self.seen_bytes += bytes as u64;
        if self.seen_bytes as f64 > self.limit_seconds * self.bytes_per_second {
            self.tripped = true;
            return true;
        }
        false
    }

    pub fn chars(&self) -> usize {
        self.chars
    }

    /// 已收到的音频时长（秒）。
    pub fn seconds(&self) -> f64 {
        self.seen_bytes as f64 / self.bytes_per_second
    }

    /// 触发告警的时长阈值（秒）。
    pub fn limit_seconds(&self) -> f64 {
        self.limit_seconds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_speech_never_trips() {
        // 10 个字约 2.2 秒；实际给 3 秒的音频，护栏不应触发。
        let mut guard = AudioDurationGuard::new("十个字的正常句子内容", 24000, 3.0).unwrap();
        assert!(!guard.observe(3 * 48000));
    }

    #[test]
    fn runaway_audio_trips_exactly_once() {
        // 2 个字期望 0.44s，阈值 = 0.44*3 + 1 ≈ 2.3s；给 10 秒必然越线。
        let mut guard = AudioDurationGuard::new("你好", 24000, 3.0).unwrap();
        assert!(guard.observe(10 * 48000));
        assert!(!guard.observe(48000), "only report once per sentence");
    }

    #[test]
    fn disabled_ratio_or_empty_text_yields_no_guard() {
        assert!(AudioDurationGuard::new("你好", 24000, 0.0).is_none());
        assert!(AudioDurationGuard::new("", 24000, 3.0).is_none());
        assert!(AudioDurationGuard::new("😄", 24000, 3.0).is_none());
    }

    #[test]
    fn reports_chars_and_seconds_for_logging() {
        let mut guard = AudioDurationGuard::new("你好呀", 16000, 3.0).unwrap();
        guard.observe(32000); // 1 秒 @16k/mono/16-bit
        assert_eq!(guard.chars(), 3);
        assert!((guard.seconds() - 1.0).abs() < 1e-6);
    }
}
