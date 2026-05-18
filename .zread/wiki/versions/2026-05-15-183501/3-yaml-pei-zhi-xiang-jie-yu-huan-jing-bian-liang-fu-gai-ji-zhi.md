本文系统解析 `config.yaml` 的完整结构、每个配置字段的默认值策略、YAML 到运行时 `AppConfig` 的转换逻辑，以及环境变量如何在加载后覆盖特定敏感字段。掌握这套三层配置机制（YAML 文件 → 内置默认值 → 环境变量覆盖），是灵活部署和运维 sime-asr-tts 服务的关键前提。

Sources: [config.rs](src/config.rs#L1-L150), [config.example.yaml](config.example.yaml#L1-L53)

## 配置加载的三级优先链

配置系统采用**优先级递增**的三级加载链：**内置默认值 → YAML 文件 → 环境变量覆盖**。这意味着即使完全不存在配置文件，服务也能以内置默认值正常启动；YAML 文件中声明的值会覆盖默认值；而环境变量则作为最终裁决层，覆盖 YAML 中的对应字段。

```mermaid
flowchart TD
    A["启动"] --> B{"SIME_CONFIG 环境变量是否设置？"}
    B -- 是 --> C["读取指定路径的 YAML 文件"]
    B -- 否 --> D{"config.yaml 是否存在于当前目录？"}
    D -- 是 --> E["读取 config.yaml"]
    D -- 否 --> F["使用 YamlConfig::default() 内置默认值"]
    C --> G["serde_yaml 反序列化 → YamlConfig"]
    E --> G
    F --> G
    G --> H["YamlConfig → AppConfig 转换"]
    H --> I["apply_runtime_env_overrides()"]
    I --> J{"RUST_LOG 环境变量是否存在且非空？"}
    J -- 是 --> K["覆盖 log_filter"]
    J -- 否 --> L["保留 YAML/默认值"]
    K --> M{"DASHSCOPE_API_KEY 环境变量是否存在且非空？"}
    L --> M
    M -- 是 --> N["覆盖 dashscope_api_key"]
    M -- 否 --> O["保留 YAML/默认值"]
    N --> P["最终 AppConfig 就绪"]
    O --> P
```

**配置文件路径**的定位逻辑同样遵循优先级原则：优先读取环境变量 `SIME_CONFIG` 指定的路径；若未设置，则尝试当前目录下的 `config.yaml`；若后者也不存在，则直接使用内置默认值。值得注意的是，通过 `SIME_CONFIG` 指定的路径**必须**存在，否则将返回 `ConfigError::Read` 错误而非静默降级——这是有意设计的安全边界，防止运维人员在显式指定路径后因文件缺失而意外运行默认配置。

Sources: [config.rs](src/config.rs#L96-L112), [config.rs](src/config.rs#L137-L149)

## YAML 配置全字段详解

配置文件由六个顶层节组成，每个节对应一个内部 `Deserialize` 结构体。所有结构体均标注 `#[serde(default, deny_unknown_fields)]`：`default` 保证缺失字段自动填充默认值，`deny_unknown_fields` 则在遇到未知键时报错，避免配置拼写错误被静默忽略。

### server 节 — 服务端口与运行模式

| YAML 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `voice_mode` | String | `"vllm"` | 运行模式：`vllm` 或 `aliyun`，决定 Provider 路径 |
| `port` | u16 | `9999` | HTTP + Socket.IO 监听端口 |
| `allowed_origins` | Vec\<String\> | `["http://localhost:3000"]` | CORS 允许的来源列表 |

`allowed_origins` 支持两种写法：标准 YAML 数组（`- http://localhost:3000`）和逗号分隔字符串（`http://localhost:3000, http://127.0.0.1:5173`）。后者的支持通过自定义反序列化器 `deserialize_allowed_origins` 实现，内部使用 `#[serde(untagged)]` 枚举先尝试数组解析、再回退到逗号拆分，兼容历史配置格式。

Sources: [config.rs](src/config.rs#L163-L185), [config.rs](src/config.rs#L349-L359), [config.rs](src/config.rs#L483-L505)

### logging 节 — 日志级别、文件输出与滚动策略

| YAML 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `level` | String | `"info"` | 日志级别：trace/debug/info/warn/error |
| `filter` | Option\<String\> | `None` | 透传给 `EnvFilter` 的自定义过滤表达式 |
| `location` | bool | `false` | 是否在日志中显示源码位置（文件名+行号） |
| `file` | Option\<String\> | `None` | 日志文件路径；设为 `false`/`off`/`none`/`null`/`0`/空字符串则禁用 |
| `rotation.max_size_mb` | u64 | `100` | 单个日志文件超过此大小（MB）后触发滚动 |
| `rotation.max_files` | Option\<usize\> | `None` | **遗留别名**，若存在则覆盖 `retention.max_files` |
| `retention.max_age_days` | u64 | `7` | 超过此天数的历史滚动文件将被删除 |
| `retention.max_files` | usize | `7` | 最多保留的滚动文件数量（磁盘用量兜底） |

**filter 与 level 的关系**：当 `filter` 存在且非空时，它直接成为运行时 `AppConfig.log_filter`；否则系统自动合成 `"sime_asr_tts={level}"` 格式的过滤器。这意味着 `level` 字段仅在未提供 `filter` 时生效——这是一种层级设计，`level` 是便捷简写，`filter` 是精确控制。

**file 字段的"禁用"语义**：`file` 字段通过自定义反序列化器 `deserialize_optional_string` 和归一化函数 `normalize_optional_string` 实现了丰富的禁用表达。YAML 中写入 `false`、`off`、`none`、`null`、`0` 或空字符串，均会被归一化为 `None`，即禁用文件日志。这一设计消除了 YAML 布尔值与字符串值之间的歧义——在 YAML 1.1 规范中，`off`、`no`、`none` 本身就是布尔 `false` 的别名，系统统一处理避免了混淆。

**rotation.max_files 的遗留别名机制**：`From<YamlConfig>` 转换时，若 `rotation.max_files` 存在（`Some`），它会覆盖 `retention.max_files` 的值；若不存在（`None`），则采用 `retention.max_files`。这允许旧配置文件继续使用 `rotation.max_files` 而无需迁移，同时新配置推荐使用 `retention.max_files` 以保持语义清晰。另外，YAML 中 `max_size_mb` 的值在转换时被乘以 `1024 * 1024` 变为字节单位存入 `AppConfig.log_rotation.max_size_bytes`。

Sources: [config.rs](src/config.rs#L187-L254), [config.rs](src/config.rs#L361-L377), [config.rs](src/config.rs#L429-L458), [config.rs](src/config.rs#L507-L543)

### vllm 节 — 本地推理引擎连接参数

| YAML 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `base_url` | String | `"http://localhost:8000"` | vLLM HTTP 服务基础地址 |
| `asr_model` | String | `"Qwen/Qwen3-ASR-1.7B"` | ASR 识别模型标识 |
| `tts_model` | String | `"Qwen/Qwen3-TTS-12Hz-1.7B-CustomVoice"` | TTS 合成模型标识 |
| `max_concurrent` | usize | `50` | 并发信号量上限，控制同时处理的请求数 |
| `ws_base_url` | Option\<String\> | `None` | TTS WebSocket 基础地址；留空则从 `base_url` 推导 |
| `ws_path` | String | `"/v1/audio/speech/stream"` | TTS WebSocket 路径 |

**ws_base_url 的自动推导**：当 YAML 中不填写 `ws_base_url`（或填写空值/禁用值），`From<YamlConfig>` 转换会将其归一化为空字符串 `""`。运行时 [ProviderFactory](15-providerfactory-mo-shi-qie-huan-vllm-aliyun-yu-bing-fa-xin-hao-liang-kong-zhi) 在创建 vLLM TTS 连接时，若发现 `ws_base_url` 为空，会基于 `base_url` 自动推导出 WebSocket 地址（将 `http://` 替换为 `ws://`），免除运维人员手动维护两套地址的负担。

Sources: [config.rs](src/config.rs#L256-L284), [config.rs](src/config.rs#L381-L399), [config.rs](src/config.rs#L464-L465)

### aliyun 节 — 阿里云 DashScope 服务参数

| YAML 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `dashscope_api_key` | Option\<String\> | `None` | DashScope API 密钥；**推荐通过环境变量提供** |
| `asr_model` | String | `"qwen3-asr-flash-realtime"` | 阿里云 ASR 实时识别模型 |
| `tts_model` | String | `"qwen3-tts-instruct-flash-realtime"` | 阿里云 TTS 实时合成模型 |
| `asr_url` | String | `"wss://dashscope.aliyuncs.com/api-ws/v1/realtime"` | ASR WebSocket 连接地址 |
| `tts_url` | String | `"wss://dashscope.aliyuncs.com/api-ws/v1/realtime"` | TTS WebSocket 连接地址 |

`dashscope_api_key` 在 YAML 中也经过 `normalize_optional_string` 归一化处理，支持与 `logging.file` 相同的禁用语义。但更关键的是——此字段是**环境变量覆盖**的核心目标，下文将详细阐述。

Sources: [config.rs](src/config.rs#L286-L311), [config.rs](src/config.rs#L401-L411), [config.rs](src/config.rs#L467-L468)

### session 节 — 会话并发与空闲回收

| YAML 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `max_concurrent_sessions` | usize | `50` | 最大同时活跃会话数 |
| `idle_timeout_ms` | u64 | `30000`（30秒） | 会话空闲超时毫秒数，超时后自动回收 |

注意 YAML 示例文件中 `idle_timeout_ms` 写的是 `60000`（60秒），而代码内置默认值是 `30000`（30秒）——这意味着示例文件有意放宽了超时时间以适应开发场景，生产部署需根据实际话轮节奏调整。此参数的运行时行为详见 [SessionManager：并发控制、分片锁与空闲回收机制](7-sessionmanager-bing-fa-kong-zhi-fen-pian-suo-yu-kong-xian-hui-shou-ji-zhi)。

Sources: [config.rs](src/config.rs#L313-L329), [config.rs](src/config.rs#L413-L419)

### audio 节 — 音频采样率

| YAML 字段 | 类型 | 默认值 | 说明 |
|---|---|---|---|
| `asr_sample_rate` | u32 | `16000` | ASR 输入音频采样率（Hz） |
| `tts_sample_rate` | u32 | `24000` | TTS 输出音频采样率（Hz） |

这两个采样率直接对应 Provider 合约要求：vLLM 和阿里云的 ASR 均期望 16kHz PCM 输入，阿里云 TTS 输出 24kHz 音频。除非 Provider 侧合约变更，不建议修改这些值。

Sources: [config.rs](src/config.rs#L331-L347), [config.rs](src/config.rs#L421-L427)

## 环境变量覆盖机制详解

环境变量覆盖发生在 YAML 加载与 `AppConfig` 构建完成**之后**，由 `apply_runtime_env_overrides` 方法执行。当前系统仅支持两个环境变量的覆盖：

| 环境变量 | 覆盖目标 | 覆盖条件 | 设计意图 |
|---|---|---|---|
| `RUST_LOG` | `AppConfig.log_filter` | 值非空（trim 后不为空字符串） | 运行时动态调整日志级别，无需修改配置文件 |
| `DASHSCOPE_API_KEY` | `AppConfig.dashscope_api_key` | 值非空（trim 后不为空字符串） | 避免密钥硬编码在 YAML 文件中，符合 12-Factor 安全原则 |

**覆盖的空值守卫**：两个覆盖逻辑都包含 `!value.trim().is_empty()` 检查。这意味着设置 `RUST_LOG=""` 或 `DASHSCOPE_API_KEY=""` 不会覆盖 YAML 中已有的值——只有真正非空的环境变量才生效。这是一种防御性设计，防止运维人员在清理环境变量时误设空字符串导致配置被意外清空。

**密钥管理的最佳实践**：`dashscope_api_key` 在 YAML 中应填写占位值（如 `your-api-key`）或留空，真实密钥通过 `DASHSCOPE_API_KEY` 环境变量注入。配置示例文件的注释已明确提示："Prefer setting DASHSCOPE_API_KEY in the process environment for deployed secrets." 这一模式将敏感数据与配置文件解耦，使配置文件可安全提交至版本控制，而密钥由部署环境注入。

Sources: [config.rs](src/config.rs#L137-L149), [config.example.yaml](config.example.yaml#L38-L39)

## 特殊反序列化行为

### UTF-8 BOM 自动剥离

`from_yaml_str` 方法在解析前会检测并移除 UTF-8 BOM（`\u{feff}`）。部分 Windows 编辑器（如记事本）在保存 UTF-8 文件时会自动添加 BOM 标记，而 YAML 解析器不识别 BOM——缺少此剥离逻辑将导致配置文件解析失败。这一细节对跨平台协作至关重要。

Sources: [config.rs](src/config.rs#L127-L128)

### deny_unknown_fields 的安全边界

所有内部 `Deserialize` 结构体均标注 `#[serde(deny_unknown_fields)]`。当 YAML 中出现拼写错误的键名（如把 `voice_mode` 写成 `voice_mod`），serde 将立即报错而非静默忽略。这确保了配置错误在启动阶段即被发现，避免运行时因配置未生效而产生的排查困境。

Sources: [config.rs](src/config.rs#L153-L161)

### 空配置文件与部分配置的降级策略

`from_yaml_str` 中，若 YAML 内容 trim 后为空字符串，直接使用 `YamlConfig::default()`——空文件等于不写任何配置。而 `#[serde(default)]` 保证每个结构体的每个字段都有独立默认值函数，因此 YAML 中只需声明需要修改的字段，缺失字段自动填充默认值。例如仅写 `server: { port: 8081 }` 即可运行，其余 20+ 个字段全部保持内置默认值。

Sources: [config.rs](src/config.rs#L129-L134), [config.rs](src/config.rs#L745-L767)

## 默认值速查表

以下表格汇总所有配置字段的内置默认值，便于运维人员快速判断哪些字段需要显式声明：

| 节 | 字段 | 内置默认值 | 备注 |
|---|---|---|---|
| server | port | 9999 | |
| server | voice_mode | `"vllm"` | |
| server | allowed_origins | `["http://localhost:3000"]` | |
| logging | level | `"info"` | 仅在 filter 为空时生效 |
| logging | filter | None | 存在时覆盖 level |
| logging | location | false | |
| logging | file | None | 多种禁用写法均归一化为 None |
| logging.rotation | max_size_mb | 100 | 转换为字节：100 × 1024² |
| logging.rotation | max_files | None | 遗留别名，覆盖 retention.max_files |
| logging.retention | max_age_days | 7 | 0 表示不按时间清理 |
| logging.retention | max_files | 7 | 可被 rotation.max_files 覆盖 |
| vllm | base_url | `"http://localhost:8000"` | |
| vllm | asr_model | `"Qwen/Qwen3-ASR-1.7B"` | |
| vllm | tts_model | `"Qwen/Qwen3-TTS-12Hz-1.7B-CustomVoice"` | |
| vllm | max_concurrent | 50 | |
| vllm | ws_base_url | None | 空时从 base_url 推导 |
| vllm | ws_path | `"/v1/audio/speech/stream"` | |
| aliyun | dashscope_api_key | None | 推荐通过环境变量覆盖 |
| aliyun | asr_model | `"qwen3-asr-flash-realtime"` | |
| aliyun | tts_model | `"qwen3-tts-instruct-flash-realtime"` | |
| aliyun | asr_url | `"wss://dashscope.aliyuncs.com/api-ws/v1/realtime"` | |
| aliyun | tts_url | `"wss://dashscope.aliyuncs.com/api-ws/v1/realtime"` | |
| session | max_concurrent_sessions | 50 | |
| session | idle_timeout_ms | 30000 | 示例文件用 60000 |
| audio | asr_sample_rate | 16000 | |
| audio | tts_sample_rate | 24000 | |

Sources: [config.rs](src/config.rs#L349-L427)

## 完整配置示例与推荐实践

以下是推荐的生产部署配置模板，包含关键注释和密钥管理的最佳实践：

```yaml
# 指定运行模式：vllm（本地推理）或 aliyun（云端 DashScope）
server:
  voice_mode: vllm
  port: 9999
  allowed_origins:
    - https://your-production-domain.com

logging:
  level: info
  # 高级场景：使用 filter 精确控制模块级别
  # filter: sime_asr_tts=debug,tower_http=info
  location: false
  file: logs/sime-asr-tts.log    # 生产环境建议启用文件日志
  rotation:
    max_size_mb: 100
  retention:
    max_age_days: 7
    max_files: 7

vllm:
  base_url: http://localhost:8000
  asr_model: Qwen/Qwen3-ASR-1.7B
  tts_model: Qwen/Qwen3-TTS-12Hz-1.7B-CustomVoice
  max_concurrent: 50
  # ws_base_url: 留空，运行时自动从 base_url 推导
  ws_path: /v1/audio/speech/stream

aliyun:
  # 密钥通过 DASHSCOPE_API_KEY 环境变量注入，YAML 中保留占位值
  dashscope_api_key: your-api-key
  asr_model: qwen3-asr-flash-realtime
  tts_model: qwen3-tts-instruct-flash-realtime
  asr_url: wss://dashscope.aliyuncs.com/api-ws/v1/realtime
  tts_url: wss://dashscope.aliyuncs.com/api-ws/v1/realtime

session:
  max_concurrent_sessions: 20
  idle_timeout_ms: 60000

audio:
  asr_sample_rate: 16000
  tts_sample_rate: 24000
```

**部署时的环境变量设置**：

```bash
# 方式一：直接在 shell 中设置
export DASHSCOPE_API_KEY=sk-your-real-api-key
export RUST_LOG=sime_asr_tts=debug    # 运行时覆盖日志级别

# 方式二：指定自定义配置文件路径
export SIME_CONFIG=/path/to/custom-config.yaml

# 方式三：启动命令行中临时注入
DASHSCOPE_API_KEY=sk-your-real-api-key RUST_LOG=warn ./sime-asr-tts
```

Sources: [config.example.yaml](config.example.yaml#L1-L53), [config.rs](src/config.rs#L8-L9)

## 从这里继续

理解配置系统的结构后，下一步建议深入以下主题：

- **YamlConfig 内部结构、serde 反序列化与默认值策略**的更深层分析：参见 [配置加载与解析：YamlConfig 内部结构、serde 反序列化与默认值策略](24-pei-zhi-jia-zai-yu-jie-xi-yamlconfig-nei-bu-jie-gou-serde-fan-xu-lie-hua-yu-mo-ren-zhi-ce-lue)
- **配置如何驱动 Provider 模式切换与并发控制**：参见 [ProviderFactory：模式切换（vllm/aliyun）与并发信号量控制](15-providerfactory-mo-shi-qie-huan-vllm-aliyun-yu-bing-fa-xin-hao-liang-kong-zhi)
- **配置如何影响会话管理行为**：参见 [SessionManager：并发控制、分片锁与空闲回收机制](7-sessionmanager-bing-fa-kong-zhi-fen-pian-suo-yu-kong-xian-hui-shou-ji-zhi)
- **日志滚动与保留的完整运行时实现**：参见 [日志子系统：上海时区格式化、RotatingLogWriter 与滚动保留策略](25-ri-zhi-zi-xi-tong-shang-hai-shi-qu-ge-shi-hua-rotatinglogwriter-yu-gun-dong-bao-liu-ce-lue)