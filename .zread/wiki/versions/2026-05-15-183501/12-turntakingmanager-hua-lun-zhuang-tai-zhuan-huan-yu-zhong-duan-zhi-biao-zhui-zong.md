**`TurnTakingManager`** 是语音会话管理子系统的核心状态机组件，专门负责维护用户与 AI 之间的对话话轮所有权、追踪话轮转换历史，以及精确计量打断（Barge-in）事件。它采用**显式状态驱动**的设计哲学——任何话轮转换都由特定事件触发，状态变更原子化，并通过回调机制通知外部监听者。在全双工语音交互场景中，该组件与 `BargeInDetector` 形成紧密协作：前者维护高层语义状态（谁在说话），后者负责底层信号检测（是否出现用户语音），两者通过 `VoiceSession` 中的事件管道桥接。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L38-L50), [turn_taking.rs](src/session/turn_taking.rs#L52-L179)

## 话轮状态与所有者模型

### TurnStatus：四种离散状态

`TurnTakingManager` 内部维护一个 `TurnStatus` 枚举，定义了对话生命周期中所有可能的状态节点：

| 状态 | 语义含义 | 进入条件 |
|------|---------|---------|
| `Idle` | 空闲等待 | AI 话轮结束 / 会话初始化 |
| `Listening` | 聆听用户语音 | `on_user_speech_start` / Barge-in 触发 |
| `Processing` | 处理用户输入 | `on_user_speech_end`（ASR 结果就绪后） |
| `Speaking` | AI 正在合成/播报 | `on_ai_speech_start` |

**`Idle` 状态是全双工模式与非全双工模式的关键分水岭。** 在非全双工模式下，`VoiceSession` 的状态机更为简单，通常仅在 `LISTENING` 和 `PROCESSING` 之间切换；而启用全双工后，`Speaking` 状态成为常态，AI 播报过程中用户随时可能通过语音打断，此时状态机需要处理从 `Speaking` 到 `Listening` 的异常跃迁。

状态通过 `as_str()` 方法映射为前端可识别的字符串（`"idle"`、`"listening"`、`"processing"`、`"speaking"`），与 `TurnState` 序列化结构对齐，确保通过 Socket.IO 向前端广播时语义一致。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L4-L21), [types.rs](src/session/types.rs#L39-L45)

### TurnOwner：话轮归属的二元对立

与 `TurnStatus` 并行的另一个核心概念是 `TurnOwner`，它标识当前话轮的拥有者是 `"user"` 还是 `"ai"`。在任意时刻，只有一个实体可以持有话轮（`Option<TurnOwner>`），这一设计天然排除了多说话者同时持有话轮的情况——即便在全双工作播场景下，系统也只承认"当前正在说话"的单一主体。`TurnOwner` 与 `TurnStatus` 的组合形成了完整的状态快照，例如：

- `Speaking` + `Some(Ai)` → AI 正在播报
- `Listening` + `Some(User)` → 用户正在说话
- `Idle` + `None` → 无人持有话轮，等待新事件

这种二元归属模型简化了中断处理的语义：当检测到 Barge-in 时，只需要将 `current_turn` 从 `Ai` 切换为 `User`，并记录 `is_interrupted` 标志即可。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L23-L36)

## 状态转换触发器：事件驱动模型

`TurnTakingManager` 不主动轮询任何外部条件，而是通过五个显式的事件入口方法实现状态推进。这些方法构成了话轮管理的全部 API 表面：

### on_user_speech_start：用户语音起始

```rust
pub fn on_user_speech_start(&mut self) {
    if self.status == TurnStatus::Speaking {
        self.handle_barge_in();
        return;
    }
    self.status = TurnStatus::Listening;
    self.current_turn = Some(TurnOwner::User);
    self.turn_start_time = Some(std::time::Instant::now());
    self.notify_state_change();
}
```

**核心洞察：** 该方法首先检查当前是否处于 `Speaking` 状态——如果是，说明 AI 正在播报时用户开始说话，这是一个典型的打断场景。此时它**委托** `handle_barge_in()` 处理异常状态转换，而非直接设置 `Listening`。**这种"守卫分支 + 委托"的模式是 `TurnTakingManager` 中最关键的状态一致性保证机制。** 在正常的非打断路径下，它记录话轮开始时间戳，为后续时长统计提供基准。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L68-L77)

### on_user_speech_end：用户语音结束

当 ASR 识别到用户语音结束时（通常由自动静默端点检测触发），`VoiceSession` 调用此方法将状态从 `Listening` 推进到 `Processing`。该方法的核心职责是**完成用户话轮的时长计量**：

```rust
if let Some(start) = self.turn_start_time.take() {
    self.user_turn_durations
        .push(start.elapsed().as_millis() as u64);
}
```

注意 `turn_start_time` 通过 `take()` 被消耗掉（变为 `None`），这意味着在下次 `on_user_speech_start` 之前，无法再次计量话轮时长——这种设计防止了重复计费或错误累积。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L79-L87)

### on_ai_speech_start / on_ai_speech_end：AI 话轮生命周期

AI 话轮由 `synthesize_sentence` 方法在 `VoiceSession` 中触发。`on_ai_speech_start` 在每次新的 TTS 句子合成开始时调用，它会重置 `is_interrupted` 标志（因为这是一个新的话轮），递增 `total_turns` 计数器，并记录开始时间。

`on_ai_speech_end` 在 TTS session 完成时调用，将 `ai_turn_durations` 中追加当前话轮时长，并将状态重置为 `Idle`。这一设计允许 AI 在一次完整回复中包含多个句子（每个句子触发一次 `on_ai_speech_start`），但话轮结束只发生一次——在最后一个句子播报完成后。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L89-L106)

## handle_barge_in：打断处理的核心语义

`handle_barge_in` 是 `TurnTakingManager` 中最重要的方法之一，它承载了全双工交互的**竞争仲裁逻辑**：

```rust
pub fn handle_barge_in(&mut self) {
    if self.status != TurnStatus::Speaking {
        return;  // 守卫条件：仅在 AI 说话时打断有意义
    }
    self.is_interrupted = true;
    self.interrupt_count += 1;
    // 记录被截断的 AI 话轮时长
    if let Some(start) = self.turn_start_time.take() {
        self.ai_turn_durations
            .push(start.elapsed().as_millis() as u64);
    }
    // 立即切换到用户话轮
    self.status = TurnStatus::Listening;
    self.current_turn = Some(TurnOwner::User);
    self.turn_start_time = Some(std::time::Instant::now());
    self.notify_state_change();
    // 触发外部回调
    if let Some(cb) = &self.on_interrupt {
        cb();
    }
}
```

**`handle_barge_in` 的关键设计决策在于它的"即时切换"语义。** 一旦检测到打断，它不做任何缓冲或延迟，立即将话轮所有权移交给用户，同时记录被中断的 AI 话轮时长。这种"硬切换"策略确保了低延迟响应——从 Barge-in 信号到状态变更的时间仅受限于方法调用开销。

另一个值得注意的细节是 `self.interrupt_count += 1` 的**幂等性风险**：由于 `BargeInDetector` 的 `process_audio` 可能连续多次返回 `true`（如果音频能量持续高于阈值），`VoiceSession` 通过 `on_barge_action` 回调中的 `handle_barge_in()` 调用必须确保不会导致重复计数。实际代码中，这一保护由 `BargeInDetector` 的 `cooldown_ms` 机制以及 `VoiceSession::handle_barge_in` 中的 `tts_provider.stop()` 和状态变更逻辑共同保证——一旦打断成功，TTS 被停止，后续即使再次检测到 Barge-in，状态已经不是 `Speaking`，`handle_barge_in` 会直接返回。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L108-L126)

## 指标收集与聚合

### TurnTakingMetrics：结构化输出

`TurnTakingManager` 维护四个核心指标，通过 `get_metrics()` 方法以 `TurnTakingMetrics` 结构输出：

| 字段 | 类型 | 计算方式 |
|------|------|---------|
| `total_turns` | `u32` | 每次 `on_ai_speech_start` 递增 |
| `interrupt_count` | `u32` | 每次 `handle_barge_in` 递增 |
| `avg_user_turn_duration` | `u64` (ms) | `user_turn_durations` 算术平均 |
| `avg_ai_turn_duration` | `u64` (ms) | `ai_turn_durations` 算术平均 |

时长的计算采用**截断策略**：被打断的 AI 话轮只记录从 `on_ai_speech_start` 到 `handle_barge_in` 的实际时长，而非完整句子的预期时长。这种设计使得 `avg_ai_turn_duration` 更能反映真实用户体验——一个被频繁打断的 AI，其平均话轮时长会显著低于预期。

`average` 辅助函数对空切片返回 0，避免了除零异常，这是一个简洁的防御性编程实践：

```rust
fn average(values: &[u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.iter().sum::<u64>() / values.len() as u64
}
```

Sources: [turn_taking.rs](src/session/turn_taking.rs#L136-L178)

### 与 VoiceSession 的数据通路

`VoiceSession` 通过 `get_turn_state()` 和 `get_turn_metrics()` 两个委托方法暴露 `TurnTakingManager` 的状态和指标。这些数据最终通过 `SessionManager` 中注册的回调桥接到 Socket.IO `turn_state` 事件：

```rust
guard.on_turn_state_change(Box::new(move |_sid, state| {
    // emit "turn_state" event via Socket.IO
}));
```

这意味着前端可以实时订阅话轮状态变化，用于驱动 UI 中的"谁在说话"指示器、打断动画等视觉反馈。

Sources: [voice_session.rs](src/session/voice_session.rs#L162-L165), [mod.rs](src/session/mod.rs#L290-L314)

## 回调注册与生命周期管理

`TurnTakingManager` 支持两类回调注册：

| 回调 | 签名 | 触发时机 | 注册方法 |
|------|------|---------|---------|
| `on_state_change` | `Fn(TurnState)` | 任何状态变更后 | `on_state_change(Box::new(...))` |
| `on_interrupt` | `Fn()` | `handle_barge_in` 成功时 | `on_interrupt(Box::new(...))` |

**当前代码中 `on_interrupt` 回调虽然定义了注册接口，但在 `VoiceSession` 中并未被外部使用。** 实际打断后的处理逻辑（停止 TTS、清空缓冲等）由 `VoiceSession::handle_barge_in` 直接处理，而非通过 `TurnTakingManager` 的回调。这种设计保留了未来扩展的可能性——如果需要将打断事件广播给更多监听者，只需在 `SessionManager` 中注册该回调即可。

`TurnState` 的 JSON 序列化格式如下：

```json
{
  "sessionId": "sess_abc123",
  "status": "speaking",
  "currentTurn": "ai",
  "isInterrupted": false
}
```

`isInterrupted` 标志仅在当前话轮被中断过的情况下为 `true`，且**不会随状态重置而自动清除**——这是一个需要特别注意的语义：当 AI 被打断后重新开始新话轮时，`is_interrupted` 会被 `on_ai_speech_start` 重置为 `false`，但在 `Listening` 或 `Processing` 状态下，它仍然反映最近一次事件是否为打断。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L128-L134), [types.rs](src/session/types.rs#L39-L45)

## 状态转换全景图

下面的话轮状态图展示了全双工模式下所有可能的转换路径：

```mermaid
stateDiagram-v2
    [*] --> Idle: session初始化
    Idle --> Listening: on_user_speech_start
    Listening --> Processing: on_user_speech_end
    Processing --> Speaking: on_ai_speech_start
    Speaking --> Idle: on_ai_speech_end
    
    Speaking --> Listening: on_user_speech_start (Barge-in)
    Listening --> Listening: on_user_speech_start (连续说话)
    
    Speaking --> Listening: handle_barge_in
    Listening --> Speaking: on_ai_speech_start (AI回复)
    
    note right of Speaking
      AI播报期间用户说话触发Barge-in
    end note
    
    note left of Listening
      用户话轮时长从此时开始计量
    end note
```

这个状态机的一个重要特性是**不存在从 `Processing` 直接到 `Listening` 的转换**——这意味着如果 LLM 处理过程中用户开始说话，系统不会直接打断处理过程，而是需要等待处理完成后才能响应新的用户输入。在实际部署中，这一约束由 `VoiceSession` 上层的事件管道保证：LLM 流式输出期间不会调用 `start_asr()`。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L52-L179)

## 设计权衡与局限性

### 单线程假设

`TurnTakingManager` 的所有方法都接收 `&mut self`，这意味着它**不是线程安全的**，必须在外部通过 `Mutex` 等同步原语保护。在 `VoiceSession` 中，整个会话对象被包裹在 `Arc<Mutex<VoiceSession>>` 中，因此 `TurnTakingManager` 的操作天然地通过 `VoiceSession` 的锁保护。这种设计简化了内部实现，但也意味着话轮状态变更不能与其他并发操作重叠。

### 时长精度

所有时长测量都使用 `std::time::Instant::elapsed().as_millis()`，精度为毫秒级。在 Rust 的 `Instant` 实现中，这通常足够精确（亚毫秒级），但转换为 `u64` 时丢失了小数部分。对于统计平均话轮时长这一用途而言，这种精度损失可以忽略。

### 缺乏话轮历史记录

当前实现仅维护 `user_turn_durations` 和 `ai_turn_durations` 两个时长向量，**不保留完整的话轮历史序列**（例如第几次话轮是谁说的、具体起止时间戳等）。如果需要支持"对话回溯"或"会话分析"等高级功能，需要扩展数据结构来记录 `Vec<(TurnOwner, u64, u64)>` 形式的时序数据。

### reset 方法的现状

`reset()` 方法被标记为 `#[allow(dead_code)]`，说明在当前代码路径中并未被调用。会话销毁时，整个 `VoiceSession` 会被丢弃，因此无需显式调用 `reset()`。该方法的存在主要是为了测试场景和未来的会话复用需求。

Sources: [turn_taking.rs](src/session/turn_taking.rs#L145-L155)

## 与相邻组件的协作关系

`TurnTakingManager` 并非独立工作，它与以下组件形成紧密的数据流和控制流关系：

- **[BargeInDetector](11-barge-in-da-duan-jian-ce-qi-rms-neng-liang-ji-suan-yu-yu-yin-chi-xu-shi-jian-pan-ding)**：通过 `VoiceSession::append_audio` 中的音频能量检测触发 Barge-in 事件，最终传递到 `TurnTakingManager::handle_barge_in`。Barge-in 的底层检测逻辑（RMS 能量计算）与高层话轮管理解耦。
- **[VoiceSession](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai)**：作为 `TurnTakingManager` 的宿主，负责将 ASR/TTS 生命周期事件转发给话轮管理器，并将话轮状态通过 Socket.IO 广播给客户端。
- **[SessionManager](7-sessionmanager-bing-fa-kong-zhi-fen-pian-suo-yu-kong-xian-hui-shou-ji-zhi)**：创建 `VoiceSession` 实例并注册所有事件回调，是话轮状态从内部向外部世界传播的桥梁。