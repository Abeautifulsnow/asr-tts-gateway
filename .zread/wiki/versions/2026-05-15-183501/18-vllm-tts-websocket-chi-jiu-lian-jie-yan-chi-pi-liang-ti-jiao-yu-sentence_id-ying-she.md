vLLM TTS Provider 是本项目的核心语音合成组件，通过持久化 WebSocket 连接与 vLLM Omni 服务交互。与阿里云 TTS 的短连接+定时批量提交模式不同，vLLM TTS 采用**单连接流式传输**架构：建立 WebSocket 后持续发送 `input.text` 消息，直到整轮对话结束时才发送 `input.done` 触发完整合成。这种设计减少了连接建立开销，但需要精密的**延迟批量提交**策略来平衡实时性与合成质量，同时通过**sentence_id 映射机制**确保多句并流时回调的准确性。本文档将深入剖析其内部状态机、批量提交窗口控制以及 sentence_id 映射的完整实现细节。

## 架构概览：持久 WebSocket 连接模型

### 核心设计决策

vLLM TTS 采用**持久化 WebSocket 连接**模型，这与传统 HTTP 请求-响应式 TTS 服务形成鲜明对比。连接建立后，客户端（即本服务）持续向 vLLM 服务端发送 `input.text` 消息，每条消息携带待合成的文本片段。服务端以流式方式返回 `audio.start`、`audio.chunk`（二进制 PCM）、`audio.done` 等事件，直到收到 `input.done` 后完成整轮合成并返回 `session.done`。这种模型的核心优势在于：**连接复用消除了每句话的握手延迟**，特别适用于长对话场景。

```mermaid
flowchart LR
    subgraph Client["VllmTtsProvider (本服务)"]
        A["start_sentence(sentence_id, text)"]
        B["finish_input() → send input.done"]
        C["receive audio chunks"]
        D["receive audio.done / session.done"]
    end

    subgraph Server["vLLM Omni TTS"]
        E["receive input.text"]
        F["stream PCM audio"]
        G["send session.done"]
    end

    A -->|"WebSocket Text"| E
    B -->|"WebSocket Text"| E
    E -->|"WebSocket Binary"| F
    F -->|"WebSocket Binary"| C
    E -->|"WebSocket Text"| D
    G -->|"WebSocket Text"| D
```

持久连接模型对**连接生命周期管理**提出了更高要求。`VllmTtsProvider` 内部维护 `is_connected` 和 `is_connecting` 两个状态标志，配合 `operation_lock` 互斥锁确保连接建立、配置变更、批量发送等操作的原子性。当 `configure()` 检测到声音、任务类型等关键参数变更时，会主动断开现有连接，下一次 `start_sentence` 将触发重连。这种**惰性重连策略**避免了频繁连接开销，同时保证了配置变更的即时生效。连接的超时控制通过 `CONNECT_TIMEOUT`（10 秒）和轮询间隔 `CONNECT_WAIT_INTERVAL`（10ms）实现，多个并发调用者会阻塞在 `ensure_connected` 上等待同一连接就绪。

Sources: [vllm_tts.rs](src/providers/vllm_tts.rs#L149-L172)

## 延迟批量提交：首句 50ms / 后续 150ms 窗口

### 设计动机与窗口选择

vLLM TTS 支持**流式输入**，即可以持续接收文本并实时合成。但过快的文本提交会导致两个问题：**合成语气断裂**（每句话独立处理，缺乏上下文连贯性）和**网络请求碎片化**（大量小数据包增加协议开销）。因此，Provider 实现了**延迟批量提交机制**：将短时间内的多句文本累积到 pending 队列中，通过定时器统一发送。

窗口参数的选择体现了工程权衡。`BATCH_DELAY_FIRST_MS` 设为 **50ms**，用于捕获 LLM 首 token 生成后的连续输出，避免首句延迟过大影响用户体验。`BATCH_DELAY_FOLLOW_MS` 设为 **150ms**，用于后续句子的累积，在保证实时性的前提下提升批量效率。这两个常量位于模块顶部，便于根据实际部署环境调整。

```mermaid
sequenceDiagram
    participant Client as VoiceSession
    participant P as VllmTtsProvider
    participant Timer as Batch Timer
    participant WS as WebSocket

    Client->>P: start_sentence(id=1, "第一句")
    P->>Timer: spawn timer (50ms)
    Note over P,Timer: pending_sentences = [{id:1, text:"第一句"}]
    
    Client->>P: start_sentence(id=2, "第二句")
    P->>Timer: abort old timer
    P->>Timer: spawn new timer (150ms)
    Note over P,Timer: pending = [{id:1,...}, {id:2,...}]

    Timer-->>P: timeout
    P->>WS: send input.text (id=1)
    P->>WS: send input.text (id=2)
    Note over P,WS: sentence_id_map = [1, 2]<br>sentence_done_map = [false, true]
```

### 批量提交实现细节

`start_sentence` 方法是批量提交的入口。它将文本通过 `split_tts_fragments` 切分为片段后，将每个片段包装为 `PendingSentence` 结构体存入队列。`PendingSentence` 记录了原始 `sentence_id`、`text` 以及是否为该句最后一个片段的标记 `is_last_fragment`。随后启动一个异步定时器，在窗口到期后调用 `flush_pending` 将所有待发送文本通过 WebSocket 发送。

`flush_pending` 是批量提交的核心。它首先检查连接状态（必须已连接且未发送过 `input.done`），然后将 `pending_sentences` 队列中的所有句子通过 `drain` 取出。对每个 `PendingSentence`，执行三个操作：**将 `sentence_id` 推入 `sentence_id_map`**、**将 `is_last_fragment` 推入 `sentence_done_map`**、**发送 `input.text` JSON 消息**。发送完成后重置 `is_first_batch` 标志，后续窗口切换为 150ms。

值得注意的是，`start_sentence` 在启动新定时器前会**取消旧定时器**。这意味着连续调用时，只有最后一次调用后的窗口到期才会触发发送。这种**滑动窗口**机制确保了文本的连续性，同时也意味着如果 LLM 持续输出，批量可能累积较多文本，但这在 150ms 的窗口下通常可控。

Sources: [vllm_tts.rs](src/providers/vllm_tts.rs#L476-L548)

## sentence_id 映射：vLLM sentence_index 与调用方 sentence_id 的双向桥接

### 映射必要性

vLLM Omni TTS 服务端返回的事件中，使用 `sentence_index`（从 0 开始的整数索引）标识当前音频对应的文本片段。然而，调用方（`VoiceSession`）为每句话分配了独立的 `sentence_id`（通常是自增的 `u32`）。当多句话的文本被批量发送到 vLLM 后，服务端按发送顺序依次递增 `sentence_index`，因此需要一种**索引映射机制**将 vLLM 的 `sentence_index` 转换为调用方的 `sentence_id`。

### 双数组映射结构

`Inner` 结构体中维护了两个关键映射数组：

| 字段 | 类型 | 用途 |
|---|---|---|
| `sentence_id_map` | `Vec<u32>` | 索引 → sentence_id 映射，`sentence_id_map[idx]` 对应 `sentence_index = idx` 的调用方 sentence_id |
| `sentence_done_map` | `Vec<bool>` | 索引 → 是否末片段标记，`sentence_done_map[idx]` 决定是否触发 `sentence_done` 回调 |

这两个数组在 `flush_pending` 时同步增长。每当一个 `PendingSentence` 被发送，其 `sentence_id` 和 `is_last_fragment` 分别被追加到两个数组中。在 `spawn_message_loop` 中处理 `audio.start` 和 `audio.done` 事件时，通过 `sentence_index` 作为数组索引查询对应的 `sentence_id` 和完成标记。

```rust
// flush_pending 中的映射构建（简化）
for s in &batch {
    guard.sentence_id_map.push(s.sentence_id);
    guard.sentence_done_map.push(s.is_last_fragment);
    // 发送 input.text ...
}
```

### 回调触发逻辑

当收到 `audio.done` 事件时，Provider 检查 `sentence_done_map[idx]`。如果该标记为 `true`（表示这是该 sentence_id 对应的最后一个文本片段），则触发 `sentence_done_handlers` 回调，通知上层该句合成完成。这种设计**精确控制回调粒度**：即使一个 sentence_id 对应多个文本片段（当文本超过 1800 字符限制被切分时），也只有最后一个片段的 `audio.done` 才会触发回调。

当收到 `session.done` 事件时，表示整轮输入已全部合成完毕，此时触发 `session_done_handlers` 回调，并清理 `sentence_id_map`、`sentence_done_map` 等映射状态，为下一轮做准备。

Sources: [vllm_tts.rs](src/providers/vllm_tts.rs#L254-L291), [vllm_tts.rs](src/providers/vllm_tts.rs#L367-L392)

## 连接状态机与并发控制

### request_id 隔离机制

vLLM TTS Provider 需要处理**中途打断**场景：当用户发起新对话时，上一轮的音频合成应立即停止。由于 WebSocket 连接是持久的，不能简单断开连接（因为新对话仍需使用同一连接），因此引入了 **`current_request_id` 计数器**。

每次调用 `stop()`、`finish_input()` 或检测到配置变更时，`current_request_id` 递增。`spawn_message_loop` 在后台循环中处理每条消息时，首先检查 `guard.current_request_id != conn_id`，如果不匹配则忽略该消息。这种**版本号隔离机制**确保了旧请求的音频数据不会错误地流入新对话的回调链。

```mermaid
stateDiagram-v2
    [*] --> Idle: new()
    Idle --> Connecting: ensure_connected()
    Connecting --> Ready: WebSocket handshake + session.config
    Ready --> Streaming: flush_pending() / input.text sent
    Streaming --> Ready: audio.done / session.done
    Ready --> Stopped: finish_input() → input.done
    Stopped --> Idle: stop() / new request
    Any --> Connecting: configure() with change
    
    note right of Connecting
        current_request_id++
        sentence_id_map.clear()
    end note
```

### Semaphore 并发限流

`VllmTtsProvider` 通过 `limit: Arc<Semaphore>` 实现并发控制。`start_sentence` 首次调用时尝试获取 `OwnedSemaphorePermit`，如果达到并发上限则返回 `ProviderError::Busy`。`active_permit` 字段持有该许可，确保同一 Provider 实例在同一时间只参与一个会话的合成流程。当 `session.done` 收到、`stop()` 调用或连接异常时，`active_permit` 被释放（设为 `None`），Semaphore 计数恢复。

Sources: [vllm_tts.rs](src/providers/vllm_tts.rs#L476-L488)

## 消息循环与事件处理

### 后台读取任务

`spawn_message_loop` 在连接建立后启动一个名为 `vllm_tts_reader` 的后台任务（通过 `spawn_logged` 包装，确保 panic 被捕获）。该循环持续从 WebSocket 读取消息，根据消息类型分发处理：

| 消息类型 | 来源 | 处理逻辑 |
|---|---|---|
| `Message::Text` | vLLM 服务端 | 解析 JSON 事件，按 `type` 字段分发到 `handle_text_message` |
| `Message::Binary` | vLLM 服务端 | 原始 PCM 音频数据，查询 `sentence_id_map` 获取 `sentence_id`，触发 `audio_chunk_handlers` |
| `Message::Close` | vLLM 服务端 | 标记连接断开，清理状态 |
| `Err` | WebSocket 层 | 记录错误，触发 `error_handlers` |

### 文本事件协议

vLLM Omni TTS 通过文本消息返回以下事件类型，Provider 在 `handle_text_message` 中逐一处理：

| 事件类型 | 触发时机 | Provider 处理 |
|---|---|---|
| `audio.start` | 某句开始合成 | 更新 `current_sentence_index` 为 `sentence_index` |
| `audio.done` | 某句合成完成 | 查询 `sentence_id_map` 和 `sentence_done_map`，决定是否触发 `sentence_done` |
| `session.done` | 整轮完成 | 清理映射数组，触发 `session_done`，`current_request_id++` |
| `error` | 服务端错误 | 触发 `error_handlers`，`active_permit = None` |

Sources: [vllm_tts.rs](src/providers/vllm_tts.rs#L293-L426)

## 停止与销毁：优雅的连接终止

### stop() 方法语义

`stop()` 方法处理两种场景：

1. **已连接且未发送 `input.done`**：发送 `input.done` 给服务端，让服务端正常结束当前合成。这是**优雅停止**路径，适用于话轮正常结束前的打断。
2. **其他情况**：直接关闭 WebSocket 连接（`ws = None`，`is_connected = false`），这是**强制中断**路径。

无论哪种路径，`stop()` 都会：**取消待发送的批量定时器**、**清空 pending 队列和映射数组**、**递增 `current_request_id`**、**释放 `active_permit`**。这些操作确保了 Provider 在停止后处于干净状态，可以被下一轮 `start_sentence` 复用。

### destroy() 方法

`destroy()` 用于 Provider 生命周期结束时的彻底清理。它取消所有定时器、断开连接、清空所有内部状态。与 `stop()` 的区别在于：`destroy()` 不发送 `input.done`，因为它假设上层已经不再需要该 Provider。

Sources: [vllm_tts.rs](src/providers/vllm_tts.rs#L642-L741)

## 健康检查：HTTP 端点反向探测

由于 vLLM TTS 使用 WebSocket 协议，而健康检查通常基于 HTTP，`health_check()` 方法需要将 WebSocket URL 转换为 HTTP URL，然后向 `/health` 端点发送 GET 请求。转换逻辑由 `ws_scheme_to_http` 辅助函数处理，将 `wss://` 转为 `https://`、`ws://` 转为 `http://`。健康检查超时设为 3 秒，返回布尔状态和健康检查耗时（毫秒）。

Sources: [vllm_tts.rs](src/providers/vllm_tts.rs#L692-L711)

## 相关文档与阅读路径

理解 vLLM TTS 的实现后，可以按以下顺序继续深入：

- **[TTS 文本分片策略：split_tts_fragments 与标点边界切分](19-tts-wen-ben-fen-pian-ce-lue-split_tts_fragments-yu-biao-dian-bian-jie-qie-fen)** — 了解 `start_sentence` 中 `split_tts_fragments` 的切分逻辑，理解 1800 字符限制和 8 种标点触发切分的具体实现。
- **[ProviderFactory：模式切换（vllm/aliyun）与并发信号量控制](15-providerfactory-mo-shi-qie-huan-vllm-aliyun-yu-bing-fa-xin-hao-liang-kong-zhi)** — 了解 `vllm_max_concurrent` 配置如何影响 Semaphore 创建，以及 Provider 实例的工厂模式管理。
- **[阿里云 TTS：commit 模式连接、批量定时器与 config_generation 重连](21-a-li-yun-tts-commit-mo-shi-lian-jie-pi-liang-ding-shi-qi-yu-config_generation-zhong-lian)** — 对比阿里云 TTS 的短连接批量提交模型，理解两种 TTS Provider 在架构选择上的差异。
- **[VoiceSession：单连接状态机与 ASR/TTS 生命周期编排](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai)** — 了解 `VoiceSession` 如何调用 `start_sentence`、`finish_input`、`stop` 等方法，以及 TTS Provider 在整个会话生命周期中的角色。