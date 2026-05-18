本文档解析 **sime-asr-tts** 服务如何将 Axum HTTP 框架与 Socket.IO WebSocket 协议融合为单一网关，形成"请求-响应"与"全双工流式"并存的通信架构。我们将从启动编排、协议分层、核心组件拓扑、回调桥接回路和并发模型五个维度拆解这一设计。

Sources: [main.rs](src/main.rs#L1-L335)

## 双协议融合的启动编排

服务的入口 `main()` 函数完成了一条清晰的初始化管线：配置加载 → 日志初始化 → Provider 工厂构建 → Socket.IO 层创建 → SessionManager 构建 → namespace 注册 → Axum Router 组装 → 监听与优雅关闭。其中最关键的架构决策在于 **`SocketIo::new_layer()`** 返回的 `(layer, io)` 二元组——`layer` 作为 Tower 中间件注入 Axum Router，`io` 作为 SocketIo 实例贯穿整个会话管理生命周期。

```mermaid
flowchart TD
    A["AppConfig::load()"] --> B["init_logging()"]
    B --> C["ProviderFactory::new() + init_all()"]
    C --> D["SocketIo::new_layer() → (layer, io)"]
    D --> E["SessionManager::new(factory, io)"]
    E --> F["io.ns('/audio', handle_connection)"]
    F --> G["CorsLayer 配置"]
    G --> H["Router::new().merge(voice_routes).layer(cors).layer(layer)"]
    H --> I["axum::serve(listener, app).with_graceful_shutdown()"]
```

这条管线的精髓在于：**Socket.IO 并非独立运行的 WebSocket 服务器，而是作为 Tower layer 嵌入 Axum 的 HTTP 处理链**。这意味着同一个 TCP 端口同时服务 REST API 和 Socket.IO 协议——HTTP 请求穿透 Tower 层直达 Axum 路由，Socket.IO 的握手与长连接则在同一层被拦截处理。

Sources: [main.rs](src/main.rs#L259-L335)

## 协议分层：HTTP REST 与 Socket.IO 共存

服务对外暴露两个协议通道，各自承担不同职责：

| 协议 | 框架 | 传输方式 | 适用场景 | 核心端点 |
|------|------|---------|---------|---------|
| HTTP REST | Axum | 请求-响应 | 批量识别、健康检查、诊断 | `/voice/health`, `/voice/asr`, `/voice/diagnose`, `/voice/tts` |
| Socket.IO | socketioxide | 全双工长连接 | 流式 ASR、实时 TTS、话轮控制 | `/audio` namespace |

**HTTP REST 路由**由 `voice_routes()` 函数构建，以 `AppState`（持有 `Arc<ProviderFactory>`）为共享状态，提供四个端点：健康检查聚合 ASR/TTS 两个 Provider 的可用性与延迟；批量 ASR 接收 base64 音频执行一次性识别；诊断端点暴露运行配置（脱敏 API Key）；TTS 信息端点返回可用语音模式说明。

**Socket.IO namespace** 通过 `io.ns("/audio", ...)` 注册，每当客户端连接到 `/audio` namespace 时触发 `handle_connection`，在该 socket 上注册所有事件处理器（`session.start`, `asr-start`, `asr-audio`, `synthesize`, `full-duplex.enable` 等共十余个）。这些处理器全部通过 `Arc<SessionManager>` 间接操作会话状态与 Provider。

Sources: [http_routes.rs](src/http_routes.rs#L1-L128), [socket/audio.rs](src/socket/audio.rs#L14-L507), [main.rs](src/main.rs#L282-L290)

## 核心组件拓扑

从 `main.rs` 的组装逻辑可以提炼出五个核心组件及其依赖关系：

```mermaid
graph TB
    subgraph 网关层
        AXUM["Axum Router<br/>+ CORS Layer"]
        SIO["Socket.IO Layer<br/>/audio namespace"]
    end
    subgraph 会话层
        SM["SessionManager<br/>DashMap + 分片锁"]
        VS["VoiceSession<br/>单连接状态机"]
    end
    subgraph Provider层
        PF["ProviderFactory<br/>模式切换 + 信号量"]
        ASR_P["AsrProvider trait<br/>vllm / aliyun"]
        TTS_P["TtsProvider trait<br/>vllm / aliyun"]
    end
    AXUM -->|"HTTP 路由"| PF
    SIO -->|"事件分发"| SM
    SM -->|"create/get/destroy"| VS
    SM -->|"create_asr/create_tts"| PF
    PF -->|"工厂方法"| ASR_P
    PF -->|"工厂方法"| TTS_P
    VS -->|"持有引用"| ASR_P
    VS -->|"持有引用"| TTS_P
    SM -.->|"回调 emit"| SIO
```

**ProviderFactory** 是模式切换的核心枢纽——根据 `voice_mode` 配置（`"vllm"` 或 `"aliyun"`）动态选择 Provider 实现。它同时管理一个 `Arc<Semaphore>` 限制 vLLM Provider 的并发请求数。工厂提供两类创建方法：`get_asr()/get_tts()` 返回全局共享的单例 Provider（用于 HTTP 批量接口和健康检查），`create_asr()/create_tts()` 则为每个新会话创建独立的 Provider 实例（用于 Socket.IO 流式交互）。

**SessionManager** 是并发安全的会话容器，以 `DashMap<String, Arc<Mutex<VoiceSession>>>` 存储活跃会话，以 `DashMap<String, String>` 维护 socket → session 的映射关系。它持有 `SocketIo` 实例引用，在创建会话时将所有 Provider 回调桥接到 Socket.IO emit。

**VoiceSession** 是每个连接的私有状态机，持有独立的 ASR/TTS Provider 实例和话轮控制组件（TurnTakingManager、BargeInDetector），其生命周期由 SessionManager 严格管控。

Sources: [providers/mod.rs](src/providers/mod.rs#L248-L317), [session/mod.rs](src/session/mod.rs#L57-L85), [session/voice_session.rs](src/session/voice_session.rs)

## 回调桥接回路：Provider 事件 → Socket.IO emit

整个系统的数据流核心是一个 **回调桥接回路**：客户端 → Socket.IO 事件 → VoiceSession → Provider → Provider 回调 → SessionManager 桥接 → Socket.IO emit → 客户端。这个回路在 `SessionManager::create_session()` 中一次性编织完成。

当会话创建时，SessionManager 为每个 Provider 注册回调函数，这些回调全部持有 `io.clone()` 和 `socket_id`，通过 `io.of("/audio")` 查找目标 socket 并 emit 事件回客户端。下表列出所有回调桥接映射：

| Provider/Session 回调源 | Socket.IO emit 事件 | 作用 |
|------------------------|--------------------|----|
| TTS `on_audio_chunk` | `audio_chunk` | 流式音频块推送（含 `AudioChunkEvent` 二进制附件） |
| TTS `on_sentence_done` | `audio_done` | 单句合成完成通知 |
| TTS `on_session_done` | `session.done` | 全部合成完成通知 |
| TTS `on_error` | `error` | TTS 错误推送 |
| ASR `on_interim` | → VoiceSession 内部（稳定性检测） | 中间结果不直接 emit，用于 `stable_interim_count` |
| ASR `on_error` | `error` | ASR 错误推送 |
| VoiceSession `on_transcription` | `transcription` | 识别结果推送（含 `isFinal` 标志） |
| VoiceSession `on_turn_state_change` | `turn_state` | 话轮状态变更推送 |
| VoiceSession `on_barge_in_detected` | `barge_in_detected` + `audio_stopped` | 打断检测通知 + TTS 停止 |
| VoiceSession `on_audio_start` | `audio_start` | 音频播放开始通知 |
| VoiceSession `on_llm_stream` | `llm_stream` | LLM 流式文本推送 |
| VoiceSession `on_auto_asr_end` | `transcription` + `asr-auto-ended` | 自动静默端点检测触发 |

这种"创建时编织、运行时触发"的模式确保了每个会话的事件回路完全封闭——回调只向创建该会话的特定 socket 发送事件，不存在跨会话的消息泄露。

Sources: [session/mod.rs](src/session/mod.rs#L126-L466), [socket/mod.rs](src/socket/mod.rs#L30-L59)

## 并发模型与共享状态保护

系统在三个层级采用了不同的并发保护策略，形成从粗到细的锁粒度递进：

| 层级 | 并发机制 | 保护对象 | 设计意图 |
|------|---------|---------|---------|
| 会话创建 | **分片锁**（64 个 `Arc<Mutex<()>>`） | 同一 session_id + socket_id 的并发创建 | 防止同一客户端重复创建会话时的竞态条件 |
| 会话容器 | **DashMap**（无锁并发 HashMap） | `sessions` + `socket_sessions` 两个映射 | 高并发读（事件分发频繁 `get_session`）+ 低频写（创建/销毁） |
| 会话状态 | **tokio::sync::Mutex**（per-session） | 单个 VoiceSession 的内部状态 | 保障 ASR/TTS 状态转换的原子性，避免 async 持有 std Mutex |
| Provider 并发 | **tokio::sync::Semaphore** | vLLM Provider 的并发请求数 | 限制对外部 vLLM 服务的压力，防止资源耗尽 |

分片锁的设计尤为精妙：`create_lock_indexes()` 根据 session_id 和 socket_id 的哈希值计算两个分片索引，按升序获取锁以避免死锁。当两个索引相同时只需一把锁，不同时按序获取两把——这确保了即使同一 socket 尝试创建不同 session_id，也会被序列化。

DashMap 的选择则服务于"读多写少"的模式：每个 Socket.IO 事件处理器首先调用 `sm.get_session(sid_str)`，这是一个无锁的并发读操作；只有 `session.start` 和 `session.end` 事件才触发写操作（创建/销毁会话）。

Sources: [session/mod.rs](src/session/mod.rs#L21-L54), [session/mod.rs](src/session/mod.rs#L567-L578), [providers/mod.rs](src/providers/mod.rs#L248-L263)

## 组件依赖与模块职责总览

```
src/
├── main.rs          — 启动编排：配置 → Provider → SocketIo → Session → Router → Serve
├── config.rs        — AppConfig：YAML 加载、环境变量覆盖、默认值策略
├── error.rs         — AppError + SocketError：统一错误类型与 Socket.IO 错误序列化
├── http_routes.rs   — Axum REST 路由：health / asr / diagnose / tts_info
├── task.rs          — spawn_logged：panic 安全的后台任务派发
├── socket/
│   ├── mod.rs       — Socket.IO 事件 payload 类型（SynthesizePayload, AudioChunkEvent 等）
│   └── audio.rs     — /audio namespace handler：十余个事件的注册与分发逻辑
├── session/
│   ├── mod.rs       — SessionManager：DashMap 容器 + 分片锁 + 回调桥接 + 空闲回收
│   ├── types.rs     — SessionStatus, StartSessionOptions, TurnState, LatencyMetrics
│   ├── voice_session.rs — VoiceSession：单连接状态机 + ASR/TTS 生命周期编排
│   ├── barge_in.rs  — BargeInDetector：RMS 能量计算与语音持续时间判定
│   └── turn_taking.rs — TurnTakingManager：话轮状态转换与中断指标追踪
└── providers/
    ├── mod.rs       — AsrProvider/TtsProvider trait + ProviderFactory + ProviderError
    ├── vllm_asr.rs  — vLLM ASR：HTTP multipart 批量识别
    ├── vllm_tts.rs  — vLLM TTS：WebSocket 持久连接与流式合成
    ├── aliyun_asr.rs — 阿里云 ASR：WebSocket 流式识别
    ├── aliyun_tts.rs — 阿里云 TTS：commit 模式连接与批量定时器
    └── tts_text.rs  — TTS 文本分片与清洗工具
```

每个模块遵循单一职责原则：`socket/audio.rs` 只负责事件注册与参数解析，将业务逻辑全部委托给 `SessionManager` → `VoiceSession`；`session/mod.rs` 只负责会话生命周期与回调桥接，不直接操作 Provider；Provider trait 层则完全不知道 Socket.IO 的存在——回调的"出口"由 SessionManager 在创建时注入。

Sources: [main.rs](src/main.rs#L4-L10)

## 延伸阅读

本页概述了整体架构的骨架与管线。要深入理解各子系统的内部机制，建议按以下顺序继续阅读：

- **Socket.IO 事件全景**：[Socket.IO 事件全景：客户端与服务端双向事件映射](5-socket-io-shi-jian-quan-jing-ke-hu-duan-yu-fu-wu-duan-shuang-xiang-shi-jian-ying-she) — 理解 `/audio` namespace 上每个事件的完整参数与触发时序
- **数据流回路**：[语音会话数据流回路：从音频采集到合成回放的完整链路](6-yu-yin-hui-hua-shu-ju-liu-hui-lu-cong-yin-pin-cai-ji-dao-he-cheng-hui-fang-de-wan-zheng-lian-lu) — 从音频采集到合成回放的全链路追踪
- **会话管理**：[SessionManager：并发控制、分片锁与空闲回收机制](7-sessionmanager-bing-fa-kong-zhi-fen-pian-suo-yu-kong-xian-hui-shou-ji-zhi) — DashMap、分片锁、空闲回收的详细设计
- **Provider 抽象**：[AsrProvider 与 TtsProvider trait 设计：接口契约与生命周期方法](14-asrprovider-yu-ttsprovider-trait-she-ji-jie-kou-qi-yue-yu-sheng-ming-zhou-qi-fang-fa) — trait 接口契约与 ProviderFactory 的模式切换