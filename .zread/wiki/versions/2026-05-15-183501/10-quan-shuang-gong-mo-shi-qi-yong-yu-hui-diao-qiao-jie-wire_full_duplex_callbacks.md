全双工语音交互允许用户在 AI 说话的同时继续输入语音，系统实时检测打断意图并切换话轮。本页聚焦 `VoiceSession` 中的 `wire_full_duplex_callbacks` 方法，阐释它是如何将 `TurnTakingManager` 和 `BargeInDetector` 的内部事件桥接到外部 Socket.IO 回调的——这是全双工架构的核心枢纽，也是理解整个话轮控制与打断机制的关键切入点。

## 全双工模式的两阶段生命周期

全双工模式的启用遵循严格的两阶段分离设计：**模式声明**与**回调桥接**。这种分离确保了在桥接发生之前，所有外部回调（如 Socket.IO emit）已经注册完毕，从而避免事件丢失或竞态条件。

```mermaid
flowchart TD
    A[会话创建 VoiceSession::new] --> B[setup_turn_taking_callbacks<br/>setup_barge_in_callbacks]
    B --> C[SessionManager 注册外部回调<br/>on_turn_state_change / on_barge_in_detected 等]
    C --> D[wire_full_duplex_callbacks<br/>桥接内部事件到外部回调]
    D --> E[客户端发送 full-duplex.enable<br/>enable_full_duplex 激活模式]
    E --> F[全双工交互循环开始<br/>ASR与TTS并行运行]
```

**第一阶段——会话初始化**：`VoiceSession::new` 构造函数中，通过 `setup_turn_taking_callbacks` 和 `setup_barge_in_callbacks` 为 `TurnTakingManager` 和 `BargeInDetector` 设置初始的占位回调。此时内部组件的事件仅记录日志，不会触发任何外部行为。这种设计使得 `VoiceSession` 本身不持有任何 Socket.IO 相关的引用，保持了组件的纯净性。

**第二阶段——回调桥接**：`SessionManager::create_session` 在 `VoiceSession` 创建完成后，依次注册所有外部回调（`on_transcription`、`on_turn_state_change`、`on_barge_in_detected` 等），然后调用 `wire_full_duplex_callbacks` 完成桥接。此后 `TurnTakingManager` 和 `BargeInDetector` 的内部事件将自动转发到外部回调链。

**第三阶段——模式激活**：客户端通过 Socket.IO 事件 `full-duplex.enable` 触发 `VoiceSession::enable_full_duplex`，设置 `is_full_duplex = true`。此后 `append_audio` 开始将音频数据送入 `BargeInDetector` 进行打断检测，`synthesize_sentence` 中 `turn_manager.on_ai_speech_start()` 和 `barge_in.activate()` 被调用，全双工交互正式开始。

Sources: [voice_session.rs](src/session/voice_session.rs#L166-L174), [mod.rs](src/session/mod.rs#L509-L513), [audio.rs](src/socket/audio.rs#L431-L458)

## 回调类型与注册接口

`VoiceSession` 定义了七种回调类型，它们都是 `Box<dyn Fn(...) + Send + Sync>` 形式，支持多回调注册（`Vec<...>`）和单回调注册（`Option<...>`）两种模式。

| 回调类型 | 存储方式 | 签名 | 触发场景 |
|---------|---------|------|---------|
| `TranscriptionCb` | `Vec` | `Fn(&str, &str, Option<&str>, bool)` | ASR 识别到 interim/final 结果 |
| `TurnStateCb` | `Vec` | `Fn(&str, &TurnState)` | 话轮状态发生变化 |
| `BargeInCb` | `Vec` | `Fn(&str, u64)` | 检测到用户打断意图 |
| `AudioStartCb` | `Vec` | `Fn(&str, u32)` | TTS 音频合成开始 |
| `LlmStreamCb` | `Vec` | `Fn(&str, &str, bool)` | LLM 流式文本返回 |
| `AutoAsrEndCb` | `Vec` | `Fn(&str)` | ASR 自动静默端点检测触发 |
| `BargeActionCb` | `Option` | `Fn()` | 打断实际执行（stop TTS） |

回调注册接口的设计采用了**追加模式**（`push`），允许多个监听器同时存在。这在 `SessionManager` 的上下文中尤为重要——同一个 `VoiceSession` 可能同时需要向 Socket.IO 发送事件和向内部延迟监控器报告。而 `on_barge_action` 使用 `Option` 是因为打断动作只能有一个执行者，多个执行者会导致重复停止 TTS 的竞态问题。

Sources: [voice_session.rs](src/session/voice_session.rs#L37-L94)

## wire_full_duplex_callbacks 的桥接逻辑

`wire_full_duplex_callbacks` 是全双工架构的核心桥接方法，它将内部组件的单一回调接口转换为外部多回调分发。其关键设计在于**所有权转移**——通过 `drain` 将外部回调从 `VoiceSession` 移出，避免生命周期问题。

### TurnManager → on_turn_state_change 桥接

```mermaid
sequenceDiagram
    participant TM as TurnTakingManager
    participant WF as wire_full_duplex_callbacks
    participant CB as 外部回调(Vec<TurnStateCb>)
    participant SK as Socket.IO emit
    
    TM->>WF: on_state_change(TurnState)
    WF->>CB: for cb in turn_cbs { cb(sid, &state) }
    CB->>SK: emit("turn_state", {status, currentTurn, isInterrupted})
```

具体实现中，`turn_cbs` 通过 `self.on_turn_state_change.drain(..).collect()` 获取外部回调的所有权。然后为 `TurnTakingManager` 注册一个新的闭包，该闭包遍历所有外部回调并逐一调用。这种设计使得 `TurnTakingManager` 只关心单一回调接口，而 `VoiceSession` 负责将单一回调扩展为多重分发。

```rust
let turn_cbs: Vec<_> = self.on_turn_state_change.drain(..).collect();
let sid = self.session_id.clone();
self.turn_manager
    .on_state_change(Box::new(move |state: TurnState| {
        for cb in &turn_cbs {
            cb(&sid, &state);
        }
    }));
```

### BargeInDetector → on_barge_in_detected 桥接

与 `TurnTakingManager` 类似，`BargeInDetector` 的 `on_barge_in` 回调也被桥接到外部多回调。区别在于打断回调需要附加**时间戳**——使用 `SystemTime::now()` 获取 UNIX 毫秒时间戳，用于前端展示打断时刻的精确计时。

```rust
let barge_cbs: Vec<_> = self.on_barge_in_detected.drain(..).collect();
let sid2 = self.session_id.clone();
self.barge_in.on_barge_in(Box::new(move || {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    for cb in &barge_cbs {
        cb(&sid2, now);
    }
}));
```

这里的时间戳采用 `SystemTime` 而非 `Instant`，是为了确保跨会话、跨实例的时间可比性，方便前端进行全局时间轴对齐。

Sources: [voice_session.rs](src/session/voice_session.rs#L245-L270)

## 内部占位回调与桥接的时序关系

`VoiceSession::new` 构造函数中调用 `setup_turn_taking_callbacks` 和 `setup_barge_in_callbacks` 设置了**占位回调**。这些回调仅记录 `tracing::debug` 日志，不做任何实质性操作。

```rust
fn setup_turn_taking_callbacks(&mut self) {
    let sid = self.session_id.clone();
    self.turn_manager
        .on_state_change(Box::new(move |state: TurnState| {
            tracing::debug!("[{sid}] Turn state: {}", state.status);
        }));
}

fn setup_barge_in_callbacks(&mut self) {
    let sid = self.session_id.clone();
    self.barge_in.on_barge_in(Box::new(move || {
        tracing::info!("[{sid}] Barge-in triggered!");
    }));
}
```

这些占位回调在 `wire_full_duplex_callbacks` 执行时会被**覆盖**。`TurnTakingManager::on_state_change` 和 `BargeInDetector::on_barge_in` 的方法实现都是直接替换内部的 `Option<Box<dyn Fn(... )>>`，因此新的桥接回调会完全替代旧的占位回调。

这种设计的精妙之处在于：**VoiceSession 可以在没有外部回调注册的情况下独立运行**，全双工组件始终保持事件通知能力；而 `SessionManager` 作为编排者，在合适的时机通过桥接将事件通路打通。这符合**依赖倒置原则**——低层组件不依赖高层的 Socket.IO 具体实现。

Sources: [voice_session.rs](src/session/voice_session.rs#L222-L243), [turn_taking.rs](src/session/turn_taking.rs#L163-L165), [barge_in.rs](src/session/barge_in.rs#L125-L127)

## SessionManager 中的完整回调注册流程

`SessionManager::create_session` 是回调注册的总入口。其代码结构清晰地展示了全双工回调桥接在整个会话生命周期中的位置。

```mermaid
flowchart LR
    subgraph 阶段1["阶段1：Provider回调"]
        A[TTS on_audio_chunk] --> A1[emit audio_chunk]
        B[TTS on_sentence_done] --> B1[emit audio_done]
        C[TTS on_session_done] --> C1[emit session.done]
        D[TTS on_error] --> D1[emit error]
    end
    
    subgraph 阶段2["阶段2：Session级回调"]
        E[on_transcription] --> E1[emit transcription]
        F[on_turn_state_change] --> F1[emit turn_state]
        G[on_barge_in_detected] --> G1[emit barge_in_detected + audio_stopped]
        H[on_barge_action] --> H1[handle_barge_in]
        I[on_audio_start] --> I1[emit audio_start]
        J[on_llm_stream] --> J1[emit llm_stream]
        K[on_auto_asr_end] --> K1[ASR end_session + emit asr-auto-ended]
    end
    
    subgraph 阶段3["阶段3：全双工桥接"]
        L[wire_full_duplex_callbacks]
    end
    
    阶段1 --> 阶段2 --> 阶段3
```

在 `SessionManager` 中，`on_turn_state_change` 回调被注册为向 `/audio` namespace 的所有 socket 发送 `turn_state` 事件；`on_barge_in_detected` 回调则同时发送 `barge_in_detected` 和 `audio_stopped` 两个事件——前者通知客户端打断已发生，后者确保当前正在播放的 TTS 音频立即停止。而 `on_barge_action` 回调通过 `spawn_logged` 异步执行 `handle_barge_in`，该操作会调用 `tts_provider.stop()` 停止后端合成，并清空 TTS 缓冲和重置话轮状态。

特别值得注意的是**桥接的时机**：`wire_full_duplex_callbacks` 在所有回调注册之后、会话插入到 `sessions` map 之前被调用。这确保了在会话对外可见之前，内部事件通路已经完全打通。

Sources: [mod.rs](src/session/mod.rs#L268-L514)

## 全双工模式激活后的交互链路

一旦 `enable_full_duplex` 被调用，`is_full_duplex` 标志被置为 `true`，后续的关键交互路径被激活：

| 交互场景 | 触发条件 | 全双工组件行为 |
|---------|---------|--------------|
| 用户开始说话 | `start_asr` 被调用 | `turn_manager.on_user_speech_start()` |
| AI 开始合成 | `synthesize_sentence` 被调用 | `turn_manager.on_ai_speech_start()` + `barge_in.activate()` |
| AI 合成完成 | TTS `on_session_done` 回调 | `turn_manager.on_ai_speech_end()` + `barge_in.deactivate()` |
| 用户音频输入 | `append_audio` 收到 PCM 数据 | `barge_in.process_audio(audio)` 进行打断检测 |
| 打断被检测 | RMS 能量超过阈值且持续足够时间 | 触发 `on_barge_action` → `handle_barge_in` |
| 打断处理 | `handle_barge_in` 执行 | `tts_provider.stop()` + `turn_manager.handle_barge_in()` + `barge_in.deactivate()` |

`turn_manager` 的状态转换与 `barge_in` 的激活/停用状态保持**严格同步**：当 AI 开始说话时 `barge_in` 被激活，用户可以在此时打断；当 AI 说完或被打断时 `barge_in` 被停用，避免误检测。

Sources: [voice_session.rs](src/session/voice_session.rs#L272-L377)

## 相关阅读

理解全双工模式启用与回调桥接后，建议继续深入以下主题：

- **打断检测器实现细节**：[Barge-in 打断检测器：RMS 能量计算与语音持续时间判定](11-barge-in-da-duan-jian-ce-qi-rms-neng-liang-ji-suan-yu-yu-yin-chi-xu-shi-jian-pan-ding)
- **话轮状态机**：[[TurnTakingManager：话轮状态转换与中断指标追踪](12-turntakingmanager-hua-lun-zhuang-tai-zhuan-huan-yu-zhong-duan-zhi-biao-zhui-zong)
- **Socket.IO 事件映射**：[Socket.IO 事件全景：客户端与服务端双向事件映射](5-socket-io-shi-jian-quan-jing-ke-hu-duan-yu-fu-wu-duan-shuang-xiang-shi-jian-ying-she)
- **会话状态类型**：[会话状态类型体系：SessionStatus、TurnState 与延迟指标](9-hui-hua-zhuang-tai-lei-xing-ti-xi-sessionstatus-turnstate-yu-yan-chi-zhi-biao)