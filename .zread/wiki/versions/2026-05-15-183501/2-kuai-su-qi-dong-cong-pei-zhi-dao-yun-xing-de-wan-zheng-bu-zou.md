本文是一份面向初学者的实操指南，带你从零完成 **sime-asr-tts** 服务的配置、编译与运行。你将理解配置文件的每一个关键段落、两种 Provider 模式（vLLM / 阿里云）的切换方式、环境变量覆盖机制，以及服务启动后可立即验证的端点。整个流程被设计为**渐进式**的——即使没有任何 YAML 文件，服务也能以内置默认值启动。

## 第一步：环境准备

### Rust 工具链安装

sime-asr-tts 基于 Rust 2021 edition 构建，使用 Tokio 异步运行时。你需要安装 Rust 工具链（建议最新稳定版）：

```bash
# 安装 rustup（Rust 工具链管理器）
# Windows: 访问 https://rustup.rs 下载安装器
# 或使用 winget:
winget install Rustlang.Rustup

# 安装完成后，确认版本
rustc --version
cargo --version
```

### 项目依赖概览

服务运行时的关键依赖如下，它们全部由 Cargo 管理，无需手动安装：

| 组件 | Crate | 作用 | 版本 |
|------|-------|------|------|
| Web 框架 | `axum` | HTTP 路由与 CORS | 0.8 |
| Socket.IO | `socketioxide` | `/audio` 命名空间双向事件 | 0.18（启用 `state` feature） |
| 异步运行时 | `tokio` | 多线程 runtime（`features = ["full"]`） | 1 |
| WebSocket 客户端 | `tokio-tungstenite` | Provider 远端 WS 连接 | 0.29（`native-tls`） |
| HTTP 客户端 | `reqwest` | vLLM ASR multipart 调用 | 0.13（`multipart`） |
| 配置解析 | `serde_yaml` | YAML 配置反序列化 | 0.9 |
| 日志 | `tracing-subscriber` | 结构化日志 + EnvFilter | 0.3 |

Sources: [Cargo.toml](Cargo.toml#L1-L61)

### 前置服务要求

根据你选择的 **voice_mode**，需要确保对应的下游服务可达：

| voice_mode | 需要的服务 | 默认地址 | 说明 |
|------------|-----------|---------|------|
| `vllm` | vLLM inference server | `http://localhost:8000` | 提供 ASR HTTP 接口 + TTS WebSocket 接口 |
| `aliyun` | 阿里云 DashScope | `wss://dashscope.aliyuncs.com/api-ws/v1/realtime` | 需要 `DASHSCOPE_API_KEY` |

> **新手提示**：如果你只是想快速验证服务能否启动，可以先不启动任何下游服务——服务本身会正常绑定端口，只是健康检查会返回 `degraded` 状态。

Sources: [config.example.yaml](config.example.yaml#L28-L43), [src/providers/mod.rs](src/providers/mod.rs#L265-L285)

## 第二步：创建配置文件

### 从示例模板复制

仓库根目录提供了 `config.example.yaml` 作为配置模板，但它**不参与运行时加载**。服务启动时查找的是 `config.yaml`（默认路径）：

```bash
# 复制模板为实际配置文件
copy config.example.yaml config.yaml
```

> **重要**：`config.yaml` 已被 `.gitignore` 排除，不会被提交到版本库。这是设计意图——配置文件可能包含 API Key 等敏感信息。

Sources: [.gitignore](.gitignore), [README.md](README.md#L72-L74)

### 配置文件完整结构

以下是 `config.example.yaml` 的完整内容，每一节都标注了用途：

```yaml
# ── 服务器基础设置 ──────────────────────────────────
server:
  voice_mode: vllm          # 运行模式：vllm | aliyun
  port: 9999                # 监听端口
  allowed_origins:          # CORS 允许的源（支持列表或逗号分隔字符串）
    - http://localhost:3000
    - http://127.0.0.1:3000
    - http://localhost:5173
    - http://127.0.0.1:5173

# ── 日志设置 ────────────────────────────────────────
logging:
  level: info               # 日志级别：trace/debug/info/warn/error
  # filter: sime_asr_tts=debug,tower_http=info   # 可选，EnvFilter 格式
  location: false           # 是否在日志中显示文件位置
  file: false               # 文件日志路径，false/off/null 关闭文件日志
  rotation:
    max_size_mb: 100        # 日志文件超过此大小则滚动（单位 MB）
  retention:
    max_age_days: 7         # 滚动日志超过此天数则删除
    max_files: 7            # 最多保留的滚动文件数

# ── vLLM Provider 配置 ─────────────────────────────
vllm:
  base_url: http://localhost:8000       # vLLM HTTP 服务地址
  asr_model: Qwen/Qwen3-ASR-1.7B       # ASR 模型标识
  tts_model: Qwen/Qwen3-TTS-12Hz-1.7B-CustomVoice  # TTS 模型标识
  max_concurrent: 50                    # 并发信号量上限
  ws_base_url: ws://localhost:8000      # WebSocket 基地址（留空则从 base_url 推导）
  ws_path: /v1/audio/speech/stream     # WebSocket 路径

# ── 阿里云 Provider 配置 ───────────────────────────
aliyun:
  dashscope_api_key: your-api-key       # 建议用环境变量 DASHSCOPE_API_KEY 覆盖
  asr_model: qwen3-asr-flash-realtime
  tts_model: qwen3-tts-instruct-flash-realtime
  asr_url: wss://dashscope.aliyuncs.com/api-ws/v1/realtime
  tts_url: wss://dashscope.aliyuncs.com/api-ws/v1/realtime

# ── 会话管理 ────────────────────────────────────────
session:
  max_concurrent_sessions: 20           # 最大并发语音会话数
  idle_timeout_ms: 60000                # 会话空闲超时（毫秒）

# ── 音频参数 ────────────────────────────────────────
audio:
  asr_sample_rate: 16000               # ASR 输入采样率
  tts_sample_rate: 24000               # TTS 输出采样率
```

Sources: [config.example.yaml](config.example.yaml#L1-L53)

### 关键配置项速查表

| 配置项 | YAML 路径 | 默认值 | 环境变量覆盖 | 影响范围 |
|--------|----------|--------|-------------|---------|
| 运行模式 | `server.voice_mode` | `vllm` | 无 | 决定 ASR/TTS Provider 类型 |
| 监听端口 | `server.port` | `9999` | 无 | HTTP + Socket.IO 服务端口 |
| CORS 源 | `server.allowed_origins` | `http://localhost:3000` | 无 | 前端跨域访问白名单 |
| 日志级别 | `logging.level` | `info` | `RUST_LOG` | 全局日志过滤 |
| 日志文件 | `logging.file` | 关闭 | 无 | 开启后日志同时写入文件 |
| DashScope Key | `aliyun.dashscope_api_key` | 空 | `DASHSCOPE_API_KEY` | 阿里云模式必需 |
| 并发上限 | `session.max_concurrent_sessions` | `50` | 无 | 最大同时活跃会话 |
| 空闲超时 | `session.idle_timeout_ms` | `30000` | 无 | 无操作自动回收时间 |

Sources: [src/config.rs](src/config.rs#L349-L427), [src/config.rs](src/config.rs#L137-L149)

### 无配置文件也能启动

`AppConfig::load()` 的加载策略是分层的：首先检查环境变量 `SIME_CONFIG` 是否指定了路径，如果指定则**必须存在**否则启动失败；否则查找默认路径 `config.yaml`，如果不存在则**回退到内置默认值**——这意味着你甚至不需要创建任何配置文件就能启动服务：

```mermaid
flowchart TD
    A[AppConfig::load] --> B{SIME_CONFIG 环境变量?}
    B -->|已设置| C[从指定路径加载 YAML]
    C --> D{文件存在?}
    D -->|否| E["❌ 启动失败<br/>ConfigError::Read"]
    D -->|是| F[解析 YAML → YamlConfig]
    B -->|未设置| G{config.yaml 存在?}
    G -->|否| H["使用 YamlConfig::default()<br/>内置默认值启动"]
    G -->|是| F
    F --> I["From&lt;YamlConfig&gt; → AppConfig"]
    I --> J[apply_runtime_env_overrides]
    J --> K["✅ 配置就绪"]

    style E fill:#f66,stroke:#c33,color:#fff
    style H fill:#6f6,stroke:#3c3,color:#333
    style K fill:#6f6,stroke:#3c3,color:#333
```

Sources: [src/config.rs](src/config.rs#L96-L149)

## 第三步：选择 Provider 模式并调整配置

### vLLM 模式（本地/自托管推理）

vLLM 模式是**默认模式**，适用于你已部署 vLLM inference server 的场景。关键配置点：

1. **`server.voice_mode: vllm`** — 这是默认值，无需显式设置
2. **`vllm.base_url`** — 确保指向你的 vLLM 服务地址（默认 `http://localhost:8000`）
3. **`vllm.ws_base_url`** — TTS WebSocket 地址，留空则自动从 `base_url` 推导（HTTP → WS 协议替换）
4. **`vllm.max_concurrent`** — 并发信号量，控制同时进行的 ASR/TTS 操作数量

> **注意**：vLLM 的 ASR 使用 HTTP multipart 批量识别，TTS 使用 WebSocket 持久连接。两者共享同一个 `Semaphore` 信号量，所以 `max_concurrent` 实际控制的是所有 vLLM 操作的总并发。

Sources: [src/providers/mod.rs](src/providers/mod.rs#L255-L261), [config.example.yaml](config.example.yaml#L28-L36)

### 阿里云模式（DashScope 云服务）

切换到阿里云模式只需修改一个字段：

```yaml
server:
  voice_mode: aliyun
```

然后配置 API Key——**强烈建议通过环境变量注入而非写在 YAML 中**：

```bash
# Windows CMD
set DASHSCOPE_API_KEY=sk-your-actual-key

# Windows PowerShell
$env:DASHSCOPE_API_KEY="sk-your-actual-key"

# 或 Linux/macOS
export DASHSCOPE_API_KEY=sk-your-actual-key
```

阿里云模式的 ASR 和 TTS 均使用 WebSocket 流式连接，URL 默认指向 `wss://dashscope.aliyuncs.com/api-ws/v1/realtime`，通常无需修改。

Sources: [src/config.rs](src/config.rs#L144-L148), [config.example.yaml](config.example.yaml#L37-L43)

### 模式切换对比

| 维度 | vLLM 模式 | 阿里云模式 |
|------|----------|----------|
| 数据流向 | 本地/自托管推理集群 | 阿里云 DashScope API |
| ASR 协议 | HTTP multipart 批量 | WebSocket 流式 |
| TTS 协议 | WebSocket 持久连接 | WebSocket commit 模式 |
| 是否需要 API Key | 不需要 | 需要（`DASHSCOPE_API_KEY`） |
| 并发控制 | 本地 Semaphore | 阿里云服务端限流 |
| 默认模型 | Qwen3-ASR/TTS-1.7B | qwen3-asr/tts-flash-realtime |

Sources: [src/providers/mod.rs](src/providers/mod.rs#L265-L285)

## 第四步：编译与启动服务

### 开发模式运行

最简单的启动方式：

```bash
cargo run
```

Cargo 会自动编译并启动服务。`Cargo.toml` 中为 dev profile 设置了 `opt-level = 1`（轻度优化），在保持较快编译速度的同时提供合理的运行性能。

启动成功后，你将在终端看到以下日志：

```
INFO sime_asr_tts: Config: mode=vllm, port=9999
INFO sime_asr_tts: Sime ASR-TTS running on http://0.0.0.0:9999
INFO sime_asr_tts: WebSocket Gateway: ws://0.0.0.0:9999/audio
INFO sime_asr_tts: Health Check: http://0.0.0.0:9999/voice/health
```

Sources: [src/main.rs](src/main.rs#L259-L335), [Cargo.toml](Cargo.toml#L45-L47)

### 服务启动内部流程

```mermaid
flowchart LR
    A["AppConfig::load()"] --> B["init_logging()"]
    B --> C["ProviderFactory::new()"]
    C --> D["factory.init_all()"]
    D --> E["SocketIo::new_layer()"]
    E --> F["SessionManager::new()"]
    F --> G["spawn_idle_reaper()"]
    G --> H["注册 /audio namespace"]
    H --> I["构建 CORS + Router"]
    I --> J["bind 0.0.0.0:port"]
    J --> K["axum::serve + graceful_shutdown"]

    style A fill:#e8f4fd,stroke:#4a90d9
    style D fill:#e8f4fd,stroke:#4a90d9
    style K fill:#d4edda,stroke:#28a745
```

启动流程的关键步骤说明：

1. **配置加载** — `AppConfig::load()` 按前述分层策略获取配置
2. **日志初始化** — 根据配置构建 tracing subscriber，支持 stdout + 文件双输出
3. **Provider 工厂初始化** — `ProviderFactory::init_all()` 根据 `voice_mode` 创建 ASR/TTS Provider 实例并调用 `init()`
4. **会话管理器** — `SessionManager` 持有 `DashMap`、分片锁、空闲回收定时器
5. **Socket.IO namespace** — 在 `/audio` 上注册事件处理器
6. **优雅关闭** — 监听 Ctrl+C，触发 `destroy_all()` 清理所有会话

Sources: [src/main.rs](src/main.rs#L259-L335)

### Release 模式构建

生产部署建议使用 release 构建，它启用了 LTO、单 codegen-units、符号表剥离和 panic=abort：

```bash
cargo build --release
```

生成的二进制文件位于 `target/release/sime-asr-tts`，体积显著减小，运行性能大幅提升。

| Profile 设置 | 值 | 效果 |
|-------------|---|------|
| `opt-level` | 3 | 最高优化等级 |
| `lto` | true | 跨 crate 链接时优化 |
| `codegen-units` | 1 | 单代码生成单元（更慢编译，更快运行） |
| `strip` | true | 剥离符号表 |
| `panic` | abort | panic 直接终止，省掉 unwind 表 |
| `debug` | 1 | 保留最小调试信息便于性能分析 |

Sources: [Cargo.toml](Cargo.toml#L49-L59)

### 常用开发命令

| 命令 | 用途 |
|------|------|
| `cargo run` | 编译并启动服务 |
| `cargo check` | 快速类型检查（不生成二进制） |
| `cargo test` | 运行所有单元测试 |
| `cargo fmt --check` | 检查代码格式 |
| `cargo clippy --all-targets --all-features -- -D warnings` | lint 检查 |

Sources: [AGENTS.md](AGENTS.md#L8-L13)

## 第五步：验证服务运行

### 健康检查端点

服务启动后，首先验证健康检查：

```bash
# 使用 curl（或浏览器直接访问）
curl http://localhost:9999/voice/health
```

预期返回（vLLM 模式，下游服务不可达时）：

```json
{
  "status": "degraded",
  "mode": "vllm",
  "providers": {
    "asr": { "healthy": false, "latency": null },
    "tts": { "healthy": false, "latency": null }
  }
}
```

当 vLLM 服务可达时，`status` 变为 `"ok"`，`healthy` 变为 `true`，`latency` 显示毫秒级响应时间。

Sources: [src/http_routes.rs](src/http_routes.rs#L31-L44)

### 诊断信息端点

查看当前运行配置（API Key 会被掩码为 `***`）：

```bash
curl http://localhost:9999/voice/diagnose
```

返回内容包含 `mode`、vLLM 配置、阿里云配置（Key 已脱敏）、会话参数等，便于排查配置问题。

Sources: [src/http_routes.rs](src/http_routes.rs#L91-L115)

### TTS 信息端点

```bash
curl http://localhost:9999/voice/tts
```

返回 TTS 模式说明，提示用户通过 WebSocket `/audio` namespace 获取语音合成服务。

Sources: [src/http_routes.rs](src/http_routes.rs#L117-L128)

### Socket.IO 连接验证

前端或测试工具可以通过 Socket.IO 客户端连接 `/audio` namespace：

```javascript
// 使用 socket.io-client
const socket = io("http://localhost:9999/audio");

socket.on("connect", () => {
  console.log("Connected to /audio namespace");
});

socket.on("error", (err) => {
  console.error("Socket error:", err);
});
```

### 端点总览

| 端点 | 方法 | 功能 | 验证方式 |
|------|------|------|---------|
| `/voice/health` | GET | 健康检查 | `curl http://localhost:9999/voice/health` |
| `/voice/asr` | POST | 批量语音识别 | 需要 base64 音频数据 |
| `/voice/diagnose` | GET | 诊断信息 | `curl http://localhost:9999/voice/diagnose` |
| `/voice/tts` | GET | TTS 模式说明 | `curl http://localhost:9999/voice/tts` |
| `/audio` (Socket.IO) | WS | 语音会话双向事件 | socket.io-client 连接 |

Sources: [src/http_routes.rs](src/http_routes.rs#L20-L29), [src/main.rs](src/main.rs#L318-L320)

## 第六步：环境变量覆盖与高级配置

### 三个保留环境变量

| 环境变量 | 覆盖目标 | 优先级 | 使用场景 |
|----------|---------|--------|---------|
| `SIME_CONFIG` | 配置文件路径 | 最高 | 部署时指定非默认路径的配置文件 |
| `RUST_LOG` | `logging.filter` | 覆盖 YAML `filter` | 运行时动态调整日志级别 |
| `DASHSCOPE_API_KEY` | `aliyun.dashscope_api_key` | 覆盖 YAML 值 | 安全注入密钥，避免写入文件 |

`apply_runtime_env_overrides()` 在 YAML 解析完成后执行，环境变量值只要非空就会覆盖 YAML 中的对应字段。这意味着你可以用一份通用配置文件，通过环境变量差异化各个部署实例。

Sources: [src/config.rs](src/config.rs#L137-L149)

### 文件日志开启

默认情况下文件日志是关闭的（`logging.file: false`）。需要落盘时设置为文件路径：

```yaml
logging:
  file: logs/service.log    # 开启文件日志
```

> **关闭语义**：`file` 字段支持多种关闭表达——`false`、`off`、`null`、`none`、空字符串、`0` 均等效于关闭。这是 `normalize_optional_string()` 函数的统一处理逻辑。

日志文件超过 `max_size_mb` 时滚动为 `service.log.1`、`service.log.2`...，历史文件按 `max_age_days` 清理过期、按 `max_files` 限制总数。

Sources: [src/config.rs](src/config.rs#L530-L543), [README.md](README.md#L127-L129)

### 自定义配置文件路径

```bash
# Windows CMD
set SIME_CONFIG=C:\path\to\my-config.yaml
cargo run

# 或 Linux/macOS
SIME_CONFIG=/etc/sime/config.yaml cargo run
```

**注意**：通过 `SIME_CONFIG` 指定的文件如果不存在，服务会直接启动失败（不会回退到默认值）。这是有意的设计——显式指定意味着你必须确保文件到位。

Sources: [src/config.rs](src/config.rs#L96-L103)

## 常见启动问题排查

| 问题现象 | 可能原因 | 解决方法 |
|----------|---------|---------|
| `Failed to load configuration` | `SIME_CONFIG` 指定的文件不存在 | 确保路径正确，或移除环境变量使用默认路径 |
| `Failed to init providers` (vLLM) | vLLM 服务不可达 | 检查 `vllm.base_url`，确保 vLLM server 运行中 |
| `Failed to init providers` (aliyun) | API Key 无效或缺失 | 设置 `DASHSCOPE_API_KEY` 环境变量 |
| `Failed to bind` | 端口被占用 | 修改 `server.port` 或释放占用端口 |
| 健康检查返回 `degraded` | Provider 下游不可达 | 检查对应 Provider 服务的运行状态 |
| CORS 被浏览器拦截 | 前端源不在 `allowed_origins` | 在配置中添加前端实际访问源 |
| `Invalid allowed origin` | origins 格式错误 | 确保 URL 格式合法（含协议头 `http://` 或 `https://`） |

Sources: [src/main.rs](src/main.rs#L261-L269), [src/main.rs](src/main.rs#L314-L316), [src/config.rs](src/config.rs#L57-L84)

## 接下来该读什么

完成快速启动后，建议按以下顺序深入理解系统：

1. **[YAML 配置详解与环境变量覆盖机制](3-yaml-pei-zhi-xiang-jie-yu-huan-jing-bian-liang-fu-gai-ji-zhi)** — 理解每一个配置字段的默认值策略、serde 反序列化细节与 `deny_unknown_fields` 保护机制
2. **[整体架构：Axum + Socket.IO 双协议网关设计](4-zheng-ti-jia-gou-axum-socket-io-shuang-xie-yi-wang-guan-she-ji)** — 从宏观视角理解 HTTP + Socket.IO 双网关的设计动机与数据流走向
3. **[Socket.IO 事件全景：客户端与服务端双向事件映射](5-socket-io-shi-jian-quan-jing-ke-hu-duan-yu-fu-wu-duan-shuang-xiang-shi-jian-ying-she)** — 掌握前端与服务端之间所有事件的名称、参数与触发时机