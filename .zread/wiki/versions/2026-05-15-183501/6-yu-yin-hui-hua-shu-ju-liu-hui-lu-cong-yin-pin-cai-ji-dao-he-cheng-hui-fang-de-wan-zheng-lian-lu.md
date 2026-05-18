本文从**第一原则**出发，剖析 `sime-asr-tts` 项目中语音会话的完整数据流回路——客户端麦克风采集 PCM 音频帧，经 Socket.IO 进入服务端，穿过 ASR 识别、话轮管理、TTS 合成层层转化，最终以音频块回放返回客户端。这条回路不仅是"数据从 A 到 B"的管道，更是一个**带状态的闭环系统**：Barge-in 打断可在任何时刻将回路从"AI 说话"折叠回"用户说话"，而延迟指标在每个关键转折点被精确捕获。

## 回路全景：七阶段数据流架构

在深入每个阶段之前，先建立对整条回路的宏观认知。下面的 Mermaid 时序图展示了从音频采集到合成回放的完整数据流路径，标注了每个关键节点的事件名、数据载体和状态转换。

> **前置说明**：图中实线箭头表示同步/异步数据流，虚线箭头表示回调驱动的 emit 回路。橙色标注为全双工增强路径，仅在 `full-duplex.enable` 后激活。

```mermaid
sequenceDiagram
    participant Client as 客户端
    participant Socket as Socket.IO Handler
    participant Session as VoiceSession (Mutex)
    participant TurnMgr as TurnTakingManager
    participant BargeIn as BargeInDetector
    participant ASR as AsrProvider
    participant TTS as TtsProvider

    Note over Client,Session: ── Phase 1: 会话建立 ──
    Client->>Socket: session.start {sessionId, voice, language...}
    Socket->>Session: create_session → VoiceSession::new()
    Session-->>ASR: configure(AsrSessionConfig)
    Session-->>TTS: configure(TtsSessionConfig)
    Session-->>ASR: preconnect()
    Session-->>TTS: preconnect()
    Socket-->>Client: session.started + capabilities

    Note over Client,Session: ── Phase 2: ASR 流式识别启动 ──
    Client->>Socket: asr-start {sessionId}
    Socket->>Session: start_asr() → status=LISTENING
    Session-->>TurnMgr: on_user_speech_start() [全双工]
    Session-->>ASR: start_session(sessionId)
    Socket-->>Client: asr-ready {mode}

    Note over Client,Session: ── Phase 3: 音频流传输 ──
    loop 每帧音频
        Client->>Socket: asr-audio {sessionId, audioBuffer}
        Socket->>Session: append_audio(audio)
        Session-->>BargeIn: process_audio(audio) [全双工·AI说话时]
        Session-->>ASR: send_audio(audio)
    end

    Note over Client,TTS: ── Barge-in 打断回路 [全双工] ──
    BargeIn-->>Session: on_barge_action → handle_barge_in()
    Session-->>TTS: stop() → 清空缓冲
    Session-->>TurnMgr: handle_barge_in()
    Socket-->>Client: barge_in_detected + audio_stopped

    Note over Client,Session: ── Phase 4: ASR 结束与识别 ──
    Client->>Socket: asr-end {sessionId} [或 auto-endpoint]
    Socket->>Session: end_asr() → status=PROCESSING
    Session-->>TurnMgr: on_user_speech_end() [全双工]
    Socket->>ASR: end_session() / recognize()
    ASR-->>Socket: AsrResult {text, language}
    Socket-->>Client: transcription {isFinal:true}
    Socket-->>Client: asr-closed

    Note over Client,TTS: ── Phase 5: TTS 文本流输入 ──
    loop LLM 流式文本
        Client->>Socket: tts-text-chunk {sessionId, text}
        Socket->>Session: feed_text_chunk(text)
        Session-->>Session: tts_buffer += text → take_ready_sentences()
        Session-->>TurnMgr: on_llm_stream [全双工]
        Session-->>TTS: start_sentence(id, clean_text) → end_sentence()
    end
    Client->>Socket: tts-text-end {sessionId}
    Socket->>Session: flush_text() → 冲刷剩余 + finish_input()

    Note over Client,Session: ── Phase 6: TTS 音频回调 ──
    TTS-->>Socket: on_audio_chunk(audio, sentence_id)
    Socket-->>Client: audio_chunk {sessionId, sentenceId, audio}
    TTS-->>Socket: on_sentence_done(sentence_id)
    Socket-->>Client: audio_done {sessionId, sentenceId}
    TTS-->>Socket: on_session_done()
    Session-->>TurnMgr: on_ai_speech_end() [全双工]
    Session-->>BargeIn: deactivate() [全双工]
    Socket-->>Client: session.done {sessionId}
```

Sources: [audio.rs](src/socket/audio.rs#L1-L507), [voice_session.rs](src/session/voice_session.rs#L1-L598), [mod.rs](src/session/mod.rs#L87-L521)

## Phase 1：会话建立——回路的初始化与回调桥接

回路的起点不是音频帧，而是**会话建立事件 `session.start`**。这一阶段完成三件关键事务：创建 VoiceSession 状态机、初始化 per-session ASR/TTS Provider 实例、以及将 Provider 回调桥接到 Socket.IO emit 回路。

**VoiceSession 创建**时，`SessionManager::create_session` 首先通过分片锁 (`acquire_create_lock`) 确保同一 session_id + socket_id 组合的并发创建互斥，然后调用 `ProviderFactory::create_asr()` 和 `create_tts()` 为每个会话生成专属 Provider 实例。这些实例被封装为 `Arc<dyn AsrProvider>` 和 `Arc<dyn TtsProvider>`，意味着每个 VoiceSession 持有独立的 ASR/TTS 连接——这是实现全双工并行的基础条件。创建后，`VoiceSession::new` 会立即调用 `asr_provider.configure()` 和 `tts_provider.configure()` 传入语言、采样率、voice 等会话参数，并执行 `preconnect()` 预建立连接。

**回调桥接**是本阶段最精巧的设计。`SessionManager::create_session` 在 VoiceSession 创建后，依次注册七组回调：TTS 的 `on_audio_chunk`、`on_sentence_done`、`on_session_done`、`on_error`；ASR 的 `on_interim`、`on_error`；以及 VoiceSession 自身的 `on_transcription`、`on_turn_state_change`、`on_barge_in_detected`、`on_auto_asr_end`、`on_audio_start`、`on_llm_stream`、`on_barge_action`。每组回调的核心模式一致：从 VoiceSession 的 `Arc<Mutex>` 中获取 Provider/状态，将结果通过 `io.of("/audio")` → `parse_socket_id` → `ns.get_socket(sid)` 定位到客户端 Socket，然后 `socket.emit()` 推送事件。最后一行 `guard.wire_full_duplex_callbacks()` 将 TurnTakingManager 和 BargeInDetector 的内部事件连接到已注册的外部回调，形成**双层回调拓扑**：内层是状态机驱动，外层是 Socket.IO emit 驱动。

客户端收到的 `session.started` 事件携带能力声明 `capabilities: {bargeIn: true, turnTaking: true, latencyTracking: true}`，客户端据此决定是否启用全双工模式。

Sources: [mod.rs](src/session/mod.rs#L87-L521), [voice_session.rs](src/session/voice_session.rs#L98-L169), [mod.rs](src/providers/mod.rs#L247-L317)

## Phase 2 & 3：音频采集与流式传输——从麦克风到 ASR 的数据管道

ASR 流式识别分为两步启动。客户端先发送 `asr-start`，Socket handler 调用 `VoiceSession::start_asr()` 将状态设为 `LISTENING`、清空音频缓冲、重置静默检测计数器，然后调用 `asr_provider.start_session()` 建立 Provider 侧的流式会话。成功后服务端回复 `asr-ready`，客户端方可开始发送音频帧。

音频帧通过 `asr-audio` 事件传输。Socket.IO 支持 JSON + binary 组合，`AsrAudioPayload` 的 `untagged` serde 枚举可解析三种格式：二元组 `(Value, Bytes)`（Socket.IO native binary）、对象内嵌 `{sessionId, audio: Bytes}`、以及 `{sessionId, audio: Value}`（base64 字符串或数字数组）。`decode_audio_value` 函数处理嵌套的 `data`/`buffer` 字段，确保各种前端编码方式都能正确提取 PCM bytes。

`append_audio` 方法执行两条并行路径：**主路径**将音频追加到 `asr_audio_buffer` 并转发到 `asr.send_audio()`；**全双工增强路径**调用 `barge_in.process_audio(audio)` 检测用户语音能量。当 AI 正在说话（`is_full_duplex == true` 且 BargeInDetector 处于 `is_active` 状态）时，BargeInDetector 对每帧音频计算 RMS 能量，若超过 `silence_threshold (0.01)` 且连续语音持续 ≥ `min_speech_duration_ms (100ms)`，触发打断。打断触发后，`on_barge_action` 回调通过 `spawn_logged` 异步执行 `handle_barge_in()`：调用 `tts_provider.stop()` 停止当前合成、清空 `tts_buffer`、将状态重置为 `LISTENING`、并在 TurnTakingManager 中执行 `handle_barge_in()` 记录中断指标。客户端同时收到 `barge_in_detected` 和 `audio_stopped` 两个事件。

Sources: [audio.rs](src/socket/audio.rs#L93-L172), [voice_session.rs](src/session/voice_session.rs#L274-L302), [barge_in.rs](src/session/barge_in.rs#L47-L87), [audio.rs](src/socket/audio.rs#L509-L564)

## Phase 4：ASR 结束与识别结果——从音频到文本的转化

ASR 识别有两种结束路径：**手动结束**（客户端发送 `asr-end`）和**自动静默端点检测**（`stable_interim_count` 机制触发 `asr-auto-ended`）。

手动结束路径在 `finish_asr_for_session` 函数中实现：首先 `end_asr()` 将 `is_asr_active` 设为 false、记录 `asr_end_at` 时间戳（用于延迟计算），然后 `take_asr_audio()` 取出缓冲区中的全部音频数据。接下来根据 ASR 是否已启动流式会话选择不同策略：若 `asr_started == true`，调用 `asr.end_session()` 结束流式会话获取结果；否则对缓冲音频调用 `asr.recognize()` 执行一次性批量识别。识别成功后，`transcription` 事件携带 `{text, language, isFinal: true}` 发送客户端，同时 `set_asr_result()` 计算 ASR 延迟（`asr_end_at` 到此刻的耗时）并通知 TurnTakingManager 的 `on_user_speech_end()`。最后发送 `asr-closed` 事件确认 ASR 通道关闭。

**自动静默端点检测**是一种优化机制，避免客户端必须手动发送 `asr-end`。当 ASR interim 回调返回的文本连续 `SILENCE_STABLE_THRESHOLD (3)` 次与上一次相同，判定用户已停止说话，触发 `on_auto_asr_end` 回调。该回调在 `spawn_logged` 任务中异步执行：先检查 `is_asr_session_started()`，然后调用 `asr.end_session()` 获取最终结果，向客户端发送 `transcription + asr-auto-ended`。这个机制的关键洞察是：interim 结果的稳定性是静默的可靠信号——当 ASR 连续多次给出相同文本，说明新音频段没有产生新的语音内容。

Sources: [audio.rs](src/socket/audio.rs#L174-L246), [voice_session.rs](src/session/voice_session.rs#L304-L348), [voice_session.rs](src/session/voice_session.rs#L379-L404), [mod.rs](src/session/mod.rs#L408-L466)

## Phase 5：TTS 文本流输入——从 LLM 文本到语音合成的桥梁

TTS 合成有三种触发方式，对应三种客户端事件：

| 触发方式 | Socket 事件 | VoiceSession 方法 | 适用场景 |
|----------|------------|-------------------|----------|
| 单句合成 | `synthesize {sessionId, text, sentenceId}` | `synthesize()` | 已有完整文本，直接合成 |
| 流式文本 | `tts-text-chunk {sessionId, text}` | `feed_text_chunk()` | LLM 流式输出，逐块输入 |
| 完整朗读 | `tts-speak-text {sessionId, text}` | `speak_full_text()` | 先停止当前合成，再输入完整文本 |

**流式文本路径**是最复杂的，也是全双工场景的核心路径。`feed_text_chunk()` 将文本追加到 `tts_buffer`，然后调用 `take_ready_sentences()` 按句子边界切分。切分策略采用双阈值设计：首句 `min_length=15, force_length=80`，后续句 `min_length=30, force_length=200`。`find_sentence_boundary()` 在 `。！？!?\n` 处切分；若缓冲长度 ≥ `force_length` 但无句子边界，强制整段输出。每句文本经过 `sanitize_text_for_tts()` 清洗（移除 Markdown、emoji、规范化标点）后，调用 `tts_provider.start_sentence(sentence_id, clean_text) + end_sentence()` 提交合成。`sentence_id` 由 `tts_send_index` 自增管理，保证客户端能按序组装音频。

**flush_text()** 在 `tts-text-end` 事件触发时执行：冲刷缓冲区剩余文本，调用 `tts_provider.finish_input()` 通知 Provider 所有文本已提交。这对应 vLLM TTS 的 `input.done` WebSocket 消息——标志着整轮文本输入的结束。

Sources: [voice_session.rs](src/session/voice_session.rs#L406-L563), [voice_session.rs](src/session/voice_session.rs#L443-L486), [voice_session.rs](src/session/voice_session.rs#L600-L700), [audio.rs](src/socket/audio.rs#L325-L429)

## Phase 6：TTS 音频回调与回放——从合成引擎到客户端扬声器

TTS Provider 的音频输出通过**回调驱动**而非请求-响应模式传递。在 Phase 1 注册的三组回调形成完整的音频回放链路：

**`on_audio_chunk(audio, sentence_id)`** 是核心数据通道。TTS Provider（无论 vLLM WebSocket 还是阿里云 commit 模式）每当产生一个音频块就触发此回调。回调内部分两步：首先通过 `spawn_logged` 异步执行 `session.lock().await → guard.on_tts_audio_chunk()` 更新延迟指标（`tts_first_chunk_latency_ms` 从 `ai_speech_start_at` 计算到首个音频块的耗时）；然后通过 Socket.IO `/audio` namespace 的 `socket.emit("audio_chunk", AudioChunkEvent)` 将音频块推送到客户端。`AudioChunkEvent` 结构包含 `sessionId`、`sentenceId` 和 `audio: Bytes`——socketioxide 会自动将 `Bytes` 字段作为二进制附件发送，避免 base64 编码开销。

**`on_sentence_done(sentence_id)`** 标记单句合成完成，客户端收到 `audio_done` 事件后可对该句音频做最终处理（如淡出、缓冲提交）。

**`on_session_done()`** 标记整轮合成结束。回调内先通过 `spawn_logged` 执行 `session.on_tts_session_done()`——在全双工模式下通知 TurnTakingManager 的 `on_ai_speech_end()`（话轮归还用户）、deactivate BargeInDetector（不再监听打断）、清空延迟时间戳；然后向客户端发送 `session.done` 事件。

这三组回调共同构成**推式数据流**：客户端无需轮询或请求音频，只要 TTS Provider 产生数据就自动推送。这种设计使得全双工场景下的音频回放可以与 ASR 识别并行进行——AI 说话的同时，用户的音频帧仍在持续流入 ASR。

Sources: [mod.rs](src/session/mod.rs#L126-L227), [voice_session.rs](src/session/voice_session.rs#L360-L377), [socket/mod.rs](src/socket/mod.rs#L52-L59)

## 全双工回路的关键转折点

全双工模式（`full-duplex.enable` 事件触发）将单向的"用户说→AI说"序列升级为**可随时打断的双向回路**。以下是全双工模式下五个关键转折点的状态转换和指标捕获：

| 转折点 | 触发条件 | 状态转换 | 延迟指标捕获 |
|--------|----------|----------|-------------|
| 用户开始说话 | `asr-start` / `barge_in` | Idle → Listening, turn=User | `turn_start_time` 记录 |
| 用户停止说话 | `asr-end` / auto-endpoint | Listening → Processing | `user_turn_durations` 记录 |
| AI 开始说话 | `synthesize_sentence` | Processing → Speaking, turn=AI | `asr_end_at`→`total_response_latency_ms`；`ai_speech_start_at` 记录；`barge_in.activate()` |
| AI 首块音频 | `on_audio_chunk` (首块) | 保持 Speaking | `ai_speech_start_at`→`tts_first_chunk_latency_ms` |
| AI 说完 / 打断 | `on_session_done` / `handle_barge_in` | Speaking → Idle / Listening | `ai_turn_durations` 记录；`interrupt_count++`（打断时） |

**延迟指标体系**（`LatencyMetrics`）捕捉三个关键时间窗口：`asr_latency_ms`（ASR 结束到结果返回）、`tts_first_chunk_latency_ms`（AI 开始说话到首个音频块）、`total_response_latency_ms`（用户停止说话到 AI 开始说话）。这三个指标分别对应 ASR 处理延迟、TTS 首块延迟和端到端响应延迟，构成全链路延迟的完整画像。

Sources: [voice_session.rs](src/session/voice_session.rs#L502-L534), [voice_session.rs](src/session/voice_session.rs#L360-L377), [types.rs](src/session/types.rs#L62-L73), [turn_taking.rs](src/session/turn_taking.rs#L68-L126)

## ASR 识别的双模式：批量 vs 流式

项目支持两种 ASR 识别模式，由客户端通过事件序列决定：

**批量模式**：客户端不发送 `asr-start`，直接通过 `asr-audio` 逐帧传输音频，最终发送 `asr-end`。此时 `asr_session_started == false`，`finish_asr_for_session` 会调用 `asr.recognize()` 对完整缓冲音频执行一次性 HTTP multipart 识别。vLLM ASR 的 `recognize()` 方法构造 `multipart::Form`（file=audio.pcm + model参数），向 `/v1/audio/transcriptions` 发送 POST 请求，获取 JSON 结果。这种方式延迟较高但实现简单。

**流式模式**：客户端先发送 `asr-start` 建立 Provider 侧的流式会话，然后持续发送 `asr-audio`。vLLM ASR 的 `start_session()` 仅初始化 `StreamState`（设置 session_id、清空缓冲），`send_audio()` 将音频追加到 `audio_buffer`。`end_session()` 取出全部缓冲音频后仍然调用 `recognize()`——即 vLLM ASR 的"流式"本质上仍是**批量提交**，区别在于客户端可以在传输过程中收到 interim 结果（通过 ASR Provider 的 `on_interim` 回调），以及自动静默端点检测可以在用户停说后自动结束。

阿里云 ASR 则采用真正的 WebSocket 流式识别——音频帧逐帧发送到阿里云 WebSocket，interim 结果实时返回。但无论 Provider 实现差异如何，VoiceSession 层面的接口契约 `AsrProvider` trait 保证了对上层统一的调用模式。

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs#L42-L185), [voice_session.rs](src/session/voice_session.rs#L274-L338), [audio.rs](src/socket/audio.rs#L93-L246), [mod.rs](src/providers/mod.rs#L166-L199)

## 回路中的并发安全：Mutex 锁的持有策略

数据流回路中的并发安全由 `Arc<Mutex<VoiceSession>>` 保障。整个设计中，**锁的持有时间被刻意压缩到最小**，以避免阻塞其他事件处理。典型的模式是：

```rust
// 获取 Provider Arc（可在 lock 外独立使用）
let (asr, should_send) = {
    let mut s = session.lock().await;
    s.append_audio(&audio);
    (s.asr_provider(), s.is_asr_session_started())
};  // ← lock 在此处释放

// 在 lock 外执行可能耗时的 Provider 操作
if should_send {
    asr.send_audio(audio).await;
}
```

这种"锁内读状态 + 取 Arc → 锁外操作"的模式贯穿所有 Socket handler。`asr_provider()` 返回 `Arc<dyn AsrProvider>` 的克隆，允许在释放 VoiceSession lock 后独立调用 Provider 的异步方法。唯一的例外是 `synthesize` 和 `feed_text_chunk` 等需要连续操作 VoiceSession 内部状态的方法——这些必须在整个操作期间持有锁，但 TTS Provider 的异步操作（WebSocket 写入）在 vLLM 实现中由内部 `operation_lock` 和批量定时器保护，不会阻塞 VoiceSession lock。

Sources: [audio.rs](src/socket/audio.rs#L156-L168), [voice_session.rs](src/session/voice_session.rs#L318-L328), [mod.rs](src/session/mod.rs#L126-L258)

## 延伸阅读

本文聚焦于数据流的宏观回路，以下页面深入各子系统细节：

- [VoiceSession：单连接状态机与 ASR/TTS 生命周期编排](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai) — VoiceSession 内部状态转换的完整生命周期
- [Barge-in 打断检测器：RMS 能量计算与语音持续时间判定](11-barge-in-da-duan-jian-ce-qi-rms-neng-liang-ji-suan-yu-yu-yin-chi-xu-shi-jian-pan-ding) — BargeInDetector 的算法细节与参数调优
- [TurnTakingManager：话轮状态转换与中断指标追踪](12-turntakingmanager-hua-lun-zhuang-tai-zhuan-huan-yu-zhong-duan-zhi-biao-zhui-zong) — 话轮状态机的四状态转换与指标收集
- [全双工模式启用与回调桥接（wire_full_duplex_callbacks）](10-quan-shuang-gong-mo-shi-qi-yong-yu-hui-diao-qiao-jie-wire_full_duplex_callbacks) — 双层回调拓扑的接线细节
- [vLLM TTS：WebSocket 持久连接、延迟批量提交与 sentence_id 映射](18-vllm-tts-websocket-chi-jiu-lian-jie-yan-chi-pi-liang-ti-jiao-yu-sentence_id-ying-she) — TTS Provider 的 WebSocket 实现与批量定时器机制
- [会话状态类型体系：SessionStatus、TurnState 与延迟指标](9-hui-hua-zhuang-tai-lei-xing-ti-xi-sessionstatus-turnstate-yu-yan-chi-zhi-biao) — 四种会话状态与三类延迟指标的结构定义