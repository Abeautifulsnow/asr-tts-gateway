## 引言

Provider 抽象层是整个语音服务的核心枢纽，负责将底层 ASR（自动语音识别）和 TTS（文本转语音）的实现细节与上层会话管理解耦。通过定义统一的 trait 接口，系统能够在不修改上层逻辑的情况下，自由切换阿里云或 vLLM 两种后端模式。本页深入解析 `AsrProvider` 与 `TtsProvider` 两个 trait 的完整接口契约、生命周期阶段以及回调注册机制，帮助读者理解 Provider 层的架构设计哲学。

**阅读前提**：建议先熟悉 [ProviderFactory：模式切换（vllm/aliyun）与并发信号量控制](15-providerfactory-mo-shi-qie-huan-vllm-aliyun-yu-bing-fa-xin-hao-liang-kong-zhi)，因为 trait 的定义与工厂模式紧密配合。

---

## trait 定位与架构角色

Provider 层在整体架构中承担"协议适配器"的角色。上层 `VoiceSession` 仅通过 trait 接口调用，完全不关心底层是阿里云的 WebSocket 流式协议，还是 vLLM 的 HTTP/Websocket 混合协议。这种设计使得同一套会话状态机可以驱动两种截然不同的底层通信模式。

```mermaid
classDiagram
    class AsrProvider {
        <<trait>>
        +init()
        +preconnect()
        +configure()
        +recognize()
        +start_session()
        +send_audio()
        +end_session()
        +cancel_session()
        +on_interim()
        +on_error()
        +on_closed()
        +health_check()
        +state()
        +destroy()
    }
    
    class TtsProvider {
        <<trait>>
        +init()
        +preconnect()
        +configure()
        +start_sentence()
        +end_sentence()
        +finish_input()
        +on_audio_chunk()
        +on_sentence_done()
        +on_session_done()
        +on_error()
        +stop()
        +health_check()
        +state()
        +destroy()
    }
    
    class VoiceSession {
        +asr_provider: Arc<dyn AsrProvider>
        +tts_provider: Arc<dyn TtsProvider>
    }
    
    class ProviderFactory {
        +create_asr()
        +create_tts()
    }
    
    class AliyunAsrProvider
    class VllmAsrProvider
    class AliyunTtsProvider
    class VllmTtsProvider
    
    AsrProvider <|.. AliyunAsrProvider
    AsrProvider <|.. VllmAsrProvider
    TtsProvider <|.. AliyunTtsProvider
    TtsProvider <|.. VllmTtsProvider
    
    VoiceSession --> AsrProvider
    VoiceSession --> TtsProvider
    ProviderFactory ..> AsrProvider
    ProviderFactory ..> TtsProvider
```

Sources: [mod.rs](src/providers/mod.rs#L167-L245)

---

## Provider 状态枚举与错误体系

### ProviderState 生命周期状态

`ProviderState` 定义了 Provider 在运行期间可能经历的七种状态，主要用于会话编排和测试场景中的状态验证。两种 Provider trait 均通过 `state()` 方法暴露当前状态。

| 状态 | 含义 | 典型触发场景 |
|------|------|------------|
| `Idle` | 空闲，尚未初始化或已完全释放 | 初始状态、destroy 后 |
| `Connecting` | 正在建立底层连接 | vLLM TTS 的 WebSocket 握手期间 |
| `Ready` | 连接就绪，可接收请求 | 连接建立完成、配置更新后 |
| `Streaming` | 正在进行数据流传输 | ASR 音频流式识别期间 |
| `Stopping` | 正在执行优雅停止 | 发送 session.finish 后等待响应 |
| `Stopped` | 已停止，但资源未完全释放 | cancel_session 后 |
| `Failed` | 发生不可恢复错误 | 连接失败、协议错误 |

Sources: [mod.rs](src/providers/mod.rs#L14-L24)

### ProviderError 与 ProviderErrorCode

所有 Provider 操作统一返回 `ProviderResult<T>`（即 `Result<T, ProviderError>`）。`ProviderError` 包含一个稳定的错误码 `ProviderErrorCode` 和描述性消息。错误码被设计为可直接映射到 Socket.IO 和 HTTP 响应中的客户端安全代码。

```rust
pub enum ProviderErrorCode {
    Busy,         // 并发限制达到
    Connect,      // 连接失败
    Send,         // 发送失败
    Receive,      // 接收失败
    Timeout,      // 操作超时
    Cancelled,    // 操作被取消
    Config,       // 配置错误
    InvalidState, // 状态非法
    External,     // 外部服务错误
    Internal,     // 内部错误
}
```

每个错误码都提供工厂方法，如 `ProviderError::busy("reason")`、`ProviderError::connect("reason")` 等，便于各实现中快速构造错误。`ProviderError` 同时实现了 `Display` 和 `std::error::Error`，可无缝融入 Rust 的错误处理链。

Sources: [mod.rs](src/providers/mod.rs#L27-L136)

---

## AsrProvider trait 接口详解

`AsrProvider` 定义了自动语音识别 Provider 的完整契约，共包含 13 个方法。该 trait 要求实现 `Send + Sync`，意味着所有实现都必须线程安全。

### 生命周期阶段

**阶段一：初始化与配置**

| 方法 | 签名 | 作用 |
|------|------|------|
| `init` | `async fn init(&self) -> ProviderResult<()>` | 初始化 Provider，记录配置参数，通常不建立网络连接 |
| `preconnect` | `async fn preconnect(&self) -> ProviderResult<()>` | 预连接（默认空实现），阿里云 ASR 在此建立 WebSocket |
| `configure` | `async fn configure(&self, config: &AsrSessionConfig) -> ProviderResult<()>` | 配置语言、采样率等会话参数 |

`AsrSessionConfig` 仅包含两个字段：`language` 和 `sample_rate`，是 ASR 识别的最小必要参数集。`configure` 拥有默认空实现，vLLM ASR 直接使用默认值，阿里云 ASR 则用它来设置语言和采样率。

Sources: [mod.rs](src/providers/mod.rs#L166-L198), [aliyun_asr.rs](src/providers/aliyun_asr.rs#L304-L318)

**阶段二：流式会话管理**

| 方法 | 签名 | 作用 |
|------|------|------|
| `start_session` | `async fn start_session(&self, session_id: &str) -> ProviderResult<()>` | 启动一个流式 ASR 会话 |
| `send_audio` | `async fn send_audio(&self, audio: Bytes) -> ProviderResult<()>` | 向 ASR 引擎发送音频数据块 |
| `end_session` | `async fn end_session(&self) -> ProviderResult<AsrResult>` | 结束会话，等待并返回最终识别结果 |
| `cancel_session` | `async fn cancel_session(&self) -> ProviderResult<()>` | 取消当前会话，丢弃所有中间结果 |

流式 ASR 的典型调用顺序为：`start_session` → 多次 `send_audio` → `end_session`。若中途需要中断，调用 `cancel_session`。vLLM ASR 在 `start_session` 内部仅记录 `session_id` 并清空缓冲，实际识别在 `end_session` 时通过一次性的 HTTP multipart 请求完成；阿里云 ASR 则在 `start_session` 时建立 WebSocket，后续音频通过 `send_audio` 逐块推送，后台读取 task 持续接收中间和最终结果。

Sources: [mod.rs](src/providers/mod.rs#L178-L181), [vllm_asr.rs](src/providers/vllm_asr.rs#L112-L153), [aliyun_asr.rs](src/providers/aliyun_asr.rs#L320-L397)

**阶段三：一次性识别（Non-streaming）**

| 方法 | 签名 | 作用 |
|------|------|------|
| `recognize` | `async fn recognize(&self, audio: &[u8], session_id: &str) -> ProviderResult<AsrResult>` | 对完整音频进行一次性识别 |

`recognize` 是批量识别场景的核心方法，被 `ProviderFactory::recognize_once` 封装为"创建-配置-识别-销毁"的一站式流程。vLLM ASR 直接将音频以 multipart 形式 POST 到 `/v1/audio/transcriptions`；阿里云 ASR 则将其封装为 `start_session` → `send_audio` → `end_session` 的组合调用。

Sources: [mod.rs](src/providers/mod.rs#L177), [vllm_asr.rs](src/providers/vllm_asr.rs#L53-L110), [aliyun_asr.rs](src/providers/aliyun_asr.rs#L324-L328)

### 回调注册机制

`AsrProvider` 提供了三个回调注册方法，均采用 `Box<dyn Fn(...) + Send + Sync>` 的闭包类型：

| 方法 | 回调签名 | 触发时机 |
|------|---------|---------|
| `on_interim` | `Fn(String)` | 收到中间识别结果（transcript）时 |
| `on_error` | `Fn(ProviderError)` | 发生错误时 |
| `on_closed` | `Fn()` | 连接被关闭时 |

这三个方法都提供默认空实现，意味着实现者可以选择性覆盖。阿里云 ASR 的后台读取 task 在收到 `conversation.item.input_audio_transcription.text` 事件时触发 `on_interim` 回调，vLLM ASR 则不提供流式 interim 结果，因此使用默认空实现。

Sources: [mod.rs](src/providers/mod.rs#L182-L194)

### 运维与监控

| 方法 | 签名 | 作用 |
|------|------|------|
| `health_check` | `async fn health_check(&self) -> (bool, Option<u64>)` | 检查 Provider 健康状态，返回（是否健康，响应延迟 ms） |
| `state` | `async fn state(&self) -> ProviderState` | 返回当前 Provider 状态 |
| `destroy` | `async fn destroy(&self) -> ProviderResult<()>` | 销毁 Provider，释放所有资源 |

Sources: [mod.rs](src/providers/mod.rs#L195-L198)

---

## TtsProvider trait 接口详解

`TtsProvider` 定义了文本转语音 Provider 的完整契约，共包含 15 个方法。与 ASR 不同，TTS 的工作模式是"逐句提交、异步返回音频"，因此接口设计更侧重于句子粒度的控制和音频回调。

### 生命周期阶段

**阶段一：初始化与配置**

| 方法 | 签名 | 作用 |
|------|------|------|
| `init` | `async fn init(&self) -> ProviderResult<()>` | 初始化 Provider |
| `preconnect` | `async fn preconnect(&self) -> ProviderResult<()>` | 预连接（默认空实现） |
| `configure` | `async fn configure(&self, config: &TtsSessionConfig) -> ProviderResult<()>` | 配置语音参数 |

`TtsSessionConfig` 比 `AsrSessionConfig` 复杂得多，包含 `voice`、`instructions`、`task_type`、`language`、`ref_audio`、`ref_text`、`sample_rate` 七个字段，支持声音克隆和语音设计等高级功能。当配置变化时（如切换 voice），vLLM TTS 会断开当前连接并在下次 `start_sentence` 时重新建立。

Sources: [mod.rs](src/providers/mod.rs#L202-L209), [vllm_tts.rs](src/providers/vllm_tts.rs#L443-L474)

**阶段二：句子级合成**

| 方法 | 签名 | 作用 |
|------|------|------|
| `start_sentence` | `async fn start_sentence(&self, sentence_id: u32, text: &str) -> ProviderResult<()>` | 提交一个句子的文本，触发合成 |
| `end_sentence` | `async fn end_sentence(&self) -> ProviderResult<()>` | 句子提交结束（批量模式下通常为无操作） |
| `finish_input` | `async fn finish_input(&self) -> ProviderResult<()>` | 标记整轮输入结束，发送 input.done |

`start_sentence` 是 TTS 的核心入口。实现内部通常会将文本通过 `split_tts_fragments` 切分为更小的片段，加入待发送队列，并启动延迟批量定时器。vLLM TTS 使用 50ms（首句）/ 150ms（后续）的延迟窗口来合并相邻句子，保证语气一致性；阿里云 TTS 则采用 commit 模式，每句单独提交。

`finish_input` 在整轮对话结束时调用，发送 `input.done` 信号，告知后端不再有更多文本。vLLM TTS 在此发送 `{"type": "input.done"}` 消息。

Sources: [mod.rs](src/providers/mod.rs#L210-L214), [vllm_tts.rs](src/providers/vllm_tts.rs#L476-L607), [aliyun_tts.rs](src/providers/aliyun_tts.rs#L618-L673)

### 回调注册机制

TTS 的回调机制比 ASR 更丰富，反映了"流式音频返回"的业务特性：

| 方法 | 回调签名 | 触发时机 |
|------|---------|---------|
| `on_audio_chunk` | `Fn(Bytes, u32)` | 收到音频数据块时（sentence_id 标识所属句子） |
| `on_sentence_done` | `Fn(u32)` | 单个句子合成完成时 |
| `on_session_done` | `Fn()` | 整轮会话完成时 |
| `on_error` | `Fn(ProviderError)` | 发生错误时 |

四个回调都提供默认空实现。vLLM TTS 的后台消息循环在收到 `audio.start` 时推进 `current_sentence_index`，收到 `audio.done` 时触发 `on_sentence_done`，收到 `session.done` 时触发 `on_session_done`。阿里云 TTS 类似，但使用 `response.audio.delta`、`response.audio.done`、`response.done` 和 `session.finished` 四种事件。

Sources: [mod.rs](src/providers/mod.rs#L215-L235)

### 控制与终止

| 方法 | 签名 | 作用 |
|------|------|------|
| `stop` | `async fn stop(&self) -> ProviderResult<()>` | 立即停止当前合成，清空队列 |
| `reset_stale_state` | `async fn reset_stale_state(&self) -> ProviderResult<()>` | 重置可能残留的状态（默认空实现） |

`stop` 是 Barge-in 打断场景的关键方法。当检测到用户打断时，`VoiceSession::handle_barge_in` 会调用 `tts_provider.stop()` 来终止当前合成。vLLM TTS 的 `stop` 实现会取消批量定时器、清空待发送队列、发送 `input.done`，并递增 `current_request_id` 以过滤后续的旧响应。

Sources: [mod.rs](src/providers/mod.rs#L236-L240), [vllm_tts.rs](src/providers/vllm_tts.rs#L642-L685)

---

## VoiceSession 中的 Provider 使用模式

### ASR 流式调用链

在 `VoiceSession` 中，ASR 的完整生命周期由以下调用链驱动：

1. `asr_provider.configure(...)` — 会话开始时配置参数
2. `asr_provider.start_session(&session_id)` — 用户开始说话
3. `asr_provider.send_audio(Bytes::copy_from_slice(&audio))` — 音频数据到达时转发
4. `asr_provider.end_session()` — 用户说完，等待最终识别结果
5. `asr_provider.cancel_session()` — 打断或超时时取消

阿里云 ASR 在 `start_session` 内部建立 WebSocket，`send_audio` 将音频 base64 编码后发送 `input_audio_buffer.append` 消息，`end_session` 发送 `session.finish` 后等待后台读取 task 写入的最终结果。vLLM ASR 的流式模式则是将所有音频缓冲到本地，`end_session` 时一次性通过 HTTP multipart 提交。

Sources: [voice_session.rs](src/session/voice_session.rs#L274-L315), [aliyun_asr.rs](src/providers/aliyun_asr.rs#L89-L175), [vllm_asr.rs](src/providers/vllm_asr.rs#L112-L153)

### TTS 句子驱动调用链

TTS 的调用由 `VoiceSession` 的句子分割逻辑驱动：

1. `tts_provider.configure(...)` — 会话开始时配置语音参数
2. `tts_provider.start_sentence(sentence_id, &text)` — 一个完整句子准备好后提交
3. `tts_provider.end_sentence()` — 句子提交结束（批量模式下无操作）
4. `tts_provider.finish_input()` — 整轮文本输入结束

回调注册通常在 `VoiceSession` 初始化时完成，通过 `on_audio_chunk`、`on_sentence_done`、`on_session_done` 将音频数据和事件通知到 Socket.IO 事件处理器。

Sources: [voice_session.rs](src/session/voice_session.rs#L406-L535)

---

## AsrProvider vs TtsProvider 接口对比

| 维度 | AsrProvider | TtsProvider |
|------|-------------|-------------|
| **输入模式** | 流式音频（字节流） | 流式文本（句子级） |
| **输出模式** | 一次性返回 `AsrResult` | 流式回调 `Bytes` + 事件回调 |
| **核心粒度** | Session（一次完整识别） | Sentence（单句合成） |
| **会话管理** | `start_session` / `end_session` / `cancel_session` | `start_sentence` / `end_sentence` / `finish_input` |
| **流式控制** | `send_audio` 逐块推送 | 内部批量定时器延迟发送 |
| **回调类型** | `on_interim`、`on_error`、`on_closed` | `on_audio_chunk`、`on_sentence_done`、`on_session_done`、`on_error` |
| **预连接** | 默认空实现，阿里云覆盖 | 默认空实现，vLLM 覆盖 |
| **并发控制** | vLLM 通过 Semaphore 限流 | vLLM 通过 Semaphore + active_permit 限流 |

Sources: [mod.rs](src/providers/mod.rs#L166-L245)

---

## trait 设计的核心原则

**原则一：最小必要接口**

两个 trait 的方法数量经过精心控制，每个方法都对应一个不可再分的原子操作。`AsrProvider` 没有 `set_language` 或 `set_sample_rate` 等单独方法，而是通过 `configure` 一次性传入配置结构体，减少接口膨胀。

**原则二：默认实现降低迁移成本**

`preconnect`、`configure`、`on_interim`、`on_error`、`on_closed`、`finish_input`、`reset_stale_state` 等方法都提供默认空实现。当新增一种 Provider 实现时，只需覆盖核心方法即可快速跑通。

**原则三：回调注册替代返回值**

TTS 的音频数据通过回调（`on_audio_chunk`）而非方法返回值传递，这是因为音频数据的生产节奏由后端控制，调用方无法预先知道何时会有数据到达。回调模式将"生产者驱动"和"消费者消费"解耦，使 `VoiceSession` 能够以统一的方式处理不同后端的音频流。

**原则四：错误码化保证可观测性**

所有错误都通过 `ProviderError` 传递，错误码被定义为枚举而非字符串，确保错误分类的稳定性和可映射性。`ProviderErrorCode` 可直接映射到 Socket.IO 的 `SocketError`，避免不同层级的错误表示混乱。

Sources: [mod.rs](src/providers/mod.rs#L59-L136), [error.rs](src/error.rs#L74-L81)

---

## 后续阅读

理解 Provider trait 的定义后，建议继续深入以下主题：

- [ProviderFactory：模式切换（vllm/aliyun）与并发信号量控制](15-providerfactory-mo-shi-qie-huan-vllm-aliyun-yu-bing-fa-xin-hao-liang-kong-zhi) — 了解 trait 对象如何在运行时动态分派
- [统一错误体系：ProviderError、ProviderErrorCode 与 SocketError 映射](16-tong-cuo-wu-ti-xi-providererror-providererrorcode-yu-socketerror-ying-she) — 深入理解跨层错误传递机制
- [VoiceSession：单连接状态机与 ASR/TTS 生命周期编排](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai) — 查看 trait 在上层会话中的实际使用方式