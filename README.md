# sime-asr-tts

高性能语音服务（ASR/TTS），使用 Rust 实现，100% 兼容现有前端 `sime-web` 的 Socket.IO v4 协议。

## 架构

```
┌─────────────────────────────────────────────────────┐
│                    前端 (sime-web)                     │
│  socket.io-client ^4.8.3  /  @siact/audio-sdk        │
└──────────────┬──────────────────────┬────────────────┘
               │ HTTP                │ Socket.IO (/audio)
               ▼                    ▼
┌─────────────────────────────────────────────────────┐
│              sime-asr-tts (Rust / Axum)              │
│                                                      │
│  ┌─────────────┐  ┌──────────────┐  ┌─────────────┐ │
│  │ HTTP Routes  │  │ Socket.IO GW │  │ Session Mgr │ │
│  │ /voice/*     │  │ /audio       │  │             │ │
│  └──────┬──────┘  └──────┬───────┘  └──────┬──────┘ │
│         │                │                  │        │
│  ┌──────┴────────────────┴──────────────────┴──────┐ │
│  │              VoiceSession (per connection)       │ │
│  │  ┌───────────┐ ┌──────────┐ ┌───────────────┐  │ │
│  │  │ ASR Provider│ │ TTS Provider│ │ Barge-in/VAD │  │ │
│  │  └─────┬─────┘ └─────┬────┘ └───────┬───────┘  │ │
│  └────────┼──────────────┼──────────────┼──────────┘ │
│           ▼              ▼              ▼             │
│  ┌────────────┐  ┌────────────┐                      │
│  │  Aliyun WS  │  │  vLLM API  │   (Provider 层)     │
│  └────────────┘  └────────────┘                      │
└─────────────────────────────────────────────────────┘
```

## 技术栈

| 组件 | Crate | 说明 |
|------|-------|------|
| Web 框架 | `axum` | Tokio 原生，高性能 |
| Socket.IO | `socketioxide` | 兼容 socket.io-client v4 |
| 异步运行时 | `tokio` | 多线程 runtime |
| WebSocket 客户端 | `tokio-tungstenite` | 阿里云/vLLM WS 连接 |
| 序列化 | `serde` / `serde_json` | 编译期零开销 |
| 日志 | `tracing` / `tracing-subscriber` | 结构化日志 |
| 配置 | `serde_yaml` | YAML 项目配置 |

## API 兼容性

与原 NestJS 版本 **100% 接口兼容**，前端零改动：

### HTTP API

| 路由 | 方法 | 功能 |
|------|------|------|
| `/voice/health` | GET | 健康检查 |
| `/voice/asr` | POST | 批量语音识别 |
| `/voice/diagnose` | GET | 诊断信息 |
| `/voice/tts` | GET | TTS 信息 |

### Socket.IO 事件（`/audio` 命名空间）

**客户端 → 服务端：** `session.start`, `session.end`, `asr-start`, `asr-audio`, `asr-end`,
`synthesize`, `stop-synthesis`, `tts-text-chunk`, `tts-text-end`, `tts-speak-text`,
`full-duplex.enable`, `session.metrics`

**服务端 → 客户端：** `session.started`, `session.ended`, `session-closed`, `transcription`,
`audio_chunk`, `audio_start`, `audio_done`, `session.done`, `turn_state`, `barge_in_detected`,
`audio_stopped`, `full-duplex.enabled`, `llm_stream`, `asr-ready`, `asr-auto-ended`,
`asr-silence-timeout`, `asr-closed`, `session.metrics`, `error`

### 客户端接入

- 接入指南（事件契约、音频格式、两种模式差异、排错与验收）：[`SKILL.md`](SKILL.md)
- TypeScript SDK 与协议冒烟脚本：[`clients/voice-sdk`](clients/voice-sdk/README.md)

```bash
cd clients/voice-sdk
npm install --include=dev && npm run build
node scripts/smoke.mjs --url http://127.0.0.1:9999
```

## 配置

服务默认读取当前目录下的 `config.yaml`。如果文件不存在，会使用内置默认配置启动。
`config.example.yaml` 仅作为配置样例，不参与运行时加载。也可以用
`SIME_CONFIG=/path/to/config.yaml` 指定配置文件路径；显式指定的文件不存在时启动失败。

```yaml
server:
  voice_mode: vllm
  port: 9999
  allowed_origins:
    - http://localhost:3000
    - http://127.0.0.1:3000
    - http://localhost:5173
    - http://127.0.0.1:5173

logging:
  level: info
  # filter: sime_asr_tts=debug,tower_http=info
  location: false
  file: false
  rotation:
    max_size_mb: 100
  retention:
    max_age_days: 7
    max_files: 7

vllm:
  base_url: http://localhost:8000
  asr_model: Qwen/Qwen3-ASR-1.7B
  tts_model: Qwen/Qwen3-TTS-12Hz-1.7B-CustomVoice
  max_concurrent: 50
  ws_base_url: ws://localhost:8000
  ws_path: /v1/audio/speech/stream

aliyun:
  dashscope_api_key: your-api-key
  asr_model: qwen3-asr-flash-realtime
  tts_model: qwen3-tts-instruct-flash-realtime
  asr_url: wss://dashscope.aliyuncs.com/api-ws/v1/realtime
  tts_url: wss://dashscope.aliyuncs.com/api-ws/v1/realtime

session:
  max_concurrent_sessions: 20
  idle_timeout_ms: 60000

audio:
  asr_sample_rate: 16000
  tts_sample_rate: 24000
```

保留的环境变量只用于运行时覆盖：

- `SIME_CONFIG`：指定 YAML 配置文件路径。
- `RUST_LOG`：覆盖 `logging.filter`，支持 tracing `EnvFilter`。
- `DASHSCOPE_API_KEY`：覆盖 `aliyun.dashscope_api_key`，适合部署环境注入密钥。

文件日志默认关闭。需要落盘时设置 `logging.file`。日志会按
`rotation.max_size_mb` 滚动为 `<file>.1`、`<file>.2` 等文件；历史日志按
`retention.max_age_days` 清理，并用 `retention.max_files` 限制最多保留的滚动文件数。

## 运行

```bash
cargo run
```
