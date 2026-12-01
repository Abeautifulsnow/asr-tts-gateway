# sime-asr-tts

**A self-hosted real-time ASR/TTS gateway in Rust.** · 用 Rust 实现的高性能语音识别与合成网关

把流式语音能力收敛成一个可自托管的服务：HTTP 负责批量识别与能力探测，Socket.IO v4 负责双工对话；后端在 vLLM（自托管）与阿里云 DashScope（云服务）之间切换只需改一行配置。内置打断（barge-in）、轮次判定、音色白名单与会话级并发控制，两种模式下客户端协议完全一致。

## 特性

| 能力 | 说明 |
|---|---|
| 双协议 | HTTP `/voice/*` 批量接口 + Socket.IO v4 `/audio` 命名空间，兼容 `socket.io-client@4` |
| 双后端 | `server.voice_mode` 切 `vllm` / `aliyun`，事件协议不变，前端零改动 |
| 打断与全双工 | 基于 RMS 能量的本地 barge-in，触发 `barge_in_detected` 并中止当前 TTS |
| 断句可控 | vLLM 批式 ASR 用本地能量端点；阿里云用服务端 VAD + 本地 interim 稳定度，两者并行取先到 |
| 音色白名单 | 请求音色不在白名单时回退默认值，避免 provider 每句 400；默认音色在启动时强校验 |
| 配置驱动 | endpoint、模型、采样率、超时、并发全部在 `src/config.rs`，代码中无硬编码常量 |
| 稳定错误码 | `PROVIDER_*` 枚举，可编程处理；provider 忙时返回 429 而非 500 |
| 可观测 | 结构化 tracing 日志、可选的按大小滚动与按天保留的文件日志 |
| 容器友好 | 多阶段镜像、`STOPSIGNAL SIGINT` 优雅关闭、健康检查与日志兜底 |

## 架构

```
┌────────────────────────────────────────────────────────┐
│              前端 / 桌面端 / 移动端                       │
│         socket.io-client ^4  ·  HTTP 客户端              │
└──────────────┬─────────────────────────┬───────────────┘
               │ HTTP /voice/*           │ Socket.IO /audio
               ▼                         ▼
┌────────────────────────────────────────────────────────┐
│                sime-asr-tts (Rust / Axum)              │
│                                                        │
│  ┌─────────────┐   ┌──────────────┐   ┌─────────────┐  │
│  │ HTTP Routes │   │ Socket.IO GW │   │ Session Mgr │  │
│  │  /voice/*   │   │    /audio    │   │  并发与超时  │  │
│  └──────┬──────┘   └──────┬───────┘   └──────┬──────┘  │
│         └─────────────────┼──────────────────┘         │
│                    ┌──────▼───────┐                    │
│                    │ VoiceSession │  每连接一份         │
│                    │ 轮次 / 打断   │                    │
│                    └──────┬───────┘                    │
│         ┌─────────────────┼─────────────────┐          │
│         ▼                 ▼                 ▼          │
│   ┌───────────┐    ┌───────────┐    ┌────────────┐    │
│   │ ASR 适配层 │    │ TTS 适配层 │    │ 文本分句    │    │
│   └─────┬─────┘    └─────┬─────┘    └────────────┘    │
└─────────┼────────────────┼─────────────────────────────┘
          ▼                ▼
   ┌─────────────┐  ┌──────────────────┐
   │ vLLM / 阿里云 │  │ vLLM / 阿里云     │
   │ ASR provider │  │ TTS provider     │
   └─────────────┘  └──────────────────┘
```

## 快速开始

### 1. 准备配置

```bash
cp config.example.yaml config.yaml
```

按实际环境改三处即可启动：`server.voice_mode`、对应 provider 的地址、以及密钥（推荐走环境变量）。

### 2. 启动

```bash
cargo run
```

默认监听 `9999`。配置缺失时使用内置默认值（默认 `vllm` 模式、端口 9999、`localhost:8001` / `localhost:8002`）。

### 3. 自检

```bash
BASE=http://127.0.0.1:9999
curl -s $BASE/voice/health     # 真实探测两个 provider，返回 ok / degraded
curl -s $BASE/voice/diagnose   # 当前模式、采样率、音色白名单
curl -s $BASE/voice/tts        # 默认音色与可选音色列表
```

## 运行模式

| | `vllm`（默认） | `aliyun` |
|---|---|---|
| ASR | `POST /v1/audio/transcriptions`，整段返回，无 interim | DashScope 实时 WebSocket，有 interim |
| TTS | `POST /v1/audio/speech` 流式，逐句合成分片 | DashScope 实时 WebSocket，按 commit 触发 |
| 断句来源 | 本地能量端点（`vllm.asr_endpoint_silence_ms`） | 服务端 VAD + 本地 interim 稳定度（`aliyun.asr_*`） |
| 音色白名单 | `vllm.tts_supported_voices` | `aliyun.tts_supported_voices` |
| 密钥 | `VLLM_API_KEY` / `vllm.api_key` | `DASHSCOPE_API_KEY` / `aliyun.dashscope_api_key` |

两种模式下**客户端事件、音频格式、错误码完全一致**，只有音色列表和断句参数来源不同。因此客户端应从 `/voice/tts` 取音色、从 `/voice/diagnose` 取采样率，不要硬编码。

## HTTP API

| 路由 | 方法 | 说明 |
|---|---|---|
| `/voice/health` | GET | 真实探测 ASR/TTS provider，返回 `status: ok \| degraded` 与各自耗时 |
| `/voice/asr` | POST | 批量识别：JSON 入参 `{ "audio": "<base64 PCM>" }`，返回 `{ text, language, emotion }` |
| `/voice/diagnose` | GET | 配置快照：当前模式、provider 地址与模型、音色白名单、会话上限、**采样率** |
| `/voice/tts` | GET | 默认音色与可选音色列表（TTS 本体的音频走 Socket.IO 或 provider 接口） |

```bash
# 批量识别（音频需为裸 PCM：16-bit 有符号小端、单声道、16 kHz）
curl -s -X POST http://127.0.0.1:9999/voice/asr \
  -H 'Content-Type: application/json' \
  -d "{\"audio\":\"$(base64 -w0 sample.pcm)\"}"
```

错误响应统一为 `{ "error": "<message>", "code": "<PROVIDER_*>" }`，provider 并发超限时 HTTP 状态为 `429`，其余为 `500`。

> `/voice/diagnose` 的 `healthy` 恒为 `true`，它是**存活探针**而非就绪探针：provider 抖动不会让它失败，避免容器被反复重启。需要真实健康状态请用 `/voice/health`。

## Socket.IO 协议

命名空间 `/audio`。

**客户端 → 服务端**

`session.start`、`session.end`、`asr-start`、`asr-audio`、`asr-end`、`synthesize`、`stop-synthesis`、`tts-text-chunk`、`tts-text-end`、`tts-speak-text`、`full-duplex.enable`、`session.metrics`

**服务端 → 客户端**

`session.started`、`session.ended`、`session-closed`、`transcription`、`audio_start`、`audio_chunk`、`audio_done`、`session.done`、`turn_state`、`barge_in_detected`、`audio_stopped`、`full-duplex.enabled`、`llm_stream`、`asr-ready`、`asr-auto-ended`、`asr-silence-timeout`、`asr-closed`、`session.metrics`、`error`

> 事件命名风格并不统一（`session.start` 用点、`session-closed` 用连字符、`audio_stopped` 用下划线），照抄即可，不要「顺手规范化」。

### 音频约定

| 方向 | 格式 | 采样率 | 声道 |
|---|---|---|---|
| ASR 上行 `asr-audio` | PCM 16-bit 有符号小端，裸数据 | 16000 Hz | 单声道 |
| TTS 下行 `audio_chunk` | PCM 16-bit 有符号小端，裸数据 | 24000 Hz | 单声道 |

硬性要求：不能发 WAV / MP3 / Opus / WebM 容器（`MediaRecorder` 产物必须先解码重采样）；服务端**不做重采样**；建议每 20–40 ms 发一帧（16 kHz 单声道约 640–1280 字节）；`audio_chunk` 的分片长度任意且不保证偶数字节，播放端需先按偶数字节重新切分。

## 配置

服务默认读取工作目录下的 `config.yaml`；文件不存在则用内置默认值启动。`config.example.yaml` 是带完整注释的样例，不参与运行时加载。

最常调整的几项：

| 配置键 | 默认值 | 说明 |
|---|---|---|
| `server.voice_mode` | `vllm` | `vllm` \| `aliyun` |
| `server.port` | `9999` | 监听端口 |
| `server.allowed_origins` | 4 个 loopback | 额外放行的跨域来源；loopback 任意端口始终放行 |
| `vllm.asr_base_url` / `vllm.tts_base_url` | `localhost:8001` / `localhost:8002` | vLLM 的 ASR、TTS 服务地址 |
| `vllm.tts_voice` | `dylan` | 默认音色，必须出现在 `tts_supported_voices` 中 |
| `aliyun.tts_voice` | `vivian` | 同上 |
| `audio.asr_sample_rate` / `tts_sample_rate` | `16000` / `24000` | 客户端必须遵循，服务端不做重采样 |
| `session.max_concurrent_sessions` | `20` | 同时在线会话上限 |
| `logging.file` | `false` | 落盘路径；配合 `rotation.max_size_mb` 与 `retention.*` 滚动保留 |

ASR 的断句参数刻意分放在两个 provider 段里（`vllm.asr_*` / `aliyun.asr_*`），一看就知道哪组对当前模式生效：

- `asr_silence_timeout_ms`：开了 ASR 但一直没人说话，超时结束本轮并发出 `asr-silence-timeout`
- `asr_endpoint_silence_ms`（vLLM）：检测到语音后，静音多久结束本轮；`0` 表示退回「从录音开始计时」
- `asr_silence_duration_ms` / `asr_stable_duration_ms`（阿里云）：服务端 VAD 与本地 interim 稳定度并行，先到者结束

## 环境变量

只有四个，其余全部走 YAML：

| 变量 | 作用 |
|---|---|
| `SIME_CONFIG` | 指定配置文件路径。**显式设置时文件必须存在**，否则启动失败 |
| `RUST_LOG` | 覆盖 `logging.filter`，支持 tracing `EnvFilter` 语法 |
| `DASHSCOPE_API_KEY` | 覆盖 `aliyun.dashscope_api_key`，空值忽略 |
| `VLLM_API_KEY` | 覆盖 `vllm.api_key`，空值忽略 |

项目不加载 `.env` 文件，需要的话由部署层（compose、systemd、K8s Secret）注入。

> `docker-compose.yml` 里的 `SIME_ASR_TTS_PORT` 只控制端口映射，由 compose 自己读取，应用并不感知；改它时要同步 `server.port`、`ports` 与 `healthcheck`。

## Docker 部署

```bash
docker build -t sime-asr-tts:latest .

docker run --rm -p 9999:9999 \
  -v "$PWD/config.yaml:/app/config.yaml:ro" \
  -e DASHSCOPE_API_KEY="your-api-key" \
  sime-asr-tts:latest
```

或用 compose（只编排网关本身，vLLM 需先手动启动）：

```bash
cp config.example.yaml config.yaml
docker compose up -d --build
```

注意三点：

- `config.yaml` 不进镜像，必须从宿主机只读挂载；Docker 在源文件缺失时会把 bind mount 建成**目录**，此时应用读配置会奇怪地失败
- vLLM 在宿主机上时，容器内用 `host.docker.internal`（需 `extra_hosts: host-gateway`）；宿主机直接 `cargo run` 时必须用 `127.0.0.1`
- 容器以 `SIGINT` 关闭（`stop_signal: SIGINT`），让 `with_graceful_shutdown` 能执行会话清理；`docker stop` 默认的 `SIGTERM` 会被忽略，白等超时后被 `SIGKILL`

## 客户端接入

- 接入指南（事件契约、音频格式、两种模式差异、排错与验收清单）：[`SKILL.md`](SKILL.md)
- TypeScript SDK 与无麦克风冒烟脚本：[`clients/voice-sdk`](clients/voice-sdk/README.md)

```bash
cd clients/voice-sdk
npm install --include=dev && npm run build
node scripts/smoke.mjs --url http://127.0.0.1:9999            # 合成 PCM 跑通全链路
node scripts/smoke.mjs --url http://127.0.0.1:9999 --skip-tts  # 只验识别
```

## 开发

```bash
cargo check
cargo test
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
```

提交前请跑全这四条。提交信息遵循 Conventional Commits（`feat(scope): ...`、`fix(scope): ...`、`refactor(scope): ...`）。

## 项目结构

```
src/
  main.rs            启动、日志初始化、服务装配
  config.rs          AppConfig 与全部默认值/解析（配置的唯一入口）
  http_routes.rs     /voice/* HTTP 处理器
  error.rs           应用错误到 HTTP 的映射
  task.rs            异步任务辅助
  socket/            /audio 命名空间与事件分发
  session/           每连接会话：轮次、打断、生命周期
  providers/         vLLM / 阿里云 的 ASR、TTS 客户端与文本分句
clients/voice-sdk/   TypeScript 客户端 SDK 与冒烟脚本
config.example.yaml  带注释的配置样例
SKILL.md             客户端接入指南
```

模块归属保持单一：Socket.IO 行为在 `socket/`，会话状态在 `session/`，provider 传输在 `providers/`，配置在 `config.rs`。

## 排错

| 症状 | 先查 |
|---|---|
| 连上了但没识别结果 | `/voice/diagnose` 的 `config.audio.asrSampleRate` 与客户端是否一致；是否误发了容器格式音频 |
| 有识别结果但没声音 | TTS 采样率是否为 24000；`audio_chunk` 是否按偶数字节切分 |
| 每句 TTS 都失败 | 音色是否在 `supportedVoices` 内；provider 日志里的 `PROVIDER_*` 错误码 |
| Socket.IO 握手被拒 | `server.allowed_origins` 是否包含前端实际来源，值必须是精确的 `scheme://host[:port]`，不能带尾斜杠或通配符 |
| 容器启动即退出 | 是否显式设了 `SIME_CONFIG` 但文件不存在；挂载点是文件还是目录 |
| 首句特别慢 | CPU 推理或模型首次加载，先调大 `vllm.asr_timeout_seconds` |

## 许可证

[Apache License 2.0](LICENSE)。可自由使用、修改与分发（含商业用途），需保留版权与许可声明、在修改的文件中注明变更，并按需附带 NOTICE 文件；同时包含专利授权条款。
