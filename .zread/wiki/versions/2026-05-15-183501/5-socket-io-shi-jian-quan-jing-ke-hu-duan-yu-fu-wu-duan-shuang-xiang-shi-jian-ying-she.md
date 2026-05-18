本文档是对 `/audio` 命名空间下全部 Socket.IO 事件的**全景式拆解**，目标是让中级开发者在不阅读源码的前提下，能够完整理解：**前端发什么事件会触发后端什么动作、后端在什么时机会向前端推送什么数据、以及事件之间如何形成闭环**。所有结论均直接映射到 `src/socket/audio.rs` 与 `src/session/mod.rs` 的实现代码。

---

## 一、命名空间与连接模型

服务在 `main.rs` 中通过 `socketioxide` 注册 `/audio` 命名空间。每个客户端连接建立时，都会执行一次 `handle_connection`，为该 Socket 实例注册全部事件处理器。这意味着**事件作用域是 per-connection 的**，同一浏览器标签页的多次 `socket.emit` 共享同一套 handler 闭包。

```rust
io.ns("/audio", move |socket: SocketRef| {
    let sm = sm.clone();
    async move {
        socket::audio::handle_connection(socket, sm).await;
    }
});
```
Sources: [main.rs](src/main.rs#L280-L285)

事件分发遵循 **"客户端 → Socket.IO Gateway → SessionManager → VoiceSession → Provider → 回调 emit → 客户端"** 的完整回路。以下按功能域分类展开。

---

## 二、会话生命周期事件

会话生命周期管理语音交互的"开始"与"结束"，是所有其他事件的上下文基础。

### 2.1 客户端 → 服务端：`session.start`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 可选，空则使用 Socket ID 作为默认值 |
| `userId` | `string` | 可选，默认 `"anonymous"` |
| `voice` | `string` | 可选，默认 `"vivian"` |
| `instructions` | `string` | 可选，TTS 语音风格描述 |
| `language` | `string` | 可选，默认 `"Auto"` |
| `taskType` | `string` | 可选，`"CustomVoice"` / `"VoiceDesign"` / `"Base"` |
| `refAudio` / `refText` | `string` | 可选，声音克隆参考音频与文本 |

服务端收到后，调用 `SessionManager::create_session`，执行以下原子操作：
1. 通过 `ProviderFactory` 创建**该 session 独占的 ASR + TTS provider 实例**
2. 为 TTS provider 注册四个回调：`on_audio_chunk` → `audio_chunk`、`on_sentence_done` → `audio_done`、`on_session_done` → `session.done`、`on_error` → `error`
3. 为 VoiceSession 注册六个回调：`on_transcription`、`on_turn_state_change`、`on_barge_in_detected`、`on_audio_start`、`on_llm_stream`、`on_auto_asr_end`
4. 为 ASR provider 注册 `on_interim`（桥接到自动静默检测）和 `on_error` 回调
5. 预连接 ASR 与 TTS provider，减少首次交互延迟
6. 调用 `wire_full_duplex_callbacks` 桥接内部状态机与外部回调

Sources: [src/socket/audio.rs](src/socket/audio.rs#L14-L55), [src/session/mod.rs](src/session/mod.rs#L80-L300)

### 2.2 服务端 → 客户端：`session.started`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 创建的 session ID |
| `fullDuplexAvailable` | `bool` | 固定为 `true` |
| `fullDuplexEnabled` | `bool` | 固定为 `false`（需显式 enable） |
| `capabilities.bargeIn` | `bool` | `true` |
| `capabilities.turnTaking` | `bool` | `true` |
| `capabilities.latencyTracking` | `bool` | `true` |

Sources: [src/socket/audio.rs](src/socket/audio.rs#L43-L52)

### 2.3 客户端 → 服务端：`session.end`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 要结束的 session ID |

服务端调用 `SessionManager::destroy_session`，清理该 session 的 ASR/TTS provider 资源，并从 `socket_sessions` 映射中移除。

### 2.4 服务端 → 客户端：`session.ended`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 已结束的 session ID |

Sources: [src/socket/audio.rs](src/socket/audio.rs#L59-L72)

---

## 三、ASR（自动语音识别）事件流

ASR 事件流支持**流式识别**（vLLM batch 模式暂存后批量识别，阿里云 WebSocket 模式实时流式）与**批量识别**（fallback）两种路径。

### 3.1 客户端 → 服务端：`asr-start`

启动 ASR 识别会话。服务端：
- 调用 `VoiceSession::start_asr()` 重置 ASR 状态（`is_asr_active=true`, `asr_session_started=false`, `status=LISTENING`）
- 调用 `asr_provider.start_session(session_id)` 初始化 provider 连接
- 设置 `asr_session_started = true`，后续 `asr-audio` 事件将直接转发到 provider

### 3.2 服务端 → 客户端：`asr-ready`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |
| `mode` | `string` | 固定为 `"batch"`（兼容标识）|

Sources: [src/socket/audio.rs](src/socket/audio.rs#L87-L96)

### 3.3 客户端 → 服务端：`asr-audio`

**二进制事件**，支持三种 payload 格式：
- `socket.emit('asr-audio', { sessionId }, audioBuffer)` — JSON + binary tuple
- `socket.emit('asr-audio', { sessionId, audio })` — JSON object with bytes
- `socket.emit('asr-audio', { sessionId, audio: "base64..." })` — base64 encoded

服务端通过 `AsrAudioPayload` 枚举统一解析。音频数据**同时写入 session 本地缓冲**（用于未 start_session 时的 fallback 批量识别）和**转发到 ASR provider**（如果 `asr_session_started=true`）。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L97-L130)

### 3.4 客户端 → 服务端：`asr-end`

结束 ASR 识别。服务端执行 `finish_asr_for_session`：
1. 获取 session 锁，取出 `asr_audio_buffer` 和 `asr_session_started` 状态
2. 如果 `asr_session_started=true`，调用 `asr.end_session()`（流式模式，等待最终识别结果）
3. 否则如果音频缓冲非空，调用 `asr.recognize()`（批量模式）
4. 空音频则返回空结果
5. 无论成功失败，都 emit `asr-closed`

### 3.5 服务端 → 客户端：`transcription`（ASR final）

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |
| `text` | `string` | 识别文本 |
| `language` | `string` | 检测到的语言 |
| `isFinal` | `bool` | 固定为 `true` |

识别成功后，调用 `VoiceSession::set_asr_result()` 计算 ASR 延迟并触发话轮状态转换。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L140-L163)

### 3.6 服务端 → 客户端：`asr-closed`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |

无论识别成功或失败都会发送，表示 ASR 会话已关闭。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L165-L174)

### 3.7 服务端 → 客户端：`asr-auto-ended`（全双工模式）

当 ASR 自动静默检测（`stable_interim_count >= 3`）触发时，自动结束 ASR 会话后发送。

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |

Sources: [src/session/mod.rs](src/session/mod.rs#L420-L460)

---

## 四、TTS（文本转语音）事件流

TTS 事件流分为**单句合成**、**流式文本合成**和**完整文本朗读**三种模式。

### 4.1 客户端 → 服务端：`synthesize`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 目标 session |
| `text` | `string` | 要合成的文本 |
| `sentenceId` | `number` | 句子 ID，用于客户端音频对齐 |

服务端调用 `VoiceSession::synthesize()`，内部执行：
1. `sanitize_text_for_tts()` 清洗文本（移除 Markdown、emoji、规范化标点）
2. `tts_provider.start_sentence(sentence_id, clean_text)`
3. `tts_provider.end_sentence()`
4. `tts_provider.finish_input()`（标记输入完成）

TTS provider 的 `on_audio_chunk` 回调会自动 emit `audio_chunk`，`on_sentence_done` 回调会自动 emit `audio_done`。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L175-L210)

### 4.2 服务端 → 客户端：`audio_chunk`

**二进制事件**，`Bytes` 字段会被 socketioxide 自动作为二进制附件发送。

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |
| `sentenceId` | `number` | 所属句子 ID |
| `audio` | `Bytes` | PCM 音频数据（二进制附件）|

Sources: [src/socket/mod.rs](src/socket/mod.rs#L45-L54)

### 4.3 服务端 → 客户端：`audio_start`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |
| `sentenceId` | `number` | 开始播放的句子 ID |

在 `VoiceSession::synthesize_sentence()` 中，调用 `tts_provider.start_sentence()` 之前触发。

Sources: [src/session/mod.rs](src/session/mod.rs#L340-L360)

### 4.4 服务端 → 客户端：`audio_done`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |
| `sentenceId` | `number` | 完成播放的句子 ID |

由 TTS provider 的 `on_sentence_done` 回调触发。

Sources: [src/session/mod.rs](src/session/mod.rs#L110-L140)

### 4.5 客户端 → 服务端：`stop-synthesis`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 目标 session |

调用 `VoiceSession::stop_synthesis()`，停止当前 TTS 输出并清理状态。

### 4.6 服务端 → 客户端：`audio_stopped`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |
| `remainingSentences` | `number` | 剩余未播放句子数（固定为 0）|

Sources: [src/socket/audio.rs](src/socket/audio.rs#L211-L240)

### 4.7 客户端 → 服务端：`tts-text-chunk`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 目标 session |
| `text` | `string` | 流式文本片段 |

服务端调用 `VoiceSession::feed_text_chunk()`，内部按句子边界切分文本（`find_sentence_boundary`），满足最小长度条件后触发 `synthesize_sentence()`。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L241-L280)

### 4.8 客户端 → 服务端：`tts-text-end`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 目标 session |

冲刷 `tts_buffer` 中剩余文本，调用 `flush_text()` 完成最后一句合成。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L281-L310)

### 4.9 客户端 → 服务端：`tts-speak-text`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 目标 session |
| `text` | `string` | 完整文本 |

先 `stop_synthesis()` 清理状态，然后 `feed_text_chunk()` + `flush_text()` 完成整段文本朗读。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L311-L360)

### 4.10 服务端 → 客户端：`session.done`

TTS provider 的 `on_session_done` 回调触发，表示整轮 TTS 输出完成。

Sources: [src/session/mod.rs](src/session/mod.rs#L141-L180)

---

## 五、全双工模式事件

全双工模式启用后，ASR 与 TTS 可并行运行，支持打断检测与话轮管理。

### 5.1 客户端 → 服务端：`full-duplex.enable`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 目标 session |

调用 `VoiceSession::enable_full_duplex()` 设置 `is_full_duplex = true`。

### 5.2 服务端 → 客户端：`full-duplex.enabled`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |

Sources: [src/socket/audio.rs](src/socket/audio.rs#L361-L390)

### 5.3 服务端 → 客户端：`turn_state`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |
| `status` | `string` | `idle` / `listening` / `processing` / `speaking` |
| `currentTurn` | `string` | `user` / `ai` / `null` |
| `isInterrupted` | `bool` | 是否被打断 |

由 `TurnTakingManager` 状态变化触发。

Sources: [src/session/mod.rs](src/session/mod.rs#L260-L290)

### 5.4 服务端 → 客户端：`barge_in_detected`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |
| `timestamp` | `number` | 打断检测时间戳（Unix 毫秒）|

触发后同时发送 `audio_stopped`（`remainingSentences: 0`）。

Sources: [src/session/mod.rs](src/session/mod.rs#L291-L320)

### 5.5 服务端 → 客户端：`llm_stream`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |
| `text` | `string` | 当前流式文本片段 |
| `isComplete` | `bool` | 是否完成 |

在 `feed_text_chunk()`（`isComplete=false`）和 `flush_text()`（`isComplete=true`）中触发。

Sources: [src/session/mod.rs](src/session/mod.rs#L361-L390)

---

## 六、诊断与监控事件

### 6.1 客户端 → 服务端：`session.metrics`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 目标 session |

### 6.2 服务端 → 客户端：`session.metrics`

| 字段 | 类型 | 说明 |
|---|---|---|
| `sessionId` | `string` | 当前 session |
| `latency` | `object` | `{ asrLatencyMs, llmFirstTokenLatencyMs, ttsFirstChunkLatencyMs, totalResponseLatencyMs }` |
| `turnTaking` | `object` | `{ totalTurns, interruptCount, avgUserTurnDuration, avgAiTurnDuration }` |
| `state` | `object` | `{ status, currentTurn, isInterrupted }` |

Sources: [src/socket/audio.rs](src/socket/audio.rs#L391-L420)

---

## 七、错误事件

### 7.1 服务端 → 客户端：`error`

统一错误格式：

| 字段 | 类型 | 说明 |
|---|---|---|
| `code` | `string` | 错误码（如 `SESSION_NOT_FOUND`、`PROVIDER_ERROR`、`INVALID_PAYLOAD`）|
| `message` | `string` | 错误描述 |

错误码定义见 `src/error.rs` 中 `SocketError` 结构。Provider 错误通过 `emit_provider_error` 自动映射，Session 级别错误通过 `emit_error` 发送。

Sources: [src/socket/audio.rs](src/socket/audio.rs#L540-L555), [src/error.rs](src/error.rs#L40-L55)

---

## 八、事件映射总览表

| 方向 | 事件名 | 触发条件 | 关键 payload |
|---|---|---|---|
| C→S | `session.start` | 初始化语音会话 | `sessionId`, `voice`, `language`... |
| S→C | `session.started` | 会话创建成功 | `sessionId`, `capabilities` |
| C→S | `session.end` | 结束会话 | `sessionId` |
| S→C | `session.ended` | 会话销毁完成 | `sessionId` |
| C→S | `asr-start` | 开始语音识别 | `sessionId` |
| S→C | `asr-ready` | ASR provider 就绪 | `sessionId`, `mode` |
| C→S | `asr-audio` | 发送音频数据 | `{ sessionId }` + binary |
| C→S | `asr-end` | 结束语音输入 | `sessionId` |
| S→C | `transcription` | ASR 识别完成 | `sessionId`, `text`, `isFinal` |
| S→C | `asr-closed` | ASR 会话关闭 | `sessionId` |
| S→C | `asr-auto-ended` | 自动静默检测触发 | `sessionId` |
| C→S | `synthesize` | 合成单句 | `sessionId`, `text`, `sentenceId` |
| S→C | `audio_chunk` | TTS 音频输出 | `sessionId`, `sentenceId`, `audio` |
| S→C | `audio_start` | 句子开始合成 | `sessionId`, `sentenceId` |
| S→C | `audio_done` | 句子合成完成 | `sessionId`, `sentenceId` |
| C→S | `stop-synthesis` | 停止合成 | `sessionId` |
| S→C | `audio_stopped` | 合成已停止 | `sessionId`, `remainingSentences` |
| C→S | `tts-text-chunk` | 流式文本输入 | `sessionId`, `text` |
| C→S | `tts-text-end` | 文本流结束 | `sessionId` |
| C→S | `tts-speak-text` | 朗读完整文本 | `sessionId`, `text` |
| S→C | `session.done` | 整轮 TTS 完成 | `sessionId` |
| C→S | `full-duplex.enable` | 启用全双工 | `sessionId` |
| S→C | `full-duplex.enabled` | 全双工已启用 | `sessionId` |
| S→C | `turn_state` | 话轮状态变化 | `sessionId`, `status`, `currentTurn` |
| S→C | `barge_in_detected` | 打断检测触发 | `sessionId`, `timestamp` |
| S→C | `llm_stream` | LLM 流式输出 | `sessionId`, `text`, `isComplete` |
| C→S | `session.metrics` | 查询会话指标 | `sessionId` |
| S→C | `session.metrics` | 返回会话指标 | `sessionId`, `latency`, `turnTaking`, `state` |
| S→C | `error` | 任意错误发生 | `code`, `message` |

---

## 九、阅读延伸

如需深入理解以下主题，请参阅对应文档：

- **[SessionManager：并发控制、分片锁与空闲回收机制](7-sessionmanager-bing-fa-kong-zhi-fen-pian-suo-yu-kong-xian-hui-shou-ji-zhi)** — `create_session` 的分片锁实现细节
- **[VoiceSession：单连接状态机与 ASR/TTS 生命周期编排](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai)** — `start_asr`、`end_asr`、`synthesize_sentence` 等状态转换
- **[全双工模式启用与回调桥接](10-quan-shuang-gong-mo-shi-qi-yong-yu-hui-diao-qiao-jie-wire_full_duplex_callbacks)** — `wire_full_duplex_callbacks` 的内部回调桥接机制
- **[Barge-in 打断检测器：RMS 能量计算与语音持续时间判定](11-barge-in-da-duan-jian-ce-qi-rms-neng-liang-ji-suan-yu-yu-yin-chi-xu-shi-jian-pan-ding)** — `BargeInDetector::process_audio` 的打断判定逻辑
- **[vLLM TTS：WebSocket 持久连接、延迟批量提交与 sentence_id 映射](18-vllm-tts-websocket-chi-jiu-lian-jie-yan-chi-pi-liang-ti-jiao-yu-sentence_id-ying-she)** — `audio_chunk` 和 `audio_done` 的底层触发来源
- **[阿里云 ASR：WebSocket 流式识别与后台读取 task 架构](20-a-li-yun-asr-websocket-liu-shi-shi-bie-yu-hou-tai-du-qu-task-jia-gou)** — `asr-start` 后 vLLM/阿里云两种 provider 的不同处理路径