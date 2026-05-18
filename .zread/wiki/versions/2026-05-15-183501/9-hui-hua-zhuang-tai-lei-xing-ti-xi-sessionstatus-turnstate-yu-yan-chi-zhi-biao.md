语音会话的生命周期由三套互补的状态系统共同刻画：**会话状态（SessionStatus）**描述单连接内的 ASR/TTS 阶段流转；**话轮状态（TurnState）**在全双工模式下追踪对话双方的话权归属与打断情况；**延迟指标（LatencyMetrics）**则为每个关键路径节点提供可观测的时延数据。三者从 `src/session/types.rs` 定义，由 `VoiceSession` 统一持有，并通过 `SessionManager` 桥接至 Socket.IO 事件流。理解它们的层级关系与更新时机，是排查交互异常和优化端到端延迟的前提。

## 会话状态：SessionStatus 的四种取值与生命周期

`SessionStatus` 是 `types.rs` 中对 `&'static str` 的简单类型别名，配合四个同模块常量构成最小表达力状态机 [src/session/types.rs](src/session/types.rs#L1-L6)。其设计意图并非追求编译期安全，而是以零成本抽象提供可读字符串，便于日志输出与前端直接展示：

| 常量 | 字面量 | 语义 |
|---|---|---|
| `IDLE` | `"idle"` | 空闲，等待用户输入或 AI 回复结束 |
| `LISTENING` | `"listening"` | 正在接收音频并流式识别 |
| `PROCESSING` | `"processing"` | ASR 结束，进入 LLM/TTS 推理阶段 |
| `SPEAKING` | `"speaking"` | TTS 合成中，正在向客户端输出音频 |

状态迁移由 `VoiceSession` 内的四个关键方法驱动。`start_asr` 在收到 `start_listening` 事件时调用，将 `status` 置为 `LISTENING` 并重置 ASR 相关缓冲 [src/session/voice_session.rs](src/session/voice_session.rs#L274-L287)。`end_asr` 在 ASR 流结束或自动静默检测触发后调用，将状态推进到 `PROCESSING` [src/session/voice_session.rs](src/session/voice_session.rs#L304-L310)。`synthesize_sentence` 在收到首句 LLM 文本并提交 TTS 时，将状态改为 `SPEAKING` [src/session/voice_session.rs](src/session/voice_session.rs#L514)。`set_asr_result` 和 `on_tts_session_done` 分别在 ASR 结果确认、TTS 全部输出完成后将状态回退到 `IDLE` [src/session/voice_session.rs](src/session/voice_session.rs#L340-L348)、[src/session/voice_session.rs](src/session/voice_session.rs#L369-L377)。

值得注意的是，`SessionStatus` 仅服务于单连接的粗粒度阶段标识。当启用全双工模式时，更细粒度的“谁在说话、是否被打断”由下一节的 `TurnState` 负责，而 `SessionStatus` 仍保留其原有语义，两者并不冲突。

Sources: [types.rs](src/session/types.rs#L1-L6), [voice_session.rs](src/session/voice_session.rs#L274-L287)

## 话轮状态：TurnState 与 TurnTakingManager 的协作模型

全双工场景下，对话双方的话权切换远比“空闲→ listening → processing → speaking”复杂。`TurnState` 是向前端暴露的序列化视图，而 `TurnTakingManager` 是后台维护话轮真相的状态机引擎，二者通过回调桥接。

### TurnState 的数据契约

`TurnState` 定义于 `types.rs`，包含三个字段 [src/session/types.rs](src/session/types.rs#L35-L40)：

- `status`（String）：与 `SessionStatus` 相同的四状态字面量，但语义上更强调“当前话轮的阶段”
- `currentTurn`（Option<String>）：`"user"` 或 `"ai"`，标识当前话权归属
- `isInterrupted`（bool）：当前 AI 话轮是否被用户打断

该结构在 `SessionManager::create_session` 中被注册为 `on_turn_state_change` 回调，每次状态变化即通过 Socket.IO `turn_state` 事件推送给客户端 [src/session/mod.rs](src/session/mod.rs#L294-L317)。

### TurnTakingManager 的内部状态机

`TurnTakingManager` 维护两组独立的枚举：`TurnStatus` 和 `TurnOwner` [src/session/turn_taking.rs](src/session/turn_taking.rs#L4-L36)。

**TurnStatus**（四态枚举）：

| 变体 | 字面量 | 触发条件 |
|---|---|---|
| `Idle` | `"idle"` | 初始状态，或 AI 话轮自然结束 |
| `Listening` | `"listening"` | 用户开始说话，或在 AI 说话时发生打断 |
| `Processing` | `"processing"` | 用户语音结束，进入 LLM 推理 |
| `Speaking` | `"speaking"` | AI 开始合成并输出音频 |

**TurnOwner**（两态枚举）：

| 变体 | 字面量 | 含义 |
|---|---|---|
| `User` | `"user"` | 当前话权在用户 |
| `Ai` | `"ai"` | 当前话权在 AI |

状态转换通过五个核心方法实现 [src/session/turn_taking.rs](src/session/turn_taking.rs#L68-L126)：

- `on_user_speech_start`：若当前正在 `Speaking`，则转 `handle_barge_in`；否则进入 `Listening`，记录话轮开始时间
- `on_user_speech_end`：计算用户话轮时长，进入 `Processing`
- `on_ai_speech_start`：进入 `Speaking`，重置 `is_interrupted`，累加 `total_turns`
- `on_ai_speech_end`：计算 AI 话轮时长，回到 `Idle`
- `handle_barge_in`：标记 `is_interrupted = true`，增加 `interrupt_count`，立即切换到 `Listening` 并将话权交给 `User`

每次状态变更都会通过 `notify_state_change` 触发回调，而回调的实际注册发生在 `VoiceSession::wire_full_duplex_callbacks` 中——它将 `TurnTakingManager` 的内部事件桥接到 `VoiceSession` 的 `on_turn_state_change` 回调列表 [src/session/voice_session.rs](src/session/voice_session.rs#L247-L270)。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L4-L36), [voice_session.rs](src/session/voice_session.rs#L247-L270)

## 话轮指标：TurnTakingMetrics 的统计维度

`TurnTakingManager` 在运行时持续累积话轮数据，最终通过 `get_metrics()` 聚合为 `TurnTakingMetrics` [src/session/turn_taking.rs](src/session/turn_taking.rs#L136-L143)。该结构包含四项指标：

| 字段 | 类型 | 说明 |
|---|---|---|
| `total_turns` | `u32` | AI 话轮总次数（每次 `on_ai_speech_start` 累加） |
| `interrupt_count` | `u32` | 用户打断次数（每次 `handle_barge_in` 累加） |
| `avg_user_turn_duration` | `u64` | 用户话轮平均时长（毫秒） |
| `avg_ai_turn_duration` | `u64` | AI 话轮平均时长（毫秒） |

时长计算采用简单的 `Instant::elapsed().as_millis()` 累加后求平均 [src/session/turn_taking.rs](src/session/turn_taking.rs#L173-L178)。需要注意的是，这些指标仅在全双工模式下有意义，因为半双工场景中 `TurnTakingManager` 不会被激活。`VoiceSession::get_turn_metrics` 对外暴露读取接口，目前未被 `SessionManager` 主动推送至客户端，主要供服务端日志和后续可观测性集成使用 [src/session/voice_session.rs](src/session/voice_session.rs#L188-L190)。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L136-L178), [voice_session.rs](src/session/voice_session.rs#L188-L190)

## 延迟指标：LatencyMetrics 的四维测量模型

`LatencyMetrics` 记录了从用户停止说话到听到 AI 回复的完整链路中的四个关键时延节点 [src/session/types.rs](src/session/types.rs#L54-L65)：

```rust
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct LatencyMetrics {
    #[serde(rename = "asrLatencyMs")]
    pub asr_latency_ms: u64,
    #[serde(rename = "llmFirstTokenLatencyMs")]
    pub llm_first_token_latency_ms: u64,
    #[serde(rename = "ttsFirstChunkLatencyMs")]
    pub tts_first_chunk_latency_ms: u64,
    #[serde(rename = "totalResponseLatencyMs")]
    pub total_response_latency_ms: u64,
}
```

### 各字段的测量时机

| 字段 | 测量位置 | 触发条件 |
|---|---|---|
| `asr_latency_ms` | `set_asr_result()` [src/session/voice_session.rs](src/session/voice_session.rs#L340-L343) | `end_asr()` 时记录 `asr_end_at`，在 ASR 最终结果返回后计算 elapsed |
| `llm_first_token_latency_ms` | 外部设置 | 由调用方（如 LLM 服务层）在收到首个 token 时填入，当前 `VoiceSession` 内未直接测量 |
| `tts_first_chunk_latency_ms` | `on_tts_audio_chunk()` [src/session/voice_session.rs](src/session/voice_session.rs#L360-L367) | 在 `synthesize_sentence()` 时记录 `ai_speech_start_at`，首段音频回调到达时计算 elapsed |
| `total_response_latency_ms` | `synthesize_sentence()` [src/session/voice_session.rs](src/session/voice_session.rs#L521-L525) | 从 `asr_end_at` 到首个 TTS 句子开始合成的端到端时延 |

### 延迟数据的消费路径

`VoiceSession` 通过 `get_latency()` 暴露 `&LatencyMetrics` 引用 [src/session/voice_session.rs](src/session/voice_session.rs#L180-L182)。当前实现中，延迟数据主要供内部诊断和日志追踪使用，尚未通过 Socket.IO 事件主动向客户端推送。但 `SessionStatus` 的更新与延迟测量紧密耦合：例如 `end_asr` 同时设置 `PROCESSING` 状态和记录 `asr_end_at` 锚点，`synthesize_sentence` 在设置 `SPEAKING` 状态时同步计算 `total_response_latency_ms`，这种设计确保了状态流转与时延统计的原子性。

Sources: [types.rs](src/session/types.rs#L54-L65), [voice_session.rs](src/session/voice_session.rs#L340-L367)

## 状态体系的协作关系与架构图

三套状态并非孤立存在，而是形成“**内部状态机 → 可观测指标 → 客户端推送**”的分层结构：

```mermaid
graph TD
    subgraph VoiceSession内部
        TM[TurnTakingManager<br/>TurnStatus/TurnOwner]
        VS[VoiceSession<br/>SessionStatus]
        LM[LatencyMetrics]
    end
    
    subgraph 回调桥接层
        CB1[on_turn_state_change]
        CB2[on_transcription/on_llm_stream]
    end
    
    subgraph Socket.IO输出
        TS[turn_state 事件]
        TR[transcription 事件]
    end
    
    TM -->|get_state()| TSData[TurnState]
    VS -->|直接影响| TSData
    LM -->|独立查询| Consumer[日志/监控]
    
    TM -->|状态变更| CB1
    VS -->|阶段切换| CB2
    CB1 --> TS
    CB2 --> TR
    
    style TM fill:#e1f5fe
    style VS fill:#e8f5e9
    style LM fill:#fff3e0
```

**设计要点解析**：

- **`SessionStatus` 与 `TurnStatus` 的并存**：前者是粗粒度的“连接生命周期”状态，后者是细粒度的“话权管理”状态。在全双工模式下，`TurnTakingManager` 的 `TurnStatus` 会经历更频繁的切换（如打断时从 `Speaking` 直接跳到 `Listening`），而 `VoiceSession::status` 同步反映相同字面量，保证前端事件的一致性。

- **回调注册的两阶段模型**：`VoiceSession` 在 `new()` 时创建 `TurnTakingManager` 和 `BargeInDetector` 的占位回调 [src/session/voice_session.rs](src/session/voice_session.rs#L166-L167)，在 `SessionManager::create_session()` 中注册 Socket.IO 发射回调 [src/session/mod.rs](src/session/mod.rs#L294-L361)，最后通过 `wire_full_duplex_callbacks()` 将内部事件与外部回调真正连接 [src/session/voice_session.rs](src/session/voice_session.rs#L247-L270)。这种延迟绑定避免了 `VoiceSession` 直接依赖 Socket.IO 层。

- **延迟指标的幂等保护**：`tts_first_chunk_latency_ms` 仅在值为 0 时才会被赋值 [src/session/voice_session.rs](src/session/voice_session.rs#L361)，防止多句合成时覆盖首句的测量结果。

Sources: [voice_session.rs](src/session/voice_session.rs#L166-L167), [mod.rs](src/session/mod.rs#L294-L361), [voice_session.rs](src/session/voice_session.rs#L247-L270)

## 状态转换的典型时序

以下是一条完整语音交互中状态与指标的协同变化：

```mermaid
sequenceDiagram
    participant Client as 客户端
    participant SM as SessionManager
    participant VS as VoiceSession
    participant TM as TurnTakingManager
    
    Client->>SM: start_listening
    SM->>VS: start_asr()
    Note over VS: status = LISTENING
    VS->>TM: on_user_speech_start()
    Note over TM: TurnStatus::Listening<br/>current_turn = User
    
    Client->>SM: audio_stream (持续)
    SM->>VS: append_audio()
    
    Note over VS: 自动静默检测触发
    SM->>VS: end_asr()
    Note over VS: status = PROCESSING<br/>asr_end_at = now
    VS->>TM: on_user_speech_end()
    Note over TM: TurnStatus::Processing
    
    SM->>VS: feed_text_chunk() / synthesize_sentence()
    Note over VS: status = SPEAKING<br/>ai_speech_start_at = now<br/>total_response_latency_ms 计算
    VS->>TM: on_ai_speech_start()
    Note over TM: TurnStatus::Speaking<br/>current_turn = Ai
    
    Client->>SM: 打断（barge_in）
    SM->>VS: handle_barge_in()
    Note over VS: status = LISTENING
    VS->>TM: handle_barge_in()
    Note over TM: is_interrupted = true<br/>TurnStatus::Listening
    
    VS->>VS: on_tts_audio_chunk() (首段)
    Note over VS: tts_first_chunk_latency_ms 计算
    
    SM->>VS: on_tts_session_done()
    Note over VS: status = IDLE
    VS->>TM: on_ai_speech_end()
    Note over TM: TurnStatus::Idle
```

在此流程中，`SessionStatus` 标记了宏观阶段，`TurnState` 追踪了话权归属与打断历史，`LatencyMetrics` 则精确锚定了每个转换点的时延数据。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L68-L126), [voice_session.rs](src/session/voice_session.rs#L340-L377)

## 延伸阅读与上下游依赖

本页聚焦状态类型本身的定义与协作。若需深入了解状态背后的完整生命周期编排，请参阅：

- **[VoiceSession：单连接状态机与 ASR/TTS 生命周期编排](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai)** — 掌握 `start_asr`、`end_asr`、`synthesize_sentence` 等方法如何驱动状态流转
- **[TurnTakingManager：话轮状态转换与中断指标追踪](12-turntakingmanager-hua-lun-zhuang-tai-zhuan-huan-yu-zhong-duan-zhi-biao-zhui-zong)** — 深入 `handle_barge_in` 与 `on_user_speech_start` 的交互细节
- **[Barge-in 打断检测器：RMS 能量计算与语音持续时间判定](11-barge-in-da-duan-jian-ce-qi-rms-neng-liang-ji-suan-yu-yu-yin-chi-xu-shi-jian-pan-ding)** — 理解打断如何触发 `TurnStatus::Listening` 的强制切换
- **[全双工模式启用与回调桥接（wire_full_duplex_callbacks）](10-quan-shuang-gong-mo-shi-qi-yong-yu-hui-diao-qiao-jie-wire_full_duplex_callbacks)** — 探究 `is_full_duplex` 标志如何激活话轮管理与延迟测量