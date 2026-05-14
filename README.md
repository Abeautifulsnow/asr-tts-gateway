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
| 配置 | `dotenvy` | .env 文件加载 |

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

**服务端 → 客户端：** `session.started`, `session.ended`, `transcription`, `audio_chunk`,
`audio_start`, `audio_done`, `turn_state`, `barge_in_detected`, `audio_stopped`,
`llm_stream`, `asr-ready`, `asr-auto-ended`, `asr-closed`, `error`

## 环境变量

```bash
# 运行模式：vllm | aliyun
VOICE_MODE=vllm

# 服务端口
PORT=9999

# Logging
# RUST_LOG 支持 tracing EnvFilter，例如：sime_asr_tts=debug,tower_http=info
LOG_LEVEL=info
LOG_LOCATION=false

# vLLM 配置
VLLM_BASE_URL=http://localhost:8000
VLLM_ASR_MODEL=Qwen/Qwen3-ASR-1.7B
VLLM_TTS_MODEL=Qwen/Qwen3-TTS-12Hz-1.7B-CustomVoice
VLLM_MAX_CONCURRENT=50

# 阿里云配置
DASHSCOPE_API_KEY=your-api-key
ALIYUN_ASR_MODEL=qwen3-asr-flash-realtime
ALIYUN_TTS_MODEL=qwen3-tts-instruct-flash-realtime

# Session 配置（本地开发/联调推荐）
MAX_CONCURRENT_SESSIONS=20
SESSION_IDLE_TIMEOUT_MS=60000

# Audio 配置（推荐保持 provider 兼容采样率）
ASR_SAMPLE_RATE=16000
TTS_SAMPLE_RATE=24000

# CORS（本地前端常用地址）
ALLOWED_ORIGINS=http://localhost:3000,http://127.0.0.1:3000,http://localhost:5173,http://127.0.0.1:5173
```

## 运行

```bash
cargo run
```
