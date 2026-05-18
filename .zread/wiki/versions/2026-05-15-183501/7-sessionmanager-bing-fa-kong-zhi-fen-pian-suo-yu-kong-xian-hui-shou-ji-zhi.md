SessionManager 是整个语音服务的中枢调度器，它负责管理所有活跃语音会话的生命周期、防止并发冲突并自动回收资源。本文档深入解析其三大核心机制：**并发控制**、**分片锁**与**空闲回收**，帮助中级开发者理解会话管理的工程考量。

## 架构定位

SessionManager 通过双层映射结构维护会话状态：`sessions` 将 `session_id` 映射到 `VoiceSession` 实例，`socket_sessions` 将 `socket_id` 映射到 `session_id`，这种设计使得服务端能够处理同一 socket 的会话复用、不同 socket 间的会话冲突等边界情况。当客户端通过 Socket.IO 连接到 `/audio` 命名空间时，`handle_connection` 注册的事件处理器将请求转发至 `SessionManager`，由其统一编排会话的创建与销毁。

```mermaid
flowchart TB
    subgraph SessionManager
        A[sessions: session_id → VoiceSession] --> B[DashMap 线程安全存储]
        C[socket_sessions: socket_id → session_id] --> B
        D[create_locks: 64 分片锁] --> E[acquire_create_lock]
        F[spawn_idle_reaper] --> G[定时扫描回收]
    end
    
    subgraph VoiceSession
        H[ASR Provider]
        I[TTS Provider]
        J[TurnTakingManager]
        K[BargeInDetector]
    end
    
    A --> H
    A --> I
```

Sources: [src/session/mod.rs](src/session/mod.rs#L56-L65)

## 并发控制模型

SessionManager 采用**两层并发控制策略**：第一层是**全局会话数上限**，通过 `max_conurrent` 配置限制服务承载能力；第二层是**会话创建互斥锁**，通过分片锁防止同一 `session_id` 或 `socket_id` 的并发创建竞争。

### 全局并发上限

当 `create_session` 被调用时，`prepare_create_session_slot` 首先检查当前活跃会话数是否达到上限：

```rust
if self.sessions.len() >= self.max_concurrent {
    return Err(crate::error::AppError::SessionLimitReached(self.max_concurrent));
}
```

如果超过限制，立即返回 `SessionLimitReached` 错误，Socket.IO 事件处理器将该错误以 `SESSION_START_ERROR` 码反馈给客户端。这一机制保证了服务端不会因会话过载而崩溃。

Sources: [src/session/mod.rs](src/session/mod.rs#L558-L562)

### 会话槽位预处理

`prepare_create_session_slot` 是创建流程的关键环节，它处理三种边界情况：

| 场景 | 处理方式 | 代码位置 |
|------|----------|----------|
| 同一 socket 已有相同 session | 直接复用现有会话 | [L531-L539](src/session/mod.rs#L531-L539) |
| 同一 socket 绑定了其他 session | 销毁旧会话，创建新会话 | [L543-L548](src/session/mod.rs#L543-L548) |
| session_id 被其他 socket 占用 | 销毁旧会话，重新绑定 | [L551-L556](src/session/mod.rs#L551-L556) |

这种**预清理策略**避免了 session_id 与 socket_id 的 1:1 映射被破坏，确保会话状态的一致性。

Sources: [src/session/mod.rs](src/session/mod.rs#L523-L565)

## 分片锁机制

在高并发场景下，直接使用单个全局锁保护会话创建会导致严重的性能瓶颈。SessionManager 引入了**分片锁（Shard Lock）** 设计，将锁空间划分为 64 个分片，每个 `session_id` 和 `socket_id` 通过哈希函数映射到特定分片。

### 分片索引计算

```mermaid
sequenceDiagram
    participant Client as 客户端
    participant SM as SessionManager
    participant Lock as 分片锁池
    
    Client->>SM: create_session(session_id, socket_id)
    SM->>SM: create_lock_indexes(session_id, socket_id)
    SM->>SM: shard_index(&("session", session_id))
    SM->>SM: shard_index(&("socket", socket_id))
    SM->>Lock: 获取第一个分片锁
    alt 两个索引不同
        SM->>Lock: 获取第二个分片锁
    end
    SM->>SM: prepare_create_session_slot
    Note over SM: 创建 VoiceSession 并注册回调
```

分片索引通过 `DefaultHasher` 计算哈希值后对 64 取模得到：

```rust
fn shard_index<T: Hash>(value: &T) -> usize {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    (hasher.finish() as usize) % SESSION_CREATE_LOCK_SHARDS
}
```

`create_lock_indexes` 函数返回 `(session_index, socket_index)` 时，还会进行排序处理：当两个索引相同时只获取一个锁，不相同时按升序获取，**彻底避免死锁**。

Sources: [src/session/mod.rs](src/session/mod.rs#L38-L48)

### 锁的获取与释放

`acquire_create_lock` 返回 `SessionCreateGuards` 结构体，持有 `OwnedMutexGuard` 的生命周期：

```rust
struct SessionCreateGuards {
    _first: OwnedMutexGuard<()>,
    _second: Option<OwnedMutexGuard<()>>,
}
```

使用 `OwnedMutexGuard`（而非普通 `MutexGuard`）是关键设计决策——它允许 guard 跨越 await 点被持有，因为 `OwnedMutexGuard` 实现了 `'static` 生命周期。这确保了在 `create_session` 的整个异步执行过程中，锁一直被持有，直到函数返回时自动释放。

Sources: [src/session/mod.rs](src/session/mod.rs#L23-L26), [src/session/mod.rs](src/session/mod.rs#L567-L578)

## 空闲回收机制

SessionManager 在 `spawn_idle_reaper` 中启动后台任务，定期扫描并回收空闲会话。这是一个**定时轮询 + 超时判定**的模型。

### 回收周期与判定

```rust
pub fn spawn_idle_reaper(self: &Arc<Self>) {
    let sm = self.clone();
    spawn_logged("session_idle_reaper", async move {
        let mut interval = tokio::time::interval(
            std::time::Duration::from_millis(sm.idle_timeout_ms.max(1000))
        );
        loop {
            interval.tick().await;
            let ids: Vec<String> = sm.sessions.iter().map(|e| e.key().clone()).collect();
            for id in ids {
                if let Some(session) = sm.get_session(&id) {
                    let is_idle = {
                        let guard = session.lock().await;
                        guard.is_idle_for(sm.idle_timeout_ms)
                    };
                    if is_idle {
                        tracing::info!("[{id}] Session idle timeout, destroying");
                        sm.destroy_session(&id).await;
                    }
                }
            }
        }
    });
}
```

回收间隔取 `idle_timeout_ms` 和 1000ms 的最大值，避免过短的轮询间隔浪费 CPU。`is_idle_for` 方法检查 `VoiceSession.last_activity` 距离当前的时间是否超过阈值，`touch()` 方法在每次会话活动时被调用以更新时间戳。

Sources: [src/session/mod.rs](src/session/mod.rs#L611-L634), [src/session/voice_session.rs](src/session/voice_session.rs#L176-L178), [src/session/voice_session.rs](src/session/voice_session.rs#L579-L581)

### 空闲时间追踪

`VoiceSession` 通过 `last_activity` 字段追踪会话活跃度，以下操作会触发 `touch()`：

- `start_asr`（启动 ASR）
- `append_audio`（接收音频数据）
- `end_asr`（结束 ASR）
- `feed_text_chunk`（接收 TTS 文本）
- `flush_text`（冲刷 TTS 文本）
- `synthesize_sentence`（触发合成）
- `on_tts_audio_chunk`（收到音频块）
- `on_tts_session_done`（TTS 会话完成）

这种细粒度的活动追踪确保了长时间无交互的会话能够被及时回收，而有持续数据流的会话则不会被误判为空闲。

Sources: [src/session/voice_session.rs](src/session/voice_session.rs#L176-L377)

## 会话生命周期与回调注册

`create_session` 的核心职责是创建 `VoiceSession` 并注册所有事件回调。创建流程分为以下阶段：

### 阶段一：Provider 创建与预连接

```mermaid
sequenceDiagram
    participant SM as SessionManager
    participant PF as ProviderFactory
    participant VS as VoiceSession
    participant Socket as Socket.IO
    
    SM->>PF: create_asr()
    SM->>PF: create_tts()
    SM->>VS: new(session_id, options, asr, tts)
    SM->>TTS: preconnect()
    SM->>ASR: preconnect()
```

每个会话拥有独立的 ASR 和 TTS Provider 实例，通过 `ProviderFactory` 创建。创建后立即调用 `preconnect()` 提前建立底层连接，减少首次请求的延迟。

Sources: [src/session/mod.rs](src/session/mod.rs#L108-L267)

### 阶段二：回调注册

SessionManager 为每个会话注册多组回调，实现 Provider 事件到 Socket.IO 的桥接：

| 回调类型 | 触发源 | 发送事件 |
|----------|--------|----------|
| `on_audio_chunk` | TTS 合成音频块 | `audio_chunk` |
| `on_sentence_done` | TTS 单句完成 | `audio_done` |
| `on_session_done` | TTS 全会话完成 | `session.done` |
| `on_error` | TTS 错误 | `error` |
| `on_transcription` | ASR 识别结果 | `transcription` |
| `on_turn_state_change` | 话轮状态变更 | `turn_state` |
| `on_barge_in_detected` | 用户打断检测 | `barge_in_detected` + `audio_stopped` |
| `on_audio_start` | TTS 开始播放 | `audio_start` |
| `on_llm_stream` | LLM 流式文本 | `llm_stream` |
| `on_auto_asr_end` | ASR 自动静默结束 | `asr-auto-ended` + `transcription` |

Sources: [src/session/mod.rs](src/session/mod.rs#L126-L466)

### 阶段三：全双工回调桥接

`wire_full_duplex_callbacks` 将 `TurnTakingManager` 和 `BargeInDetector` 的内部事件桥接到 SessionManager 注册的回调链上，实现话轮管理和打断检测的闭环。

Sources: [src/session/mod.rs](src/session/mod.rs#L509-L513), [src/session/voice_session.rs](src/session/voice_session.rs#L247-L270)

## 测试覆盖

SessionManager 的测试用例覆盖了核心并发和冲突场景：

| 测试用例 | 验证目标 |
|----------|----------|
| `prepare_create_session_slot_reuses_same_socket_session` | 同一 socket 复用已有会话 |
| `prepare_create_session_slot_removes_target_session_owned_by_other_socket` | session_id 被其他 socket 占用时的清理 |
| `create_lock_serializes_same_socket_id` | 同一 socket_id 并发创建被序列化 |
| `create_lock_serializes_same_session_id` | 同一 session_id 并发创建被序列化 |

其中 `create_lock_serializes_same_socket_id` 和 `create_lock_serializes_same_session_id` 测试使用 `Barrier` 协调 4 个并发任务同时尝试创建，验证 `max_active` 始终不超过 1，证明分片锁有效防止了并发冲突。

Sources: [src/session/mod.rs](src/session/mod.rs#L744-L893)

## 阅读导航

- [VoiceSession：单连接状态机与 ASR/TTS 生命周期编排](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai)：深入了解 VoiceSession 内部状态管理和回调分发
- [会话状态类型体系：SessionStatus、TurnState 与延迟指标](9-hui-hua-zhuang-tai-lei-xing-ti-xi-sessionstatus-turnstate-yu-yan-chi-zhi-biao)：理解会话状态枚举和度量指标
- [ProviderFactory：模式切换（vllm/aliyun）与并发信号量控制](15-providerfactory-mo-shi-qie-huan-vllm-aliyun-yu-bing-fa-xin-hao-liang-kong-zhi)：了解 Provider 创建工厂和并发控制
- [spawn_logged 后台任务：panic 捕获与安全任务派发](27-spawn-logged-hou-tai-ren-wu-panic-bu-huo-yu-an-quan-ren-wu-pai-fa)：理解 idle_reaper 等后台任务的安全保障机制