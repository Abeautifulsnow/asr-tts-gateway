## 机制概述

**`stable_interim_count`** 是 SIME 语音服务中实现 ASR（自动语音识别）自动静默端点检测（Auto Endpoint Detection）的核心状态机变量。该机制通过监测 ASR 引擎返回的流式中间结果（interim results）的稳定性，智能判断用户发言是否结束，从而自动触发 ASR 会话终结与后续 TTS 合成流程。

在传统的语音交互模式中，客户端需要显式发送 `asr-end` 事件来标记用户发言结束。而 `stable_interim_count` 机制使得服务端能够**自主检测发言停顿**，无需客户端干预即可自动完成识别会话的收尾，显著提升了全双工语音交互的流畅度与用户体验。

### 核心设计思想

该机制基于一个关键观察：当 ASR 引擎连续多次返回**完全相同的 interim 文本**时，极大概率意味着说话人已经停止发言，当前识别结果已趋于稳定。此时，系统可以安全地将该结果视为最终结果，并触发下游的 LLM 推理与 TTS 合成。

| 特性 | 说明 |
|------|------|
| **触发条件** | 连续 `N` 次收到完全相同的 interim 文本 |
| **默认阈值** | `SILENCE_STABLE_THRESHOLD = 3` |
| **作用域** | 单个 `VoiceSession` 实例内部 |
| **线程安全** | 通过 `VoiceSession` 的 Mutex 保护 |
| **回调机制** | 触发 `on_auto_asr_end` 回调链 |

Sources: [voice_session.rs](src/session/voice_session.rs#L13-L14), [voice_session.rs](src/session/voice_session.rs#L78-L79)

---

## 核心数据结构与状态变量

### `VoiceSession` 中的相关字段

```rust
pub struct VoiceSession {
    // ASR 状态追踪
    is_asr_active: bool,
    asr_session_started: bool,

    // ASR 自动静默检测
    last_interim_text: String,      // 上一次 interim 文本
    stable_interim_count: u32,      // 连续相同次数计数器
    asr_end_at: Option<std::time::Instant>,
    
    // 事件回调
    on_auto_asr_end: Vec<AutoAsrEndCb>,
}
```

### 关键常量

```rust
/// 自动静默检测阈值：连续 N 次相同 interim 文本则触发 auto-endpoint
const SILENCE_STABLE_THRESHOLD: u32 = 3;
```

Sources: [voice_session.rs](src/session/voice_session.rs#L46-L95), [voice_session.rs](src/session/voice_session.rs#L13-L14)

---

## 状态机与生命周期

### 状态转换图

```mermaid
stateDiagram-v2
    [*] --> IDLE: VoiceSession::new()
    IDLE --> LISTENING: start_asr()
    LISTENING --> LISTENING: interim text 变化 (stable_interim_count=0)
    LISTENING --> LISTENING: interim 相同但<N (stable_interim_count++)
    LISTENING --> PROCESSING: 连续3次相同 interim → on_auto_asr_end
    PROCESSING --> IDLE: end_session() 完成
    LISTENING --> PROCESSING: 手动 asr-end / end_asr()
```

### 计数器重置时机

`stable_interim_count` 在以下场景会被重置为 `0`：

1. **新 ASR 会话启动时**：`start_asr()` 方法内显式重置
2. **interim 文本发生变化时**：检测到新的文本内容
3. **自动静默检测触发后**：达到阈值触发回调时重置

Sources: [voice_session.rs](src/session/voice_session.rs#L274-L281)

---

## 阈值触发逻辑详解

### `handle_asr_interim` 方法实现

```rust
/// 处理 ASR interim 结果：稳定性检测 + transcription 回调
pub fn handle_asr_interim(&mut self, text: &str) {
    // 通知 transcription 回调（interim）
    for cb in &self.on_transcription {
        cb(&self.session_id, text, Some("zh"), false);
    }

    // 自动静默检测
    if text == self.last_interim_text {
        self.stable_interim_count += 1;
        if self.stable_interim_count >= SILENCE_STABLE_THRESHOLD {
            tracing::info!(
                "[{}] Auto-endpoint detected ({} consecutive stable interims)",
                self.session_id,
                self.stable_interim_count
            );
            for cb in &self.on_auto_asr_end {
                cb(&self.session_id);
            }
            self.stable_interim_count = 0;
        }
    } else {
        self.stable_interim_count = 0;
        self.last_interim_text = text.to_string();
    }
}
```

### 触发条件分析

| 场景 | `last_interim_text` | `stable_interim_count` | 行为 |
|------|---------------------|------------------------|------|
| 首次收到 "你好" | "" → "你好" | 0 → 0 | 更新文本，计数器保持0 |
| 再次收到 "你好" | "你好" | 0 → 1 | 计数器递增 |
| 第三次收到 "你好" | "你好" | 1 → 2 | 计数器递增 |
| 第四次收到 "你好" | "你好" | 2 → 3 ≥ threshold | **触发 `on_auto_asr_end`** |
| 收到 "世界" | "你好" → "世界" | 3 → 0 | 重置计数器，更新文本 |

Sources: [voice_session.rs](src/session/voice_session.rs#L379-L404)

---

## 回调注册与端到端处理

### `on_auto_asr_end` 回调注册

在 `SessionManager::create_session` 中，`on_auto_asr_end` 回调被注册为自动静默检测触发后的核心处理逻辑：

```rust
guard.on_auto_asr_end(Box::new(move |sid| {
    // ... 异步闭包，通过 spawn_logged 在后台执行
    spawn_logged("session_auto_asr_end", async move {
        let asr = {
            let mut guard = session.lock().await;
            if !guard.is_asr_session_started() {
                return;  // 防御性检查：未启动则跳过
            }
            guard.end_asr();          // 标记 ASR 结束
            guard.asr_provider()      // 获取 ASR provider 进行终结
        };

        let result = asr.end_session().await;  // 发送 session.finish，等待 final 结果
        // ... 通过 Socket.IO 向客户端 emit 结果
    });
}));
```

### 端到端事件序列

```mermaid
sequenceDiagram
    participant C as 客户端
    participant SM as SessionManager
    participant VS as VoiceSession
    participant AP as AliyunAsrProvider
    participant Ali as 阿里云 ASR

    C->>SM: asr-start
    SM->>AP: start_session()
    AP->>Ali: WebSocket 连接 + session.update
    
    loop 音频流式传输
        C->>SM: asr-audio (binary)
        SM->>AP: send_audio()
        AP->>Ali: input_audio_buffer.append
    end
    
    loop ASR 实时识别
        Ali-->>AP: interim: "你好"
        AP-->>SM: on_interim("你好")
        SM->>VS: handle_asr_interim("你好")
        Note over VS: stable_interim_count = 0 → 1
        
        Ali-->>AP: interim: "你好"
        AP-->>SM: on_interim("你好")
        SM->>VS: handle_asr_interim("你好")
        Note over VS: stable_interim_count = 1 → 2
        
        Ali-->>AP: interim: "你好"
        AP-->>SM: on_interim("你好")
        SM->>VS: handle_asr_interim("你好")
        Note over VS: stable_interim_count = 2 → 3 ≥ threshold
    end
    
    VS-->>SM: on_auto_asr_end 回调触发
    SM->>VS: end_asr()
    SM->>AP: end_session()
    AP->>Ali: session.finish
    Ali-->>AP: completed: "你好"
    AP-->>SM: AsrResult { text: "你好" }
    
    SM->>C: emit "transcription" (isFinal=true)
    SM->>C: emit "asr-auto-ended"
```

Sources: [session/mod.rs](src/session/mod.rs#L412-L465)

---

## 与 Provider 层的交互

### `AsrProvider` Trait 中的 `on_interim` 方法

`stable_interim_count` 机制的有效运行依赖于 ASR Provider 对流式 interim 结果的持续推送。`AsrProvider` trait 定义了 `on_interim` 回调接口：

```rust
#[async_trait]
pub trait AsrProvider: Send + Sync {
    async fn on_interim(
        &self,
        _callback: Box<dyn Fn(String) + Send + Sync>
    ) -> ProviderResult<()>;
    // ...
}
```

### `AliyunAsrProvider` 中的实现

在 `AliyunAsrProvider` 的后台读取 task 中，当收到 `conversation.item.input_audio_transcription.text` 事件时，interim 回调被触发：

```rust
"conversation.item.input_audio_transcription.text" => {
    let interim = event["transcript"]
        .as_str()
        .or_else(|| event["text"].as_str())
        .unwrap_or("")
        .to_string();
    tracing::debug!("ASR interim: \"{interim}\"");
    let cb_guard = interim_cb.lock().await;
    if let Some(cb) = cb_guard.as_ref() {
        cb(interim);  // 触发 VoiceSession::handle_asr_interim
    }
}
```

Sources: [providers/mod.rs](src/providers/mod.rs#L182-L184), [providers/aliyun_asr.rs](src/providers/aliyun_asr.rs#L207-L219)

---

## 与全双工模式的关系

`stable_interim_count` 机制与全双工交互模式紧密协作：

| 组件 | 交互关系 |
|------|----------|
| **Barge-in** | 用户打断时，barge-in 检测优先于静默检测，会重置 ASR 状态 |
| **TurnTakingManager** | `start_asr()` 时通知 `on_user_speech_start()`，`set_asr_result()` 时通知 `on_user_speech_end()` |
| **TTS Pipeline** | 自动静默检测触发后，最终 transcription 结果进入 LLM → TTS 合成链路 |

在全双工模式下，自动静默检测避免了用户需要手动点击"停止说话"的操作，实现了真正的"说完即走"体验。

Sources: [voice_session.rs](src/session/voice_session.rs#L274-L285), [voice_session.rs](src/session/voice_session.rs#L340-L348)

---

## 设计优势与局限性

### 优势

1. **零客户端干预**：服务端自主判断发言结束，客户端无需维护复杂的端点检测逻辑
2. **实时性强**：基于流式 interim 结果，延迟低至 1-2 个 interim 周期
3. **与 Provider 解耦**：`stable_interim_count` 逻辑完全在 `VoiceSession` 中实现，不同 ASR Provider 仅需提供 `on_interim` 回调

### 局限性

1. **固定阈值**：`SILENCE_STABLE_THRESHOLD = 3` 为编译期常量，无法根据场景动态调整
2. **文本完全匹配**：仅支持完全相同的字符串匹配，对微小差异（如标点变化）敏感
3. **依赖 ASR 引擎的 interim 质量**：若 ASR 引擎 interim 结果不稳定，可能导致过早或延迟触发

Sources: [voice_session.rs](src/session/voice_session.rs#L13-L14)

---

## 相关页面导航

- 前置阅读：[VoiceSession：单连接状态机与 ASR/TTS 生命周期编排](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai)
- 前置阅读：[SessionManager：并发控制、分片锁与空闲回收机制](7-sessionmanager-bing-fa-kong-zhi-fen-pian-suo-yu-kong-xian-hui-shou-ji-zhi)
- 相关机制：[Barge-in 打断检测器：RMS 能量计算与语音持续时间判定](11-barge-in-da-duan-jian-ce-qi-rms-neng-liang-ji-suan-yu-yu-yin-chi-xu-shi-jian-pan-ding)
- 相关机制：[TurnTakingManager：话轮状态转换与中断指标追踪](12-turntakingmanager-hua-lun-zhuang-tai-zhuan-huan-yu-zhong-duan-zhi-biao-zhui-zong)
- Provider 实现：[阿里云 ASR：WebSocket 流式识别与后台读取 task 架构](20-a-li-yun-asr-websocket-liu-shi-shi-bie-yu-hou-tai-du-qu-task-jia-gou)