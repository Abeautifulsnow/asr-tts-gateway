/// 应用配置，从 YAML 文件加载
use serde::Deserialize;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const CONFIG_PATH_ENV: &str = "SIME_CONFIG";
const DEFAULT_CONFIG_PATH: &str = "config.yaml";

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub port: u16,
    pub voice_mode: String,
    pub allowed_origins: Vec<String>,
    pub log_filter: String,
    pub log_location: bool,
    pub log_file: Option<String>,
    pub log_rotation: LogRotationConfig,
    pub log_retention: LogRetentionConfig,

    // vLLM
    pub vllm_asr_base_url: String,
    pub vllm_tts_base_url: String,
    pub vllm_api_key: String,
    pub vllm_asr_model: String,
    pub vllm_tts_model: String,
    pub vllm_tts_voice: String,
    /// 当前 TTS 模型接受的音色白名单（匹配时大小写不敏感）。
    /// 空列表 = 不校验，前端传入的音色原样透传。
    pub vllm_tts_supported_voices: Vec<String>,
    /// vLLM TTS 的随机种子（负数 = 不发送，恢复随机采样）。
    pub vllm_tts_seed: i64,
    /// vLLM TTS 每字允许生成的 codec token 数（0 = 不发送 max_new_tokens）。
    pub vllm_tts_max_new_tokens_per_char: f64,
    /// 前端没传 instructions 时使用的默认朗读约束（空串 = 不发送）。
    pub vllm_tts_default_instructions: String,
    pub vllm_max_concurrent: usize,
    pub vllm_asr_timeout_seconds: u64,
    pub vllm_tts_timeout_seconds: u64,

    // 阿里云
    pub dashscope_api_key: String,
    pub aliyun_asr_model: String,
    pub aliyun_tts_model: String,
    pub aliyun_tts_voice: String,
    /// 阿里云实时 TTS 接受的音色白名单（匹配时大小写不敏感）；空列表 = 不校验。
    pub aliyun_tts_supported_voices: Vec<String>,
    pub aliyun_asr_url: String,
    pub aliyun_tts_url: String,
    pub aliyun_tts_response_activity_timeout_ms: u64,
    pub aliyun_asr_silence_duration_ms: u64,

    // Session
    pub max_concurrent_sessions: usize,
    pub session_idle_timeout_ms: u64,

    // ASR 断句参数：按 `voice_mode` 从 `vllm.*` 或 `aliyun.*` 段解析到这一组，
    // 供 VoiceSession 统一消费。在该模式下不起作用的一律解析为「关闭」，
    // 避免 YAML 里出现「看起来能调、实际不生效」的键。
    pub asr_stable_duration_ms: u64,
    pub asr_silence_timeout_ms: u64,
    pub asr_endpoint_silence_ms: u64,
    pub asr_max_utterance_ms: u64,
    pub asr_energy_threshold: f32,

    // Audio
    pub asr_sample_rate: u32,
    pub tts_sample_rate: u32,
    /// TTS 音频时长护栏倍数（0 = 关闭）。只告警，不打断合成。
    pub tts_duration_guard_ratio: f64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogRotationConfig {
    pub max_size_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogRetentionConfig {
    pub max_age_days: u64,
    pub max_files: usize,
}

/// 配置加载错误。
///
/// `Read` / `Parse` 来自文件读取与 YAML 反序列化；`Invalid` 表示解析成功但语义
/// 不成立（如默认音色不在白名单内）。后者如果拖到运行期，表现是每句 TTS 一次
/// 400 Invalid voice，很难定位，所以在启动阶段就失败。
#[derive(Debug)]
pub enum ConfigError {
    Read {
        path: PathBuf,
        source: io::Error,
    },
    Parse {
        path: PathBuf,
        source: serde_yaml::Error,
    },
    /// 结构能解析，但语义自相矛盾（如默认音色不在白名单内）。
    Invalid {
        message: String,
    },
}

fn mask_secret(s: &str) -> String {
    if s.len() <= 8 {
        "****".to_string()
    } else {
        format!(
            "{}{}{}",
            &s[..4],
            "*".repeat(s.len() - 8),
            &s[s.len() - 4..]
        )
    }
}

impl fmt::Display for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "AppConfig {{ port: {}, voice_mode: {}, vllm_asr_base_url: {}, vllm_tts_base_url: {}, vllm_tts_voice: {}, aliyun_tts_voice: {}, dashscope_api_key: {} }}",
            self.port,
            self.voice_mode,
            self.vllm_asr_base_url,
            self.vllm_tts_base_url,
            self.vllm_tts_voice,
            self.aliyun_tts_voice,
            mask_secret(&self.dashscope_api_key),
        )
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => {
                write!(f, "failed to read config file {}: {source}", path.display())
            }
            Self::Parse { path, source } => {
                write!(
                    f,
                    "failed to parse config file {} as YAML: {source}",
                    path.display()
                )
            }
            Self::Invalid { message } => write!(f, "invalid config: {message}"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
            Self::Invalid { .. } => None,
        }
    }
}

impl AppConfig {
    pub fn load() -> Result<Self, ConfigError> {
        let mut config = match std::env::var_os(CONFIG_PATH_ENV).map(PathBuf::from) {
            Some(path) => Self::from_yaml_file(path)?,
            None => Self::from_optional_yaml_file(DEFAULT_CONFIG_PATH)?,
        };
        config.apply_runtime_env_overrides();
        // 环境变量覆盖完再校验，避免校验的是「半成品」配置。
        // 失败直接向上抛：main 打印可读原因后退出，不带病启动。
        config.validate()?;
        Ok(config)
    }

    fn from_optional_yaml_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        if path.exists() {
            Self::from_yaml_file(path)
        } else {
            Ok(Self::from(YamlConfig::default()))
        }
    }

    pub fn from_yaml_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let source = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_yaml_str(&source).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }

    pub fn from_yaml_str(source: &str) -> Result<Self, serde_yaml::Error> {
        // Some Windows editors prepend a UTF-8 BOM; strip it before YAML parsing.
        let source = source.strip_prefix('\u{feff}').unwrap_or(source);
        let yaml_config = if source.trim().is_empty() {
            YamlConfig::default()
        } else {
            serde_yaml::from_str(source)?
        };
        Ok(Self::from(yaml_config))
    }

    fn apply_runtime_env_overrides(&mut self) {
        if let Ok(value) = std::env::var("RUST_LOG") {
            if !value.trim().is_empty() {
                self.log_filter = value;
            }
        }

        if let Ok(value) = std::env::var("DASHSCOPE_API_KEY") {
            if !value.trim().is_empty() {
                self.dashscope_api_key = value;
            }
        }

        if let Ok(value) = std::env::var("VLLM_API_KEY") {
            if !value.trim().is_empty() {
                self.vllm_api_key = value;
            }
        }
    }

    /// 语义校验：默认音色必须落在自己的白名单内。
    ///
    /// provider 不会替我们纠正配置里的 `tts_voice`，写错就是每句合成一次
    /// 400 Invalid voice；启动即失败比运行期刷错误日志更容易定位。
    /// 白名单显式写成空数组时视为「关闭校验」，允许任意音色。
    ///
    /// 两段都校验（而不是只校验当前 `voice_mode`）：配置文件里通常两套都留着，
    /// 切换模式时才不会立刻踩到 400；代价只是一次字符串比较。
    fn validate(&self) -> Result<(), ConfigError> {
        Self::validate_voice_pair(
            "vllm",
            &self.vllm_tts_voice,
            &self.vllm_tts_supported_voices,
        )?;
        Self::validate_voice_pair(
            "aliyun",
            &self.aliyun_tts_voice,
            &self.aliyun_tts_supported_voices,
        )?;

        if self.vllm_tts_max_new_tokens_per_char < 0.0 {
            return Err(ConfigError::Invalid {
                message: "vllm.tts_max_new_tokens_per_char 不能为负（0 表示关闭封顶）".to_string(),
            });
        }
        if self.tts_duration_guard_ratio < 0.0 {
            return Err(ConfigError::Invalid {
                message: "audio.tts_duration_guard_ratio 不能为负（0 表示关闭告警）".to_string(),
            });
        }
        Ok(())
    }

    /// 单段校验。报错文案直接列出允许值，省得运维再翻代码或文档。
    ///
    /// 命中判断用 `eq_ignore_ascii_case`，与 `resolve_tts_voice` 的匹配口径一致，
    /// 否则会出现「启动放行、运行期却按另一套规则判定」的错觉。
    fn validate_voice_pair(
        section: &str,
        voice: &str,
        supported_voices: &[String],
    ) -> Result<(), ConfigError> {
        // 空串无论白名单是否配置都是坏值：provider 会把它当音色名直接 400。
        let voice = voice.trim();
        if voice.is_empty() {
            return Err(ConfigError::Invalid {
                message: format!("{section}.tts_voice must not be empty"),
            });
        }

        if supported_voices.is_empty() {
            return Ok(());
        }

        if supported_voices
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(voice))
        {
            return Ok(());
        }

        Err(ConfigError::Invalid {
            message: format!(
                "{section}.tts_voice `{voice}` is not in {section}.tts_supported_voices (allowed: {}); \
                 set it to one of them, or set the list to [] to disable validation",
                supported_voices.join(", ")
            ),
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct YamlConfig {
    server: ServerConfig,
    logging: LoggingConfig,
    vllm: VllmConfig,
    aliyun: AliyunConfig,
    session: SessionConfig,
    audio: AudioConfig,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ServerConfig {
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default = "default_voice_mode")]
    voice_mode: String,
    #[serde(
        default = "default_allowed_origins",
        deserialize_with = "deserialize_allowed_origins"
    )]
    allowed_origins: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            port: default_port(),
            voice_mode: default_voice_mode(),
            allowed_origins: default_allowed_origins(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LoggingConfig {
    #[serde(default = "default_log_level")]
    level: String,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    location: bool,
    #[serde(
        default = "default_log_file",
        deserialize_with = "deserialize_optional_string"
    )]
    file: Option<String>,
    #[serde(default)]
    rotation: LogRotationYamlConfig,
    #[serde(default)]
    retention: LogRetentionYamlConfig,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            filter: None,
            location: false,
            file: default_log_file(),
            rotation: LogRotationYamlConfig::default(),
            retention: LogRetentionYamlConfig::default(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LogRotationYamlConfig {
    #[serde(default = "default_log_rotation_max_size_mb")]
    max_size_mb: u64,
    #[serde(default)]
    max_files: Option<usize>,
}

impl Default for LogRotationYamlConfig {
    fn default() -> Self {
        Self {
            max_size_mb: default_log_rotation_max_size_mb(),
            max_files: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LogRetentionYamlConfig {
    #[serde(default = "default_log_retention_max_age_days")]
    max_age_days: u64,
    #[serde(default = "default_log_retention_max_files")]
    max_files: usize,
}

impl Default for LogRetentionYamlConfig {
    fn default() -> Self {
        Self {
            max_age_days: default_log_retention_max_age_days(),
            max_files: default_log_retention_max_files(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct VllmConfig {
    #[serde(default = "default_vllm_asr_base_url")]
    asr_base_url: String,
    #[serde(default = "default_vllm_tts_base_url")]
    tts_base_url: String,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default = "default_vllm_asr_model")]
    asr_model: String,
    #[serde(default = "default_vllm_tts_model")]
    tts_model: String,
    #[serde(default = "default_vllm_tts_voice")]
    tts_voice: String,
    #[serde(default = "default_vllm_tts_supported_voices")]
    tts_supported_voices: Vec<String>,
    #[serde(default = "default_vllm_tts_seed")]
    tts_seed: i64,
    #[serde(default = "default_vllm_tts_max_new_tokens_per_char")]
    tts_max_new_tokens_per_char: f64,
    #[serde(default = "default_vllm_tts_default_instructions")]
    tts_default_instructions: String,
    #[serde(default = "default_vllm_max_concurrent")]
    max_concurrent: usize,
    #[serde(default = "default_vllm_asr_timeout_seconds")]
    asr_timeout_seconds: u64,
    #[serde(default = "default_vllm_tts_timeout_seconds")]
    tts_timeout_seconds: u64,
    // ── 批式 ASR 断句（vLLM 一次性返回文本，没有 interim，只能靠本地计时/能量判断）──
    #[serde(default = "default_asr_silence_timeout_ms")]
    asr_silence_timeout_ms: u64,
    #[serde(default = "default_vllm_asr_endpoint_silence_ms")]
    asr_endpoint_silence_ms: u64,
    #[serde(default = "default_vllm_asr_max_utterance_ms")]
    asr_max_utterance_ms: u64,
    #[serde(default = "default_asr_energy_threshold")]
    asr_energy_threshold: f32,
}

impl Default for VllmConfig {
    fn default() -> Self {
        Self {
            asr_base_url: default_vllm_asr_base_url(),
            tts_base_url: default_vllm_tts_base_url(),
            api_key: None,
            asr_model: default_vllm_asr_model(),
            tts_model: default_vllm_tts_model(),
            tts_voice: default_vllm_tts_voice(),
            tts_supported_voices: default_vllm_tts_supported_voices(),
            tts_seed: default_vllm_tts_seed(),
            tts_max_new_tokens_per_char: default_vllm_tts_max_new_tokens_per_char(),
            tts_default_instructions: default_vllm_tts_default_instructions(),
            max_concurrent: default_vllm_max_concurrent(),
            asr_timeout_seconds: default_vllm_asr_timeout_seconds(),
            tts_timeout_seconds: default_vllm_tts_timeout_seconds(),
            asr_silence_timeout_ms: default_asr_silence_timeout_ms(),
            asr_endpoint_silence_ms: default_vllm_asr_endpoint_silence_ms(),
            asr_max_utterance_ms: default_vllm_asr_max_utterance_ms(),
            asr_energy_threshold: default_asr_energy_threshold(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AliyunConfig {
    #[serde(default)]
    dashscope_api_key: Option<String>,
    #[serde(default = "default_aliyun_asr_model")]
    asr_model: String,
    #[serde(default = "default_aliyun_tts_model")]
    tts_model: String,
    #[serde(default = "default_aliyun_tts_voice")]
    tts_voice: String,
    /// 音色白名单：请求里的音色不在列表内会回退到 tts_voice 并告警，
    /// 避免 provider 因为一个写错的音色在每句合成上返回 400。
    #[serde(default = "default_aliyun_tts_supported_voices")]
    tts_supported_voices: Vec<String>,
    #[serde(default = "default_aliyun_url")]
    asr_url: String,
    #[serde(default = "default_aliyun_url")]
    tts_url: String,
    #[serde(default = "default_aliyun_tts_response_activity_timeout_ms")]
    tts_response_activity_timeout_ms: u64,
    /// 服务端 VAD：检测到语音后连续静音多久判定一句说完（写入 turn_detection）。
    #[serde(default = "default_aliyun_asr_silence_duration_ms")]
    asr_silence_duration_ms: u64,
    /// 本地 interim 稳定检测：文本连续不变超过该值即触发 auto-endpoint。
    #[serde(default = "default_asr_stable_duration_ms")]
    asr_stable_duration_ms: u64,
    /// 开麦后一直没说话的超时（两种模式共用同一语义）。
    #[serde(default = "default_asr_silence_timeout_ms")]
    asr_silence_timeout_ms: u64,
}

impl Default for AliyunConfig {
    fn default() -> Self {
        Self {
            dashscope_api_key: None,
            asr_model: default_aliyun_asr_model(),
            tts_model: default_aliyun_tts_model(),
            tts_voice: default_aliyun_tts_voice(),
            tts_supported_voices: default_aliyun_tts_supported_voices(),
            asr_url: default_aliyun_url(),
            tts_url: default_aliyun_url(),
            tts_response_activity_timeout_ms: default_aliyun_tts_response_activity_timeout_ms(),
            asr_silence_duration_ms: default_aliyun_asr_silence_duration_ms(),
            asr_stable_duration_ms: default_asr_stable_duration_ms(),
            asr_silence_timeout_ms: default_asr_silence_timeout_ms(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SessionConfig {
    #[serde(default = "default_max_concurrent_sessions")]
    max_concurrent_sessions: usize,
    #[serde(default = "default_session_idle_timeout_ms")]
    idle_timeout_ms: u64,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            max_concurrent_sessions: default_max_concurrent_sessions(),
            idle_timeout_ms: default_session_idle_timeout_ms(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AudioConfig {
    #[serde(default = "default_asr_sample_rate")]
    asr_sample_rate: u32,
    #[serde(default = "default_tts_sample_rate")]
    tts_sample_rate: u32,
    #[serde(default = "default_tts_duration_guard_ratio")]
    tts_duration_guard_ratio: f64,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            asr_sample_rate: default_asr_sample_rate(),
            tts_sample_rate: default_tts_sample_rate(),
            tts_duration_guard_ratio: default_tts_duration_guard_ratio(),
        }
    }
}

fn default_port() -> u16 {
    9999
}

fn default_voice_mode() -> String {
    "vllm".to_string()
}

fn default_allowed_origins() -> Vec<String> {
    vec!["http://localhost:3000".to_string()]
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_log_file() -> Option<String> {
    None
}

fn default_log_rotation_max_size_mb() -> u64 {
    100
}

fn default_log_retention_max_age_days() -> u64 {
    7
}

fn default_log_retention_max_files() -> usize {
    7
}

fn default_vllm_asr_base_url() -> String {
    "http://localhost:8001".to_string()
}

fn default_vllm_tts_base_url() -> String {
    "http://localhost:8002".to_string()
}

fn default_vllm_asr_model() -> String {
    "Qwen/Qwen3-ASR-1.7B".to_string()
}

fn default_vllm_tts_model() -> String {
    "Qwen/Qwen3-TTS-12Hz-1.7B-CustomVoice".to_string()
}

/// 默认音色。选 dylan 是因为实测古文句上它最不容易「加戏」：
/// 同一句 vivian 11.6s、sohee 6.2s，dylan 4.2s。
fn default_vllm_tts_voice() -> String {
    "dylan".to_string()
}

/// Qwen3-TTS CustomVoice 内置音色。阿里云音色（Cherry / Maia 等）不在其中，
/// 前端遗留值必须被拦下，否则每合成一句就是一次 400。
fn default_vllm_tts_supported_voices() -> Vec<String> {
    [
        "aiden", "dylan", "eric", "ono_anna", "ryan", "serena", "sohee", "uncle_fu", "vivian",
    ]
    .iter()
    .map(|voice| voice.to_string())
    .collect()
}

/// vLLM TTS 的采样种子。
///
/// 同一个音色、同一句文本，不固定种子时每次合成结果都不同（实测同一句返回
/// 3.1s / 4.1s / 5.8s 三种长度，MD5 全不同），偶尔会凭空多出笑声、语气词或
/// 音色漂移；固定种子后同样的输入完全可复现。负数 = 不发送 seed，恢复随机采样。
fn default_vllm_tts_seed() -> i64 {
    42
}

/// vLLM TTS 每字允许生成的 codec token 数。
///
/// Qwen3-TTS 是 12Hz codec（12 token/秒音频），实测约 3 token/字；取 6 就是 2 倍
/// 余量，正常语速不会碰到，模型「跑飞」时会被干净截断。0 = 不发送 `max_new_tokens`。
/// 换模型或换 codec 时按实测比例调这里，不需要改代码。
fn default_vllm_tts_max_new_tokens_per_char() -> f64 {
    6.0
}

/// 前端没传 instructions 时的默认朗读约束。
///
/// 实测古文句「塞雨巧催燕泪落，蒙蒙吹湿汉衣冠。」在固定 seed 下会多出 8 秒笑声
/// （11.6s vs 正常 3.6s）；加上这条约束后降到 5.2s 且可复现，普通句子时长基本不变。
/// 设为空串则不发送 instructions。
fn default_vllm_tts_default_instructions() -> String {
    "请正常朗读，不要添加笑声、语气词或任何额外声音。".to_string()
}

/// TTS 音频时长护栏：实际音频超过「字数/4.5 秒 × ratio」时打 warn，只观测不打断。
/// 0 = 关闭。用来发现「某句异常长」，不影响正常播放。
fn default_tts_duration_guard_ratio() -> f64 {
    3.0
}

/// 音色列表清洗：去掉首尾空白与空项，保留配置里的大小写作为规范写法。
fn sanitize_voice_list(voices: Vec<String>) -> Vec<String> {
    voices
        .into_iter()
        .map(|voice| voice.trim().to_string())
        .filter(|voice| !voice.is_empty())
        .collect()
}

fn default_vllm_max_concurrent() -> usize {
    50
}

fn default_vllm_asr_timeout_seconds() -> u64 {
    15
}

/// 流式响应的整体时长上限：覆盖建连、首包等待与逐段音频读尽的全部时间。
fn default_vllm_tts_timeout_seconds() -> u64 {
    120
}

fn default_aliyun_asr_model() -> String {
    "qwen3-asr-flash-realtime".to_string()
}

fn default_aliyun_tts_model() -> String {
    "qwen3-tts-instruct-flash-realtime".to_string()
}

fn default_aliyun_tts_voice() -> String {
    // 原默认值 "Cherry" 不在阿里云实时 TTS 的支持列表里（直接 400 Invalid voice），
    // 换成列表内的 vivian，与 vllm 段的默认保持一致。
    "vivian".to_string()
}

/// 阿里云实时 TTS 的官方音色集合（与 vllm 的 Qwen3-TTS 同一批）。
/// 请求里的音色不在其中时，resolve_tts_voice 会回退到 tts_voice 并告警。
fn default_aliyun_tts_supported_voices() -> Vec<String> {
    default_vllm_tts_supported_voices()
}

fn default_aliyun_url() -> String {
    "wss://dashscope.aliyuncs.com/api-ws/v1/realtime".to_string()
}

fn default_aliyun_tts_response_activity_timeout_ms() -> u64 {
    15_000
}

fn default_aliyun_asr_silence_duration_ms() -> u64 {
    1200
}

fn default_max_concurrent_sessions() -> usize {
    50
}

fn default_session_idle_timeout_ms() -> u64 {
    30000
}

/// 本地 interim 稳定检测阈值：只有流式 ASR（aliyun）会产生 interim。
fn default_asr_stable_duration_ms() -> u64 {
    1200
}

/// 开麦后一直没说话的超时，vllm / aliyun 两段共用同一默认值。
fn default_asr_silence_timeout_ms() -> u64 {
    8000
}

/// vLLM 批式能量断句：0 = 关闭，退回「从录音开始固定计时」的历史行为。
fn default_vllm_asr_endpoint_silence_ms() -> u64 {
    0
}

/// vLLM 批式单轮硬上限：0 = 不限单轮时长。
fn default_vllm_asr_max_utterance_ms() -> u64 {
    0
}

/// 与 `session::barge_in::DEFAULT_SILENCE_THRESHOLD` 保持一致。
fn default_asr_energy_threshold() -> f32 {
    0.01
}

fn default_asr_sample_rate() -> u32 {
    16000
}

fn default_tts_sample_rate() -> u32 {
    24000
}

impl From<YamlConfig> for AppConfig {
    fn from(value: YamlConfig) -> Self {
        let log_filter = value
            .logging
            .filter
            .filter(|filter| !filter.trim().is_empty())
            .unwrap_or_else(|| format!("sime_asr_tts={}", value.logging.level));

        // ASR 断句参数按模式解析：
        // - aliyun：服务端 VAD（asr_silence_duration_ms）+ 本地 interim 稳定（asr_stable_duration_ms）。
        //   本地能量断句与单轮上限位于 `check_silence_timeout` 且被 `has_spoken` 短路，
        //   收到非空 interim 后必然不触发，故在该模式下固定关闭、不出现在 YAML 里。
        // - vllm（含未知模式，与 ProviderFactory 的兜底分支一致）：批式 ASR 没有 interim，
        //   只能靠能量断句 / 单轮上限兜底。
        let is_aliyun = value
            .server
            .voice_mode
            .trim()
            .eq_ignore_ascii_case("aliyun");
        let asr_stable_duration_ms = if is_aliyun {
            value.aliyun.asr_stable_duration_ms
        } else {
            default_asr_stable_duration_ms()
        };
        let asr_silence_timeout_ms = if is_aliyun {
            value.aliyun.asr_silence_timeout_ms
        } else {
            value.vllm.asr_silence_timeout_ms
        };
        let (asr_endpoint_silence_ms, asr_max_utterance_ms, asr_energy_threshold) = if is_aliyun {
            (0, 0, default_asr_energy_threshold())
        } else {
            (
                value.vllm.asr_endpoint_silence_ms,
                value.vllm.asr_max_utterance_ms,
                value.vllm.asr_energy_threshold,
            )
        };

        Self {
            port: value.server.port,
            voice_mode: value.server.voice_mode,
            allowed_origins: value.server.allowed_origins,
            log_filter,
            log_location: value.logging.location,
            log_file: normalize_optional_string(value.logging.file),
            log_rotation: LogRotationConfig {
                max_size_bytes: value
                    .logging
                    .rotation
                    .max_size_mb
                    .saturating_mul(1024 * 1024),
            },
            log_retention: LogRetentionConfig {
                max_age_days: value.logging.retention.max_age_days,
                max_files: value
                    .logging
                    .rotation
                    .max_files
                    .unwrap_or(value.logging.retention.max_files),
            },

            vllm_asr_base_url: value.vllm.asr_base_url,
            vllm_tts_base_url: value.vllm.tts_base_url,
            vllm_api_key: normalize_optional_string(value.vllm.api_key)
                .unwrap_or_else(|| "EMPTY".to_string()),
            vllm_asr_model: value.vllm.asr_model,
            vllm_tts_model: value.vllm.tts_model,
            vllm_tts_voice: value.vllm.tts_voice,
            vllm_tts_supported_voices: sanitize_voice_list(value.vllm.tts_supported_voices),
            vllm_tts_seed: value.vllm.tts_seed,
            vllm_tts_max_new_tokens_per_char: value.vllm.tts_max_new_tokens_per_char,
            vllm_tts_default_instructions: value.vllm.tts_default_instructions,
            vllm_max_concurrent: value.vllm.max_concurrent,
            vllm_asr_timeout_seconds: value.vllm.asr_timeout_seconds,
            vllm_tts_timeout_seconds: value.vllm.tts_timeout_seconds,

            dashscope_api_key: normalize_optional_string(value.aliyun.dashscope_api_key)
                .unwrap_or_default(),
            aliyun_asr_model: value.aliyun.asr_model,
            aliyun_tts_model: value.aliyun.tts_model,
            aliyun_tts_voice: value.aliyun.tts_voice,
            aliyun_asr_url: value.aliyun.asr_url,
            aliyun_tts_url: value.aliyun.tts_url,
            aliyun_tts_supported_voices: sanitize_voice_list(value.aliyun.tts_supported_voices),
            aliyun_tts_response_activity_timeout_ms: value.aliyun.tts_response_activity_timeout_ms,
            aliyun_asr_silence_duration_ms: value.aliyun.asr_silence_duration_ms,

            max_concurrent_sessions: value.session.max_concurrent_sessions,
            session_idle_timeout_ms: value.session.idle_timeout_ms,
            asr_stable_duration_ms,
            asr_silence_timeout_ms,
            asr_endpoint_silence_ms,
            asr_max_utterance_ms,
            asr_energy_threshold,

            asr_sample_rate: value.audio.asr_sample_rate,
            tts_sample_rate: value.audio.tts_sample_rate,
            tts_duration_guard_ratio: value.audio.tts_duration_guard_ratio,
        }
    }
}

fn deserialize_allowed_origins<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Origins {
        List(Vec<String>),
        CommaSeparated(String),
    }

    let origins = Origins::deserialize(deserializer)?;
    let values = match origins {
        Origins::List(values) => values,
        Origins::CommaSeparated(value) => value
            .split(',')
            .map(str::trim)
            .filter(|origin| !origin.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
    };
    Ok(values)
}

fn deserialize_optional_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_yaml::Value>::deserialize(deserializer)?;
    match value {
        None | Some(serde_yaml::Value::Null) => Ok(None),
        Some(serde_yaml::Value::Bool(false)) => Ok(None),
        Some(serde_yaml::Value::Bool(true)) => Err(serde::de::Error::custom(
            "expected string, null, or false for optional string",
        )),
        Some(serde_yaml::Value::Number(value))
            if value.as_i64() == Some(0) || value.as_u64() == Some(0) =>
        {
            Ok(None)
        }
        Some(serde_yaml::Value::String(value)) => Ok(normalize_optional_string(Some(value))),
        Some(other) => Err(serde::de::Error::custom(format!(
            "expected string, null, false, or 0 for optional string, got {other:?}"
        ))),
    }
}

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    let value = value?;
    let value = value.trim();
    if value.is_empty()
        || matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "none" | "off"
        )
    {
        None
    } else {
        Some(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::AppConfig;
    use std::sync::{Mutex, OnceLock};

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
    }

    #[test]
    fn loads_yaml_config_with_nested_sections() {
        let config = AppConfig::from_yaml_str(
            r#"
server:
  port: 8080
  voice_mode: aliyun
  allowed_origins:
    - http://localhost:3000
    - http://127.0.0.1:5173
logging:
  level: debug
  location: true
  file: false
vllm:
  asr_base_url: http://vllm-asr:8001
  tts_base_url: http://vllm-tts:8002
  asr_model: asr-model
  tts_model: tts-model
  tts_voice: vllm-voice
  max_concurrent: 7
  asr_timeout_seconds: 42
  tts_timeout_seconds: 90
  asr_silence_timeout_ms: 5000
  asr_endpoint_silence_ms: 700
  asr_max_utterance_ms: 30000
  asr_energy_threshold: 0.02
aliyun:
  dashscope_api_key: test-key
  asr_model: aliyun-asr
  tts_model: aliyun-tts
  tts_voice: aliyun-voice
  asr_url: wss://asr.example.test
  tts_url: wss://tts.example.test
  tts_response_activity_timeout_ms: 12345
  asr_silence_duration_ms: 800
  asr_stable_duration_ms: 900
  asr_silence_timeout_ms: 6000
session:
  max_concurrent_sessions: 3
  idle_timeout_ms: 4000
audio:
  asr_sample_rate: 8000
  tts_sample_rate: 22050
"#,
        )
        .expect("parse config");

        assert_eq!(config.port, 8080);
        assert_eq!(config.voice_mode, "aliyun");
        assert_eq!(config.allowed_origins.len(), 2);
        assert_eq!(config.log_filter, "sime_asr_tts=debug");
        assert!(config.log_location);
        assert_eq!(config.log_file, None);
        assert_eq!(config.log_rotation.max_size_bytes, 100 * 1024 * 1024);
        assert_eq!(config.log_retention.max_age_days, 7);
        assert_eq!(config.log_retention.max_files, 7);
        assert_eq!(config.vllm_asr_base_url, "http://vllm-asr:8001");
        assert_eq!(config.vllm_tts_base_url, "http://vllm-tts:8002");
        assert_eq!(config.vllm_tts_voice, "vllm-voice");
        assert_eq!(config.vllm_max_concurrent, 7);
        assert_eq!(config.aliyun_tts_voice, "aliyun-voice");
        assert_eq!(config.aliyun_asr_url, "wss://asr.example.test");
        assert_eq!(config.session_idle_timeout_ms, 4000);
        assert_eq!(config.tts_sample_rate, 22050);
        assert_eq!(config.aliyun_tts_response_activity_timeout_ms, 12_345);
        assert_eq!(config.aliyun_asr_silence_duration_ms, 800);
        assert_eq!(config.vllm_asr_timeout_seconds, 42);
        assert_eq!(config.vllm_tts_timeout_seconds, 90);
        // voice_mode = aliyun：只取 aliyun 段的断句参数
        assert_eq!(config.asr_stable_duration_ms, 900);
        assert_eq!(config.asr_silence_timeout_ms, 6_000);
        assert_eq!(config.asr_endpoint_silence_ms, 0);
        assert_eq!(config.asr_max_utterance_ms, 0);
        assert_eq!(config.asr_energy_threshold, 0.01);
    }

    #[test]
    fn empty_yaml_uses_defaults() {
        let config = AppConfig::from_yaml_str("").expect("parse empty config");

        assert_eq!(config.port, 9999);
        assert_eq!(config.voice_mode, "vllm");
        assert_eq!(config.allowed_origins, vec!["http://localhost:3000"]);
        assert_eq!(config.log_filter, "sime_asr_tts=info");
        assert_eq!(config.log_file, None);
        assert_eq!(config.log_rotation.max_size_bytes, 100 * 1024 * 1024);
        assert_eq!(config.log_retention.max_age_days, 7);
        assert_eq!(config.log_retention.max_files, 7);
        assert_eq!(config.vllm_asr_base_url, "http://localhost:8001");
        assert_eq!(config.vllm_tts_base_url, "http://localhost:8002");
        assert_eq!(config.vllm_tts_voice, "dylan");
        assert_eq!(config.vllm_tts_supported_voices.len(), 9);
        assert!(config
            .vllm_tts_supported_voices
            .contains(&"vivian".to_string()));
        // 默认固定采样种子，避免同一句每次合成都不一样（详见 default_vllm_tts_seed）。
        assert_eq!(config.vllm_tts_seed, 42);
        assert_eq!(config.vllm_tts_max_new_tokens_per_char, 6.0);
        assert!(!config.vllm_tts_default_instructions.is_empty());
        assert_eq!(config.tts_duration_guard_ratio, 3.0);
        assert_eq!(config.asr_sample_rate, 16000);
        assert_eq!(config.aliyun_asr_silence_duration_ms, 1200);
        assert_eq!(config.asr_stable_duration_ms, 1200);
        assert_eq!(config.asr_silence_timeout_ms, 8000);
        assert_eq!(config.vllm_asr_timeout_seconds, 15);
        assert_eq!(config.vllm_tts_timeout_seconds, 120);
        assert_eq!(config.asr_endpoint_silence_ms, 0);
        assert_eq!(config.asr_max_utterance_ms, 0);
        assert_eq!(config.asr_energy_threshold, 0.01);
    }

    /// vllm 与 aliyun 两段默认共用同一批官方音色；漂移会让同一个前端音色在切模式后
    /// 突然被回退成默认值，所以这里把「两段相等」和「默认音色在白名单内」固定下来。
    #[test]
    fn both_modes_default_to_the_same_supported_voices() {
        let config = AppConfig::from_yaml_str("").expect("parse empty config");

        assert_eq!(
            config.aliyun_tts_supported_voices,
            config.vllm_tts_supported_voices
        );
        assert_eq!(config.aliyun_tts_supported_voices.len(), 9);
        assert!(
            config
                .aliyun_tts_supported_voices
                .iter()
                .any(|voice| voice == &config.aliyun_tts_voice),
            "default aliyun voice must be inside its own whitelist"
        );
        assert!(
            config
                .vllm_tts_supported_voices
                .iter()
                .any(|voice| voice == &config.vllm_tts_voice),
            "default vllm voice must be inside its own whitelist"
        );
    }

    #[test]
    fn validate_rejects_default_voice_outside_whitelist() {
        let config = AppConfig::from_yaml_str(
            r#"
aliyun:
  tts_voice: Cherry
  tts_supported_voices: [vivian, ryan]
"#,
        )
        .expect("parse config");

        let err = config.validate().expect_err("Cherry must be rejected");
        assert!(
            err.to_string().contains("aliyun.tts_voice `Cherry`"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_accepts_case_insensitive_match_and_empty_whitelist() {
        let canonical = AppConfig::from_yaml_str(
            r#"
aliyun:
  tts_voice: VIVIAN
  tts_supported_voices: [vivian, ryan]
"#,
        )
        .expect("parse config");
        assert!(canonical.validate().is_ok());

        let disabled = AppConfig::from_yaml_str(
            r#"
aliyun:
  tts_voice: Cherry
  tts_supported_voices: []
"#,
        )
        .expect("parse config");
        assert!(disabled.validate().is_ok());
    }

    #[test]
    fn validate_rejects_blank_default_voice_when_whitelist_present() {
        let config = AppConfig::from_yaml_str(
            r#"
vllm:
  tts_voice: "   "
  tts_supported_voices: [vivian]
"#,
        )
        .expect("parse config");

        assert!(config.validate().is_err());
    }

    #[test]
    fn example_config_passes_voice_validation() {
        let config = AppConfig::from_yaml_str(include_str!("../config.example.yaml"))
            .expect("config.example.yaml must parse");
        assert!(
            config.validate().is_ok(),
            "config.example.yaml has an out-of-whitelist default voice"
        );
    }

    #[test]
    fn partial_asr_endpoint_sections_keep_other_defaults() {
        let config = AppConfig::from_yaml_str(
            r#"
vllm:
  asr_endpoint_silence_ms: 600
  asr_timeout_seconds: 30
"#,
        )
        .expect("parse config");

        assert_eq!(config.asr_endpoint_silence_ms, 600);
        assert_eq!(config.vllm_asr_timeout_seconds, 30);
        assert_eq!(config.vllm_tts_timeout_seconds, 120);
        // 未声明的字段保持默认值
        assert_eq!(config.asr_silence_timeout_ms, 8000);
        assert_eq!(config.asr_max_utterance_ms, 0);
        assert_eq!(config.asr_energy_threshold, 0.01);
        assert_eq!(config.vllm_asr_base_url, "http://localhost:8001");
    }

    #[test]
    fn vllm_mode_reads_endpoint_knobs_from_vllm_section() {
        let config = AppConfig::from_yaml_str(
            r#"
server:
  voice_mode: vllm
vllm:
  asr_endpoint_silence_ms: 700
  asr_max_utterance_ms: 30000
  asr_energy_threshold: 0.02
  asr_silence_timeout_ms: 5000
aliyun:
  asr_stable_duration_ms: 900
  asr_silence_timeout_ms: 6000
"#,
        )
        .expect("parse config");

        assert_eq!(config.asr_endpoint_silence_ms, 700);
        assert_eq!(config.asr_max_utterance_ms, 30_000);
        assert_eq!(config.asr_energy_threshold, 0.02);
        assert_eq!(config.asr_silence_timeout_ms, 5_000);
        // aliyun 段的键在 vllm 模式下不参与解析
        assert_eq!(config.asr_stable_duration_ms, 1200);
    }

    #[test]
    fn unknown_voice_mode_falls_back_to_vllm_asr_knobs() {
        let config = AppConfig::from_yaml_str(
            r#"
server:
  voice_mode: unknown
vllm:
  asr_endpoint_silence_ms: 600
aliyun:
  asr_stable_duration_ms: 900
"#,
        )
        .expect("parse config");

        assert_eq!(config.asr_endpoint_silence_ms, 600);
        assert_eq!(config.asr_stable_duration_ms, 1200);
    }

    #[test]
    fn legacy_session_asr_knobs_are_rejected() {
        // 旧键已迁移到 vllm.* / aliyun.*，必须报错而不是静默忽略。
        let result = AppConfig::from_yaml_str(
            r#"
session:
  asr_endpoint_silence_ms: 5000
"#,
        );

        assert!(result.is_err(), "legacy session.asr_* key must be rejected");
    }

    #[test]
    fn vllm_supported_voices_override_and_sanitize() {
        let config = AppConfig::from_yaml_str(
            r#"
server:
  voice_mode: vllm
vllm:
  tts_supported_voices:
    - aiden
    - "  Ryan  "
    - ""
    - serena
"#,
        )
        .expect("parse config");

        assert_eq!(
            config.vllm_tts_supported_voices,
            vec!["aiden", "Ryan", "serena"]
        );
    }

    #[test]
    fn empty_supported_voices_disables_validation() {
        let config = AppConfig::from_yaml_str(
            r#"
vllm:
  tts_supported_voices: []
"#,
        )
        .expect("parse config");

        assert!(config.vllm_tts_supported_voices.is_empty());
    }

    #[test]
    fn example_config_parses() {
        let config = AppConfig::from_yaml_str(include_str!("../config.example.yaml"))
            .expect("config.example.yaml must parse");

        assert_eq!(config.voice_mode, "vllm");
        assert_eq!(config.aliyun_asr_silence_duration_ms, 1200);
        // vllm 模式取 vllm 段的断句参数
        assert_eq!(config.asr_silence_timeout_ms, 8000);
        assert_eq!(config.asr_endpoint_silence_ms, 0);
    }

    #[test]
    fn local_config_yaml_parses_when_present() {
        // config.yaml 被 git 忽略；存在时确保它跟得上 schema 变更（本地迁移护栏）。
        // 用 manifest 目录拼绝对路径：其他测试会切换 CWD，相对路径会被带跑。
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config.yaml");
        if !path.exists() {
            return;
        }
        let config = AppConfig::from_yaml_file(&path).expect("local config.yaml must parse");
        config
            .validate()
            .expect("local config.yaml must pass voice validation");
    }

    #[test]
    fn missing_default_config_uses_builtin_defaults() {
        let _guard = env_lock();
        let current_dir = std::env::current_dir().expect("current dir");
        let dir = std::env::temp_dir().join(format!(
            "sime-asr-tts-config-default-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&dir).expect("create temp dir");
        std::env::remove_var(super::CONFIG_PATH_ENV);
        std::env::set_current_dir(&dir).expect("enter temp dir");

        let config = AppConfig::load().expect("load builtin defaults");

        std::env::set_current_dir(current_dir).expect("restore current dir");
        let _ = std::fs::remove_dir(&dir);

        assert_eq!(config.port, 9999);
        assert_eq!(config.voice_mode, "vllm");
        assert_eq!(config.log_file, None);
    }

    #[test]
    fn explicit_missing_config_path_returns_read_error() {
        let _guard = env_lock();
        let previous = std::env::var_os(super::CONFIG_PATH_ENV);
        let path = std::env::temp_dir().join(format!(
            "sime-asr-tts-missing-config-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        std::env::set_var(super::CONFIG_PATH_ENV, &path);

        let result = AppConfig::load();

        if let Some(previous) = previous {
            std::env::set_var(super::CONFIG_PATH_ENV, previous);
        } else {
            std::env::remove_var(super::CONFIG_PATH_ENV);
        }

        assert!(matches!(result, Err(super::ConfigError::Read { .. })));
    }

    #[test]
    fn load_rejects_out_of_whitelist_default_voice() {
        let _guard = env_lock();
        let previous = std::env::var_os(super::CONFIG_PATH_ENV);
        let path = std::env::temp_dir().join(format!(
            "sime-asr-tts-invalid-voice-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(
            &path,
            "aliyun:\n  tts_voice: Cherry\n  tts_supported_voices: [vivian]\n",
        )
        .expect("write temp config");
        std::env::set_var(super::CONFIG_PATH_ENV, &path);

        let result = AppConfig::load();

        if let Some(previous) = previous {
            std::env::set_var(super::CONFIG_PATH_ENV, previous);
        } else {
            std::env::remove_var(super::CONFIG_PATH_ENV);
        }
        let _ = std::fs::remove_file(&path);

        assert!(
            matches!(result, Err(super::ConfigError::Invalid { .. })),
            "out-of-whitelist default voice must fail config loading"
        );
    }

    #[test]
    fn allowed_origins_accepts_comma_separated_legacy_value() {
        let config = AppConfig::from_yaml_str(
            r#"
server:
  allowed_origins: http://localhost:3000, http://127.0.0.1:5173
"#,
        )
        .expect("parse config");

        assert_eq!(
            config.allowed_origins,
            vec!["http://localhost:3000", "http://127.0.0.1:5173"]
        );
    }

    #[test]
    fn logging_file_accepts_explicit_path_and_disabled_values() {
        let enabled = AppConfig::from_yaml_str(
            r#"
logging:
  file: logs/service.log
"#,
        )
        .expect("parse config");
        assert_eq!(enabled.log_file.as_deref(), Some("logs/service.log"));

        for disabled in ["false", "null", "off", "none", "0", "\"\""] {
            let source = format!(
                r#"
logging:
  file: {disabled}
"#
            );
            let config = AppConfig::from_yaml_str(&source).expect("parse config");
            assert_eq!(config.log_file, None, "disabled value: {disabled}");
        }
    }

    #[test]
    fn logging_rotation_and_retention_accept_yaml_limits() {
        let config = AppConfig::from_yaml_str(
            r#"
logging:
  file: logs/service.log
  rotation:
    max_size_mb: 12
  retention:
    max_age_days: 14
    max_files: 3
"#,
        )
        .expect("parse config");

        assert_eq!(config.log_file.as_deref(), Some("logs/service.log"));
        assert_eq!(config.log_rotation.max_size_bytes, 12 * 1024 * 1024);
        assert_eq!(config.log_retention.max_age_days, 14);
        assert_eq!(config.log_retention.max_files, 3);
    }

    #[test]
    fn logging_rotation_max_files_remains_legacy_alias_for_retention() {
        let config = AppConfig::from_yaml_str(
            r#"
logging:
  file: logs/service.log
  rotation:
    max_size_mb: 12
    max_files: 3
"#,
        )
        .expect("parse config");

        assert_eq!(config.log_rotation.max_size_bytes, 12 * 1024 * 1024);
        assert_eq!(config.log_retention.max_age_days, 7);
        assert_eq!(config.log_retention.max_files, 3);
    }

    #[test]
    fn partial_sections_keep_field_defaults() {
        let config = AppConfig::from_yaml_str(
            r#"
server:
  port: 8081
vllm:
  max_concurrent: 2
"#,
        )
        .expect("parse config");

        assert_eq!(config.port, 8081);
        assert_eq!(config.voice_mode, "vllm");
        assert_eq!(config.allowed_origins, vec!["http://localhost:3000"]);
        assert_eq!(config.vllm_max_concurrent, 2);
        assert_eq!(config.vllm_asr_base_url, "http://localhost:8001");
        assert_eq!(config.vllm_tts_base_url, "http://localhost:8002");
        assert_eq!(config.vllm_tts_voice, "dylan");
        // 默认值与白名单对齐：Cherry 不在 DashScope 支持列表内，会 400 Invalid voice。
        assert_eq!(config.aliyun_tts_voice, "vivian");
        assert_eq!(
            config.aliyun_tts_url,
            "wss://dashscope.aliyuncs.com/api-ws/v1/realtime"
        );
        assert_eq!(config.aliyun_tts_response_activity_timeout_ms, 15_000);
        assert_eq!(config.session_idle_timeout_ms, 30000);
    }
}
