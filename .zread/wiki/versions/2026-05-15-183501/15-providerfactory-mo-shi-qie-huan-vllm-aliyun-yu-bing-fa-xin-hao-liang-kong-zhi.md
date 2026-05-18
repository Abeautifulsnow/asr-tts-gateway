`ProviderFactory` 是整个语音服务的**Provider 抽象层入口**，负责根据运行时配置在 **vLLM** 与 **阿里云** 两套后端实现之间进行无缝切换，并为 vLLM 后端提供**全局并发信号量控制**。它将 ASR（自动语音识别）与 TTS（文本转语音）的底层差异封装在统一的 trait 接口之后，使上层 `SessionManager` 与 `VoiceSession` 无需关心具体使用的是哪一家云服务。理解 ProviderFactory 的设计，有助于掌握整个项目如何通过**工厂模式 + 策略模式**实现多后端解耦，以及如何在资源受限场景下做精细化并发管控。

## 核心职责：统一接口下的多后端封装

`ProviderFactory` 的核心设计哲学是**"配置即策略"**。它在启动时读取 `AppConfig.voice_mode`，根据该字段的值决定后续所有 ASR/TTS 请求的 Provider 实现。工厂内部维护一份克隆后的 `AppConfig`，并持有唯一的 `vllm_limit: Arc<Semaphore>` 信号量实例。该信号量被所有 vLLM Provider 共享，用于限制同时访问 vLLM 服务的并发数。无论最终后端是 vLLM 还是阿里云，对外暴露的 API 完全一致：`init_all` 用于初始化全局 Provider 模板，`create_asr` 和 `create_tts` 用于为每个语音会话创建独立的 Provider 实例，`recognize_once` 则提供一次性的 ASR 识别便利方法。

```rust
pub struct ProviderFactory {
    config: crate::config::AppConfig,
    asr: Option<Box<dyn AsrProvider>>,
    tts: Option<Box<dyn TtsProvider>>,
    vllm_limit: Arc<Semaphore>,
}
```

Sources: [mod.rs](src/providers/mod.rs#L247-L253)

## 模式切换机制：配置驱动的策略选择

### 切换开关：`voice_mode`

ProviderFactory 的模式切换逻辑非常简洁：在 `init_all`、`create_asr` 和 `create_tts` 中，通过 `match self.config.voice_mode.as_str()` 进行分支判断。当 `voice_mode` 为 `"aliyun"` 时，实例化 `AliyunAsrProvider` 和 `AliyunTtsProvider`；否则（默认 `"vllm"`），实例化 `VllmAsrProvider` 和 `VllmTtsProvider`。这种设计使得**切换后端仅需修改配置文件**，无需改动任何业务代码。

| 配置值 | ASR Provider | TTS Provider | 典型使用场景 |
|--------|--------------|--------------|--------------|
| `vllm` (默认) | `VllmAsrProvider` | `VllmTtsProvider` | 私有化部署、内网 vLLM 服务 |
| `aliyun` | `AliyunAsrProvider` | `AliyunTtsProvider` | 阿里云 DashScope 云端 API |

Sources: [mod.rs](src/providers/mod.rs#L265-L285)

### vLLM 与阿里云 Provider 的关键差异

两种后端的内部实现差异显著，这也是工厂模式价值所在。**vLLM ASR** 基于 HTTP multipart 批量识别，而 **阿里云 ASR** 基于 WebSocket 流式实时识别；**vLLM TTS** 通过 WebSocket 持久连接进行流式音频合成，而 **阿里云 TTS** 采用 commit 模式的 WebSocket 连接。这些差异被完全封装在各自的 Provider 实现中，上层通过统一的 `AsrProvider` 和 `TtsProvider` trait 调用。

```mermaid
graph TD
    A[ProviderFactory] -->|voice_mode = "vllm"| B[VllmAsrProvider]
    A -->|voice_mode = "vllm"| C[VllmTtsProvider]
    A -->|voice_mode = "aliyun"| D[AliyunAsrProvider]
    A -->|voice_mode = "aliyun"| E[AliyunTtsProvider]
    B -->|HTTP multipart| F[vLLM ASR Service]
    C -->|WebSocket streaming| G[vLLM TTS Service]
    D -->|WebSocket streaming| H[Aliyun DashScope ASR]
    E -->|WebSocket commit| I[Aliyun DashScope TTS]
    J[VoiceSession] -->|create_asr/create_tts| A
```

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs), [aliyun_asr.rs](src/providers/aliyun_asr.rs), [vllm_tts.rs](src/providers/vllm_tts.rs), [aliyun_tts.rs](src/providers/aliyun_tts.rs)

## 并发信号量控制：vLLM 的精细化资源管控

### 信号量的必要性与设计

vLLM 作为自托管的大模型推理服务，其并发能力受限于 GPU 显存和算力。如果不加控制，大量并发请求可能导致服务过载、响应延迟激增甚至 OOM（Out of Memory）。因此，**vLLM Provider 需要全局并发限制，而阿里云作为弹性云服务，由供应商在云端处理扩容，无需应用层额外控制**。

ProviderFactory 在 `new` 方法中根据 `config.vllm_max_concurrent`（默认 50）创建一个 `tokio::sync::Semaphore`，并通过 `Arc` 共享给所有 vLLM Provider 实例。当 `create_asr` 或 `create_tts` 创建 vLLM Provider 时，该信号量的克隆被注入到 Provider 内部。

```rust
impl ProviderFactory {
    pub fn new(config: &crate::config::AppConfig) -> Self {
        Self {
            config: config.clone(),
            asr: None,
            tts: None,
            vllm_limit: Arc::new(Semaphore::new(config.vllm_max_concurrent.max(1))),
        }
    }
}
```

Sources: [mod.rs](src/providers/mod.rs#L255-L263)

### 信号量的使用方式

在 vLLM Provider 内部，信号量通过 `try_acquire_owned()` 尝试获取一个许可。当并发数达到上限时，立即返回 `ProviderError::busy`，避免请求堆积。这种**快速失败（fail-fast）**策略比等待超时的设计更适合高并发实时语音场景，因为 ASR/TTS 请求通常有严格的延迟要求，排队等待往往意味着用户体验下降。

以 `VllmAsrProvider` 为例，在 `recognize` 方法中：

```rust
let _permit = self
    .limit
    .clone()
    .try_acquire_owned()
    .map_err(|_| ProviderError::busy("vLLM concurrency limit reached"))?;
```

Sources: [vllm_asr.rs](src/providers/vllm_asr.rs#L70-L73)

而在 `VllmTtsProvider` 中，信号量许可在 `start_sentence` 中延迟获取，确保持久连接建立后才占用并发资源：

```rust
{
    let mut guard = self.inner.lock().await;
    if guard.active_permit.is_none() {
        guard.active_permit = Some(
            self.limit
                .clone()
                .try_acquire_owned()
                .map_err(|_| ProviderError::busy("vLLM concurrency limit reached"))?,
        );
    }
}
```

Sources: [vllm_tts.rs](src/providers/vllm_tts.rs#L455-L463)

### 阿里云 Provider 的信号量策略

阿里云 Provider（`AliyunAsrProvider` 和 `AliyunTtsProvider`）在构造时**不接收信号量参数**。这是因为阿里云 DashScope 作为云端服务，其并发能力由阿里云基础设施保障，应用层无需也不应做额外的并发限制。这种**差异化注入**体现了工厂模式的灵活性：同一套接口，不同实现按需获取不同资源。

Sources: [aliyun_asr.rs](src/providers/aliyun_asr.rs#L78-L96), [aliyun_tts.rs](src/providers/aliyun_tts.rs#L86-L104)

## 生命周期管理：模板实例与会话实例

### `init_all`：全局 Provider 模板

`init_all` 在应用启动时（`main.rs` 中）被调用一次，创建两个**全局 Provider 实例**作为模板。这些实例主要用于健康检查和诊断接口（如 `/voice/health`），不直接参与语音会话处理。通过 `get_asr()` 和 `get_tts()` 可以获取这些全局实例的引用。

```rust
pub async fn init_all(&mut self) -> ProviderResult<()> {
    let asr: Box<dyn AsrProvider> = match self.config.voice_mode.as_str() {
        "aliyun" => Box::new(aliyun_asr::AliyunAsrProvider::new(&self.config)),
        _ => Box::new(vllm_asr::VllmAsrProvider::new(
            &self.config,
            self.vllm_limit.clone(),
        )),
    };
    let tts: Box<dyn TtsProvider> = match self.config.voice_mode.as_str() {
        "aliyun" => Box::new(aliyun_tts::AliyunTtsProvider::new(&self.config)),
        _ => Box::new(vllm_tts::VllmTtsProvider::new(
            &self.config,
            self.vllm_limit.clone(),
        )),
    };
    asr.init().await?;
    tts.init().await?;
    self.asr = Some(asr);
    self.tts = Some(tts);
    Ok(())
}
```

Sources: [mod.rs](src/providers/mod.rs#L265-L285)

### `create_asr` / `create_tts`：会话级 Provider 实例

每个语音会话（`VoiceSession`）拥有独立的 ASR 和 TTS Provider 实例，由 `SessionManager::create_session` 调用 `create_asr` 和 `create_tts` 创建。这种**每会话独立实例**的设计确保了会话状态隔离，避免不同会话间的数据混淆。vLLM Provider 实例共享同一个 `Arc<Semaphore>`，而阿里云 Provider 实例则完全独立。

```rust
let asr: Arc<dyn crate::providers::AsrProvider> = Arc::from(self.factory.create_asr());
let tts: Arc<dyn crate::providers::TtsProvider> = Arc::from(self.factory.create_tts());
```

Sources: [mod.rs](src/session/mod.rs#L157-L158)

### `recognize_once`：一次性 ASR 识别

`recognize_once` 是为 HTTP API（`/voice/asr`）设计的便利方法，封装了"创建 → 配置 → 识别 → 销毁"的完整生命周期。它使用 `create_asr` 创建临时实例，执行一次批量识别后立即销毁，确保资源及时释放。

```rust
pub async fn recognize_once(
    &self,
    audio: &[u8],
    session_id: &str,
) -> ProviderResult<AsrResult> {
    let asr = self.create_asr();
    asr.init().await?;
    if let Err(e) = asr.configure(...).await {
        let _ = asr.destroy().await;
        return Err(e);
    }
    let result = asr.recognize(audio, session_id).await;
    if let Err(e) = asr.destroy().await {
        tracing::warn!("[{session_id}] ASR one-shot destroy failed: {e}");
    }
    result
}
```

Sources: [mod.rs](src/providers/mod.rs#L323-L345)

## 配置关联与信号量参数

`ProviderFactory` 的并发控制能力与配置紧密关联。以下是相关配置项的说明：

| 配置项 | 类型 | 默认值 | 说明 |
|--------|------|--------|------|
| `server.voice_mode` | `String` | `"vllm"` | 全局模式切换开关，`"vllm"` 或 `"aliyun"` |
| `vllm.max_concurrent` | `usize` | `50` | vLLM 后端全局并发信号量大小 |

配置加载后，`vllm_max_concurrent` 被映射到 `AppConfig` 的 `vllm_max_concurrent` 字段，最终在 `ProviderFactory::new` 中用于初始化信号量。

Sources: [config.rs](src/config.rs#L10-L38)

## 总结与延伸阅读

`ProviderFactory` 通过**工厂模式 + 策略模式**的组合，实现了以下核心目标：
1. **后端解耦**：vLLM 与阿里云的差异对上层完全透明，切换仅需改配置。
2. **并发管控**：vLLM 信号量防止自托管服务过载，阿里云则无需应用层干预。
3. **生命周期隔离**：全局模板实例用于健康检查，会话级实例确保状态隔离。

如需深入了解各 Provider 的具体实现，可参考以下页面：
- [vLLM ASR：HTTP multipart 批量识别与流式音频缓冲](17-vllm-asr-http-multipart-pi-liang-shi-bie-yu-liu-shi-yin-pin-huan-chong)
- [vLLM TTS：WebSocket 持久连接、延迟批量提交与 sentence_id 映射](18-vllm-tts-websocket-chi-jiu-lian-jie-yan-chi-pi-liang-ti-jiao-yu-sentence_id-ying-she)
- [阿里云 ASR：WebSocket 流式识别与后台读取 task 架构](20-a-li-yun-asr-websocket-liu-shi-shi-bie-yu-hou-tai-du-qu-task-jia-gou)
- [阿里云 TTS：commit 模式连接、批量定时器与 config_generation 重连](21-a-li-yun-tts-commit-mo-shi-lian-jie-pi-liang-ding-shi-qi-yu-config_generation-zhong-lian)