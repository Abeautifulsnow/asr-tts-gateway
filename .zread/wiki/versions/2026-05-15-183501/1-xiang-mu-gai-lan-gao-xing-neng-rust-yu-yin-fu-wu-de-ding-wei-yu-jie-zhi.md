**sime-asr-tts** 是一个用 Rust 编写的高性能语音服务网关，将 **ASR（语音识别）** 和 **TTS（语音合成）** 两种核心语音能力统一封装在单一服务进程中，通过 HTTP REST API 和 Socket.IO v4 双协议对外暴露接口，100% 兼容现有前端 `sime-web` 的 Socket.IO 协议——这意味着前端代码无需任何改动即可从原 NestJS 版本无缝迁移到本服务。项目采用 Tokio 异步运行时驱动全链路并发，以 Axum 作为 Web 框架、socketioxide 实现 Socket.IO 服务端，配合 dashmap 分片并发和 Semaphore 信号量控制，在保证接口兼容性的前提下实现了从协议层到 Provider 层的全栈性能提升。

Sources: [README.md](README.md#L1-L9), [Cargo.toml](Cargo.toml#L1-L61), [main.rs](src/main.rs#L226-L289)

## 项目定位：为什么用 Rust 重写语音服务

原系统基于 NestJS（Node.js）构建，虽然接口设计成熟，但在语音服务的特定场景下存在几个核心瓶颈：Node.js 单线程模型在处理大量并发 WebSocket 连接和音频流时，垃圾回收停顿会导致音频卡顿；NestJS 的 Socket.IO 适配层在事件分发时引入了不必要的中间件开销；阿里云和 vLLM 的 WebSocket 长连接管理在 Node.js 中需要手动维护连接池，缺乏编译期的状态安全保证。

Rust 重写的定位价值体现在三个维度：

| 维度 | Node.js (NestJS) | Rust (sime-asr-tts) | 收益说明 |
|------|-------------------|---------------------|----------|
| **运行时性能** | 单线程 + GC 停顿 | 多线程 Tokio + 零 GC | 音频流处理无卡顿风险，延迟更稳定 |
| **并发安全** | 运行时动态检查 | 编译期类型系统保证 | DashMap 分片锁 + Mutex 状态机，数据竞争在编译期被阻止 |
| **资源占用** | V8 引擎 ~50MB+ 基础内存 | 单二进制 ~5MB，无运行时依赖 | 适合边缘部署和容器化场景，启动速度从秒级降至毫秒级 |

项目的核心设计哲学是**"协议兼容、性能替换"**——前端零改动，后端从 Node.js 生态切换到 Rust 生态，获得编译期安全和运行时性能的双重收益。

Sources: [README.md](README.md#L1-L9), [Cargo.toml](Cargo.toml#L43-L61)

## 架构全景：双协议网关与 Provider 抽象层

项目的整体架构可以用一个分层图来理解。从上到下，客户端通过两条协议通道接入服务，中间是会话管理和话轮控制层，底部是可切换的 Provider 实现：

```mermaid
graph TB
    subgraph "客户端层"
        WEB["sime-web 前端<br/>socket.io-client v4"]
        SDK["@siact/audio-sdk"]
    end

    subgraph "协议网关层 (Axum + socketioxide)"
        HTTP["HTTP Routes<br/>/voice/*"]
        SIO["Socket.IO GW<br/>/audio namespace"]
        CORS["CORS Layer<br/>tower-http"]
    end

    subgraph "会话管理层"
        SM["SessionManager<br/>DashMap + 分片锁"]
        VS["VoiceSession<br/>状态机 + 回调链"]
        TT["TurnTakingManager<br/>话轮状态转换"]
        BI["BargeInDetector<br/>RMS 能量检测"]
    end

    subgraph "Provider 抽象层"
        PF["ProviderFactory<br/>模式切换 + Semaphore"]
        ASR_T["AsrProvider trait"]
        TTS_T["TtsProvider trait"]
    end

    subgraph "Provider 实现层"
        VA["vLLM ASR<br/>HTTP multipart"]
        VT["vLLM TTS<br/>WebSocket 持久连接"]
        AA["Aliyun ASR<br/>WebSocket 流式"]
        AT["Aliyun TTS<br/>commit 模式连接"]
    end

    WEB --> HTTP
    WEB --> SIO
    SDK --> SIO
    HTTP --> PF
    SIO --> SM
    SM --> VS
    VS --> TT
    VS --> BI
    VS --> PF
    PF --> ASR_T
    PF --> TTS_T
    ASR_T --> VA
    ASR_T --> AA
    TTS_T --> VT
    TTS_T --> AT
    CORS --> HTTP
    CORS --> SIO
```

这个架构的核心设计思想是**"数据流回路"**：客户端发送音频 → Socket.IO 事件分发 → VoiceSession 状态机处理 → Provider 执行识别/合成 → 回调链触发 → Socket.IO emit 回传音频/文本 → 客户端接收。整条回路在 Rust 中以异步任务链的形式运行，每个环节都是非阻塞的，避免了 Node.js 中常见的回调嵌套和 GC 中断。

Sources: [main.rs](src/main.rs#L226-L289), [socket/audio.rs](src/socket/audio.rs#L1-L12), [session/mod.rs](src/session/mod.rs#L1-L50), [providers/mod.rs](src/providers/mod.rs#L1-L200)

## 核心模块职责速览

项目源码结构清晰，每个模块承担明确的职责。以下是完整的源码目录和各模块的核心功能：

```
src/
├── main.rs              ← 入口：配置加载、日志初始化、Axum + Socket.IO 组装、优雅关闭
├── config.rs            ← 配置体系：YamlConfig → AppConfig 转换、环境变量覆盖
├── error.rs             ← 统一错误：AppError 枚举 + SocketError 映射
├── http_routes.rs       ← HTTP 路由：/voice/health、/voice/asr、/voice/diagnose、/voice/tts
├── task.rs              ← spawn_logged：panic 捕获的安全任务派发
├── providers/
│   ├── mod.rs           ← AsrProvider/TtsProvider trait + ProviderFactory 工厂
│   ├── vllm_asr.rs      ← vLLM ASR：HTTP multipart 批量识别
│   ├── vllm_tts.rs      ← vLLM TTS：WebSocket 持久连接 + sentence_id 映射
│   ├── aliyun_asr.rs    ← 阿里云 ASR：WebSocket 流式识别 + 后台读取 task
│   ├── aliyun_tts.rs    ← 阿里云 TTS：commit 模式连接 + config_generation 重连
│   └── tts_text.rs      ← TTS 文本处理：分片策略 + Markdown 清洗
├── session/
│   ├── mod.rs           ← SessionManager：DashMap 并发 + 分片锁 + 空闲回收
│   ├── voice_session.rs ← VoiceSession：单连接状态机 + ASR/TTS 生命周期编排
│   ├── turn_taking.rs   ← TurnTakingManager：话轮状态转换 + 中断指标追踪
│   ├── barge_in.rs      ← BargeInDetector：RMS 能量计算 + 语音持续时间判定
│   └── types.rs         ← 类型体系：SessionStatus、TurnState、LatencyMetrics
└── socket/
    ├── mod.rs           ← Socket.IO 数据结构：事件 payload 定义
    └── audio.rs         ← /audio namespace：完整事件注册 + 分发逻辑
```

各模块之间的关系遵循一个清晰的依赖方向：`main.rs` 是编排入口，组装 `config` → `ProviderFactory` → `SessionManager` → `Socket.IO handler` → `Axum Router` 的完整链路；`session` 层依赖 `providers` 层提供语音能力，`socket` 层依赖 `session` 层管理会话状态，`http_routes` 直接调用 `ProviderFactory` 处理无状态请求。

Sources: [main.rs](src/main.rs#L1-L16), [get_dir_structure](.)

## 技术栈全景表

项目选用的每个核心 Crate 都服务于明确的设计目标：

| Crate | 版本 | 设计角色 | 为什么选它 |
|-------|------|----------|-----------|
| **axum** | 0.8 | Web 框架 | Tokio 原生、零成本抽象、与 tower 中间件生态无缝集成 |
| **socketioxide** | 0.18 | Socket.IO 服务端 | 兼容 socket.io-client v4、支持 state 提取器、与 Axum Router 共享同一 Tokio runtime |
| **tokio** | 1 (full) | 异步运行时 | 多线程调度、TCP/WS 全异步、驱动所有 I/O |
| **tokio-tungstenite** | 0.29 | WebSocket 客户端 | 连接阿里云/vLLM WS、native-tls TLS 支持 |
| **reqwest** | 0.13 | HTTP 客户端 | vLLM ASR multipart 上传、multipart feature |
| **serde / serde_json** | 1 | 序列化 | 编译期零开销序列化、Socket.IO payload 解析 |
| **dashmap** | 6 | 并发 Map | SessionManager 存储活跃会话、分片锁减少争用 |
| **tracing** | 0.1 | 结构化日志 | 替代 log、支持 span 层级追踪 |
| **tracing-subscriber** | 0.3 | 日志订阅 | EnvFilter 动态过滤 + 文件滚动输出 |
| **bytes** | 1 | 字节缓冲 | Socket.IO binary 附件、零拷贝音频传输 |
| **uuid** | 1 (v4) | ID 生成 | 测试和日志中的唯一标识 |
| **async-trait** | 0.1 | 异步 trait | AsrProvider/TtsProvider trait 的 async 方法支持 |

Release 编译配置也体现了性能优先的设计意图：`opt-level = 3`、`lto = true`、`codegen-units = 1`、`strip = true`、`panic = "abort"`——这些设置牺牲了编译速度和 unwind 能力，换取最小二进制体积和最高运行时性能。

Sources: [Cargo.toml](Cargo.toml#L1-L61)

## 双协议接口：HTTP REST 与 Socket.IO 事件

服务同时暴露 HTTP 和 Socket.IO 两种协议接口，各自服务于不同的使用场景：

### HTTP REST API（无状态、一次性请求）

| 路由 | 方法 | 功能 | 适用场景 |
|------|------|------|----------|
| `/voice/health` | GET | 健康检查（含 ASR/TTS 延迟） | 监控系统、负载均衡器探活 |
| `/voice/asr` | POST | 批量语音识别（base64 音频） | 单次识别、非实时场景 |
| `/voice/diagnose` | GET | 诊断信息（配置脱敏摘要） | 运维排查、部署验证 |
| `/voice/tts` | GET | TTS 能力信息（模式、音色列表） | 前端初始化、能力发现 |

### Socket.IO 事件（有状态、实时流式交互）

Socket.IO `/audio` 命名空间承载了实时语音交互的全部事件，分为客户端→服务端和服务端→客户端两个方向：

**客户端 → 服务端（12 个事件）：** `session.start`、`session.end`、`asr-start`、`asr-audio`、`asr-end`、`synthesize`、`stop-synthesis`、`tts-text-chunk`、`tts-text-end`、`tts-speak-text`、`full-duplex.enable`、`session.metrics`

**服务端 → 客户端（13 个事件）：** `session.started`、`session.ended`、`transcription`、`audio_chunk`、`audio_start`、`audio_done`、`turn_state`、`barge_in_detected`、`audio_stopped`、`llm_stream`、`asr-ready`、`asr-auto-ended`、`asr-closed`、`error`

这些事件名称和 payload 格式与原 NestJS 版本完全一致，前端开发者无需修改任何 Socket.IO 调用代码。

Sources: [README.md](README.md#L28-L65), [http_routes.rs](src/http_routes.rs#L1-L128), [socket/audio.rs](src/socket/audio.rs#L1-L50), [socket/mod.rs](src/socket/mod.rs#L1-L60)

## Provider 双模式切换：vLLM 与阿里云

项目的语音能力通过 **Provider 抽象层**实现模式切换，只需修改 `config.yaml` 中的 `server.voice_mode` 字段即可在两种引擎之间切换，无需改动任何业务代码：

| 特性 | vLLM 模式 | 阿里云模式 |
|------|-----------|------------|
| **ASR 连接方式** | HTTP multipart 批量识别 | WebSocket 流式识别 |
| **TTS 连接方式** | WebSocket 持久连接 + 批量提交 | WebSocket commit 模式 + 定时器 |
| **并发控制** | Semaphore 信号量（默认 50） | 阿里云侧限流 |
| **延迟特性** | 本地部署、网络延迟低 | 云端服务、延迟受网络影响 |
| **适用场景** | 私有化部署、高并发低延迟 | 快速接入、无需自建推理服务 |
| **配置关键字** | `vllm.base_url`、`vllm.ws_base_url` | `aliyun.dashscope_api_key`、`aliyun.asr_url` |

`ProviderFactory` 在初始化时根据 `voice_mode` 创建对应的 ASR 和 TTS 实例，后续每个 `VoiceSession` 创建时会从工厂获取独立的 Provider 实例（per-session 模式），确保会话间状态隔离。

Sources: [providers/mod.rs](src/providers/mod.rs#L257-L347), [config.rs](src/config.rs#L1-L50)

## 运行方式与配置入口

服务默认读取当前目录下的 `config.yaml`；如果文件不存在，使用内置默认配置启动——这意味着零配置即可运行。`config.example.yaml` 仅作为配置样例参考，不参与运行时加载。也可以通过 `SIME_CONFIG=/path/to/config.yaml` 环境变量指定配置文件路径，此时如果文件不存在则启动失败（显式指定意味着用户有明确的配置意图）。

运行时环境变量覆盖机制保留了三个关键入口：

| 环境变量 | 覆盖目标 | 优先级说明 |
|----------|----------|------------|
| `SIME_CONFIG` | 配置文件路径 | 启动时生效，决定配置来源 |
| `RUST_LOG` | `logging.filter` | 运行时覆盖，支持 tracing EnvFilter 语法（如 `sime_asr_tts=debug`） |
| `DASHSCOPE_API_KEY` | `aliyun.dashscope_api_key` | 运行时覆盖，适合部署环境注入密钥、避免 YAML 明文存储 |

启动只需一行命令：`cargo run`。生产部署建议使用 `cargo build --release` 编译优化二进制。

Sources: [README.md](README.md#L67-L95), [config.rs](src/config.rs#L75-L115), [config.example.yaml](config.example.yaml#L1-L53)

## 阅读路线建议

本文档作为项目概览，建立了对 sime-asr-tts 的整体认知框架。接下来建议按照以下路线深入探索：

1. **快速上手**：先跑起来 → [快速启动：从配置到运行的完整步骤](2-kuai-su-qi-dong-cong-pei-zhi-dao-yun-xing-de-wan-zheng-bu-zou)，再理解配置 → [YAML 配置详解与环境变量覆盖机制](3-yaml-pei-zhi-xiang-jie-yu-huan-jing-bian-liang-fu-gai-ji-zhi)

2. **架构理解**：从宏观到微观 → [整体架构：Axum + Socket.IO 双协议网关设计](4-zheng-ti-jia-gou-axum-socket-io-shuang-xie-yi-wang-guan-she-ji) → [Socket.IO 事件全景：客户端与服务端双向事件映射](5-socket-io-shi-jian-quan-jing-ke-hu-duan-yu-fu-wu-duan-shuang-xiang-shi-jian-ying-she) → [语音会话数据流回路：从音频采集到合成回放的完整链路](6-yu-yin-hui-hua-shu-ju-liu-hui-lu-cong-yin-pin-cai-ji-dao-he-cheng-hui-fang-de-wan-zheng-lian-lu)

3. **会话管理深入**：[SessionManager：并发控制、分片锁与空闲回收机制](7-sessionmanager-bing-fa-kong-zhi-fen-pian-suo-yu-kong-xian-hui-shou-ji-zhi) → [VoiceSession：单连接状态机与 ASR/TTS 生命周期编排](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai) → [会话状态类型体系：SessionStatus、TurnState 与延迟指标](9-hui-hua-zhuang-tai-lei-xing-ti-xi-sessionstatus-turnstate-yu-yan-chi-zhi-biao)

4. **全双工与话轮**：[全双工模式启用与回调桥接](10-quan-shuang-gong-mo-shi-qi-yong-yu-hui-diao-qiao-jie-wire_full_duplex_callbacks) → [Barge-in 打断检测器](11-barge-in-da-duan-jian-ce-qi-rms-neng-liang-ji-suan-yu-yu-yin-chi-xu-shi-jian-pan-ding) → [TurnTakingManager](12-turntakingmanager-hua-lun-zhuang-tai-zhuan-huan-yu-zhong-duan-zhi-biao-zhui-zong) → [ASR 自动静默端点检测](13-asr-zi-dong-jing-mo-duan-dian-jian-ce-stable_interim_count-ji-zhi)

5. **Provider 实现**：从抽象到具体 → [AsrProvider 与 TtsProvider trait 设计](14-asrprovider-yu-ttsprovider-trait-she-ji-jie-kou-qi-yue-yu-sheng-ming-zhou-qi-fang-fa) → [ProviderFactory](15-providerfactory-mo-shi-qie-huan-vllm-aliyun-yu-bing-fa-xin-hao-liang-kong-zhi) → vLLM/阿里云各自的 ASR/TTS 实现详解

6. **基础设施**：[配置加载与解析](24-pei-zhi-jia-zai-yu-jie-xi-yamlconfig-nei-bu-jie-gou-serde-fan-xu-lie-hua-yu-mo-ren-zhi-ce-lue) → [日志子系统](25-ri-zhi-zi-xi-tong-shang-hai-shi-qu-ge-shi-hua-rotatinglogwriter-yu-gun-dong-bao-liu-ce-lue) → [优雅关闭](26-you-ya-guan-bi-ctrl-c-xin-hao-chu-li-yu-destroy_all-hui-hua-qing-li) → [spawn_logged](27-spawn_logged-hou-tai-ren-wu-panic-bu-huo-yu-an-quan-ren-wu-pai-fa)