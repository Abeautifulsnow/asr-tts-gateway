VoiceSession 是系统中**最核心的原子单元**——每个 Socket.IO 客户端连接对应一个 VoiceSession 实例，它封装了该连接从音频采集到语音合成回放的完整生命周期。VoiceSession 不是一个简单的数据容器，而是一个**状态驱动的编排器**：它通过 `SessionStatus` 四态状态机精确控制 ASR 与 TTS 的启停时序，同时以回调桥接机制将内部组件事件（话轮转换、打断检测）映射到外部 Socket.IO 事件发射回路。理解 VoiceSession 的状态流转与生命周期编排，是深入整个语音会话数据流的必要前提。

Sources: [voice_session.rs](src/session/voice_session.rs#L1-L95), [types.rs](src/session/types.rs#L1-L8)

## 状态机骨架：SessionStatus 四态模型

VoiceSession 的核心状态由 `SessionStatus` 类型驱动，这是一个基于 `&'static str` 的轻量状态常量体系，定义了四个确定性状态：

| 状态常量 | 值 | 语义 | 对应行为 |
|---|---|---|---|
| `IDLE` | `"idle"` | 空闲，无活跃 ASR 或 TTS | 等待新音频输入或文本合成请求 |
| `LISTENING` | `"listening"` | ASR 正在接收音频 | `is_asr_active = true`，音频缓冲区正在累积 |
| `PROCESSING` | `"processing"` | ASR 已结束，等待最终识别结果 | `is_asr_active = false`，`asr_end_at` 已记录 |
| `SPEAKING` | `"speaking"` | TTS 正在合成语音输出 | `start_sentence` 已调用，`barge_in` 已激活（全双工模式下） |

状态转换由 VoiceSession 的生命周期方法显式驱动，不存在隐式状态跃迁。这种设计确保了 ASR 与 TTS 的启停时序在任何并发场景下都有确定性的语义边界。

Sources: [types.rs](src/session/types.rs#L1-L8)

```mermaid
stateDiagram-v2
    direction LR
    [*] --> IDLE : new()
    IDLE --> LISTENING : start_asr()
    LISTENING --> PROCESSING : end_asr()
    PROCESSING --> IDLE : set_asr_result()
    IDLE --> SPEAKING : synthesize_sentence()
    SPEAKING --> IDLE : on_tts_session_done()
    SPEAKING --> LISTENING : handle_barge_in()
    LISTENING --> IDLE : destroy()
```

关键设计要点：`handle_barge_in` 将状态从 SPEAKING 直接切换至 LISTENING，而非回到 IDLE——这是因为打断发生后系统需要立即重新接收用户语音，而非等待新一轮显式 ASR 启动指令。同样，`on_tts_session_done` 将状态回归 IDLE，标志着一次完整话轮的终结。

Sources: [voice_session.rs](src/session/voice_session.rs#L274-L377), [voice_session.rs](src/session/voice_session.rs#L350-L358)

## VoiceSession 结构体：字段语义与职责分区

VoiceSession 的字段按职责可划分为四个功能域：

**身份与元数据域**——`session_id`、`user_id`、`voice`、`instructions`、`language`、`created_at`、`last_activity`。这些字段在 `new()` 构造时由 `StartSessionOptions` 一次性注入，`last_activity` 则通过 `touch()` 方法持续刷新，服务于空闲回收判定。

**Provider 持有域**——`asr_provider: Arc<dyn AsrProvider>` 和 `tts_provider: Arc<dyn TtsProvider>`。每个 VoiceSession 独占一对 Provider 实例，这是**per-session 架构**的核心特征：ASR 与 TTS 的连接状态、配置参数、回调注册全部绑定在单会话维度，不同会话之间不存在 Provider 共享，从而避免了跨会话状态污染。

**全双工组件域**——`turn_manager: TurnTakingManager`、`barge_in: BargeInDetector`、`latency: LatencyMetrics`、`is_full_duplex: bool`。这四个字段仅在 `enable_full_duplex()` 被调用后才参与活跃逻辑。`is_full_duplex` 是一个模式开关，它决定了 `start_asr()`、`append_audio()`、`synthesize_sentence()` 等方法是否触发话轮追踪和打断检测逻辑。

**ASR/TTS 状态追踪域**——ASR 方向包含 `is_asr_active`、`asr_audio_buffer`、`asr_session_started`、`last_interim_text`、`stable_interim_count`、`asr_end_at`；TTS 方向包含 `tts_buffer`、`tts_send_index`、`ai_speech_start_at`。这些字段构成了 ASR 与 TTS 各自的局部状态机，与全局 `SessionStatus` 协同工作。

Sources: [voice_session.rs](src/session/voice_session.rs#L46-L95)

| 功能域 | 关键字段 | 生命周期作用 |
|---|---|---|
| 身份与元数据 | `session_id`, `last_activity` | 标识唯一连接；驱动空闲回收 |
| Provider 持有 | `asr_provider`, `tts_provider` | per-session ASR/TTS 连接与回调注册 |
| 全双工组件 | `turn_manager`, `barge_in`, `is_full_duplex` | 话轮追踪、打断检测、模式开关 |
| ASR 状态追踪 | `is_asr_active`, `asr_audio_buffer`, `stable_interim_count` | 音频缓冲、流式会话标记、自动静默检测 |
| TTS 状态追踪 | `tts_buffer`, `tts_send_index`, `ai_speech_start_at` | 流式文本切分、句子编号、延迟计算基准 |

## 构造流程：从 StartSessionOptions 到完整实例

`VoiceSession::new()` 是一个异步构造器，它执行三个关键阶段：

**阶段一：Provider 配置注入**——调用 `asr_provider.configure()` 传入 `AsrSessionConfig`（language + sample_rate），以及 `tts_provider.configure()` 传入 `TtsSessionConfig`（voice、instructions、task_type、language、ref_audio、ref_text、sample_rate）。配置失败仅记录 warn 日志而不中断构造——这是容错设计，因为 Provider 的 `preconnect()` 将在稍后由 SessionManager 调用，可在那时重试连接建立。

**阶段二：实例初始化**——所有字段填充默认值：`status = IDLE`、`is_asr_active = false`、`asr_session_started = false`、`tts_send_index = 0`、回调 Vec 均为空。`turn_manager` 和 `barge_in` 以默认配置创建。

**阶段三：内部回调桥接**——调用 `setup_turn_taking_callbacks()` 和 `setup_barge_in_callbacks()`，在 `turn_manager` 和 `barge_in` 内部注册日志回调。此时注册的回调仅做 tracing 输出，**实际的事件 → Socket.IO emit 桥接**在稍后由 SessionManager 通过 `wire_full_duplex_callbacks()` 完成。

Sources: [voice_session.rs](src/session/voice_session.rs#L98-L169)

```mermaid
flowchart TD
    A["StartSessionOptions<br/>（前端 Socket.IO payload）"] --> B["VoiceSession::new()"]
    B --> C["asr_provider.configure()<br/>AsrSessionConfig"]
    B --> D["tts_provider.configure()<br/>TtsSessionConfig"]
    C --> E["字段初始化<br/>status=IDLE, callbacks=Vec::new"]
    D --> E
    E --> F["setup_turn_taking_callbacks()<br/>内部 tracing 回调"]
    E --> G["setup_barge_in_callbacks()<br/>内部 tracing 回调"]
    F --> H["VoiceSession 实例就绪"]
    G --> H
    H --> I["SessionManager 注册外部回调<br/>→ Socket.IO emit 回路"]
    I --> J["wire_full_duplex_callbacks()<br/>drain 内部回调 → 桥接"]
```

## ASR 生命周期：音频缓冲、流式会话与自动静默检测

VoiceSession 的 ASR 生命周期由三个公共方法驱动：`start_asr()` → `append_audio()` → `end_asr()`，辅以 `set_asr_result()` 关闭识别闭环。

**`start_asr()`** 将状态切换至 LISTENING，清除音频缓冲区和静默检测计数器，标记 `is_asr_active = true`、`asr_session_started = false`。在全双工模式下，它同时触发 `turn_manager.on_user_speech_start()`，开始追踪用户话轮。

**`append_audio()`** 是 ASR 的核心数据入口。它执行双重职责：在全双工模式下，音频数据先经过 `barge_in.process_audio()` 检测是否触发打断；随后，如果 `is_asr_active` 为 true，音频追加到 `asr_audio_buffer`。`take_asr_audio()` 提供缓冲区的一次性取出接口，用于外部将累积音频发送到 ASR provider 的流式会话。

**`end_asr()`** 将状态切换至 PROCESSING，标记 `is_asr_active = false`，记录 `asr_end_at = Instant::now()`——这是后续延迟计算的关键时间锚点。

**`set_asr_result()`** 在最终识别结果返回时调用，它计算 `asr_latency_ms = asr_end_at.elapsed()`，在全双工模式下触发 `turn_manager.on_user_speech_end()`，并将状态回归 IDLE。

Sources: [voice_session.rs](src/session/voice_session.rs#L274-L348)

**自动静默端点检测**是 VoiceSession ASR 方向的智能化机制。当 ASR provider 通过 `on_interim` 回调持续推送中间识别结果时，`handle_asr_interim()` 比对当前文本与 `last_interim_text`：如果文本未变化，`stable_interim_count` 递增；当计数达到 `SILENCE_STABLE_THRESHOLD = 3`，系统判定用户已停止说话，触发 `on_auto_asr_end` 回调，由 SessionManager 调用 `end_asr()` + `asr_provider.end_session()` 完成识别闭环。若文本发生变化，计数重置为 0 并更新 `last_interim_text`。这一机制避免了依赖客户端显式发送"停止录音"信号，使服务端具备自主判断话轮终结的能力。

Sources: [voice_session.rs](src/session/voice_session.rs#L380-L404), [voice_session.rs](src/session/voice_session.rs#L14)

| ASR 方法 | 状态转换 | 核心副作用 |
|---|---|---|
| `start_asr()` | → LISTENING | 清除缓冲/计数器；全双工 → turn_manager.on_user_speech_start |
| `append_audio()` | — | barge_in.process_audio（全双工）；音频累积 |
| `end_asr()` | → PROCESSING | 记录 asr_end_at 时间锚点 |
| `set_asr_result()` | → IDLE | 计算 asr_latency_ms；全双工 → turn_manager.on_user_speech_end |
| `handle_asr_interim()` | — | stable_interim_count 自增/重置；可能触发 auto_asr_end |

## TTS 生命周期：流式文本切分与句子合成编排

VoiceSession 的 TTS 方向采用**流式文本切分 → 逐句合成**的管线架构，由 `feed_text_chunk()` → `flush_text()` → `synthesize_sentence()` 三级方法驱动。

**`feed_text_chunk()`** 是 TTS 文本的流式入口：新文本追加到 `tts_buffer`，然后调用 `take_ready_sentences()` 尝试提取可合成句子。提取出的句子通过 `synthesize_many()` 逐句送入 TTS provider。在全双工模式下，它同时触发 `on_llm_stream` 回调（标记 `is_complete = false`），向客户端推送 LLM 流式输出进度。

**`take_ready_sentences()` → `collect_ready_sentences()`** 实现了自适应句子边界切分策略。切分逻辑使用两组阈值：首句采用更激进参数（`min_length = 15, force_length = 80`），后续句采用更保守参数（`min_length = 30, force_length = 200`）。策略流程：首先尝试按标点边界（。！？!?换行）切分，若切出片段长度 ≥ min_length 则认可；若缓冲区长度 ≥ force_length 则强制切分（即使牺牲标点完整性）；否则保留在缓冲区等待更多文本。这种**首句加速、后续稳态**的设计确保了首句 TTS 响应延迟最小化，同时后续句子保持足够的语义完整性。

**`flush_text()`** 在 LLM 流结束时调用：将 `tts_buffer` 中剩余文本作为最后一句强制送出，触发 `on_llm_stream(is_complete = true)` 回调，然后调用 `tts_provider.finish_input()` 通知 provider 输入流结束。

**`synthesize_sentence()`** 是单句合成的核心编排方法：先调用 `sanitize_text_for_tts()` 清洗 Markdown/emoji/异常标点，将状态切换至 SPEAKING，触发 `on_audio_start` 回调。在全双工模式下，它记录 `ai_speech_start_at` 时间锚点（用于计算 `total_response_latency_ms` 和 `tts_first_chunk_latency_ms`），激活 `barge_in` 检测器，并通知 `turn_manager.on_ai_speech_start()`。然后调用 `tts_provider.start_sentence(sentence_id, &clean)` + `tts_provider.end_sentence()` 完成单句提交。

Sources: [voice_session.rs](src/session/voice_session.rs#L406-L535)

```mermaid
flowchart LR
    subgraph "流式文本切分管线"
        A["LLM 流式文本"] --> B["feed_text_chunk()<br/>tts_buffer += text"]
        B --> C["take_ready_sentences()<br/>标点边界 / 强制长度"]
        C --> D["synthesize_many()<br/>逐句合成"]
        D --> E["synthesize_sentence()<br/>sanitize → start_sentence → end_sentence"]
        F["LLM 流结束"] --> G["flush_text()<br/>冲刷剩余 + finish_input"]
    end
```

| TTS 方法 | 状态转换 | 核心副作用 |
|---|---|---|
| `feed_text_chunk()` | — | tts_buffer 累积；句子切分；llm_stream 回调 |
| `flush_text()` | — | 冲刷剩余文本；finish_input；llm_stream(is_complete=true) |
| `synthesize_sentence()` | → SPEAKING | sanitize；on_audio_start；全双工 → barge_in.activate + turn_manager |
| `speak_full_text()` | IDLE → SPEAKING → IDLE | stop_synthesis + feed + flush；失败时 cleanup |
| `stop_synthesis()` | → IDLE | tts_provider.stop()；reset_tts_session_state |
| `on_tts_session_done()` | → IDLE | 全双工 → turn_manager.on_ai_speech_end + barge_in.deactivate |

**`speak_full_text()`** 是非流式场景的便捷入口：它先调用 `stop_synthesis()` 清除当前 TTS 状态，然后将整段文本通过 `feed_text_chunk()` + `flush_text()` 一次性送入合成管线。若合成失败，`cleanup_failed_full_text_synthesis()` 会再次调用 `tts_provider.stop()` 并重置所有 TTS 局部状态（`tts_buffer`、`tts_send_index`、`status = IDLE`），确保失败后不会留下脏状态。

Sources: [voice_session.rs](src/session/voice_session.rs#L537-L577)

## 回调桥接架构：从内部事件到 Socket.IO emit

VoiceSession 采用**两阶段回调注册**模式，这是其架构中最精巧的设计之一。

**阶段一：VoiceSession 内部注册**——在构造期间，SessionManager 通过 `on_transcription()`、`on_turn_state_change()`、`on_barge_in_detected()` 等方法向 VoiceSession 的回调 Vec 推入闭包。这些闭包捕获了 `socketioxide::SocketIo` 实例和 `socket_id`，其核心逻辑是查找 `/audio` namespace 下的目标 Socket 并 emit 对应事件。

**阶段二：`wire_full_duplex_callbacks()` 桥接**——当所有外部回调注册完毕后，SessionManager 调用此方法执行**drain-and-bridge**：将 `on_turn_state_change` Vec 中的所有闭包 drain 出来，打包为一个聚合闭包注册到 `turn_manager.on_state_change()`；同样将 `on_barge_in_detected` Vec drain 后注册到 `barge_in.on_barge_in()`。这意味着 TurnTakingManager 和 BargeInDetector 的内部事件触发时，会遍历所有已注册的外部回调，形成 **内部组件 → 外部回调集合 → Socket.IO emit** 的完整事件传播链。

Sources: [voice_session.rs](src/session/voice_session.rs#L192-L270), [mod.rs](src/session/mod.rs#L269-L513)

回调类型定义体现了事件语义的精确分化：

| 回调类型 | 签名 | 触发时机 | 传播目标 |
|---|---|---|---|
| `TranscriptionCb` | `Fn(&str, &str, Option<&str>, bool)` | ASR interim/final 结果 | Socket `"transcription"` |
| `TurnStateCb` | `Fn(&str, &TurnState)` | 话轮状态变更 | Socket `"turn_state"` |
| `BargeInCb` | `Fn(&str, u64)` | 打断检测触发 | Socket `"barge_in_detected"` + `"audio_stopped"` |
| `AudioStartCb` | `Fn(&str, u32)` | TTS 单句合成开始 | Socket `"audio_start"` |
| `LlmStreamCb` | `Fn(&str, &str, bool)` | LLM 流式文本 | Socket `"llm_stream"` |
| `AutoAsrEndCb` | `Fn(&str)` | 自动静默端点检测 | end_asr + end_session + emit `"asr-auto-ended"` |
| `BargeActionCb` | `Fn()` | 打断动作执行 | handle_barge_in（stop TTS + 状态切换） |

其中 `BargeActionCb` 是唯一的 `Option`（而非 Vec）类型回调，因为打断动作在单一会话中只需要一个执行器——它直接调用 `handle_barge_in()` 停止 TTS 合成、清除缓冲区、切换状态至 LISTENING。

Sources: [voice_session.rs](src/session/voice_session.rs#L38-L44), [voice_session.rs](src/session/voice_session.rs#L350-L358)

```mermaid
flowchart TD
    subgraph "内部组件层"
        TM["TurnTakingManager<br/>on_state_change()"]
        BI["BargeInDetector<br/>on_barge_in()"]
    end
    subgraph "VoiceSession 回调层"
        TCB["on_turn_state_change<br/>Vec&lt;TurnStateCb&gt;"]
        BCB["on_barge_in_detected<br/>Vec&lt;BargeInCb&gt;"]
    end
    subgraph "wire_full_duplex_callbacks 桥接"
        W["drain(Vec) → 聚合闭包<br/>注册到内部组件"]
    end
    subgraph "SessionManager 注册层"
        SM["SessionManager::create_session()<br/>推入 Socket.IO emit 闭包"]
    end
    subgraph "Socket.IO emit 层"
        S1["emit 'turn_state'"]
        S2["emit 'barge_in_detected'"]
        S3["emit 'audio_stopped'"]
    end
    
    SM --> TCB
    SM --> BCB
    TCB --> W
    BCB --> W
    W --> TM
    W --> BI
    TM --> |"TurnState 变更"| S1
    BI --> |"打断触发"| S2
    BI --> |"打断触发"| S3
```

## 全双工模式：ASR + TTS 并行与打断闭环

全双工模式由 `enable_full_duplex()` 开启，它将 `is_full_duplex` 标记为 true。此开关在 VoiceSession 的多个关键方法中作为条件分支的判定依据，决定了以下行为是否激活：

**ASR 方向的全双工增强**——`start_asr()` 触发 `turn_manager.on_user_speech_start()`；`set_asr_result()` 触发 `turn_manager.on_user_speech_end()`。

**TTS 方向的全双工增强**——`synthesize_sentence()` 记录 `ai_speech_start_at` 时间锚点、计算 `total_response_latency_ms`、激活 `barge_in`、触发 `turn_manager.on_ai_speech_start()`；`on_tts_session_done()` 触发 `turn_manager.on_ai_speech_end()` 和 `barge_in.deactivate()`。

**音频输入的双重处理**——`append_audio()` 在全双工模式下先执行 `barge_in.process_audio(audio)`，如果返回 true 则触发 `on_barge_action` 回调，进而调用 `handle_barge_in()`：停止 TTS 合成、清除 `tts_buffer`、重置 `tts_send_index = 0`、状态切换至 LISTENING、通知 `turn_manager.handle_barge_in()`、停用 `barge_in` 检测器。

**`feed_text_chunk()` / `flush_text()` 的 LLM 流通知**——在全双工模式下向客户端推送 `on_llm_stream` 回调，使前端能实时显示 LLM 思考进度。

Sources: [voice_session.rs](src/session/voice_session.rs#L171-L174), [voice_session.rs](src/session/voice_session.rs#L283-L286), [voice_session.rs](src/session/voice_session.rs#L291-L295), [voice_session.rs](src/session/voice_session.rs#L521-L528)

全双工模式下的完整打断闭环流程如下：用户在 AI 说话期间发送音频 → `append_audio()` 中 `barge_in.process_audio()` 检测到持续语音能量超阈值 → 返回 true → 触发 `on_barge_action` 回调 → SessionManager 在异步任务中调用 `handle_barge_in()` → `tts_provider.stop()` 停止当前合成 → 状态切换至 LISTENING → `turn_manager.handle_barge_in()` 记录中断指标 → 客户端收到 `"barge_in_detected"` + `"audio_stopped"` 事件 → 系统重新进入 ASR 接收阶段。

Sources: [voice_session.rs](src/session/voice_session.rs#L350-L358), [mod.rs](src/session/mod.rs#L349-L361)

## 延迟指标追踪：四维延迟度量体系

VoiceSession 通过 `LatencyMetrics` 结构追踪四个关键延迟维度，这些指标在全双工模式下由各个生命周期方法的时间锚点协同计算：

| 延迟指标 | 计算方式 | 时间锚点来源 |
|---|---|---|
| `asr_latency_ms` | `asr_end_at.elapsed()` | `end_asr()` 记录 → `set_asr_result()` 计算 |
| `total_response_latency_ms` | `asr_end_at.elapsed()` | `end_asr()` 记录 → `synthesize_sentence()` 计算 |
| `tts_first_chunk_latency_ms` | `ai_speech_start_at.elapsed()` | `synthesize_sentence()` 记录 → `on_tts_audio_chunk()` 计算 |
| `llm_first_token_latency_ms` | 未在 VoiceSession 内计算 | 由外部 LLM 层注入 |

`asr_end_at` 在 `end_asr()` 时记录，它同时服务于 `asr_latency_ms` 和 `total_response_latency_ms` 的计算——前者在 `set_asr_result()` 时闭合（ASR 结果返回延迟），后者在 `synthesize_sentence()` 时闭合（从用户停止说话到 AI 开始说话的总响应延迟）。`ai_speech_start_at` 在 `synthesize_sentence()` 时记录，在 TTS provider 回调 `on_tts_audio_chunk()` 时闭合，度量从合成请求提交到首块音频返回的延迟。`tts_first_chunk_latency_ms` 仅在首次音频块时计算（值为 0 时触发），后续块不再更新。

Sources: [voice_session.rs](src/session/voice_session.rs#L340-L343), [voice_session.rs](src/session/voice_session.rs#L360-L367), [voice_session.rs](src/session/voice_session.rs#L522-L525), [types.rs](src/session/types.rs#L63-L73)

## 会话销毁：Provider 资源释放的确定性闭环

`destroy()` 方法是 VoiceSession 生命周期的终结点，它执行三层资源释放：

1. `asr_provider.cancel_session()` ——取消可能仍在运行的 ASR 流式会话
2. `asr_provider.destroy()` ——释放 ASR provider 的连接与内部资源
3. `tts_provider.destroy()` ——释放 TTS provider 的连接与内部资源

每层释放均以 `unwrap_or_else` / warn 日志容错，确保即使某一层失败也不会阻断后续层的执行。这种**逐层容错释放**模式保证了在任何异常状态下，会话销毁都不会留下部分未清理的资源。

Sources: [voice_session.rs](src/session/voice_session.rs#L583-L598)

## 与 SessionManager 的协作边界

VoiceSession 本身不持有 Socket.IO 引用，也不直接执行 emit——所有与外部通信的行为均通过回调闭包间接完成。SessionManager 在 `create_session()` 中承担了**回调编织者**的角色：它创建 VoiceSession 实例后，依次注册 TTS provider 回调（`on_audio_chunk`、`on_sentence_done`、`on_session_done`、`on_error`）、ASR provider 回调（`on_interim`、`on_error`）、VoiceSession 级回调（`on_transcription`、`on_turn_state_change`、`on_barge_in_detected`、`on_auto_asr_end`、`on_audio_start`、`on_llm_stream`），最后调用 `wire_full_duplex_callbacks()` 将内部组件事件桥接到已注册的外部回调集合。

VoiceSession 与 SessionManager 的职责划分清晰：VoiceSession 负责**状态管理 + 生命周期编排 + 事件触发**，SessionManager 负责**回调注册 + Socket.IO emit + 并发控制 + 空闲回收**。VoiceSession 的 `asr_provider()` 和 `tts_provider_arc()` 方法返回 Arc 克隆，使得 SessionManager 可以在 VoiceSession Mutex lock 外部独立调用 Provider 的异步方法（如 `preconnect()`、`end_session()`），避免了在 lock 持有期间执行长时间异步操作的风险。

Sources: [mod.rs](src/session/mod.rs#L88-L521), [voice_session.rs](src/session/voice_session.rs#L318-L328)

## 延伸阅读

- **VoiceSession 的并发安全与生命周期回收**由 SessionManager 统一管理，详见 [SessionManager：并发控制、分片锁与空闲回收机制](7-sessionmanager-bing-fa-kong-zhi-fen-pian-suo-yu-kong-xian-hui-shou-ji-zhi)
- **SessionStatus 与 TurnState 的类型体系**定义了状态常量与指标结构，详见 [会话状态类型体系：SessionStatus、TurnState 与延迟指标](9-hui-hua-zhuang-tai-lei-xing-ti-xi-sessionstatus-turnstate-yu-yan-chi-zhi-biao)
- **全双工回调桥接的具体实现**在 [全双工模式启用与回调桥接（wire_full_duplex_callbacks）](10-quan-shuang-gong-mo-shi-qi-yong-yu-hui-diao-qiao-jie-wire_full_duplex_callbacks) 中有更深入的剖析
- **Barge-in 检测器的 RMS 能量计算与判定逻辑**详见 [Barge-in 打断检测器：RMS 能量计算与语音持续时间判定](11-barge-in-da-duan-jian-ce-qi-rms-neng-liang-ji-suan-yu-yu-yin-chi-xu-shi-jian-pan-ding)
- **TurnTakingManager 的状态转换与中断指标追踪**详见 [TurnTakingManager：话轮状态转换与中断指标追踪](12-turntakingmanager-hua-lun-zhuang-tai-zhuan-huan-yu-zhong-duan-zhi-biao-zhui-zong)
- **ASR 自动静默端点检测**的 stable_interim_count 机制详见 [ASR 自动静默端点检测（stable_interim_count 机制）](13-asr-zi-dong-jing-mo-duan-dian-jian-ce-stable_interim_count-ji-zhi)
- **TTS 文本切分策略与标点边界判定**详见 [TTS 文本分片策略：split_tts_fragments 与标点边界切分](19-tts-wen-ben-fen-pian-ce-lue-split_tts_fragments-yu-biao-dian-bian-jie-qie-fen)