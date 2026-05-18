vLLM ASR Provider 是项目中与 vLLM 语音识别服务交互的核心实现，其设计哲学在于**将流式音频输入转化为一次性 HTTP multipart 批量请求**——客户端持续推送音频片段，Provider 在内部缓冲区中累积全部 PCM 数据，直到会话结束时才将完整音频打包为 multipart form 发送到 vLLM 的 `/v1/audio/transcriptions` 端点。这种「**流式收蓄 + 批量发射**」模式意味着 vLLM ASR 并非真正的 WebSocket 流式识别，而是对 OpenAI Whisper-compatible API 的同步适配，与阿里云 ASR 的实时 WebSocket 流式架构形成鲜明对照。

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs#L1-L186), [mod.rs](src/providers/mod.rs#L166-L199)

## 核心数据结构：VllmAsrProvider 与 StreamState

`VllmAsrProvider` 持有五个关键字段，各自承担独立的职责域：

| 字段 | 类型 | 职责 |
|------|------|------|
| `base_url` | `String` | vLLM 服务根 URL，默认 `http://localhost:8000` |
| `model` | `String` | ASR 模型标识，默认 `Qwen/Qwen3-ASR-1.7B` |
| `client` | `reqwest::Client` | HTTP 客户端，15s 全局超时 |
| `stream_state` | `Mutex<StreamState>` | 流式会话的音频缓冲与 session_id |
| `state` | `Mutex<ProviderState>` | Provider 生命周期状态 |
| `limit` | `Arc<Semaphore>` | 并发请求信号量，由 ProviderFactory 共享 |

`StreamState` 是流式模式的核心缓冲结构，仅包含两个字段：`session_id: Option<String>` 标识当前活跃的流式会话，`audio_buffer: Vec<u8>` 以原始字节向量累积所有接收到的 PCM 音频片段。这两个字段通过 `Mutex` 保护，确保 `send_audio` 和 `end_session` 不会并发冲突。当 `session_id` 为 `None` 时，`send_audio` 将拒绝接收音频并返回 `ProviderError::invalid_state`。

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs#L10-L23), [config.rs](src/config.rs#L381-L387)

## 构造与初始化

`VllmAsrProvider::new` 从 `AppConfig` 中提取 `vllm_base_url` 和 `vllm_asr_model`，同时接收由 `ProviderFactory` 分发的 `Arc<Semaphore>` 作为并发限额。`reqwest::Client` 以 15 秒超时构建，所有后续的 HTTP 请求均受此超时约束。初始化方法 `init` 仅记录日志并将 `ProviderState` 推进至 `Ready`，不涉及任何网络连接——这是与阿里云 ASR（需要 WebSocket 预连接）的重要差异：**vLLM ASR 的 init 是零成本的本地状态变更**。

```mermaid
stateDiagram-v2
    [*] --> Idle: new()
    Idle --> Ready: init()
    Ready --> Streaming: start_session / recognize
    Streaming --> Ready: recognize 成功 / end_session 成功
    Streaming --> Failed: recognize 失败
    Failed --> Ready: 下次 recognize
    Ready --> Stopped: cancel_session
    Stopped --> Ready: 下次 recognize
```

该状态机揭示了 vLLM ASR 的关键特性：**Failed 状态不会被持久化**——下一次 `recognize` 调用会隐式将状态设为 `Streaming`，成功后回归 `Ready`。换言之，单次请求失败不会封锁后续请求通道。

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs#L25-L51)

## HTTP multipart 请求构造与识别流程

`recognize` 方法是 vLLM ASR 的核心执行路径，无论是单次调用还是流式会话终结，最终都汇聚到同一个 HTTP multipart POST 请求。其构造流程如下：

```mermaid
flowchart TD
    A["try_acquire_owned(limit)"] -->|"失败"| B["ProviderError::busy"]
    A -->|"成功"| C["state → Streaming"]
    C --> D["构建 multipart Form"]
    D --> E["Part::bytes(audio) → file_name: audio.pcm<br/>mime: audio/pcm"]
    D --> F["text('model', self.model)"]
    E & F --> G["POST {base_url}/v1/audio/transcriptions<br/>Authorization: Bearer EMPTY"]
    G -->|"网络错误"| H["ProviderError::connect"]
    G -->|"HTTP 非 2xx"| I["state → Failed<br/>ProviderError::external"]
    G -->|"成功"| J["解析 JSON → text + language"]
    J --> K["state → Ready<br/>返回 AsrResult"]
```

multipart form 的设计遵循 OpenAI Whisper API 兼容格式：音频数据以 `file` 字段提交，MIME 类型声明为 `audio/pcm`（而非通用的 `audio/wav`），文件名固定为 `audio.pcm`。模型标识以 `text` 字段 `model` 传入。Authorization header 使用硬编码的 `Bearer EMPTY`，表明 vLLM 服务端可能不执行认证校验或依赖其他鉴权机制。

并发控制通过 `try_acquire_owned()` 实现——这是**非阻塞式信号量获取**，当并发限额已满时立即返回 `ProviderError::busy("vLLM concurrency limit reached")`，不会排队等待。该信号量在 `ProviderFactory` 中创建，默认容量为 50（由 `vllm_max_concurrent` 配置），并被所有 vLLM ASR/TTS 实例共享。

响应解析从 JSON 中提取 `text`（必需，缺失时降级为空字符串）和 `language`（可选），`emotion` 字段始终为 `None`——vLLM ASR 不提供情感识别能力。

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs#L53-L110), [mod.rs](src/providers/mod.rs#L248-L261), [config.rs](src/config.rs#L393-L395)

## 流式音频缓冲：start_session → send_audio → end_session

vLLM ASR 的流式模式并非真正的逐帧实时识别，而是**累积式缓冲 + 终点批量提交**。其完整生命周期如下：

1. **`start_session(session_id)`**：将 `StreamState.session_id` 设为给定值，清空 `audio_buffer`，将 `ProviderState` 推进至 `Streaming`。此步骤仅初始化内部状态，不向 vLLM 服务发送任何请求。

2. **`send_audio(audio: Bytes)`**：验证 `session_id` 存在（否则返回 `invalid_state` 错误），将音频字节追加到 `audio_buffer`。每次调用都是纯本地操作——数据仅在内存中累积，无网络 I/O。

3. **`end_session()`**：提取 `session_id` 和 `audio_buffer`（通过 `std::mem::take` 原子性取出并清空），若缓冲为空则直接返回空结果（语言降级为 `"zh"`），否则委托给 `recognize(&audio, &session_id)` 执行完整的 HTTP multipart 请求。

```mermaid
sequenceDiagram
    participant Client as Socket.IO Client
    participant Socket as /audio Handler
    participant Session as VoiceSession
    participant ASR as VllmAsrProvider
    participant vLLM as vLLM Server

    Client->>Socket: asr-start {sessionId}
    Socket->>Session: start_asr() + asr.start_session()
    ASR-->>ASR: session_id = sid, buffer cleared

    Client->>Socket: asr-audio {sessionId, binary}
    Socket->>Session: append_audio() + asr.send_audio()
    ASR-->>ASR: audio_buffer.extend(audio)

    Client->>Socket: asr-audio (多次...)
    Socket->>ASR: send_audio() (多次...)
    Note over ASR: 仅内存缓冲，无网络请求

    Client->>Socket: asr-end {sessionId}
    Socket->>Session: end_asr() + take_asr_audio()
    Socket->>ASR: end_session()
    ASR->>ASR: take(session_id, audio_buffer)
    ASR->>vLLM: POST /v1/audio/transcriptions (multipart)
    vLLM-->>ASR: {text, language}
    ASR-->>Socket: AsrResult
    Socket->>Client: transcription {text, isFinal: true}
```

这个流程的关键洞察在于：**vLLM ASR 的延迟等于全部音频的传输时间 + 服务端推理时间**。由于音频只在 `end_session` 时一次性发送，用户无法在说话过程中获得任何中间结果。这与 [阿里云 ASR](20-a-li-yun-asr-websocket-liu-shi-shi-bie-yu-hou-tai-du-qu-task-jia-gou) 的实时 interim 回报形成根本差异。

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs#L112-L153), [audio.rs](src/socket/audio.rs#L93-L246)

## 会话取消与资源回收

`cancel_session` 是流式模式的安全退出通道：将 `session_id` 设为 `None`、清空 `audio_buffer`、将 `ProviderState` 设为 `Stopped`。所有操作均在 `Mutex` 保护下完成，确保与 `send_audio` 不存在并发竞态。`destroy` 方法直接委托给 `cancel_session`，即 vLLM ASR 的销毁逻辑等同于取消当前活跃会话——没有需要关闭的持久连接或需要释放的远端资源。

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs#L155-L185)

## 健康检查机制

`health_check` 向 `{base_url}/health` 发送 GET 请求，使用独立的 3 秒超时（不受 `client` 的 15s 全局超时约束——此处使用 `.timeout()` 方法覆盖），返回布尔健康状态与耗时毫秒数。该端点被 `/voice/health` HTTP API 和 `/voice/diagnose` 诊断端点共同消费，是系统运行状态监控的基础数据源。

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs#L163-L174), [http_routes.rs](src/http_routes.rs#L31-L44)

## 双入口调用路径：Socket.IO 流式 vs HTTP REST 单次

vLLM ASR 在系统中存在两条调用路径，各自对应不同的使用场景：

| 调用路径 | 入口 | 触发方式 | 调用链 |
|----------|------|----------|--------|
| **Socket.IO 流式** | `asr-start` → `asr-audio` → `asr-end` | 客户端实时语音交互 | `start_session` → `send_audio`(×N) → `end_session` → `recognize` |
| **HTTP REST 单次** | `POST /voice/asr` | 外部批量识别请求 | `ProviderFactory::recognize_once` → `create_asr` → `init` → `configure` → `recognize` → `destroy` |

Socket.IO 流式路径中，`/audio` namespace handler 在 `asr-start` 事件中调用 `asr.start_session()`，在 `asr-audio` 中调用 `asr.send_audio()`，在 `asr-end` 中调用 `asr.end_session()`。若 `asr_session_started` 为 false（即未经过 `asr-start`），则 `asr-end` handler 直接从 `VoiceSession` 的本地缓冲 `take_asr_audio()` 取出音频并调用 `asr.recognize()` 进行一次性识别。

HTTP REST 单次路径通过 `ProviderFactory::recognize_once` 实现：临时创建一个新的 `VllmAsrProvider` 实例，执行完整的 `init → configure → recognize → destroy` 生命周期，确保每次请求独立无状态泄漏。这种方式牺牲了连接复用效率，但保证了请求间的完全隔离。

Sources: [mod.rs](src/providers/mod.rs#L299-L345), [audio.rs](src/socket/audio.rs#L93-L246), [http_routes.rs](src/http_routes.rs#L46-L89)

## 错误映射与并发限流策略

vLLM ASR 的错误映射覆盖了请求生命周期的每个阶段：

| 错误场景 | ProviderErrorCode | 错误消息模式 | HTTP 状态码映射 |
|----------|-------------------|--------------|-----------------|
| 并发限额已满 | `Busy` | `"vLLM concurrency limit reached"` | 429 Too Many Requests |
| HTTP 请求发送失败 | `Connect` | `"ASR request failed: {reqwest_error}"` | 500 Internal Server Error |
| vLLM 返回非 2xx | `External` | `"ASR failed: {status} {body}"` | 500 Internal Server Error |
| 响应 JSON 解析失败 | `Receive` | `"Invalid ASR response JSON: {serde_error}"` | 500 Internal Server Error |
| 流式模式未 start_session | `InvalidState` | `"Cannot send ASR audio before start_session"` | — |

并发限流的 `Semaphore` 由 `ProviderFactory` 在初始化时创建（容量 = `vllm_max_concurrent`，默认 50），并通过 `Arc` 分发给所有 `VllmAsrProvider` 和 `VllmTtsProvider` 实例。这意味着**ASR 和 TTS 共用同一个并发池**——50 个信号量许可中，ASR 请求和 TTS 请求相互竞争，而非各自保留独立配额。`try_acquire_owned()` 的非阻塞语义确保请求不会在信号量上排队等待，而是立即获得明确的失败反馈。

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs#L55-L59), [mod.rs](src/providers/mod.rs#L248-L261), [http_routes.rs](src/http_routes.rs#L74-L87)

## 配置参数与默认值

vLLM ASR 的行为受以下配置参数控制：

| YAML 键 | AppConfig 字段 | 默认值 | 作用域 |
|---------|-----------------|--------|--------|
| `vllm.base_url` | `vllm_base_url` | `http://localhost:8000` | ASR/TTS 共用 |
| `vllm.asr_model` | `vllm_asr_model` | `Qwen/Qwen3-ASR-1.7B` | 仅 ASR |
| `vllm.max_concurrent` | `vllm_max_concurrent` | `50` | ASR/TTS 共享信号量 |
| `audio.asr_sample_rate` | `asr_sample_rate` | `16000` | 通过 `AsrSessionConfig` 传递 |

`asr_sample_rate` 不直接在 `VllmAsrProvider` 内部使用，而是通过 `AsrProvider::configure` 方法传入 `AsrSessionConfig`，供下游可能需要的采样率转换或格式校验使用。vLLM ASR 当前未在 `configure` 中执行任何实际操作（默认 trait 实现返回 `Ok(())`），但保留了扩展接口。

Sources: [config.rs](src/config.rs#L256-L284), [config.rs](src/config.rs#L381-L395), [mod.rs](src/providers/mod.rs#L170-L176)

## 架构对比：vLLM ASR vs 阿里云 ASR

将 vLLM ASR 与阿里云 ASR 并置观察，可以清晰识别两种 Provider 实现的架构分野：

| 维度 | vLLM ASR | 阿里云 ASR |
|------|----------|-----------|
| **传输协议** | HTTP multipart POST | WebSocket 持久连接 |
| **识别模式** | 批量：全量音频一次提交 | 流式：逐帧实时推送 |
| **中间结果** | 无 interim 回报 | 实时 interim + final |
| **连接成本** | 零（init 无网络操作） | 高（需 WebSocket 预连接） |
| **并发控制** | 共享信号量 try_acquire | 独立连接管理 |
| **延迟特征** | 全量传输 + 推理（无中间反馈） | 首帧低延迟 + 持续增量 |
| **认证方式** | Bearer EMPTY（无认证） | DashScope API Key |

vLLM ASR 的批量模式在短音频场景（如 HTTP REST 单次识别）下表现良好，但在长时语音交互中，**无法提供 interim 识别结果**意味着客户端必须等待整段语音发送完毕后才能获得文本，这对于全双工交互场景是一个显著的体验瓶颈。系统通过 [ASR 自动静默端点检测](13-asr-zi-dong-jing-mo-duan-dian-jian-ce-stable_interim_count-ji-zhi) 的 `stable_interim_count` 机制在阿里云 ASR 上实现了自动端点检测，而 vLLM ASR 模式下该机制无法生效（因为没有 interim 回调触发）。

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs#L1-L186), [mod.rs](src/providers/mod.rs#L166-L199)

## 延伸阅读

- [AsrProvider 与 TtsProvider trait 设计](14-asrprovider-yu-ttsprovider-trait-she-ji-jie-kou-qi-yue-yu-sheng-ming-zhou-qi-fang-fa)：理解 `AsrProvider` trait 的完整接口契约与 vLLM ASR 如何实现每个方法
- [ProviderFactory](15-providerfactory-mo-shi-qie-huan-vllm-aliyun-yu-bing-fa-xin-hao-liang-kong-zhi)：追踪共享信号量的创建与分发机制
- [阿里云 ASR](20-a-li-yun-asr-websocket-liu-shi-shi-bie-yu-hou-tai-du-qu-task-jia-gou)：对比 WebSocket 流式识别的架构差异
- [VoiceSession](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai)：查看 `VoiceSession` 如何编排 ASR Provider 的流式生命周期
- [HTTP REST API](23-http-rest-api-jian-kang-jian-cha-pi-liang-asr-zhen-duan-yu-tts-xin-xi-duan-dian)：了解 `/voice/asr` 端点如何调用 `recognize_once`