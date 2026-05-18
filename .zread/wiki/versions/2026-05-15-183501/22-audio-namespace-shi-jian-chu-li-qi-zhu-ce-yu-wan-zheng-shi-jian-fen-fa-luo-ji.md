`/audio` namespace 是整个语音服务与客户端交互的核心通道。每个客户端 Socket.IO 连接建立后，服务端会立即执行一次性的 `handle_connection` 函数，将**所有事件处理器注册到该 socket 实例**上。本页文档深入剖析这些事件处理器是如何被注册、它们如何处理输入数据、如何与底层的 `SessionManager` 和 `VoiceSession` 交互，以及最终如何通过 Socket.IO 将结果回传给客户端的完整回路。

> **阅读前提**：建议先理解 [Socket.IO 事件全景：客户端与服务端双向事件映射](5-socket-io-shi-jian-quan-jing-ke-hu-duan-yu-fu-wu-duan-shuang-xiang-shi-jian-ying-she) 中定义的事件契约，以及 [SessionManager：并发控制、分片锁与空闲回收机制](7-sessionmanager-bing-fa-kong-zhi-fen-pian-suo-yu-kong-xian-hui-shou-ji-zhi) 的会话生命周期管理。

---

## Namespace 注册入口：从 `main.rs` 到 `handle_connection`

整个事件分发体系的入口在 [main.rs](src/main.rs#L282-L290) 中。当 Axum 服务器启动时，`SocketIo` 层被创建，随后 `/audio` namespace 通过 `io.ns("/audio", ...)` 注册。这里的 `move |socket: SocketRef|` 闭包捕获了 `session_mgr` 的 Arc 克隆，每当有新的客户端连接 `/audio` namespace 时，该闭包被触发，调用 `socket::audio::handle_connection(socket, sm).await`。

这一设计的精妙之处在于**每个连接只注册一次事件处理器**，但所有处理器共享同一个 `SessionManager` 实例（通过 `Arc` 实现）。这意味着所有事件处理都经过同一个会话管理中枢，而会话状态则通过 `Arc<Mutex<VoiceSession>>` 在各自的生命周期内被安全地隔离。

Sources: [src/main.rs](src/main.rs#L282-L290)

---

## `handle_connection` 函数：事件处理器注册全景

`handle_connection` 函数本身是一个**线性的注册代码块**，没有复杂的分支判断，每个事件通过 `socket.on(event_name, move |socket, Data(data)| { ... })` 的模式注册。函数体内按逻辑功能划分为以下 12 个事件处理器。理解它们的关键不是记住每个事件的名字，而是理解其**三大共同特征**：

| 特征 | 说明 |
|---|---|
| **闭包捕获** | 每个 `move` 闭包捕获 `session_mgr` 的 Arc 克隆，确保多连接并发安全 |
| **async block** | 所有业务逻辑包裹在 `async move` 中，socketioxide 内部会自动调度到 tokio runtime |
| **错误统一封装** | 所有错误最终通过 `emit_error` 或 `emit_provider_error` 发送统一的 `SocketError` 结构 |

Sources: [src/socket/audio.rs](src/socket/audio.rs#L7-L300)

---

## 会话生命周期事件：`session.start` 与 `session.end`

### `session.start` —— 会话创建与能力宣告

这是最复杂的事件处理器之一。它的核心职责是调用 `SessionManager::create_session`，并在成功后将服务端的**能力集（Capabilities）**宣告给客户端。能力集包含三个布尔值：`barge_in`、`turn_taking`、`latency_tracking`，分别对应打断检测、话轮管理和延迟追踪功能。

`sessionId` 字段的解析策略体现了**容错设计**：如果客户端未提供或提供了空字符串，则自动回退到 socket 连接 ID（`conn_socket_id`）。创建成功后，服务端发送 `session.started` 事件，携带 `sessionId`、`fullDuplexAvailable`（固定为 `true`）、`fullDuplexEnabled`（初始为 `false`）和能力集。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L14-L51)

### `session.end` —— 会话显式销毁

该处理器通过 `sessionId` 查找会话，调用 `destroy_session` 进行清理，随后发送 `session.ended` 确认。如果会话不存在，则发送 `SESSION_NOT_FOUND` 错误。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L53-L68)

---

## ASR 流式识别事件：`asr-start`、`asr-audio`、`asr-end`

### `asr-start` —— 启动流式 ASR 会话

此事件标志着一次流式语音识别的开始。处理器首先获取会话，然后调用 `session.start_asr()` 初始化 ASR 状态（将 `is_asr_active` 设为 `true`，清空音频缓冲，重置 `stable_interim_count` 等）。接着调用 `asr.start_session(sid_str)` 通知底层 provider 建立流式连接。成功后发送 `asr-ready` 事件，携带 `sessionId` 和 `mode: "batch"`。

这里需要注意**`asr-ready` 中的 `"batch"` 是兼容标记**，实际底层 provider 可能是流式的（阿里云 WebSocket）或批量的（vLLM HTTP multipart）。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L70-L101)

### `asr-audio` —— 音频数据流转发

这是唯一一个处理**二进制数据**的事件。前端通过 Socket.IO binary event 发送音频，socketioxide 将 JSON payload 和 binary attachment 组合为 `AsrAudioPayload`。

`AsrAudioPayload` 枚举支持三种输入格式，通过 `into_parts()` 统一解析为 `(sessionId, audio_bytes)`：

| 变体 | 说明 |
|---|---|
| `BinaryTuple` | Socket.IO binary event 的标准格式：`(JSON, binary attachment)` |
| `ObjectBytes` | JSON 对象中包含 `sessionId` 和 `audio` 字段（`bytes::Bytes`） |
| `ObjectValue` | JSON 对象中 `audio` 为通用 `Value`，支持 base64 或数组解码 |

解析后的音频数据有两个去向：一是追加到 `VoiceSession` 的内部缓冲（`append_audio`），二是如果 ASR session 已启动，则通过 `asr.send_audio(audio)` 转发给底层 provider。这一设计使得**音频数据在发送到 provider 之前已经被缓冲**，为 `asr-end` 时的批量回退提供了数据基础。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L103-L130)

### `asr-end` —— 结束识别并获取最终文本

`asr-end` 的核心逻辑被提取为独立的 `finish_asr_for_session` 函数。它的执行路径如下：

1. 获取会话和当前状态
2. **分支判断**：
   - 如果 `asr_session_started` 为真（流式模式）：调用 `asr.end_session()` 获取最终文本
   - 如果 `asr_session_started` 为假但音频缓冲非空（批量模式）：调用 `asr.recognize(&audio, sid_str)` 进行一次性识别
   - 如果音频为空：返回空结果
3. 成功后发送 `transcription` 事件（`isFinal: true`），并将结果保存到会话
4. 无论成功失败，最后发送 `asr-closed` 事件通知客户端 ASR 会话已关闭

这一分支设计是**"流式优先、批量兜底"**策略的体现，确保无论前端以何种模式交互，都能获得一致的结果语义。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L132-L186)

---

## TTS 合成事件：`synthesize`、`stop-synthesis`、`tts-text-chunk`、`tts-text-end`、`tts-speak-text`

### `synthesize` —— 单句合成

客户端发送 `SynthesizePayload`，包含 `sessionId`、`text`、`sentenceId`。处理器获取会话后调用 `session.synthesize(text, sentence_id)`。

关键设计点：**TTS provider 的回调在 `SessionManager::create_session` 中已经注册**。当 `synthesize` 被调用时，provider 内部会在音频数据就绪时自动触发 `on_audio_chunk` 回调，该回调通过 `socket.emit("audio_chunk", ...)` 将音频数据发送给客户端。同理，`on_sentence_done` 回调会自动发送 `audio_done`。因此，`synthesize` 事件处理器本身**不直接 emit 任何音频数据**，它只是启动了一个异步的 TTS 合成流程。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L188-L220)

### `stop-synthesis` —— 停止当前合成

调用 `session.stop_synthesis()` 停止 provider 的当前合成任务，清空内部缓冲，然后发送 `audio_stopped` 事件，`remainingSentences` 固定为 `0`。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L222-L247)

### `tts-text-chunk` —— 流式文本片段

这是为**流式 LLM 输出**设计的接口。客户端持续发送文本片段，服务端将它们追加到 `VoiceSession` 的 `tts_buffer` 中。`feed_text_chunk` 内部会调用 `collect_ready_sentences` 按标点边界切分句子，一旦凑齐一个完整句子，就自动触发 TTS 合成。

这一设计实现了**"边接收 LLM 流式输出，边合成语音"**的流式 TTS 体验。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L249-L274)

### `tts-text-end` —— 文本流结束

当 LLM 输出结束时，客户端发送此事件。服务端调用 `session.flush_text()` 冲刷剩余文本，触发最后一个（或几个）句子的合成，并发送 `llm_stream` 的 `isComplete: true` 回调。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L276-L294)

### `tts-speak-text` —— 朗读完整文本

这是一个**一站式接口**，先 `stop_synthesis()` 停止当前合成，然后通过 `feed_text_chunk` + `flush_text` 完成新文本的合成。在调用前会先发送 `audio_stopped` 事件，通知客户端之前的音频已被中断。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L296-L331)

---

## 全双工与会话管理事件

### `full-duplex.enable` —— 启用全双工模式

调用 `session.enable_full_duplex()` 将 `is_full_duplex` 设为 `true`，然后发送 `full-duplex.enabled` 确认。启用后，ASR 和 TTS 可以并行运行，Barge-in 打断检测和 TurnTaking 话轮管理开始生效。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L333-L358)

### `session.metrics` —— 查询会话指标

返回当前会话的延迟指标（`get_latency()`）、话轮指标（`get_turn_metrics()`）和当前话轮状态（`get_turn_state()`）。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L360-L386)

---

## 连接断开事件：`disconnect`

当客户端断开连接时，`on_disconnect` 处理器被触发。它调用 `sm.destroy_socket_session(&conn_sid)` 清理与该 socket 关联的所有会话资源。这里的 `conn_sid` 是**连接级别的 socket ID**，而非会话 ID，体现了 socket-session 的一对多映射关系。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L388-L403)

---

## `AsrAudioPayload`：多格式音频输入的解析适配

`AsrAudioPayload` 枚举是处理前端不同音频发送方式的**适配层**。其 `into_parts()` 方法的实现逻辑如下：

```rust
impl AsrAudioPayload {
    fn into_parts(self) -> Option<(String, bytes::Bytes)> {
        match self {
            Self::BinaryTuple(data, audio) => data["sessionId"]
                .as_str()
                .map(|sid| (sid.to_string(), audio)),
            Self::ObjectBytes { session_id, audio } => Some((session_id, audio)),
            Self::ObjectValue { session_id, audio } => {
                decode_audio_value(&audio).map(|audio| (session_id, audio))
            }
        }
    }
}
```

`decode_audio_value` 函数提供了**三层降级**的解码策略：

1. 如果值是字符串：尝试 base64 解码
2. 如果值是数组：将每个元素转为 `u8`
3. 如果值是对象：递归查找 `data` 或 `buffer` 字段

这一设计允许前端使用最方便的格式发送音频数据，服务端自动适配。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L405-L454)

---

## 错误处理与统一响应

所有事件处理器共享两个错误 emit 函数：

| 函数 | 使用场景 | 发送事件 |
|---|---|---|
| `emit_error` | 客户端参数错误、会话不存在等 | `error`（`SocketError`） |
| `emit_provider_error` | ASR/TTS provider 返回的错误 | `error`（`SocketError`） |

`SocketError` 结构定义在 [src/error.rs](src/error.rs)，包含 `code` 和 `message` 两个字段，客户端可以根据 `code` 做分类处理。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L456-L466)

---

## 事件分发回路总览

下面的 Mermaid 序列图展示了 `/audio` namespace 中**一次完整的 ASR + TTS 交互**中，事件处理器如何串联起客户端、Socket.IO、SessionManager、VoiceSession 和 Provider 的完整回路：

```mermaid
sequenceDiagram
    participant C as 客户端
    participant S as /audio Namespace<br>(handle_connection)
    participant SM as SessionManager
    participant VS as VoiceSession
    participant P as ASR/TTS Provider

    C->>S: connect → /audio
    S->>SM: session.start
    SM->>VS: create_session
    SM->>P: 注册 TTS/ASR 回调
    S-->>C: session.started

    C->>S: asr-start
    S->>VS: start_asr
    VS->>P: asr.start_session
    S-->>C: asr-ready

    loop 音频流式传输
        C->>S: asr-audio (binary)
        S->>VS: append_audio
        VS->>P: send_audio
    end

    C->>S: asr-end
    S->>VS: end_asr / take_asr_audio
    VS->>P: end_session / recognize
    P-->>S: 回调: on_interim / on_error
    S-->>C: transcription (isFinal=true)
    S-->>C: asr-closed

    C->>S: tts-text-chunk / tts-speak-text
    S->>VS: feed_text_chunk / speak_full_text
    VS->>P: start_sentence
    P-->>S: 回调: on_audio_chunk
    S-->>C: audio_chunk (binary)
    P-->>S: 回调: on_sentence_done
    S-->>C: audio_done

    C->>S: disconnect / session.end
    S->>SM: destroy_socket_session / destroy_session
    SM->>VS: destroy
    VS->>P: cancel_session / destroy
```

---

## 关键设计原则总结

1. **一次注册，多次复用**：`handle_connection` 在每个连接建立时只执行一次，所有处理器通过 `Arc<SessionManager>` 共享会话管理中枢
2. **异步闭包捕获**：`socket.on` 的闭包内部使用 `async move`，业务逻辑完全异步化，不阻塞 Socket.IO 事件循环
3. **回调驱动回传**：TTS 音频数据不是由事件处理器直接发送，而是由 provider 回调触发 `socket.emit`，实现了**生产者-消费者模式的解耦**
4. **多格式输入适配**：`AsrAudioPayload` 的枚举设计兼容了多种前端音频发送方式
5. **统一错误契约**：所有错误最终都映射到 `SocketError`，客户端可以通过 `code` 字段做统一处理

---

## 推荐阅读顺序

| 下一步阅读 | 说明 |
|---|---|
| [Socket.IO 事件全景：客户端与服务端双向事件映射](5-socket-io-shi-jian-quan-jing-ke-hu-duan-yu-fu-wu-duan-shuang-xiang-shi-jian-ying-she) | 理解客户端视角的事件协议 |
| [SessionManager：并发控制、分片锁与空闲回收机制](7-sessionmanager-bing-fa-kong-zhi-fen-pian-suo-yu-kong-xian-hui-shou-ji-zhi) | 深入理解会话创建和销毁的并发控制 |
| [VoiceSession：单连接状态机与 ASR/TTS 生命周期编排](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai) | 理解 VoiceSession 内部的状态流转 |
| [HTTP REST API：健康检查、批量 ASR、诊断与 TTS 信息端点](23-http-rest-api-jian-kang-jian-cha-pi-liang-asr-zhen-duan-yu-tts-xin-xi-duan-dian) | 了解与 Socket.IO 并行的 HTTP 接口 |