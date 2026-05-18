Barge-in 打断检测器是全双工语音交互系统的核心组件，负责在 AI 播放语音期间实时监测用户语音活动，当检测到用户意图插话时触发打断逻辑。与基于 ASR 文本的传统打断方式不同，本实现采用**基于 PCM 音频能量的实时检测机制**，通过对原始音频流进行 RMS（Root Mean Square）能量分析，在毫秒级延迟内完成语音活动判定，无需等待 ASR 文本返回即可立即响应用户输入意图。

该检测器的设计目标是在保证低误报率的前提下实现最短的打断延迟，其关键挑战在于区分真实用户语音与环境噪声、AI 语音回授等干扰源。通过能量阈值、持续时间门限和冷却窗口的三重过滤机制，系统能够在复杂声学环境中稳定可靠地执行打断决策。

Sources: [barge_in.rs](src/session/barge_in.rs#L1-L129)

## 架构定位与数据流

BargeInDetector 在全双工语音会话中扮演"声学守门人"角色。当 AI 正在播放语音时，检测器被激活并持续监听用户输入的音频流；一旦判定用户正在说话，立即触发打断信号，驱动整个会话状态从"AI 说"切换到"用户说"。

### 在 VoiceSession 中的位置

BargeInDetector 作为 VoiceSession 的核心成员之一，与 TurnTakingManager、ASR/TTS Provider 共同构成全双工会话的完整闭环。其架构层级如下：

```mermaid
graph TD
    subgraph VoiceSession
        A[BargeInDetector<br/>声学打断检测]
        B[TurnTakingManager<br/>话轮状态管理]
        C[ASR Provider<br/>语音识别]
        D[TTS Provider<br/>语音合成]
    end
    
    E[客户端音频流] -->|PCM 数据| A
    A -->|barge_in 触发| B
    B -->|状态变更| F[Socket.IO 事件 emit]
    C -->|transcription| B
    D -->|audio_chunk| G[客户端播放]
```

检测器在 VoiceSession 中以 `barge_in: BargeInDetector` 字段存在，仅在 `is_full_duplex` 为 true 时启用。音频数据通过 `append_audio()` 方法流入检测器，打断事件通过回调函数向上游传播。

Sources: [voice_session.rs](src/session/voice_session.rs#L75-L78)

### 与 TurnTakingManager 的交互关系

BargeInDetector 与 TurnTakingManager 形成"检测-执行"分离架构：检测器专注于声学层面的语音活动识别，而话轮管理器负责高层的对话状态机转换。两者的协作时序如下：

```mermaid
sequenceDiagram
    participant A as 客户端音频
    participant B as BargeInDetector
    participant V as VoiceSession
    participant T as TurnTakingManager
    
    A->>B: PCM 音频帧
    B->>B: RMS 能量计算
    B->>B: 持续时间判定
    B-->>V: 触发打断回调
    V->>T: handle_barge_in()
    T->>T: 状态 → Listening
    T-->>V: 通知状态变更
    V->>V: 停止 TTS、清空缓冲
```

这种分离设计使得声学检测算法可以独立演进，而不会影响上层话轮管理逻辑。TurnTakingManager 的详细状态转换机制请参阅 [TurnTakingManager：话轮状态转换与中断指标追踪](12-turntakingmanager-hua-lun-zhuang-tai-zhuan-huan-yu-zhong-duan-zhi-biao-zhui-zong)。

Sources: [voice_session.rs](src/session/voice_session.rs#L347-L355), [turn_taking.rs](src/session/turn_taking.rs#L1-L179)

## 核心检测算法

Barge-in 检测算法基于三个核心假设：用户语音的能量显著高于环境噪声、用户持续说话时间超过短暂噪声的持续时间、两次打断事件之间需要足够冷却时间以避免抖动。算法围绕这三个假设设计了三重过滤机制。

### RMS 能量计算

检测器接收的音频数据为 PCM 16-bit 小端格式原始字节流。能量计算过程如下：

1. **字节到样本转换**：将字节流按每 2 字节一组解析为 `i16` 样本值，采用小端序（`i16::from_le_bytes`）
2. **平方和累加**：对每个样本值计算平方，累加所有样本的平方值
3. **均方根计算**：取平均值后开方得到 RMS 值
4. **归一化**：将 RMS 值除以 16-bit 最大幅度 32768，映射到 [0, 1] 区间

```rust
fn calculate_energy(&self, audio: &[u8]) -> f32 {
    // PCM 16-bit → samples
    let samples: Vec<i16> = audio
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();

    let sum: f64 = samples.iter().map(|&s| (s as f64).powi(2)).sum();
    let rms = (sum / samples.len() as f64).sqrt();
    (rms / 32768.0).min(1.0) as f32
}
```

**关键设计考量**：使用 `chunks_exact(2)` 而非 `chunks(2)`，确保当音频数据长度为奇数时丢弃最后一个不完整样本，避免 `from_le_bytes`  panic。归一化到 [0, 1] 区间使得阈值参数具有物理直观性——`silence_threshold: 0.01` 表示约 -40dBFS 的信号电平。

Sources: [barge_in.rs](src/session/barge_in.rs#L88-L104)

### 持续时间判定逻辑

检测器采用"能量阈值 + 持续时间门限"的**类施密特触发器（Schmitt Trigger）机制**，防止短暂噪声误触发：

- 当能量首次超过阈值时，记录 `speech_start_time = Instant::now()`
- 能量持续超过阈值期间，不断检查 `elapsed >= min_speech_duration_ms`
- 一旦满足持续时间条件，触发打断
- 能量回落到阈值以下时，立即重置 `speech_start_time`，取消计时

```rust
pub fn process_audio(&mut self, audio: &[u8]) -> bool {
    let energy = self.calculate_energy(audio);
    if energy > self.config.silence_threshold {
        let now = Instant::now();
        if self.speech_start_time.is_none() {
            self.speech_start_time = Some(now);
            return false;
        }
        let elapsed_ms = self.speech_start_time.unwrap().elapsed().as_millis() as u64;
        if elapsed_ms >= self.config.min_speech_duration_ms {
            return self.handle_speech_detected();
        }
        return false;
    }
    self.speech_start_time = None;
    false
}
```

这种设计的优势在于：只有**持续**的语音活动才能触发打断，短暂的键盘敲击、环境爆音等瞬态噪声即使能量超过阈值，也会在持续时间判定前因能量回落而被过滤掉。

Sources: [barge_in.rs](src/session/barge_in.rs#L35-L56)

### 冷却窗口与防抖

为避免同一语音片段连续触发多次打断，检测器实现了基于 UNIX 时间戳的冷却机制：

```rust
fn handle_speech_detected(&mut self) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;

    if now - self.last_barge_in_time < self.config.cooldown_ms {
        return false;
    }
    self.last_barge_in_time = now;
    // ... 触发回调
}
```

冷却窗口使用 `SystemTime::UNIX_EPOCH` 而非 `Instant`，是因为该时间戳需要与外部系统（如 Socket.IO 事件中的 `timestamp` 字段）对齐。`Instant` 是单调时钟，不适合跨系统时间传递。

Sources: [barge_in.rs](src/session/barge_in.rs#L58-L73)

## 配置参数与物理意义

`BargeInConfig` 定义了四个可配置参数，其默认值经过实际场景调优：

| 参数 | 默认值 | 物理意义 | 调优建议 |
|------|--------|----------|----------|
| `enabled` | `true` | 是否启用打断检测 | 仅在调试或特定场景关闭 |
| `silence_threshold` | `0.01` | 语音/静默判定阈值（归一化能量） | 嘈杂环境适当提高，安静环境可降低 |
| `min_speech_duration_ms` | `100` | 触发打断所需的最短语音持续时间 | 越短响应越快，但误报率上升 |
| `cooldown_ms` | `1000` | 两次打断间的最小间隔 | 防止同一句话触发多次打断 |

**阈值选择原理**：`0.01` 的归一化能量对应约 -40dBFS。在 16-bit PCM 中，这相当于 RMS 值约 327（样本值），对于正常语音（通常占满量程的 10%~30%，即 0.1~0.3 归一化值）而言有充足的余量，同时高于一般环境噪声基底。

Sources: [barge_in.rs](src/session/barge_in.rs#L10-L25)

## 生命周期管理与状态转换

BargeInDetector 具有明确的生命周期状态：`Inactive`（默认）→ `Active`（AI 说话时）→ `Inactive`（打断触发或 AI 说完）。状态转换由 VoiceSession 的 TTS 生命周期事件驱动。

### 激活与停用时机

| 触发条件 | 调用方法 | 说明 |
|----------|----------|------|
| TTS 开始合成首句 | `barge_in.activate()` | AI 开始说话，开启打断监听 |
| 打断成功触发 | `barge_in.deactivate()` | 用户已取得话权，停止检测 |
| TTS 会话完成 | `barge_in.deactivate()` | AI 说完，回到空闲状态 |
| 重置会话 | `barge_in.reset()` | 清理所有状态 |

```rust
// AI 开始说话时激活
if self.is_full_duplex {
    self.barge_in.activate();
}

// 打断触发后停用
pub async fn handle_barge_in(&mut self) -> ProviderResult<()> {
    self.barge_in.deactivate();
    // ... 其他处理
}

// TTS 会话结束时停用
pub fn on_tts_session_done(&mut self) {
    if self.is_full_duplex {
        self.barge_in.deactivate();
    }
}
```

Sources: [voice_session.rs](src/session/voice_session.rs#L505-L511), [voice_session.rs](src/session/voice_session.rs#L347-L355), [voice_session.rs](src/session/voice_session.rs#L369-L378)

### 与 TTS 停止的级联操作

当打断触发时，`handle_barge_in()` 方法执行以下级联操作：

1. **停止 TTS Provider**：调用 `tts_provider.stop().await`，立即切断 AI 语音输出
2. **清空 TTS 缓冲**：`self.tts_buffer.clear()` 和 `self.tts_send_index = 0`，丢弃待合成的文本
3. **切换会话状态**：`self.status = LISTENING`，告知上层应用当前处于听态
4. **通知话轮管理器**：`self.turn_manager.handle_barge_in()` 更新话轮状态并记录中断指标
5. **停用检测器**：`self.barge_in.deactivate()` 防止重复触发

```rust
pub async fn handle_barge_in(&mut self) -> ProviderResult<()> {
    self.tts_provider.stop().await?;
    self.tts_buffer.clear();
    self.tts_send_index = 0;
    self.status = LISTENING;
    self.turn_manager.handle_barge_in();
    self.barge_in.deactivate();
    Ok(())
}
```

Sources: [voice_session.rs](src/session/voice_session.rs#L347-L355)

## 回调桥接与事件传播

BargeInDetector 内部仅维护一个 `on_barge_in` 回调槽位。在 VoiceSession 初始化时，通过 `setup_barge_in_callbacks()` 设置内部调试日志；在 `wire_full_duplex_callbacks()` 阶段，将外部注册的多个回调（如 Socket.IO emit）桥接到检测器。

### 回调注册的两阶段设计

```mermaid
sequenceDiagram
    participant S as SessionManager
    participant V as VoiceSession
    participant B as BargeInDetector
    
    S->>V: on_barge_in_detected(cb1)
    S->>V: on_barge_in_detected(cb2)
    Note over V: 回调暂存于 Vec
    
    S->>V: wire_full_duplex_callbacks()
    V->>V: drain 所有 on_barge_in_detected
    V->>B: on_barge_in(统一回调)
    
    Note over B: 触发时
    B-->>V: 执行统一回调
    V->>V: 遍历 cb1, cb2...
```

这种设计的优势在于：BargeInDetector 保持极简接口（仅一个回调），而 VoiceSession 负责管理多播语义。`wire_full_duplex_callbacks()` 确保了全双工组件的回调注册时机可控，避免在回调尚未注册完成前就开始检测。

Sources: [voice_session.rs](src/session/voice_session.rs#L178-L205), [voice_session.rs](src/session/voice_session.rs#L247-L266)

### Socket.IO 事件输出

当打断触发时，SessionManager 注册的回调会向客户端发送两个事件：

| 事件名 | 字段 | 说明 |
|--------|------|------|
| `barge_in_detected` | `sessionId`, `timestamp` | 通知客户端检测到打断意图 |
| `audio_stopped` | `sessionId`, `remainingSentences: 0` | 告知客户端音频已停止，无剩余句子 |

```rust
guard.on_barge_in_detected(Box::new(move |_sid, timestamp| {
    socket.emit("barge_in_detected", &json!({
        "sessionId": _sid,
        "timestamp": timestamp,
    })).ok();
    socket.emit("audio_stopped", &json!({
        "sessionId": _sid,
        "remainingSentences": 0,
    })).ok();
}));
```

Sources: [mod.rs](src/session/mod.rs#L247-L274)

## 性能特征与优化考量

### 计算复杂度分析

BargeInDetector 的每次 `process_audio` 调用包含以下计算：

1. **字节到样本转换**：O(n/2)，n 为音频字节数
2. **平方和累加**：O(n/2)
3. **除法/开方**：O(1)
4. **时间检查**：O(1)

总体复杂度为 **O(n)**，其中 n 为音频帧字节数。对于常见的 20ms/16kHz/16bit 音频帧（640 字节），每次调用约处理 320 个样本，在现代 CPU 上的耗时可忽略不计（< 1μs）。

### 与 ASR 并行检测的优势

与依赖 ASR 文本结果的打断方式相比，能量检测具有显著的低延迟优势：

| 方案 | 典型延迟 | 依赖条件 |
|------|----------|----------|
| ASR 文本打断 | 200-500ms | 需要 ASR 引擎返回文本 |
| 能量检测（本方案） | 100ms + 网络延迟 | 仅需原始音频 |

`min_speech_duration_ms: 100` 意味着用户开始说话后 100ms 即可触发打断，而 ASR 通常需要收集 200-500ms 的音频才能产生可靠的文本结果。这种低延迟特性对于需要快速响应的用户体验至关重要。

Sources: [barge_in.rs](src/session/barge_in.rs#L18-L20)

### 局限性与改进方向

当前实现存在以下局限性：

1. **无频率分析**：仅基于时域 RMS 能量，无法区分用户语音与背景音乐、AI 语音回授。引入频域特征（如基频检测）可进一步提升准确率。

2. **固定阈值**：`silence_threshold` 为固定值，在动态变化的噪声环境中可能不够鲁棒。可引入自适应阈值算法（如基于噪声基底估计的 VAD）。

3. **单声道假设**：代码未处理多声道音频，若输入为立体声，`chunks_exact(2)` 会错误地将左右声道样本混合解析。

4. **无增益控制**：未对输入音频进行 AGC（自动增益控制），在输入音量波动较大时检测稳定性下降。

## 与其他模块的关联阅读

- **全双工模式启用**：了解如何开启 `is_full_duplex` 以激活 Barge-in 检测，请参阅 [全双工模式启用与回调桥接](10-quan-shuang-gong-mo-shi-qi-yong-yu-hui-diao-qiao-jie-wire_full_duplex_callbacks)。
- **话轮管理**：打断后的状态转换由 TurnTakingManager 处理，详细机制请参阅 [TurnTakingManager：话轮状态转换与中断指标追踪](12-turntakingmanager-hua-lun-zhuang-tai-zhuan-huan-yu-zhong-duan-zhi-biao-zhui-zong)。
- **ASR 自动静默检测**：了解用户说完后如何自动触发 ASR 结束，请参阅 [ASR 自动静默端点检测](13-asr-zi-dong-jing-mo-duan-dian-jian-ce-stable_interim_count-ji-zhi)。