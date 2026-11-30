/// VoiceSession: 管理单个客户端的语音交互状态
///
/// 全双工增强：ASR + TTS 并行、Barge-in 打断、话轮管理、延迟监控
use std::sync::{Arc, LazyLock};

use super::barge_in::{calculate_pcm_energy, BargeInDetector};
use super::turn_taking::TurnTakingManager;
use super::types::*;
use crate::providers::tts_text::strip_stage_directions;
use crate::providers::{
    AsrProvider, AsrSessionConfig, ProviderError, ProviderResult, TtsProvider, TtsSessionConfig,
};

/// 自动静默检测阈值：连续 N 次相同 interim 文本则触发 auto-endpoint
/// 默认值可通过 config.yaml session.asr_stable_duration_ms 覆盖
const DEFAULT_STABLE_DURATION_MS: u64 = 1200;

/// 强制分割时句子的最小长度（字符数），低于此值不触发边界分割
const MIN_FORCE_SPLIT_CHARS: usize = 5;

static RE_TABLE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\|[^\n]*\|").expect("valid table regex"));
static RE_HEADING: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"#{1,6}\s+").expect("valid heading regex"));
static RE_BOLD: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\*\*(.*?)\*\*").expect("valid bold regex"));
static RE_ITALIC: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\*(.*?)\*").expect("valid italic regex"));
static RE_CODE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"`([^`]*)`").expect("valid inline code regex"));
static RE_LINK: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\[([^\]]+)\]\([^)]+\)").expect("valid link regex"));
static RE_LIST: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)^[-*+]\s+").expect("valid list regex"));
static RE_QUOTE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?m)^>\s+").expect("valid quote regex"));
static RE_DECIMAL: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(\d)\.(\d)").expect("valid decimal regex"));
static RE_SPACE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\s+").expect("valid whitespace regex"));

/// 音色解析结果分类。
///
/// 日志与后续逻辑都只看这个枚举，不再各自重新判断一次「是否回退」，
/// 避免匹配规则改动后两处结论不一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceOutcome {
    /// 前端未传（或用默认值）。
    Default,
    /// 命中白名单；白名单为空时原样透传也算命中。
    Matched,
    /// 不在白名单内，已回退默认音色。
    Fallback,
}

struct ResolvedVoice {
    voice: String,
    outcome: VoiceOutcome,
}

/// 解析本次会话的 TTS 音色。
///
/// - 前端未传或只传空白 → 用当前 provider 的默认音色（启动时已校验它落在白名单内，
///   见 `AppConfig::validate`，所以这里不再二次校验默认值）；
/// - 配置了白名单且命中（大小写不敏感）→ 用白名单里的规范写法；
/// - 配置了白名单但未命中 → 告警并回退默认音色，避免 provider 每句都 400；
/// - 白名单为空 → 不校验，原样透传（仅在配置里显式写成空列表时发生；两个 provider 段默认都有值）。
fn resolve_tts_voice(
    requested_voice: Option<&str>,
    default_tts_voice: &str,
    supported_voices: &[String],
) -> ResolvedVoice {
    let Some(requested) = requested_voice
        .map(str::trim)
        .filter(|voice| !voice.is_empty())
    else {
        return ResolvedVoice {
            voice: default_tts_voice.to_string(),
            outcome: VoiceOutcome::Default,
        };
    };

    if supported_voices.is_empty() {
        return ResolvedVoice {
            voice: requested.to_string(),
            outcome: VoiceOutcome::Matched,
        };
    }

    if let Some(canonical) = supported_voices
        .iter()
        .find(|voice| voice.eq_ignore_ascii_case(requested))
    {
        return ResolvedVoice {
            voice: canonical.clone(),
            outcome: VoiceOutcome::Matched,
        };
    }

    tracing::warn!(
        "ignoring unsupported TTS voice `{requested}`, falling back to `{default_tts_voice}`; supported: {}",
        supported_voices.join(", ")
    );
    ResolvedVoice {
        voice: default_tts_voice.to_string(),
        outcome: VoiceOutcome::Fallback,
    }
}

/// 把音色解析结果打成一行 info。
///
/// 命中白名单时没有其它日志，没有这行就无法区分「切了音色但没生效」和
/// 「被回退成默认值」；抽成独立函数是为了不让 `VoiceSession::new` 继续变长。
fn log_resolved_voice(session_id: &str, requested: Option<&str>, resolved: &ResolvedVoice) {
    let note = match resolved.outcome {
        VoiceOutcome::Default => " (config default)",
        VoiceOutcome::Matched => "",
        VoiceOutcome::Fallback => " (fallback: not in whitelist)",
    };
    match requested {
        Some(requested) => tracing::info!(
            "[{session_id}] TTS voice: requested=\"{requested}\" -> resolved=\"{}\"{note}",
            resolved.voice
        ),
        None => tracing::info!(
            "[{session_id}] TTS voice: requested=<none> -> resolved=\"{}\"{note}",
            resolved.voice
        ),
    }
}

/// 配置 ASR provider；失败只告警，不阻断会话建立。
async fn configure_asr_provider(
    session_id: &str,
    provider: &Arc<dyn AsrProvider>,
    options: &StartSessionOptions,
    sample_rate: u32,
) {
    provider
        .configure(&AsrSessionConfig {
            language: options.language.clone(),
            sample_rate,
        })
        .await
        .unwrap_or_else(|e| tracing::warn!("[{session_id}] ASR configure failed: {e}"));
}

/// 配置 TTS provider（传递完整会话参数）；失败只告警，不阻断会话建立。
async fn configure_tts_provider(
    session_id: &str,
    provider: &Arc<dyn TtsProvider>,
    options: &StartSessionOptions,
    voice: &str,
    sample_rate: u32,
) {
    provider
        .configure(&TtsSessionConfig {
            voice: voice.to_string(),
            instructions: options.instructions.clone(),
            task_type: options.task_type.clone(),
            language: options.language.clone(),
            ref_audio: options.ref_audio.clone(),
            ref_text: options.ref_text.clone(),
            sample_rate,
        })
        .await
        .unwrap_or_else(|e| tracing::warn!("[{session_id}] TTS configure failed: {e}"));
}

// ── 静音超时原因 ─────────────────────────────────────────
/// `on_silence_timeout` 的触发原因。上层据此决定是否回传 ASR 最终文本。
pub const SILENCE_REASON_ENDPOINT: &str = "endpoint-silence";
pub const SILENCE_REASON_MAX_UTTERANCE: &str = "max-utterance";
pub const SILENCE_REASON_NO_SPEECH: &str = "no-speech";

// ── 回调类型 ─────────────────────────────────────────
type TranscriptionCb = Box<dyn Fn(&str, &str, Option<&str>, bool) + Send + Sync>;
type TurnStateCb = Box<dyn Fn(&str, &TurnState) + Send + Sync>;
type BargeInCb = Box<dyn Fn(&str, u64) + Send + Sync>;
type AudioStartCb = Box<dyn Fn(&str, u32) + Send + Sync>;
type LlmStreamCb = Box<dyn Fn(&str, &str, bool) + Send + Sync>;
type AutoAsrEndCb = Box<dyn Fn(&str) + Send + Sync>;
/// 第二个参数是触发原因：`endpoint-silence` / `max-utterance` 表示用户说过话，
/// `no-speech` 表示全程未开口。上层据此决定是否把 ASR 最终文本回传前端。
type SilenceTimeoutCb = Box<dyn Fn(&str, &str) + Send + Sync>;
type BargeActionCb = Box<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone)]
pub struct VoiceSessionConfig {
    pub asr_sample_rate: u32,
    pub tts_sample_rate: u32,
    pub default_tts_voice: String,
    /// 当前 provider 接受的音色白名单（大小写不敏感）。空 = 不校验。
    pub supported_tts_voices: Vec<String>,
    pub stable_duration_ms: u64,
    pub silence_timeout_ms: u64,
    /// 检测到语音后，连续静音超过该值即判定「说完」。0 = 关闭，沿用固定窗口。
    pub endpoint_silence_ms: u64,
    /// 单轮 ASR 最长时长（兜底）。0 = 不限。
    pub max_utterance_ms: u64,
    /// 判定「有声」的 PCM RMS 能量阈值（归一化到 0.0~1.0）。
    pub energy_threshold: f32,
}

pub struct VoiceSession {
    pub session_id: String,
    #[allow(dead_code)]
    pub user_id: String,
    #[allow(dead_code)]
    pub voice: String,
    #[allow(dead_code)]
    pub instructions: Option<String>,
    #[allow(dead_code)]
    pub language: String,
    pub status: SessionStatus,
    #[allow(dead_code)]
    pub created_at: std::time::Instant,
    last_activity: std::time::Instant,

    // Provider（ASR + TTS 专属此 session）
    asr_provider: Arc<dyn AsrProvider>,
    tts_provider: Arc<dyn TtsProvider>,

    // 全双工组件
    turn_manager: TurnTakingManager,
    barge_in: BargeInDetector,
    latency: LatencyMetrics,
    is_full_duplex: bool,

    // ASR 状态追踪
    is_asr_active: bool,
    asr_audio_buffer: Vec<u8>,
    /// 用于流式 ASR：是否已经调用过 asr.start_session
    asr_session_started: bool,

    // ASR 自动静默检测
    last_interim_text: String,
    stable_since: Option<std::time::Instant>,
    stable_duration_ms: u64,
    asr_end_at: Option<std::time::Instant>,
    ai_speech_start_at: Option<std::time::Instant>,

    // ASR 无语音输入超时
    asr_started_at: Option<std::time::Instant>,
    has_spoken: bool,
    silence_timeout_fired: bool,
    silence_timeout_ms: u64,

    // ASR 能量断句（批式 provider 没有 interim 可用时的「说完」判定）
    endpoint_silence_ms: u64,
    max_utterance_ms: u64,
    energy_threshold: f32,
    has_speech_energy: bool,
    last_voice_at: Option<std::time::Instant>,

    // TTS 文本缓冲（服务端句子分割）
    tts_buffer: String,
    tts_send_index: u32,

    // ── 事件回调（SessionManager 创建时注册）──
    on_transcription: Vec<TranscriptionCb>,
    on_turn_state_change: Vec<TurnStateCb>,
    on_barge_in_detected: Vec<BargeInCb>,
    on_audio_start: Vec<AudioStartCb>,
    on_llm_stream: Vec<LlmStreamCb>,
    on_auto_asr_end: Vec<AutoAsrEndCb>,
    on_silence_timeout: Vec<SilenceTimeoutCb>,
    on_barge_action: Option<BargeActionCb>,
}

impl VoiceSession {
    pub async fn new(
        session_id: String,
        options: StartSessionOptions,
        asr_provider: Arc<dyn AsrProvider>,
        tts_provider: Arc<dyn TtsProvider>,
        config: VoiceSessionConfig,
    ) -> Self {
        let requested_voice = options
            .voice
            .as_deref()
            .map(str::trim)
            .filter(|voice| !voice.is_empty());
        let resolved = resolve_tts_voice(
            requested_voice,
            &config.default_tts_voice,
            &config.supported_tts_voices,
        );
        log_resolved_voice(&session_id, requested_voice, &resolved);
        let voice = resolved.voice.clone();
        let instructions = options.instructions.clone();

        configure_asr_provider(&session_id, &asr_provider, &options, config.asr_sample_rate).await;
        configure_tts_provider(
            &session_id,
            &tts_provider,
            &options,
            &voice,
            config.tts_sample_rate,
        )
        .await;

        let sid = session_id.clone();
        let mut session = Self {
            session_id: sid.clone(),
            user_id: options.user_id,
            voice,
            instructions,
            language: options.language,
            status: IDLE,
            created_at: std::time::Instant::now(),
            last_activity: std::time::Instant::now(),
            asr_provider,
            tts_provider,
            turn_manager: TurnTakingManager::new(),
            barge_in: BargeInDetector::new(None),
            latency: LatencyMetrics::default(),
            is_full_duplex: false,
            is_asr_active: false,
            asr_audio_buffer: Vec::new(),
            asr_session_started: false,
            last_interim_text: String::new(),
            stable_since: None,
            stable_duration_ms: if config.stable_duration_ms > 0 {
                config.stable_duration_ms
            } else {
                DEFAULT_STABLE_DURATION_MS
            },
            asr_end_at: None,
            ai_speech_start_at: None,
            asr_started_at: None,
            has_spoken: false,
            silence_timeout_fired: false,
            silence_timeout_ms: config.silence_timeout_ms,
            endpoint_silence_ms: config.endpoint_silence_ms,
            max_utterance_ms: config.max_utterance_ms,
            energy_threshold: config.energy_threshold,
            has_speech_energy: false,
            last_voice_at: None,
            tts_buffer: String::new(),
            tts_send_index: 0,
            on_transcription: Vec::new(),
            on_turn_state_change: Vec::new(),
            on_barge_in_detected: Vec::new(),
            on_audio_start: Vec::new(),
            on_llm_stream: Vec::new(),
            on_auto_asr_end: Vec::new(),
            on_silence_timeout: Vec::new(),
            on_barge_action: None,
        };

        session.setup_turn_taking_callbacks();
        session.setup_barge_in_callbacks();
        session
    }

    pub fn enable_full_duplex(&mut self) {
        self.is_full_duplex = true;
        tracing::info!("[{}] Full-duplex mode enabled", self.session_id);
    }

    pub fn touch(&mut self) {
        self.last_activity = std::time::Instant::now();
    }

    pub fn get_latency(&self) -> &LatencyMetrics {
        &self.latency
    }

    pub fn get_turn_state(&self) -> TurnState {
        self.turn_manager.get_state()
    }

    pub fn get_turn_metrics(&self) -> TurnTakingMetrics {
        self.turn_manager.get_metrics()
    }

    // ── 回调注册 ──────────────────────────────────────────────

    pub fn on_transcription(&mut self, cb: TranscriptionCb) {
        self.on_transcription.push(cb);
    }

    pub fn on_turn_state_change(&mut self, cb: TurnStateCb) {
        self.on_turn_state_change.push(cb);
    }

    pub fn on_barge_in_detected(&mut self, cb: BargeInCb) {
        self.on_barge_in_detected.push(cb);
    }

    pub fn on_audio_start(&mut self, cb: AudioStartCb) {
        self.on_audio_start.push(cb);
    }

    pub fn on_llm_stream(&mut self, cb: LlmStreamCb) {
        self.on_llm_stream.push(cb);
    }

    pub fn on_auto_asr_end(&mut self, cb: AutoAsrEndCb) {
        self.on_auto_asr_end.push(cb);
    }

    pub fn on_silence_timeout(&mut self, cb: SilenceTimeoutCb) {
        self.on_silence_timeout.push(cb);
    }

    pub fn on_barge_action(&mut self, cb: BargeActionCb) {
        self.on_barge_action = Some(cb);
    }

    // ── 内部回调连接 ──────────────────────────────────────────

    fn setup_turn_taking_callbacks(&mut self) {
        let sid = self.session_id.clone();

        // turn_manager 状态变化 → 通知所有 on_turn_state_change
        self.turn_manager
            .on_state_change(Box::new(move |state: TurnState| {
                tracing::debug!("[{sid}] Turn state: {}", state.status);
                // 实际 emit 由 SessionManager 注册的回调处理
            }));
    }

    fn setup_barge_in_callbacks(&mut self) {
        let sid = self.session_id.clone();

        // barge_in 触发 → stop_synthesis + handle_barge_in + 通知回调
        self.barge_in.on_barge_in(Box::new(move || {
            tracing::info!("[{sid}] Barge-in triggered!");
            // 实际处理在 SessionManager 注册的回调中
        }));
    }

    /// 由 SessionManager 在注册回调后调用，将内部 turn_manager / barge_in
    /// 事件桥接到已注册的外部回调
    pub fn wire_full_duplex_callbacks(&mut self) {
        // ── turn_manager → on_turn_state_change ──
        let turn_cbs = std::mem::take(&mut self.on_turn_state_change);
        let sid = self.session_id.clone();
        self.turn_manager
            .on_state_change(Box::new(move |state: TurnState| {
                for cb in &turn_cbs {
                    cb(&sid, &state);
                }
            }));

        // ── barge_in → on_barge_in_detected ──
        let barge_cbs = std::mem::take(&mut self.on_barge_in_detected);
        let sid2 = self.session_id.clone();
        self.barge_in.on_barge_in(Box::new(move || {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            for cb in &barge_cbs {
                cb(&sid2, now);
            }
        }));
    }

    // ── ASR ──────────────────────────────────────────────────────

    pub fn start_asr(&mut self) {
        self.is_asr_active = true;
        self.asr_session_started = false;
        self.status = LISTENING;
        self.asr_audio_buffer.clear();
        self.last_interim_text.clear();
        self.stable_since = None;
        self.asr_end_at = None;
        self.asr_started_at = Some(std::time::Instant::now());
        self.has_spoken = false;
        self.silence_timeout_fired = false;
        self.has_speech_energy = false;
        self.last_voice_at = None;

        if self.is_full_duplex {
            self.turn_manager.on_user_speech_start();
        }
        self.touch();
    }

    /// 将音频追加到缓冲，并转发到 ASR provider（流式模式）
    pub fn append_audio(&mut self, audio: &[u8]) {
        if self.is_full_duplex && self.barge_in.process_audio(audio) {
            if let Some(cb) = &self.on_barge_action {
                cb();
            }
        }
        if !self.is_asr_active {
            self.touch();
            return;
        }
        self.asr_audio_buffer.extend_from_slice(audio);

        // 能量断句：只记录「最后一次检测到有声」的时间，不设置 `has_spoken`，
        // 后者必须由真实的 interim 文本驱动（开麦噪声不能取消无语音超时）。
        if self.endpoint_silence_ms > 0 && calculate_pcm_energy(audio) > self.energy_threshold {
            self.has_speech_energy = true;
            self.last_voice_at = Some(std::time::Instant::now());
        }

        // Provider-agnostic safety net: drive the ASR timeout from every audio
        // frame so vLLM (HTTP batch, no interim events) can still decide when
        // the user finished speaking.
        self.check_silence_timeout();

        self.touch();
    }

    pub fn end_asr(&mut self) {
        self.is_asr_active = false;
        self.asr_session_started = false;
        self.status = PROCESSING;
        self.asr_end_at = Some(std::time::Instant::now());
        self.touch();
    }

    /// 取出 ASR 缓冲的音频数据（用于发送到 ASR provider）
    pub fn take_asr_audio(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.asr_audio_buffer)
    }

    /// 获取 ASR provider 的 Arc 克隆（可在 VoiceSession lock 外独立使用）
    pub fn asr_provider(&self) -> Arc<dyn AsrProvider> {
        self.asr_provider.clone()
    }

    pub fn tts_provider(&self) -> &dyn TtsProvider {
        self.tts_provider.as_ref()
    }

    pub fn tts_provider_arc(&self) -> Arc<dyn TtsProvider> {
        self.tts_provider.clone()
    }

    /// 标记 ASR session 已启动（流式模式）
    pub fn set_asr_session_started(&mut self) {
        self.asr_session_started = true;
    }

    /// ASR session 是否已启动
    pub fn is_asr_session_started(&self) -> bool {
        self.asr_session_started
    }

    pub fn set_asr_result(&mut self, text: &str) {
        if let Some(end_at) = self.asr_end_at {
            self.latency.asr_latency_ms = end_at.elapsed().as_millis() as u64;
        }
        if self.is_full_duplex {
            self.turn_manager.on_user_speech_end(text);
        }
        self.status = IDLE;
    }

    pub async fn handle_barge_in(&mut self) -> ProviderResult<()> {
        self.tts_provider.stop().await?;
        self.tts_buffer.clear();
        self.tts_send_index = 0;
        self.status = LISTENING;
        self.turn_manager.handle_barge_in();
        self.barge_in.deactivate();
        Ok(())
    }

    pub fn on_tts_audio_chunk(&mut self) {
        if self.latency.tts_first_chunk_latency_ms == 0 {
            if let Some(start_at) = self.ai_speech_start_at {
                self.latency.tts_first_chunk_latency_ms = start_at.elapsed().as_millis() as u64;
            }
        }
        self.touch();
    }

    pub fn on_tts_session_done(&mut self) {
        if self.is_full_duplex {
            self.turn_manager.on_ai_speech_end();
            self.barge_in.deactivate();
        }
        self.ai_speech_start_at = None;
        self.status = IDLE;
        self.touch();
    }

    /// 处理 ASR interim 结果：稳定性检测 + transcription 回调
    pub fn handle_asr_interim(&mut self, text: &str) {
        // Silence timeout 已触发，丢弃后续所有 ASR 结果
        if self.silence_timeout_fired {
            return;
        }

        // 通知 transcription 回调（interim）
        for cb in &self.on_transcription {
            cb(&self.session_id, text, Some("zh"), false);
        }

        // 空 interim 不参与稳定性检测：ASR 尚未识别出文字时不应触发 auto-endpoint
        if text.is_empty() {
            // 无语音输入超时：用户开启了 ASR 但一直没说话
            self.check_silence_timeout();
            return;
        }

        // 首次收到非空 interim，标记用户已开始说话
        if !self.has_spoken {
            self.has_spoken = true;
        }

        // 自动静默检测：interim 文本不变超过阈值则认为用户停止说话
        if text == self.last_interim_text {
            if self.stable_since.is_none() {
                self.stable_since = Some(std::time::Instant::now());
            }
            let elapsed_ms = self
                .stable_since
                .map(|t| t.elapsed().as_millis() as u64)
                .unwrap_or(0);
            if elapsed_ms >= self.stable_duration_ms {
                tracing::info!(
                    "[{}] Auto-endpoint detected (interim stable for {}ms >= {}ms)",
                    self.session_id,
                    elapsed_ms,
                    self.stable_duration_ms
                );
                for cb in &self.on_auto_asr_end {
                    cb(&self.session_id);
                }
                self.stable_since = None;
            }
        } else {
            self.stable_since = None;
            self.last_interim_text = text.to_string();
        }
    }

    /// 用户开了 ASR 但一直没说话时触发 `on_silence_timeout`。Provider-agnostic：
    /// 调用方既可以来自 `append_audio`（vLLM 批量模式靠 PCM 能量判断），
    /// 也可以来自 `handle_asr_interim` 收到空 interim 时（Aliyun 流式模式）。
    fn check_silence_timeout(&mut self) {
        if self.silence_timeout_fired || self.has_spoken || !self.is_asr_active {
            return;
        }
        let now = std::time::Instant::now();
        let started = self.asr_started_at.unwrap_or(now);
        let elapsed_ms = now.duration_since(started).as_millis() as u64;

        // 单轮上限兜底：无论有无语音，超时必须结束，避免无限录音。
        if self.max_utterance_ms > 0 && elapsed_ms >= self.max_utterance_ms {
            self.fire_silence_timeout(elapsed_ms, SILENCE_REASON_MAX_UTTERANCE);
            return;
        }

        // 能量断句：仅在显式开启（endpoint_silence_ms > 0）且已检测到语音时生效，
        // 计时基准从「开始录音」改为「最后一帧有声」。
        if self.endpoint_silence_ms > 0 && self.has_speech_energy {
            let Some(last_voice_at) = self.last_voice_at else {
                return;
            };
            let silent_ms = now.duration_since(last_voice_at).as_millis() as u64;
            if silent_ms >= self.endpoint_silence_ms {
                self.fire_silence_timeout(silent_ms, SILENCE_REASON_ENDPOINT);
            }
            return;
        }

        // 历史行为：从开始录音固定计时（无语音输入，或未开启能量断句）。
        if self.silence_timeout_ms == 0 {
            return;
        }
        if elapsed_ms >= self.silence_timeout_ms {
            self.fire_silence_timeout(elapsed_ms, SILENCE_REASON_NO_SPEECH);
        }
    }

    fn fire_silence_timeout(&mut self, elapsed_ms: u64, reason: &str) {
        self.silence_timeout_fired = true;
        tracing::info!(
            "[{}] ASR silence timeout ({reason}) after {elapsed_ms}ms",
            self.session_id
        );
        for cb in &self.on_silence_timeout {
            cb(&self.session_id, reason);
        }
    }

    // ── TTS ──────────────────────────────────────────────────────

    /// 接收流式文本，按句子边界切分，触发 TTS 合成
    pub async fn feed_text_chunk(&mut self, text: &str) -> ProviderResult<()> {
        self.tts_buffer.push_str(text);
        let sentences = self.take_ready_sentences();
        // llm_stream 回调（非完成）
        if self.is_full_duplex {
            for cb in &self.on_llm_stream {
                cb(&self.session_id, text, false);
            }
        }
        self.touch();
        self.synthesize_many(sentences).await
    }

    /// 流结束，冲刷剩余文本
    pub async fn flush_text(&mut self) -> ProviderResult<()> {
        let mut sentences = Vec::new();
        let remaining = self.tts_buffer.trim().to_string();
        self.tts_buffer.clear();
        if !remaining.is_empty() {
            sentences.push((remaining, self.tts_send_index));
            self.tts_send_index += 1;
        }
        // llm_stream 完成回调
        if self.is_full_duplex {
            for cb in &self.on_llm_stream {
                cb(&self.session_id, "", true);
            }
        }
        self.synthesize_many(sentences).await?;
        self.tts_provider.finish_input().await?;
        self.touch();
        Ok(())
    }

    fn take_ready_sentences(&mut self) -> Vec<(String, u32)> {
        let mut sentences = Vec::new();
        self.collect_ready_sentences(&mut sentences);
        sentences
    }

    fn collect_ready_sentences(&mut self, sentences: &mut Vec<(String, u32)>) {
        let buf = self.tts_buffer.clone();
        if buf.is_empty() {
            return;
        }

        let is_first = self.tts_send_index == 0;
        let min_length = if is_first { 15 } else { 30 };
        let force_length = if is_first { 80 } else { 200 };

        // 匹配硬句子边界
        if let Some(idx) = find_sentence_boundary(&buf) {
            let sentence = buf[..idx].trim().to_string();
            // Take the boundary sentence if it's long enough, OR if the buffer
            // exceeds force_length (we must split regardless of sentence length)
            if sentence.len() >= min_length
                || (buf.len() >= force_length && sentence.len() >= MIN_FORCE_SPLIT_CHARS)
            {
                self.tts_buffer = buf[idx..].to_string();
                sentences.push((sentence, self.tts_send_index));
                self.tts_send_index += 1;
                self.collect_ready_sentences(sentences);
                return;
            }
        }

        // No boundary found but buffer exceeds force_length — hard split
        if buf.len() >= force_length {
            sentences.push((buf, self.tts_send_index));
            self.tts_send_index += 1;
            self.tts_buffer.clear();
        }
    }

    async fn synthesize_many(&mut self, sentences: Vec<(String, u32)>) -> ProviderResult<()> {
        for (text, sentence_id) in sentences {
            self.synthesize_sentence(&text, sentence_id).await?;
        }
        Ok(())
    }

    pub async fn synthesize(&mut self, text: &str, sentence_id: u32) -> ProviderResult<()> {
        self.synthesize_sentence(text, sentence_id).await?;
        self.tts_provider.finish_input().await?;
        self.touch();
        Ok(())
    }

    async fn synthesize_sentence(&mut self, text: &str, sentence_id: u32) -> ProviderResult<()> {
        let clean = sanitize_text_for_tts(text);
        tracing::debug!(
            "[{}] TTS synthesize sentence {}: raw={:?} clean={:?}",
            self.session_id,
            sentence_id,
            text,
            clean
        );
        if clean.is_empty() {
            return Ok(());
        }
        self.status = SPEAKING;

        // audio_start 回调
        for cb in &self.on_audio_start {
            cb(&self.session_id, sentence_id);
        }

        if self.is_full_duplex {
            self.ai_speech_start_at = Some(std::time::Instant::now());
            if let Some(end_at) = self.asr_end_at {
                self.latency.total_response_latency_ms = end_at.elapsed().as_millis() as u64;
            }
            self.turn_manager.on_ai_speech_start();
            self.barge_in.activate();
        }
        self.tts_provider
            .start_sentence(sentence_id, &clean)
            .await?;
        self.tts_provider.end_sentence().await?;
        self.touch();
        Ok(())
    }

    pub async fn stop_synthesis(&mut self) -> ProviderResult<()> {
        self.tts_provider.stop().await?;
        self.reset_tts_session_state();
        Ok(())
    }

    fn reset_tts_session_state(&mut self) {
        self.tts_buffer.clear();
        self.tts_send_index = 0;
        self.status = IDLE;
        if self.is_full_duplex {
            self.barge_in.deactivate();
        }
    }

    pub async fn speak_full_text(&mut self, text: &str) -> ProviderResult<()> {
        self.stop_synthesis().await?;
        if let Err(err) = self.feed_text_chunk(text).await {
            self.cleanup_failed_full_text_synthesis(&err).await;
            return Err(err);
        }
        if let Err(err) = self.flush_text().await {
            self.cleanup_failed_full_text_synthesis(&err).await;
            return Err(err);
        }
        Ok(())
    }

    async fn cleanup_failed_full_text_synthesis(&mut self, err: &ProviderError) {
        tracing::warn!(
            "[{}] Full-text TTS failed after stop; clearing local TTS state: {err}",
            self.session_id
        );
        if let Err(stop_err) = self.tts_provider.stop().await {
            tracing::warn!(
                "[{}] TTS stop failed during failed full-text cleanup: {stop_err}",
                self.session_id
            );
        }
        self.reset_tts_session_state();
    }

    pub fn is_idle_for(&self, timeout_ms: u64) -> bool {
        self.last_activity.elapsed().as_millis() as u64 >= timeout_ms
    }

    pub async fn destroy(&self) {
        if let Err(e) = self.asr_provider.cancel_session().await {
            tracing::warn!(
                "[{}] ASR cancel failed during destroy: {e}",
                self.session_id
            );
        }
        if let Err(e) = self.asr_provider.destroy().await {
            tracing::warn!("[{}] ASR destroy failed: {e}", self.session_id);
        }
        if let Err(e) = self.tts_provider.destroy().await {
            tracing::warn!("[{}] TTS destroy failed: {e}", self.session_id);
        }
        tracing::info!("[{}] Session destroyed", self.session_id);
    }
}

/// 查找句子边界（。！？!?\n）
fn find_sentence_boundary(text: &str) -> Option<usize> {
    for (i, ch) in text.char_indices() {
        if matches!(ch, '。' | '！' | '？' | '!' | '?' | '\n') {
            return Some(i + ch.len_utf8());
        }
    }
    None
}

/// 移除 emoji 字符（保留常见中/英文/数字/标点）
fn remove_emojis(s: &str) -> String {
    s.chars()
        .filter(|c| {
            let cp = *c as u32;
            !((0x1F300..=0x1F9FF).contains(&cp)
                || (0x2600..=0x26FF).contains(&cp)
                || (0x2700..=0x27BF).contains(&cp)
                || (0x1F000..=0x1F02F).contains(&cp)
                || (0x1F0A0..=0x1F0FF).contains(&cp)
                || (0x1F100..=0x1F64F).contains(&cp)
                || (0x1F680..=0x1F6FF).contains(&cp)
                || (0x1F1E0..=0x1F1FF).contains(&cp)
                || (0xFE00..=0xFE0F).contains(&cp)
                || (0x1F900..=0x1F9FF).contains(&cp)
                || (0x1FA00..=0x1FA6F).contains(&cp)
                || (0x1FA70..=0x1FAFF).contains(&cp)
                || (0x2300..=0x23FF).contains(&cp)
                || (0x2B50..=0x2B55).contains(&cp)
                || (0x25A0..=0x25FF).contains(&cp)
                || cp == 0x3297
                || cp == 0x3299
                || cp == 0x303D
                || cp == 0x00A9
                || cp == 0x00AE
                || cp == 0x2122)
        })
        .collect()
}

/// 清洗文本用于 TTS 合成
pub fn sanitize_text_for_tts(text: &str) -> String {
    let mut s = text.to_string();

    // 移除围栏代码块
    while let Some(start) = s.find("```") {
        if let Some(end) = s[start + 3..].find("```") {
            let end = start + 3 + end + 3;
            s.replace_range(start..end, "");
        } else {
            s.replace_range(start.., "");
            break;
        }
    }

    s = RE_TABLE.replace_all(&s, "").to_string();

    s = RE_HEADING.replace_all(&s, "").to_string();

    s = RE_BOLD.replace_all(&s, "$1").to_string();
    s = RE_ITALIC.replace_all(&s, "$1").to_string();

    s = RE_CODE.replace_all(&s, "$1").to_string();

    s = RE_LINK.replace_all(&s, "$1").to_string();

    s = RE_LIST.replace_all(&s, "").to_string();

    s = RE_QUOTE.replace_all(&s, "").to_string();

    s = RE_DECIMAL.replace_all(&s, "${1}点${2}").to_string();

    s = s.replace("\r\n", "\n");
    while s.contains("\n\n") {
        s = s.replace("\n\n", "。");
    }
    s = s.replace('\n', "，");

    // 移除 emoji、中英文括号、省略号，清理连续标点
    s = remove_emojis(&s);
    // 先把「（笑）」这类动作整段删掉，再清掉剩下的括号；
    // 顺序不能反：先清括号会把动作词单独留在句子里（变成「笑 你好。」）。
    s = strip_stage_directions(&s);
    s = s.replace(['（', '）', '(', ')'], " ");
    s = s
        .replace("...", "。")
        .replace("……", "。")
        .replace('…', "。");
    while s.contains("。。") {
        s = s.replace("。。", "。");
    }
    while s.contains("，，") {
        s = s.replace("，，", "，");
    }
    while s.contains("，。") {
        s = s.replace("，。", "。");
    }
    while s.contains("。，") {
        s = s.replace("。，", "。");
    }

    s = RE_SPACE.replace_all(&s, " ").trim().to_string();

    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use bytes::Bytes;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };
    use tokio::sync::Mutex;

    struct FakeAsrProvider;

    #[async_trait]
    impl AsrProvider for FakeAsrProvider {
        async fn init(&self) -> ProviderResult<()> {
            Ok(())
        }

        async fn recognize(
            &self,
            _audio: &[u8],
            _session_id: &str,
        ) -> ProviderResult<crate::providers::AsrResult> {
            Ok(crate::providers::AsrResult {
                text: String::new(),
                language: Some("zh".to_string()),
                emotion: None,
            })
        }

        async fn start_session(&self, _session_id: &str) -> ProviderResult<()> {
            Ok(())
        }

        async fn send_audio(&self, _audio: Bytes) -> ProviderResult<()> {
            Ok(())
        }

        async fn end_session(&self) -> ProviderResult<crate::providers::AsrResult> {
            self.recognize(&[], "test").await
        }

        async fn cancel_session(&self) -> ProviderResult<()> {
            Ok(())
        }

        async fn health_check(&self) -> (bool, Option<u64>) {
            (true, Some(0))
        }

        async fn state(&self) -> crate::providers::ProviderState {
            crate::providers::ProviderState::Ready
        }

        async fn destroy(&self) -> ProviderResult<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeTtsProvider {
        stop_count: AtomicUsize,
        finish_count: AtomicUsize,
        fail_start: AtomicBool,
        configured_voice: Mutex<Option<String>>,
        started: Mutex<Vec<(u32, String)>>,
    }

    #[async_trait]
    impl TtsProvider for FakeTtsProvider {
        async fn init(&self) -> ProviderResult<()> {
            Ok(())
        }

        async fn configure(&self, config: &TtsSessionConfig) -> ProviderResult<()> {
            *self.configured_voice.lock().await = Some(config.voice.clone());
            Ok(())
        }

        async fn start_sentence(&self, sentence_id: u32, text: &str) -> ProviderResult<()> {
            if self.fail_start.load(Ordering::SeqCst) {
                return Err(ProviderError::send("forced start failure"));
            }
            self.started
                .lock()
                .await
                .push((sentence_id, text.to_string()));
            Ok(())
        }

        async fn end_sentence(&self) -> ProviderResult<()> {
            Ok(())
        }

        async fn finish_input(&self) -> ProviderResult<()> {
            self.finish_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn stop(&self) -> ProviderResult<()> {
            self.stop_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn health_check(&self) -> (bool, Option<u64>) {
            (true, Some(0))
        }

        async fn state(&self) -> crate::providers::ProviderState {
            crate::providers::ProviderState::Ready
        }

        async fn destroy(&self) -> ProviderResult<()> {
            Ok(())
        }
    }

    fn start_options() -> StartSessionOptions {
        StartSessionOptions {
            user_id: "u1".to_string(),
            voice: Some("vivian".to_string()),
            instructions: None,
            language: "Auto".to_string(),
            task_type: None,
            ref_audio: None,
            ref_text: None,
        }
    }

    fn test_session_config(default_tts_voice: &str, silence_timeout_ms: u64) -> VoiceSessionConfig {
        VoiceSessionConfig {
            asr_sample_rate: 16000,
            tts_sample_rate: 24000,
            default_tts_voice: default_tts_voice.to_string(),
            supported_tts_voices: Vec::new(),
            stable_duration_ms: 1200,
            silence_timeout_ms,
            // 默认关闭能量断句，保持历史测试语义不变
            endpoint_silence_ms: 0,
            max_utterance_ms: 0,
            energy_threshold: 0.015,
        }
    }

    fn endpoint_session_config(
        endpoint_silence_ms: u64,
        max_utterance_ms: u64,
    ) -> VoiceSessionConfig {
        VoiceSessionConfig {
            endpoint_silence_ms,
            max_utterance_ms,
            ..test_session_config("vivian", 8000)
        }
    }

    fn vllm_voices() -> Vec<String> {
        vec![
            "aiden".to_string(),
            "ryan".to_string(),
            "vivian".to_string(),
        ]
    }

    #[test]
    fn resolve_tts_voice_prefers_supported_frontend_override() {
        let resolved = resolve_tts_voice(Some("ryan"), "vivian", &vllm_voices());
        assert_eq!(resolved.voice, "ryan");
        assert_eq!(resolved.outcome, VoiceOutcome::Matched);
    }

    #[test]
    fn resolve_tts_voice_normalizes_case_using_config_spelling() {
        let resolved = resolve_tts_voice(Some("Ryan"), "vivian", &vllm_voices());
        assert_eq!(resolved.voice, "ryan");
        assert_eq!(resolved.outcome, VoiceOutcome::Matched);
    }

    #[test]
    fn resolve_tts_voice_falls_back_for_unsupported_frontend_voice() {
        // 前端遗留的 DashScope 音色不能再透传给 vLLM，否则每句 TTS 都 400。
        let resolved = resolve_tts_voice(Some("Cherry"), "vivian", &vllm_voices());
        assert_eq!(resolved.voice, "vivian");
        assert_eq!(resolved.outcome, VoiceOutcome::Fallback);
    }

    #[test]
    fn resolve_tts_voice_passes_through_when_no_allowlist() {
        let resolved = resolve_tts_voice(Some("Cherry"), "vivian", &[]);
        assert_eq!(resolved.voice, "Cherry");
        assert_eq!(resolved.outcome, VoiceOutcome::Matched);
    }

    #[test]
    fn resolve_tts_voice_uses_default_when_missing_or_blank() {
        for requested in [None, Some(""), Some("  ")] {
            let resolved = resolve_tts_voice(requested, "Cherry", &[]);
            assert_eq!(resolved.voice, "Cherry");
            assert_eq!(resolved.outcome, VoiceOutcome::Default);
        }
    }

    #[test]
    fn sanitize_text_removes_markdown_for_tts() {
        let input = "# Title\n**你好** [link](https://example.com)\n`code`\n1.5";
        let output = sanitize_text_for_tts(input);
        assert!(!output.contains('#'));
        assert!(!output.contains("**"));
        assert!(!output.contains("https://"));
        assert!(output.contains("1点5"));
    }

    #[test]
    fn sanitize_text_removes_stage_directions() {
        assert_eq!(sanitize_text_for_tts("（笑）你好。"), "你好。");
        assert_eq!(sanitize_text_for_tts("他说（叹气）好的。"), "他说好的。");
    }

    #[test]
    fn sanitize_text_removes_emoji_and_special_punctuation() {
        let input = "🧪测试（括号）执行中...…✅完成";
        let output = sanitize_text_for_tts(input);
        assert!(!output.contains('🧪'));
        assert!(!output.contains('✅'));
        assert!(!output.contains('（'));
        assert!(!output.contains('）'));
        assert!(!output.contains("..."));
        assert!(!output.contains("……"));
        assert!(!output.contains('…'));
        assert!(!output.contains("。。"));
        assert!(output.contains("测试 括号 执行中。完成"));
    }

    #[tokio::test]
    async fn speak_full_text_waits_for_stop_before_starting_new_sentence() {
        let tts = Arc::new(FakeTtsProvider::default());
        let mut session = VoiceSession::new(
            "s1".to_string(),
            start_options(),
            Arc::new(FakeAsrProvider),
            tts.clone(),
            test_session_config("vivian", 8000),
        )
        .await;

        session
            .speak_full_text("这是一个足够长的测试句子，用于触发语音合成。")
            .await
            .expect("speak text");

        assert_eq!(tts.stop_count.load(Ordering::SeqCst), 1);
        assert_eq!(tts.finish_count.load(Ordering::SeqCst), 1);
        let started = tts.started.lock().await;
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].0, 0);
        assert!(started[0].1.contains("测试句子"));
    }

    #[tokio::test]
    async fn constructor_uses_default_voice_when_frontend_omits_voice() {
        let tts = Arc::new(FakeTtsProvider::default());
        let session = VoiceSession::new(
            "s1".to_string(),
            StartSessionOptions {
                voice: None,
                ..start_options()
            },
            Arc::new(FakeAsrProvider),
            tts.clone(),
            test_session_config("Cherry", 8000),
        )
        .await;

        assert_eq!(session.voice, "Cherry");
        assert_eq!(tts.configured_voice.lock().await.as_deref(), Some("Cherry"));
    }

    #[tokio::test]
    async fn constructor_uses_frontend_voice_when_present() {
        let tts = Arc::new(FakeTtsProvider::default());
        let session = VoiceSession::new(
            "s1".to_string(),
            StartSessionOptions {
                voice: Some("Cherry".to_string()),
                ..start_options()
            },
            Arc::new(FakeAsrProvider),
            tts.clone(),
            test_session_config("Maia", 8000),
        )
        .await;

        assert_eq!(session.voice, "Cherry");
        assert_eq!(tts.configured_voice.lock().await.as_deref(), Some("Cherry"));
    }

    #[tokio::test]
    async fn constructor_allows_explicit_custom_frontend_voice_override() {
        let tts = Arc::new(FakeTtsProvider::default());
        let session = VoiceSession::new(
            "s1".to_string(),
            StartSessionOptions {
                voice: Some("CustomVoice".to_string()),
                ..start_options()
            },
            Arc::new(FakeAsrProvider),
            tts.clone(),
            test_session_config("Maia", 8000),
        )
        .await;

        assert_eq!(session.voice, "CustomVoice");
        assert_eq!(
            tts.configured_voice.lock().await.as_deref(),
            Some("CustomVoice")
        );
    }

    #[tokio::test]
    async fn synthesize_single_sentence_finishes_tts_input() {
        let tts = Arc::new(FakeTtsProvider::default());
        let mut session = VoiceSession::new(
            "s1".to_string(),
            start_options(),
            Arc::new(FakeAsrProvider),
            tts.clone(),
            test_session_config("vivian", 8000),
        )
        .await;

        session
            .synthesize("这是一个足够长的单句测试，用于触发语音合成。", 7)
            .await
            .expect("synthesize");

        assert_eq!(tts.finish_count.load(Ordering::SeqCst), 1);
        let started = tts.started.lock().await;
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].0, 7);
    }

    #[tokio::test]
    async fn speak_full_text_cleans_local_state_when_new_synthesis_fails() {
        let tts = Arc::new(FakeTtsProvider::default());
        tts.fail_start.store(true, Ordering::SeqCst);
        let mut session = VoiceSession::new(
            "s1".to_string(),
            start_options(),
            Arc::new(FakeAsrProvider),
            tts.clone(),
            test_session_config("vivian", 8000),
        )
        .await;

        let result = session
            .speak_full_text("这是一个足够长的失败测试句子，用于触发语音合成。")
            .await;

        assert!(result.is_err());
        assert_eq!(tts.stop_count.load(Ordering::SeqCst), 2);
        assert!(session.tts_buffer.is_empty());
        assert_eq!(session.tts_send_index, 0);
        assert_eq!(session.status, IDLE);
    }

    fn silent_pcm_frame() -> Vec<u8> {
        // 320 samples of true silence — vLLM batch mode just buffers audio and
        // never produces interim events, so the timeout must fire from
        // append_audio alone.
        vec![0u8; 640]
    }

    fn speech_pcm_frame() -> Vec<u8> {
        // 320 samples of a ±3000 square wave.
        // RMS ≈ 3000 / 32768 ≈ 0.0916, well above SPEECH_ENERGY_THRESHOLD (0.015).
        let mut out = Vec::with_capacity(640);
        for i in 0..320 {
            let sample: i16 = if i % 2 == 0 { 3000 } else { -3000 };
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    async fn silence_timeout_session(silence_timeout_ms: u64) -> (VoiceSession, Arc<AtomicUsize>) {
        let fired = Arc::new(AtomicUsize::new(0));
        let mut session = VoiceSession::new(
            "s1".to_string(),
            start_options(),
            Arc::new(FakeAsrProvider),
            Arc::new(FakeTtsProvider::default()),
            test_session_config("vivian", silence_timeout_ms),
        )
        .await;
        let counter = fired.clone();
        session.on_silence_timeout(Box::new(move |_sid, _reason| {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        (session, fired)
    }

    #[tokio::test]
    async fn append_audio_fires_silence_timeout_without_interim_events() {
        let (mut session, fired) = silence_timeout_session(50).await;
        session.start_asr();
        // Backdate asr_started_at so the threshold is already exceeded.
        session.asr_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(120));

        session.append_audio(&silent_pcm_frame());

        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert!(session.silence_timeout_fired);
        // Guard against future regressions that route this back through the
        // interim path: the vLLM-equivalent fixture must never have produced
        // an interim event for the timeout to be considered valid here.
        assert!(session.last_interim_text.is_empty());
        assert!(session.stable_since.is_none());
    }

    #[tokio::test]
    async fn append_audio_with_speech_energy_does_not_cancel_silence_timeout() {
        // After removing energy-based has_spoken logic, append_audio no longer
        // cancels the silence timeout — only a real non-empty interim transcript
        // can do that. This test documents the new contract and prevents future
        // regressions that re-introduce PCM-energy speech detection here.
        let (mut session, fired) = silence_timeout_session(50).await;
        session.start_asr();
        session.asr_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(120));

        session.append_audio(&speech_pcm_frame());

        // Timeout fires because has_spoken remains false (no interim text)
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert!(!session.has_spoken);
        assert!(session.silence_timeout_fired);
    }

    async fn endpoint_session(
        endpoint_silence_ms: u64,
        max_utterance_ms: u64,
    ) -> (VoiceSession, Arc<AtomicUsize>) {
        let fired = Arc::new(AtomicUsize::new(0));
        let mut session = VoiceSession::new(
            "s1".to_string(),
            start_options(),
            Arc::new(FakeAsrProvider),
            Arc::new(FakeTtsProvider::default()),
            endpoint_session_config(endpoint_silence_ms, max_utterance_ms),
        )
        .await;
        let counter = fired.clone();
        session.on_silence_timeout(Box::new(move |_sid, _reason| {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        (session, fired)
    }

    #[tokio::test]
    async fn speech_then_endpoint_silence_fires_timeout() {
        let (mut session, fired) = endpoint_session(300, 0).await;
        session.start_asr();

        session.append_audio(&speech_pcm_frame());
        assert!(session.has_speech_energy);
        assert_eq!(fired.load(Ordering::SeqCst), 0);

        // 回拨「最后一帧有声」的时间，模拟用户已经沉默超过窗口
        session.last_voice_at =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(400));
        session.append_audio(&silent_pcm_frame());

        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert!(session.silence_timeout_fired);
    }

    #[tokio::test]
    async fn continuous_speech_is_not_cut_by_fixed_window() {
        // 录音已持续 20s（远超 8s 的无语音超时），但只要还在说话就不应结束。
        let (mut session, fired) = endpoint_session(300, 0).await;
        session.start_asr();
        session.asr_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(20));

        for _ in 0..3 {
            session.append_audio(&speech_pcm_frame());
        }

        assert_eq!(fired.load(Ordering::SeqCst), 0);
        assert!(!session.silence_timeout_fired);
    }

    #[tokio::test]
    async fn max_utterance_caps_endless_speech() {
        let (mut session, fired) = endpoint_session(300, 1_000).await;
        session.start_asr();
        session.asr_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(1_500));

        // 即使检测到语音，超过单轮上限也要强制结束
        session.append_audio(&speech_pcm_frame());

        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert!(session.silence_timeout_fired);
    }

    #[tokio::test]
    async fn no_speech_still_uses_no_speech_timeout() {
        let (mut session, fired) = endpoint_session(300, 0).await;
        session.start_asr();
        session.asr_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(8_100));

        session.append_audio(&silent_pcm_frame());

        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert!(!session.has_speech_energy);
    }

    #[tokio::test]
    async fn append_audio_below_silence_timeout_ms_does_not_fire() {
        // Within the timeout window: no callback yet.
        let (mut session, fired) = silence_timeout_session(5_000).await;
        session.start_asr();
        session.asr_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(100));

        session.append_audio(&silent_pcm_frame());

        assert_eq!(fired.load(Ordering::SeqCst), 0);
        assert!(!session.silence_timeout_fired);
    }

    #[tokio::test]
    async fn append_audio_with_silence_timeout_disabled_never_fires() {
        // silence_timeout_ms == 0 disables the feature entirely.
        let (mut session, fired) = silence_timeout_session(0).await;
        session.start_asr();
        session.asr_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(60));

        session.append_audio(&silent_pcm_frame());

        assert_eq!(fired.load(Ordering::SeqCst), 0);
        assert!(!session.silence_timeout_fired);
    }

    #[tokio::test]
    async fn append_audio_before_start_asr_does_not_fire_silence_timeout() {
        let (mut session, fired) = silence_timeout_session(50).await;
        // Note: no start_asr() — is_asr_active is false.
        session.append_audio(&silent_pcm_frame());

        assert_eq!(fired.load(Ordering::SeqCst), 0);
        assert!(!session.silence_timeout_fired);
    }

    #[tokio::test]
    async fn start_asr_after_timeout_allows_another_silence_timeout() {
        // Pins the contract that start_asr resets *all* silence-timeout state
        // (has_spoken, silence_timeout_fired, asr_started_at). If a future
        // refactor forgets one of these, the vLLM-mode safety net breaks
        // silently for the second turn of a session.
        let (mut session, fired) = silence_timeout_session(50).await;

        session.start_asr();
        session.asr_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(120));
        session.append_audio(&silent_pcm_frame());
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        session.end_asr();

        session.start_asr();
        assert!(!session.silence_timeout_fired);
        assert!(!session.has_spoken);
        session.asr_started_at =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(120));
        session.append_audio(&silent_pcm_frame());

        assert_eq!(fired.load(Ordering::SeqCst), 2);
    }
}
