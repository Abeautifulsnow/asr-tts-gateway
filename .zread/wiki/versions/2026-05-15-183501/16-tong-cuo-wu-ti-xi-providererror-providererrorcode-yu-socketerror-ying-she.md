本项目的错误处理采用**三层递进架构**：底层 Provider 错误（`ProviderError`）封装 ASR/TTS 引擎的原始故障语义；中间 `AppError` 在会话管理层进行聚合；顶层 `SocketError` 负责将服务端错误以标准化 JSON 结构推送给 Socket.IO 客户端。这种分层设计确保了错误信息在不同层级间的语义不丢失、客户端可消费、服务端可追踪。本文档将完整阐述三层错误类型的定义、转换关系以及在 vLLM 与阿里云两套 Provider 实现中的实际用法。

## 三层错误架构总览

```mermaid
flowchart TD
    subgraph Provider["Provider 层"]
        PEC[ProviderErrorCode<br/>枚举语义分类]
        PE[ProviderError<br/>{code, message}]
        PR[ProviderResult&lt;T&gt;<br/>Result<T, ProviderError>]
    end

    subgraph Session["会话管理层"]
        AE[AppError<br/>聚合 Provider/Session/配置错误]
    end

    subgraph Gateway["Socket.IO/HTTP 网关层"]
        SE[SocketError<br/>{code, message} JSON 推送]
    end

    subgraph Client["客户端"]
        ERR["error 事件<br/>{code, message}"]
    end

    PEC -->|as_str()| PE
    PE -->|From| AE
    AE -->|From&lt;&AppError&gt;| SE
    PE -->|From&lt;&ProviderError&gt;| SE
    SE -->|emit("error")| ERR
```

**三层架构的核心设计原则**：`ProviderErrorCode` 作为**稳定的机器可读标识**贯穿全链路，`message` 作为**人类可读描述**仅在日志和调式时暴露，`SocketError` 作为**客户端可消费的标准结构**统一通过 Socket.IO `error` 事件推送。这种设计避免了不同 Provider 实现间错误码的碎片化，使客户端能够基于标准化 code 进行重试、降级或提示策略。

Sources: [error.rs](src/error.rs#L1-L82), [providers/mod.rs](src/providers/mod.rs#L1-L347)

---

## ProviderErrorCode：稳定语义分类体系

`ProviderErrorCode` 定义了 10 种跨 Provider 的错误语义，每种语义都对应一个全大写的字符串常量，这些常量是 Provider 层与客户端之间的**稳定契约**。

| 枚举变体 | 字符串常量 | 典型触发场景 | 对应 HTTP 状态码 |
|----------|-----------|-------------|----------------|
| `Busy` | `PROVIDER_BUSY` | 并发信号量不足（vLLM 模式） | `429 Too Many Requests` |
| `Connect` | `PROVIDER_CONNECT_ERROR` | WebSocket/HTTP 连接建立失败 | `500` |
| `Send` | `PROVIDER_SEND_ERROR` | WebSocket 发送消息失败 | `500` |
| `Receive` | `PROVIDER_RECEIVE_ERROR` | 接收响应数据失败/格式错误 | `500` |
| `Timeout` | `PROVIDER_TIMEOUT` | 连接或请求超时 | `504 Gateway Timeout` |
| `Cancelled` | `PROVIDER_CANCELLED` | 用户主动取消（预留） | `499` |
| `Config` | `PROVIDER_CONFIG_ERROR` | 配置参数错误/缺失 | `400 Bad Request` |
| `InvalidState` | `PROVIDER_INVALID_STATE` | 在不合适的状态下执行操作 | `409 Conflict` |
| `External` | `PROVIDER_EXTERNAL_ERROR` | ASR/TTS 引擎返回业务错误 | `502 Bad Gateway` |
| `Internal` | `PROVIDER_INTERNAL_ERROR` | Provider 内部未分类错误 | `500` |

`ProviderErrorCode::as_str()` 方法将这些枚举值映射为大写的字符串常量，这些字符串直接出现在 Socket.IO `error` 事件的 `code` 字段中，成为客户端处理错误的唯一依据。

Sources: [providers/mod.rs](src/providers/mod.rs#L31-L56)

---

## ProviderError：Provider 层的结构化错误

`ProviderError` 是 Provider 实现中**实际抛出和传递的错误类型**，它封装了一个 `ProviderErrorCode` 和一个描述字符串。设计上提供了 10 个便捷的构造工厂方法，使 Provider 实现代码在语义表达上更加清晰。

```rust
// 构造方式：语义工厂方法
ProviderError::busy("vLLM concurrency limit reached")
ProviderError::connect("vLLM TTS connect failed: ...")
ProviderError::send("ASR request build failed: ...")
ProviderError::receive("Invalid ASR response JSON: ...")
ProviderError::timeout("vLLM TTS connect timed out")
ProviderError::config("ASR request build failed: ...")
ProviderError::invalid_state("Cannot flush pending without an active connection")
ProviderError::external("ASR failed: 401 Unauthorized")
```

**关键设计特征**：

**一是`code` 字段私有化且不可变**。`ProviderError` 的 `code` 和 `message` 字段均为私有，外部只能通过 `code()`、`code_str()` 和 `message()` 方法读取，这保证了错误实例一旦创建就不可变，避免了在传播过程中被意外修改。

**二是`std::error::Error` 和 `std::fmt::Display` 双 trait 实现**。`Display` 实现输出 `"CODE: message"` 格式，方便日志记录；`Error` trait 使 `ProviderError` 可以无缝嵌入 Rust 的错误处理生态。

**三是`ProviderResult<T>` 类型别名**。全项目统一使用 `Result<T, ProviderError>` 的别名，使 trait 方法签名简洁一致。在 `AsrProvider` 和 `TtsProvider` 的所有异步方法中，`ProviderResult<()>` 和 `ProviderResult<AsrResult>` 是标准的返回类型。

Sources: [providers/mod.rs](src/providers/mod.rs#L58-L120)

---

## AppError：会话管理层的聚合错误

`AppError` 定义了 7 种会话管理层面的错误变体，它是 `SessionManager` 方法的统一错误返回类型。当 Provider 层的 `ProviderError` 需要向上层传递时，通过 `From<ProviderError>` 实现自动转换为 `AppError::ProviderError`。

```mermaid
flowchart LR
    subgraph AppError_Enum["AppError 枚举"]
        SNF[SessionNotFound]
        SLR[SessionLimitReached]
        PE[ProviderError]
        AERR[AsrError]
        TE[TtsError]
        CE[ConfigError]
        IE[Internal]
    end

    subgraph Conversion["From 转换"]
        FP[ProviderError] -->|From| PE
    end
```

`AppError` 的 `Display` 实现将每种变体格式化为人类可读的字符串，而 `From<&AppError> for SocketError` 实现则将其映射为客户端可消费的 `code` 字符串：

| AppError 变体 | SocketError.code | SocketError.message |
|---------------|------------------|---------------------|
| `SessionNotFound` | `SESSION_NOT_FOUND` | `"Session not found: {id}"` |
| `SessionLimitReached` | `SESSION_LIMIT_REACHED` | `"Max concurrent sessions ({limit}) reached"` |
| `ProviderError` | `PROVIDER_ERROR` | `"Provider error: {msg}"` |
| `AsrError` | `ASR_ERROR` | `"ASR error: {msg}"` |
| `TtsError` | `TTS_ERROR` | `"TTS error: {msg}"` |
| `ConfigError` | `CONFIG_ERROR` | `"Config error: {msg}"` |
| `Internal` | `INTERNAL_ERROR` | `"Internal error: {msg}"` |

**关键使用场景**：`SessionManager::create_session()` 返回 `Result<..., AppError>`，当并发会话数达到上限时直接返回 `AppError::SessionLimitReached`，当 Provider 初始化失败时通过 `From` 自动转换 `ProviderError` 为 `AppError::ProviderError`。

Sources: [error.rs](src/error.rs#L1-L68)

---

## SocketError：客户端可消费的标准化错误

`SocketError` 是**三层错误架构的最终输出**，它仅包含两个公有字段：`code`（字符串错误码）和 `message`（描述信息），并实现了 `serde::Serialize` 以便直接通过 Socket.IO 的 `emit` 发送。

```rust
#[derive(serde::Serialize)]
pub struct SocketError {
    pub code: String,
    pub message: String,
}
```

**双转换路径**是 `SocketError` 设计的核心特征：

**路径一：AppError → SocketError**。`SessionManager` 层面的错误（如会话不存在、并发超限）通过 `From<&AppError>` 转换为 `SocketError`。这种路径下 `code` 是硬编码的大写常量（如 `SESSION_NOT_FOUND`）。

**路径二：ProviderError → SocketError**。`Provider` 层面的底层错误通过 `From<&ProviderError>` 转换为 `SocketError`。这种路径下 `code` 直接复用 `ProviderErrorCode::as_str()` 的输出（如 `PROVIDER_CONNECT_ERROR`），`message` 复用 `ProviderError::message()`，**完全保留了 Provider 层的原始语义**。

```mermaid
sequenceDiagram
    participant Client as Socket.IO Client
    participant Socket as Socket Gateway<br/>(socket/audio.rs)
    participant Session as SessionManager
    participant Provider as Provider<br/>(vLLM/Aliyun)

    Provider->>Provider: ProviderError::connect("...")
    Provider->>Session: Result::Err(ProviderError)
    Session->>Session: AppError::from(ProviderError)
    Note over Session: 可选：转换为 AppError
    Session->>Socket: Result::Err(AppError) 或 Err(ProviderError)
    Socket->>Socket: SocketError::from(&err)
    Socket->>Client: emit("error", {code, message})
```

Sources: [error.rs](src/error.rs#L48-L81), [socket/audio.rs](src/socket/audio.rs#L520-L540)

---

## 三层映射在 Socket.IO 网关中的实际运用

`socket/audio.rs` 是错误映射的核心枢纽，它定义了两个错误发送辅助函数：

```rust
fn emit_error(socket: &SocketRef, code: &str, message: &str) {
    socket.emit("error", &SocketError::new(code, message)).ok();
}

fn emit_provider_error(socket: &SocketRef, err: &ProviderError) {
    socket.emit("error", &SocketError::from(err)).ok();
}
```

**`emit_error` 用于会话层错误**：当 session 不存在、payload 格式错误等场景下，直接使用硬编码的 `code` 和 `message` 构造 `SocketError`。例如在 `asr-start` 事件中，当 session 不存在时调用 `emit_error(&socket, "SESSION_NOT_FOUND", "Session not found")`。

**`emit_provider_error` 用于 Provider 层错误**：当 ASR 启动、TTS 合成等操作中 Provider 返回 `Err(ProviderError)` 时，直接通过 `From<&ProviderError>` 转换并发送。例如在 `asr-start` 事件中，当 `asr.start_session()` 失败时调用 `emit_provider_error(&socket, &e)`。

```mermaid
flowchart TD
    subgraph SocketEvents["Socket.IO 事件处理"]
        SS[session.start] -->|create_session Err| EE1[emit_error<br/>SESSION_START_ERROR]
        AS[asr-start] -->|start_session Err| EPE1[emit_provider_error<br/>PROVIDER_CONNECT_ERROR]
        SY[synthesize] -->|synthesize Err| EPE2[emit_provider_error<br/>PROVIDER_SEND_ERROR]
        ST[stop-synthesis] -->|stop Err| EPE3[emit_provider_error<br/>PROVIDER_*]
        TTC[tts-text-chunk] -->|feed_text_chunk Err| EPE4[emit_provider_error<br/>PROVIDER_*]
        AE[asr-end] -->|end_session/recog Err| EPE5[emit_provider_error<br/>PROVIDER_*]
    end
```

**典型的 ProviderError → SocketError 映射示例**（以 vLLM TTS 连接超时为例）：

1. `vllm_tts.rs` 中 `ensure_connected()` 连接超时 → 创建 `ProviderError::timeout("vLLM TTS connect timed out")`
2. `VoiceSession::synthesize()` 返回 `ProviderResult` 的 `Err(...)`
3. `socket/audio.rs` `synthesize` 事件 handler 捕获到 `Err(e)`
4. 调用 `emit_provider_error(&socket, &e)` → `SocketError { code: "PROVIDER_TIMEOUT", message: "PROVIDER_TIMEOUT: vLLM TTS connect timed out" }`
5. 客户端收到 `error` 事件，可根据 `code == "PROVIDER_TIMEOUT"` 实施指数退避重连

Sources: [socket/audio.rs](src/socket/audio.rs#L520-L540), [providers/vllm_tts.rs](src/providers/vllm_tts.rs#L1-L768)

---

## ProviderError 在 vLLM 与阿里云实现中的使用模式

### vLLM ASR（HTTP multipart 批量识别）

vLLM ASR 在 `recognize()` 方法中遵循**"配置错误 → 连接错误 → 发送错误 → 接收错误 → 外部错误"**的递进式错误构造：

```rust
// 配置阶段错误
let mut request = url.into_client_request()
    .map_err(|e| ProviderError::config(format!("ASR request build failed: {e}")))?;

// 连接阶段错误
let resp = self.client.post(&url).send().await
    .map_err(|e| ProviderError::connect(format!("ASR request failed: {e}")))?;

// 外部服务错误
if !resp.status().is_success() {
    return Err(ProviderError::external(format!("ASR failed: {s} {b}")));
}

// 接收/解析错误
let text_str = resp.text().await
    .map_err(|e| ProviderError::receive(e.to_string()))?;
```

Sources: [providers/vllm_asr.rs](src/providers/vllm_asr.rs#L1-L186)

### vLLM TTS（WebSocket 持久连接）

vLLM TTS 的错误处理更加复杂，因为它需要管理**持久 WebSocket 连接的生命周期**。`ensure_connected()` 方法是其错误处理的核心：

```rust
async fn ensure_connected(...) -> ProviderResult<()> {
    // 等待连接建立（带超时）
    loop {
        if guard.is_connected && guard.ws.is_some() { return Ok(()); }
        // 超时 → ProviderError::timeout(...)
    }
    
    // 实际 WebSocket 连接
    let (ws, _) = match tokio::time::timeout(CONNECT_TIMEOUT, connect_async(&url)).await {
        Ok(Ok(ws)) => ws,
        Ok(Err(e)) => Err(ProviderError::connect(...)),
        Err(_) => Err(ProviderError::timeout(...)),
    };
    
    // 发送 session.config
    ws_write.send(...).await
        .map_err(|e| ProviderError::send(...))?;
}
```

vLLM TTS 还通过 `emit_error()` 内部方法将错误分发给所有注册的错误回调：

```rust
async fn emit_error(inner: &Arc<Mutex<Inner>>, err: ProviderError) {
    let mut guard = inner.lock().await;
    guard.active_permit = None;  // 释放并发信号量
    for cb in &guard.error_handlers {
        cb(err.clone());
    }
}
```

Sources: [providers/vllm_tts.rs](src/providers/vllm_tts.rs#L1-L768)

### 阿里云 ASR/TTS（WebSocket 流式）

阿里云 Provider 在连接建立失败时同样使用 `ProviderError::connect()`，在 WebSocket 消息发送失败时使用 `ProviderError::send()`，在响应解析失败时使用 `ProviderError::receive()`。其错误模式与 vLLM 一致，体现了**`ProviderErrorCode` 作为跨 Provider 统一语义契约**的设计价值。

Sources: [providers/aliyun_asr.rs](src/providers/aliyun_asr.rs#L1-L506), [providers/aliyun_tts.rs](src/providers/aliyun_tts.rs#L1-L865)

---

## ProviderError 在 HTTP API 中的映射

`/voice/asr` 端点是 HTTP 层使用 `ProviderError` 的典型示例：

```rust
match state.factory.recognize_once(&audio, "http-api").await {
    Ok(result) => Ok(Json(...)),
    Err(e) => {
        let status = if e.code() == ProviderErrorCode::Busy {
            StatusCode::TOO_MANY_REQUESTS  // 429
        } else {
            StatusCode::INTERNAL_SERVER_ERROR  // 500
        };
        Err((
            status,
            Json(serde_json::json!({
                "error": e.message(),
                "code": e.code_str(),
            })),
        ))
    }
}
```

这里展示了 `ProviderError` 如何指导 HTTP 状态码的选择：**只有 `Busy` 被显式映射为 `429`（并发限制），其余所有 Provider 错误统一返回 `500`**。这种保守策略确保了客户端不会因为未知的 Provider 错误码而困惑。

Sources: [http_routes.rs](src/http_routes.rs#L45-L70)

---

## VoiceSession 中的错误传播与处理

`VoiceSession` 是错误传播的中间节点，它的大部分方法签名返回 `ProviderResult<()>`（即 `Result<(), ProviderError>`），在错误发生时直接向上层传递：

```rust
// 流式文本 → 句子分割 → TTS
pub async fn feed_text_chunk(&mut self, text: &str) -> ProviderResult<()> {
    self.tts_buffer.push_str(text);
    let sentences = self.take_ready_sentences();
    self.synthesize_many(sentences).await  // 错误直接向上传递
}

pub async fn synthesize(&mut self, text: &str, sentence_id: u32) -> ProviderResult<()> {
    self.synthesize_sentence(text, sentence_id).await?;
    self.tts_provider.finish_input().await?;  // ? 自动传播 ProviderError
    Ok(())
}
```

`VoiceSession` 还提供了错误恢复机制。`speak_full_text()` 在失败时会调用 `cleanup_failed_full_text_synthesis()` 清理 TTS 状态，避免错误状态污染后续操作：

```rust
pub async fn speak_full_text(&self, text: &str) -> ProviderResult<()> {
    self.stop_synthesis().await?;
    if let Err(err) = self.feed_text_chunk(text).await {
        self.cleanup_failed_full_text_synthesis(&err).await;
        return Err(err);
    }
    // ...
}
```

Sources: [session/voice_session.rs](src/session/voice_session.rs#L400-L599)

---

## 错误码扩展指南

当新增 Provider 实现或添加新的错误场景时，应遵循以下原则：

**一是优先复用现有 `ProviderErrorCode`**。现有的 10 种语义已经覆盖了连接、发送、接收、超时、配置、状态、外部、内部等主要场景，新 Provider 应通过 `message` 字段提供具体细节而非新增枚举变体。

**二是保持 `code_str()` 的稳定性**。`ProviderErrorCode::as_str()` 的返回值是客户端错误处理的基础，任何变更都会破坏客户端的兼容性。

**三是遵循构造工厂方法的语义**。`ProviderError::connect(...)` 仅用于连接建立失败，`ProviderError::send(...)` 仅用于消息发送失败，不要跨语义使用。

**四是在 HTTP 和 Socket.IO 层使用正确的转换路径**。Provider 层错误应通过 `emit_provider_error()` 发送以保留原始语义，会话层错误应通过 `emit_error()` 使用硬编码 code。

---

## 相关阅读

- [AsrProvider 与 TtsProvider trait 设计：接口契约与生命周期方法](14-asrprovider-yu-ttsprovider-trait-she-ji-jie-kou-qi-yue-yu-sheng-ming-zhou-qi-fang-fa) — 了解 Provider 接口方法签名中 `ProviderResult<T>` 的约定
- [ProviderFactory：模式切换（vllm/aliyun）与并发信号量控制](15-providerfactory-mo-shi-qie-huan-vllm-aliyun-yu-bing-fa-xin-hao-liang-kong-zhi) — 了解并发限制如何触发 `ProviderError::busy`
- [/audio namespace 事件处理器注册与完整事件分发逻辑](22-audio-namespace-shi-jian-chu-li-qi-zhu-ce-yu-wan-zheng-shi-jian-fen-fa-luo-ji) — 了解 Socket.IO 事件处理中 `emit_error` 和 `emit_provider_error` 的完整使用场景
- [vLLM ASR：HTTP multipart 批量识别与流式音频缓冲](17-vllm-asr-http-multipart-pi-liang-shi-bie-yu-liu-shi-yin-pin-huan-chong) — 了解 vLLM ASR 中 ProviderError 的构造实践
- [vLLM TTS：WebSocket 持久连接、延迟批量提交与 sentence_id 映射](18-vllm-tts-websocket-chi-jiu-lian-jie-yan-chi-pi-liang-ti-jiao-yu-sentence_id-ying-she) — 了解 vLLM TTS 中连接生命周期管理与错误分发
- [阿里云 ASR：WebSocket 流式识别与后台读取 task 架构](20-a-li-yun-asr-websocket-liu-shi-shi-bie-yu-hou-tai-du-qu-task-jia-gou) — 了解阿里云 ASR 中 ProviderError 的构造实践
- [阿里云 TTS：commit 模式连接、批量定时器与 config_generation 重连](21-a-li-yun-tts-commit-mo-shi-lian-jie-pi-liang-ding-shi-qi-yu-config_generation-zhong-lian) — 了解阿里云 TTS 中连接管理与错误处理