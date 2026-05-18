本项目同时暴露 Socket.IO 网关和 HTTP REST 两类接口。Socket.IO 负责实时、双向的语音会话（见 [`/audio namespace 事件处理器注册与完整事件分发逻辑`](22-audio-namespace-shi-jian-chu-li-qi-zhu-ce-yu-wan-zheng-shi-jian-fen-fa-luo-ji)），而 HTTP 端点则面向运维监控、批量单条识别以及客户端配置发现等场景。本页将深入介绍 `src/http_routes.rs` 中注册的四个端点，涵盖其设计意图、请求/响应契约，以及与底层 Provider 抽象层的交互方式。

Sources: [http_routes.rs](src/http_routes.rs#L1-L29)

---

## 路由注册与状态共享

`voice_routes` 函数在启动时由 `main.rs` 调用，通过 Axum 的 `Router` 将四个端点挂载到独立前缀下，并通过 `AppState` 向每个 Handler 注入共享的 `ProviderFactory` 实例。这种设计确保了 HTTP 层与 Socket.IO 层共用同一套 Provider 连接池和配置，避免重复初始化。

```rust
pub fn voice_routes(factory: Arc<ProviderFactory>) -> Router {
    let state = AppState { factory };
    Router::new()
        .route("/voice/health", get(health))
        .route("/voice/asr", post(asr))
        .route("/voice/diagnose", get(diagnose))
        .route("/voice/tts", get(tts_info))
        .with_state(state)
}
```

状态共享的上下文如下：启动阶段 `ProviderFactory` 已根据当前配置（vLLM 或阿里云模式）完成 Provider 的实例化和初始化。因此 HTTP 端点中的 `health`、`diagnose` 等请求可直接复用这些已就绪的连接配置，无需重新构造 Provider。

Sources: [http_routes.rs](src/http_routes.rs#L20-L29), [main.rs](src/main.rs#L280-L286)

---

## 端点一览

| 端点 | 方法 | 功能 | 典型场景 |
|------|------|------|----------|
| `/voice/health` | GET | 聚合 ASR/TTS 健康状态与延迟 | 负载均衡器探活、服务网格健康检查 |
| `/voice/asr` | POST | 单次批量音频识别（Base64） | 文件上传转文本、后台批量处理 |
| `/voice/diagnose` | GET | 返回运行期配置快照（脱敏） | 排查配置问题、确认 Provider 模式 |
| `/voice/tts` | GET | 返回 TTS 可用模式与音色列表 | 前端动态展示可用音色、引导用户连接 WebSocket |

Sources: [http_routes.rs](src/http_routes.rs#L24-L28)

---

## `/voice/health`：聚合健康检查

该端点同步调用当前 ASR 和 TTS Provider 的 `health_check()` 方法，返回一个聚合状态。逻辑非常直接：若两者均健康则整体为 `"ok"`，否则标记为 `"degraded"`，同时带上各自的响应延迟（毫秒）。

```rust
async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let (asr_ok, asr_lat) = state.factory.get_asr().health_check().await;
    let (tts_ok, tts_lat) = state.factory.get_tts().health_check().await;
    let status = if asr_ok && tts_ok { "ok" } else { "degraded" };
    Json(serde_json::json!({
        "status": status,
        "mode": state.factory.current_mode(),
        "providers": {
            "asr": { "healthy": asr_ok, "latency": asr_lat },
            "tts": { "healthy": tts_ok, "latency": tts_lat },
        }
    }))
}
```

不同 Provider 的实现策略存在差异。vLLM 模式下，`VllmAsrProvider` 的 `health_check` 向其 HTTP base URL 的 `/health` 端点发起 GET 请求，超时 3 秒；`VllmTtsProvider` 同样检测 HTTP 健康端点，但需先将 WebSocket URL 转换为 HTTP 方案，再拼接 `/health` 路径。阿里云模式下，`AliyunAsrProvider` 与 `AliyunTtsProvider` 的 `health_check` 则尝试建立 WebSocket 握手后立即发送 `Close` 帧，通过连接可达性判断健康状态，同样设 3 秒超时。这种差异体现了两种 Provider 在传输层协议上的根本不同：vLLM 以 HTTP 为主，WebSocket 仅用于 TTS 流式合成；阿里云则在 ASR 和 TTS 上均使用 WebSocket 进行实时通信。

Sources: [http_routes.rs](src/http_routes.rs#L31-L44), [vllm_asr.rs](src/providers/vllm_asr.rs#L148-L157), [vllm_tts.rs](src/providers/vllm_tts.rs#L694-L708), [aliyun_asr.rs](src/providers/aliyun_asr.rs#L428-L465), [aliyun_tts.rs](src/providers/aliyun_tts.rs#L782-L818)

---

## `/voice/asr`：单次批量识别

这是 HTTP 层唯一承载业务计算量的端点。客户端需将音频数据以 Base64 编码后放入 JSON 的 `audio` 字段，服务端解码后调用 `ProviderFactory::recognize_once` 完成一次性识别。该接口适合文件上传后的离线转写，或作为 Socket.IO 实时流的补充。

### 请求处理流程

请求到达后，Handler 首先校验 `audio` 字段存在性，随后用 `base64::Engine` 解码。解码成功后，调用 `factory.recognize_once(&audio, "http-api")`。`recognize_once` 的实现逻辑是：先通过 `create_asr()` 新建一个临时 Provider 实例，完成 `init` → `configure`（配置为 `"Auto"` 语言和采样率）→ `recognize` → `destroy` 的完整生命周期。识别成功返回 `AsrResult`，包含 `text`、`language` 和 `emotion` 三个字段；失败则根据 `ProviderErrorCode` 映射到不同 HTTP 状态码。

```rust
match state.factory.recognize_once(&audio, "http-api").await {
    Ok(result) => Ok(Json(serde_json::json!({
        "text": result.text,
        "language": result.language,
        "emotion": result.emotion,
    }))),
    Err(e) => {
        let status = if e.code() == ProviderErrorCode::Busy {
            StatusCode::TOO_MANY_REQUESTS
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        Err((status, Json(serde_json::json!({
            "error": e.message(),
            "code": e.code_str(),
        }))))
    }
}
```

### 错误映射与限流

`ProviderErrorCode::Busy` 映射到 HTTP 429（Too Many Requests），其余错误映射到 500。Busy 状态通常由 vLLM 模式下的并发信号量耗尽触发，当并发请求数超过 `vllm_max_concurrent` 配置时，`try_acquire_owned()` 会失败并返回 `ProviderError::busy("vLLM concurrency limit reached")`。这一设计使得 HTTP 层能够直接复用 Provider 内部的限流机制，无需在 HTTP Handler 中重复实现。

Sources: [http_routes.rs](src/http_routes.rs#L46-L89), [providers/mod.rs](src/providers/mod.rs#L282-L306), [vllm_asr.rs](src/providers/vllm_asr.rs#L61-L66)

---

## `/voice/diagnose`：运行期诊断信息

该端点返回当前服务的配置快照，用于快速排查环境或配置问题。返回 JSON 包含 `mode`（当前运行模式）、`vllm` 配置块、`aliyun` 配置块（其中 `apiKey` 已脱敏为 `"***"`）以及 `session` 配置块。

```rust
Json(serde_json::json!({
    "healthy": true,
    "config": {
        "mode": state.factory.current_mode(),
        "vllm": { "baseUrl": config.vllm_base_url, ... },
        "aliyun": { "apiKey": if config.dashscope_api_key.is_empty() { "" } else { "***" }, ... },
        "session": { "maxConcurrent": config.max_concurrent_sessions, ... },
    },
    "timestamp": chrono::Utc::now().timestamp_millis(),
}))
```

设计上的一个关键考虑是**安全性**：`dashscope_api_key` 无论是否为空，都不会在响应中明文返回。`vllm` 与 `aliyun` 两个配置块同时存在，便于在切换模式时直接对比配置差异。`timestamp` 字段则帮助客户端判断诊断信息的时效性。

Sources: [http_routes.rs](src/http_routes.rs#L91-L115)

---

## `/voice/tts`：TTS 能力与音色信息

由于 TTS 功能依赖 WebSocket 流式传输，HTTP 端点仅提供静态的元数据查询。该端点返回三种 TTS 模式（`CustomVoice`、`VoiceDesign`、`Base`）及对应的可用音色列表。前端在连接 `/audio` Socket.IO namespace 之前，可调用此端点向用户展示可选音色，提升交互体验。

```json
{
  "message": "TTS is provided via WebSocket. Connect to /audio namespace.",
  "modes": ["CustomVoice", "VoiceDesign", "Base"],
  "voices": {
    "CustomVoice": ["vivian", "ryan", "aiden"],
    "VoiceDesign": "Natural language voice description",
    "Base": "Voice cloning with reference audio"
  }
}
```

这一设计与 Socket.IO 层的 `start_session` 事件形成互补：HTTP 端点负责"发现"，WebSocket 负责"执行"。

Sources: [http_routes.rs](src/http_routes.rs#L117-L127)

---

## 整体架构关系

HTTP 端点与 Socket.IO 共享 `ProviderFactory`，但两者的 Provider 使用模式不同。Socket.IO 会话为每个连接创建独立的 Provider 实例，而 HTTP 端点的 `health` 和 `diagnose` 复用工厂级别的共享实例，`/voice/asr` 则通过 `recognize_once` 创建临时实例并在识别完成后立即销毁。

```mermaid
graph TD
    A[Axum Router] -->|voice_routes| B[/voice/health]
    A -->|voice_routes| C[/voice/asr]
    A -->|voice_routes| D[/voice/diagnose]
    A -->|voice_routes| E[/voice/tts]
    B -->|health_check| F[ProviderFactory.get_asr/tts]
    C -->|recognize_once| G[临时 ASR Provider]
    D -->|config| F
    E -->|静态 JSON| H[无需 Provider]
    F --> I[vLLM / Aliyun Provider]
```

Sources: [http_routes.rs](src/http_routes.rs#L20-L29), [providers/mod.rs](src/providers/mod.rs#L237-L306)

---

## 推荐阅读顺序

本页内容位于 "Socket.IO 网关与 HTTP 路由" 章节，建议在理解以下主题后阅读：

- 若需了解 Provider 的并发限流与模式切换机制，请参阅 [`ProviderFactory：模式切换（vllm/aliyun）与并发信号量控制`](15-providerfactory-mo-shi-qie-huan-vllm-aliyun-yu-bing-fa-xin-hao-liang-kong-zhi)。
- 若需了解 ASR/TTS Provider trait 的完整方法定义，请参阅 [`AsrProvider 与 TtsProvider trait 设计：接口契约与生命周期方法`](14-asrprovider-yu-ttsprovider-trait-she-ji-jie-kou-qi-yue-yu-sheng-ming-zhou-qi-fang-fa)。
- 若需了解 HTTP 层与 Socket.IO 的统一错误映射，请参阅 [`统一错误体系：ProviderError、ProviderErrorCode 与 SocketError 映射`](16-tong-cuo-wu-ti-xi-providererror-providererrorcode-yu-socketerror-ying-she)。
- 若需了解 HTTP 服务启动时的 CORS 配置和优雅关闭逻辑，请参阅 [`优雅关闭：Ctrl+C 信号处理与 destroy_all 会话清理`](26-you-ya-guan-bi-ctrl-c-xin-hao-chu-li-yu-destroy-all-hui-hua-qing-li)。