阿里云 TTS Provider 实现了基于 **DashScope Realtime WebSocket** 协议的流式语音合成能力。与 vLLM TTS 的即时提交模式不同，阿里云 TTS 采用 **commit 模式**：文本先通过 `input_text_buffer.append` 追加到服务端缓冲区，再通过 `input_text_buffer.commit` 触发一次完整合成，服务端返回 `response.audio.delta` 音频流片段。这种模式要求客户端精细管理连接生命周期、批量缓冲策略和配置变更时的重连逻辑，以确保 sentenceId 的精确映射和音频流的连续播放。

本文档将深入解析其三大核心机制：**commit 模式 WebSocket 连接建立**、**批量定时器与队列调度**、以及 **config_generation 重连防护**。

---

## 1. 核心架构与数据结构

`AliyunTtsProvider` 的核心状态由 `Inner` 结构体维护，通过 `Arc<Mutex<Inner>>` 实现跨异步任务的线程安全访问。`Inner` 中包含了连接状态、待发送队列、活跃句子标识、定时器句柄和回调处理器等全部运行时信息。

```mermaid
classDiagram
    class AliyunTtsProvider {
        +api_key: String
        +model: String
        +base_url: String
        +inner: Arc~Mutex~Inner~~
        +new(config) AliyunTtsProvider
    }
    
    class Inner {
        +ws: Option~WsSink~
        +is_ready: bool
        +is_sending: bool
        +sentence_queue: Vec~PendingSentence~
        +current_batch: Vec~u32~
        +batch_timer: Option~JoinHandle~~
        +current_request_id: u32
        +config_generation: u64
        +active_sentence_id: Option~u32~
        +finish_requested: bool
        +finish_sent: bool
    }
    
    class PendingSentence {
        +sentence_id: u32
        +text: String
        +is_last_fragment: bool
    }
    
    class ConnectSnapshot {
        +request_id: u32
        +config_generation: u64
        +voice: String
        +instructions: String
        +sample_rate: u32
    }
    
    AliyunTtsProvider --> Inner
    Inner --> PendingSentence
    Inner --> ConnectSnapshot
```

`PendingSentence` 是队列中的基本单元，每个单元携带 sentence_id 和文本内容，`is_last_fragment` 标记该句是否为输入的最后一个片段，用于在 `response.audio.done` 或 `response.done` 到来时触发 sentence_done 回调。`ConnectSnapshot` 则用于在异步连接建立过程中捕获配置的快照，防止连接完成后配置已变更导致的竞态问题。

Sources: [aliyun_tts.rs](src/providers/aliyun_tts.rs#L29-L41), [aliyun_tts.rs](src/providers/aliyun_tts.rs#L43-L67)

---

## 2. commit 模式连接建立与 session.update 握手

### 2.1 连接建立流程

`AliyunTtsProvider` 提供了两条连接路径：**`ensure_connected`**（惰性连接，在 `preconnect` 或批量定时器触发时调用）和 **`connect_current_request`**（在 `finish_input` 阶段按需连接，带超时保护）。两者都向 `wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model={model}` 发起 WebSocket 连接，并在连接成功后立即发送 `session.update` 配置帧。

```mermaid
sequenceDiagram
    participant Client as AliyunTtsProvider
    participant WS as DashScope WebSocket
    participant Loop as Message Loop
    
    Client->>+WS: WebSocket Handshake (+Authorization Bearer)
    WS-->>Client: Connection Established
    Client->>WS: session.update {mode: "commit", voice, response_format, ...}
    WS-->>Client: Session Configured
    Client->>Loop: spawn_message_loop(ws_read, conn_id)
```

`session.update` 是 commit 模式的核心配置。`mode` 必须设为 `"commit"`，表示后续文本需要通过 `input_text_buffer.commit` 显式触发合成。`response_format` 固定为 `"pcm"`，`sample_rate` 默认为 24000Hz，`instructions` 仅在非空时传入。连接建立后，`spawn_message_loop` 会启动一个后台读取任务，持续监听服务端推送的事件。

Sources: [aliyun_tts.rs](src/providers/aliyun_tts.rs#L124-L174), [aliyun_tts.rs](src/providers/aliyun_tts.rs#L176-L254)

### 2.2 消息循环与事件分发

后台消息循环通过 `spawn_logged`（panic 捕获包装）运行，处理以下核心事件：

| 事件类型 | 处理逻辑 |
|---|---|
| `response.audio.delta` | Base64 解码 delta 字段，通过 `audio_chunk_handlers` 回调分发 PCM 音频数据，附带 `active_sentence_id` |
| `response.audio.done` | 当前句子最后一个片段合成完成，触发 `sentence_done_handlers` |
| `response.done` | 服务端完成当前批次处理；若队列仍非空则立即 `flush_batch`，若已标记 `finish_requested` 则发送 `session.finish` |
| `session.finished` | 服务端确认会话结束，重置连接状态并触发 `session_done_handlers` |
| `error` / `Close` / `Err` | 记录错误，重置连接状态，触发 error/session_done 回调，`current_request_id` 递增以隔离旧连接的影响 |

消息循环通过 `conn_id`（即连接建立时的 `current_request_id`）进行**请求隔离**：所有事件处理前都会检查 `guard.current_request_id != conn_id`，不匹配则忽略或退出循环，防止旧连接的消息污染新请求的状态。

Sources: [aliyun_tts.rs](src/providers/aliyun_tts.rs#L411-L573)

---

## 3. 批量定时器与队列调度策略

### 3.1 延迟批量机制的设计动机

阿里云 commit 模式下，服务端不提供可靠的 per-sentence 边界信息。如果一次性提交多个句子，无法准确判断音频流中各 sentence 的分界，导致 `sentence_done` 回调无法精确触发。因此，本实现采用**单句单 commit 策略**：`sentence_queue` 中每个 `PendingSentence` 独立成批，每次 `flush_batch` 只从队首取出一个句子进行 `append + commit`。

为了平衡延迟与吞吐量，引入了**延迟批量定时器**：

| 批次类型 | 延迟时间 | 触发条件 |
|---|---|---|
| 首句 | 50ms | `is_first_batch == true` |
| 后续句 | 150ms | `is_first_batch == false` |

`BATCH_DELAY_FIRST_MS = 50` 用于快速响应首个输入，`BATCH_DELAY_FOLLOW_MS = 150` 用于汇聚后续可能连续到达的文本片段，减少不必要的连接开销。

Sources: [aliyun_tts.rs](src/providers/aliyun_tts.rs#L76-L78)

### 3.2 批量定时器生命周期

`start_sentence` 是批量调度的入口。当 `VoiceSession` 通过 LLM 流接收到新句子时，调用 `start_sentence` 将文本分片后推入 `sentence_queue`，并启动（或重置）`batch_timer`。

```mermaid
sequenceDiagram
    participant VS as VoiceSession
    participant AP as AliyunTtsProvider
    participant Timer as Batch Timer Task
    
    VS->>AP: start_sentence(sentence_id, text)
    AP->>AP: split_tts_fragments(text)
    AP->>AP: sentence_queue.push(PendingSentence)
    AP->>Timer: schedule_batch_flush(delay_ms)
    
    Note over Timer: delay: 50ms/150ms
    
    Timer->>AP: ensure_connected(...)
    Timer->>AP: flush_batch(...)
    AP->>WS: input_text_buffer.append
    AP->>WS: input_text_buffer.commit
    WS-->>AP: response.audio.delta / response.done
```

`schedule_batch_flush` 的核心逻辑如下：定时器到期后，先调用 `ensure_connected` 确保连接就绪（若连接失败则通过 error handlers 上报），再调用 `flush_batch` 将队首句子发送。发送完成后清空 `active_timer_request_id`，标记该批次处理完毕。若队列中仍有句子，`response.done` 的处理逻辑会立即触发下一次 `flush_batch`，形成**链式自动 flush**，无需等待新的定时器。

Sources: [aliyun_tts.rs](src/providers/aliyun_tts.rs#L618-L673), [aliyun_tts.rs](src/providers/aliyun_tts.rs#L353-L409)

### 3.3 请求 ID 管理与竞态防护

`current_request_id` 是阿里云 TTS Provider 的**逻辑会话标识符**，用于隔离不同轮次的 TTS 请求。`start_sentence` 中仅在 TTS 完全空闲时（无连接、无发送、无排队、无定器）才递增 `current_request_id`。这一设计的核心目的是：**同一批次的多条 sentence fragment 共享同一个 request_id**，确保批量定时器在执行过程中不会因 request_id 不匹配而提前退出。

```rust
if guard.active_timer_request_id.is_none()
    && guard.ws.is_none()
    && !guard.is_ready
    && !guard.is_sending
    && guard.sentence_queue.is_empty()
{
    guard.current_request_id += 1;
}
```

定时器任务中的每一步都会重新获取锁并检查 `guard.current_request_id != request_id`，一旦不匹配立即返回，防止旧定时器任务干扰新会话。

Sources: [aliyun_tts.rs](src/providers/aliyun_tts.rs#L634-L646)

---

## 4. config_generation 重连与配置一致性

### 4.1 配置变更检测

`configure` 方法负责更新 TTS 会话参数（voice、instructions、sample_rate）。当任何参数发生变化时，`config_generation` 会递增，并触发连接重置：

```rust
if changed {
    guard.config_generation = guard.config_generation.wrapping_add(1);
    if guard.ws.is_some() {
        tracing::debug!("TTS config changed, closing TTS connection");
        guard.current_request_id += 1;
        Self::reset_connection_state(&mut guard, false);
    }
}
```

这里的关键在于**延迟断开**：配置变更时并不立即关闭已有连接，而是标记 `current_request_id` 递增并清空连接状态。旧的消息循环会因为 `conn_id` 不匹配而自行退出，新请求将在下一次 `ensure_connected` 或 `connect_current_request` 时建立新连接。

Sources: [aliyun_tts.rs](src/providers/aliyun_tts.rs#L592-L616)

### 4.2 连接快照与丢弃防护

`connect_current_request` 是带**超时保护**的连接路径（`CONNECT_TIMEOUT = 10s`），它在连接建立前捕获 `ConnectSnapshot`，连接完成后进行**三重校验**：

1. **`request_id` 匹配**：防止连接期间会话已切换
2. **`config_generation` + 所有配置字段匹配**：防止连接期间 voice/instructions/sample_rate 已变更
3. **连接未重复建立**：防止竞态导致的多连接问题

任何一项不匹配，`connect_current_request` 都会调用 `close_discarded_connection` 优雅关闭新建立的 WebSocket（发送 Close 帧），并返回 `Ok(false)` 或 `Ok(true)` 告知调用方结果。

```mermaid
sequenceDiagram
    participant AP as AliyunTtsProvider
    participant WS as DashScope
    
    AP->>AP: snapshot = {request_id, config_generation, voice, ...}
    AP->>WS: connect_async(request)
    WS-->>AP: WebSocket + ws_read/ws_write
    AP->>AP: lock inner
    alt snapshot expired
        AP->>WS: close_discarded_connection("...")
        WS-->>AP: Closed
    else snapshot valid
        AP->>AP: store ws_write, is_ready = true
        AP->>AP: spawn_message_loop(...)
    end
```

`close_discarded_connection` 设置了 1 秒超时，即使关闭失败也不阻塞主流程，仅以 `debug` 级别记录。

Sources: [aliyun_tts.rs](src/providers/aliyun_tts.rs#L176-L254), [aliyun_tts.rs](src/providers/aliyun_tts.rs#L256-L263)

---

## 5. finish_input 与会话结束

当 LLM 流输入完成后，`VoiceSession` 调用 `finish_input`。其处理逻辑分为三种情况：

| 场景 | 处理行为 |
|---|---|
| 无待发送数据且无连接 | 直接返回，重置 `finish_requested/finish_sent` |
| 有待发送数据但无连接 | 调用 `connect_current_request` 建立连接后 flush |
| 有待发送数据且有连接 | 直接 `flush_batch`，队列排空后自动发送 `session.finish` |

`session.finish` 是向 DashScope 发出的**主动结束信号**，服务端确认后返回 `session.finished`，此时 `reset_connection_state(true)` 清空全部状态并触发 `session_done_handlers`。

`send_session_finish_locked` 还会重置 `is_first_batch = true`，为下一轮会话的首句保留 50ms 的快速延迟。

Sources: [aliyun_tts.rs](src/providers/aliyun_tts.rs#L680-L736), [aliyun_tts.rs](src/providers/aliyun_tts.rs#L314-L331)

---

## 6. 状态机与生命周期方法

`AliyunTtsProvider` 的完整生命周期通过 `TtsProvider` trait 定义，涵盖初始化、配置、句子发送、输入结束、停止和销毁等阶段。以下是各方法在阿里云实现中的行为映射：

| Trait 方法 | 阿里云实现行为 |
|---|---|
| `init` | 记录 Provider 初始化日志 |
| `preconnect` | 调用 `do_connect` → `ensure_connected` 预建立 WebSocket |
| `configure` | 更新 voice/instructions/sample_rate，触发 `config_generation` 递增与连接重置 |
| `start_sentence` | 分片文本、推入队列、启动/重置批量定时器 |
| `end_sentence` | 批量模式下无操作（空实现） |
| `finish_input` | 取消定时器、按需连接、flush 队列、发送 `session.finish` |
| `on_audio_chunk` | 注册 PCM 音频数据回调 |
| `on_sentence_done` | 注册句子完成回调 |
| `on_session_done` | 注册会话结束回调 |
| `on_error` | 注册错误处理回调 |
| `stop` | 取消定时器、清空队列、重置状态、触发 `session_done` |
| `health_check` | 连接 WebSocket 后发送 Close 帧，返回连接耗时 |
| `state` | 返回 `Streaming` / `Ready` / `Idle` |
| `destroy` | 取消定时器、清空队列、重置连接、`current_request_id` 递增 |

`stop` 与 `destroy` 的核心区别在于：`stop` 会触发 `session_done_handlers` 确保 `VoiceSession` 回到 idle 状态，而 `destroy` 仅做资源清理。

Sources: [aliyun_tts.rs](src/providers/aliyun_tts.rs#L576-L864)

---

## 7. 与 vLLM TTS 的关键差异对比

| 维度 | 阿里云 TTS (commit 模式) | vLLM TTS (流式即时提交) |
|---|---|---|
| **协议** | WebSocket (DashScope Realtime) | WebSocket (vLLM 自定义协议) |
| **发送模式** | 延迟批量（50ms/150ms）+ 单句 commit | 即时逐句发送，无延迟缓冲 |
| **音频格式** | PCM (Base64 编码) | PCM (二进制帧) |
| **句子边界** | 客户端通过单句 commit 精确控制 | 服务端 sentence_id 主动映射 |
| **重连策略** | `config_generation` + `request_id` 双重快照校验 | 基于 `sentence_id` 的断点续传 |
| **会话结束** | 显式 `session.finish` → `session.finished` | 服务端自动检测输入结束 |
| **配置变更** | 递增 `config_generation`，延迟重置连接 | 实时生效，无需重连 |

Sources: [vllm_tts.rs](src/providers/vllm_tts.rs) (参考对比)

---

## 8. 阅读延伸

- **[ProviderFactory：模式切换（vllm/aliyun）与并发信号量控制](15-providerfactory-mo-shi-qie-huan-vllm-aliyun-yu-bing-fa-xin-hao-liang-kong-zhi)**：了解 `AliyunTtsProvider` 在工厂中的注册与实例化方式
- **[TTS 文本分片策略：split_tts_fragments 与标点边界切分](19-tts-wen-ben-fen-pian-ce-lue-split_tts_fragments-yu-biao-dian-bian-jie-qie-fen)**：深入理解 `start_sentence` 中如何将长文本切分为 1800 字符以内的提交片段
- **[VoiceSession：单连接状态机与 ASR/TTS 生命周期编排](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai)**：了解 `AliyunTtsProvider` 如何被 `VoiceSession` 驱动调用