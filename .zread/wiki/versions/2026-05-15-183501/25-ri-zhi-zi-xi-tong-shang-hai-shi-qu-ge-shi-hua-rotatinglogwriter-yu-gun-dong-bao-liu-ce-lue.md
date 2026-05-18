本篇深入解析 sime-asr-tts 日志子系统的三大核心机制：**上海时区时间格式化**（确保运维人员看到的是本地时间而非 UTC）、**RotatingLogWriter 滚动写入器**（基于文件体积的自动轮转）、以及**双维保留策略**（年龄淘汰 + 数量上限的双重磁盘防护）。整个日志子系统自包含于 [main.rs](src/main.rs)，配置模型则定义在 [config.rs](src/config.rs)，两者通过 `AppConfig` 的 `log_rotation` 与 `log_retention` 字段衔接。

## 整体架构：从配置到输出的数据流

日志子系统的启动流程是一条清晰的 **配置解析 → 初始化 → 双通道输出** 链路。`init_logging` 函数是整条链路的编排者，它接收 `AppConfig`，构建 `ShanghaiTimer` 与 `EnvFilter`，然后根据是否配置了 `log_file` 字段决定输出通道的数量——仅 stdout 或 stdout + file 双通道。当文件日志启用时，`RotatingLogWriter` 作为 `std::io::Write` 的实现体被包裹在 `std::sync::Mutex` 中，成为 tracing-subscriber 的 file layer 写入目标。

```mermaid
flowchart TD
    A["AppConfig.load()"] --> B["init_logging(config)"]
    B --> C["EnvFilter::try_new(log_filter)"]
    B --> D["ShanghaiTimer (UTC+8)"]
    B --> E{"config.log_file?"}
    E -- "Some(path)" --> F["RotatingLogWriter::new(path, rotation, retention)"]
    F --> G["Mutex&lt;RotatingLogWriter&gt;"]
    G --> H["tracing_subscriber::registry()"]
    H --> I["stdout_layer (with_timer + with_file + with_line_number)"]
    H --> J["file_layer (with_timer + with_ansi=false + with_writer=Mutex)"]
    I --> K[".init()"]
    J --> K
    E -- "None" --> L["tracing_subscriber::registry()"]
    L --> M["stdout_layer only"]
    M --> N[".init()"]
    
    style F fill:#f9e79f,stroke:#d4ac0d
    style D fill:#aed6f1,stroke:#2980b9
    style C fill:#d5f5e3,stroke:#27ae60
```

Sources: [main.rs](src/main.rs#L228-L257), [config.rs](src/config.rs#L429-L480)

## ShanghaiTimer：上海时区时间格式化

**核心问题**：服务器日志通常使用 UTC 时间戳，但对于中国境内的运维团队，UTC+0 时间与本地感知存在 8 小时偏差，排障时需要手动换算，极易出错。`ShanghaiTimer` 通过实现 tracing-subscriber 的 `FormatTime` trait，将每条日志的时间戳自动转换为 **Asia/Shanghai (UTC+8)** 格式，消除了这一认知摩擦。

### 实现细节

`ShanghaiTimer` 是一个零大小单元结构体（`#[derive(Clone, Copy)]`），其 `FormatTime` 实现仅做一件事：调用 `format_shanghai_time` 并将结果写入 tracing 的 `Writer`：

```rust
#[derive(Clone, Copy)]
struct ShanghaiTimer;

impl FormatTime for ShanghaiTimer {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", format_shanghai_time(chrono::Utc::now()))
    }
}
```

`format_shanghai_time` 函数是时间转换的核心引擎。它通过 `chrono::FixedOffset::east_opt(8 * 3600)` 构造 UTC+8 的固定偏移量（该值在编译期即可确定有效，因此用 `expect` 而非运行时错误处理），然后将 UTC 时间投影到该偏移时区，最终以 ISO 8601 微秒精度格式输出：

```rust
fn format_shanghai_time(now_utc: chrono::DateTime<chrono::Utc>) -> String {
    let offset = chrono::FixedOffset::east_opt(8 * 3600).expect("valid Shanghai UTC offset");
    now_utc
        .with_timezone(&offset)
        .format("%Y-%m-%dT%H:%M:%S%.6f%:z")
        .to_string()
}
```

输出格式示例：`2026-05-15T09:23:19.000000+08:00`。其中 `%.6f` 保证微秒级精度（6 位小数），`%:z` 输出带冒号的时区偏移（`+08:00`）。这一格式的选择兼顾了**机器可解析性**（ISO 8601 标准）与**人类可读性**（尾部时区标记明确指示这是本地时间而非 UTC）。

Sources: [main.rs](src/main.rs#L31-L46)

### 时间格式化的关键设计决策

| 决策维度 | 选择 | 理由 |
|----------|------|------|
| 时区类型 | `FixedOffset` 而非 `chrono_tz::Tz` | 避免引入额外依赖；UTC+8 是固定偏移，无需时区数据库 |
| 精度级别 | 微秒（`%.6f`） | 语音服务的 ASR/TTS 延迟指标以毫秒计量，日志时间需要匹配这一精度层级 |
| 偏移表示 | `+08:00`（`%:z`）而非 `+0800` | ISO 8601 扩展格式，冒号分隔更易人眼辨读 |
| 错误处理 | `expect("valid Shanghai UTC offset")` | `8 * 3600` 在 `i32` 范围内且合法，运行时失败属编程错误而非用户输入错误 |

Sources: [main.rs](src/main.rs#L40-L46)

### 双通道共享同一 Timer

一个值得注意的架构细节：`ShanghaiTimer` 在 `init_logging` 中被构造为单一实例 `timer`，然后同时传入 stdout layer 和 file layer。这意味着**两个输出通道的时间戳完全一致**——当你同时在终端和文件中查看同一条日志时，时间戳不会因通道不同而产生偏差。此外，file layer 额外设置了 `with_ansi(false)`，确保文件中的日志不包含 ANSI 颜色转义码，保持纯文本的可解析性。

Sources: [main.rs](src/main.rs#L228-L257)

## RotatingLogWriter：基于体积的滚动写入器

**核心问题**：长期运行的语音服务日志量极大（每个会话产生 ASR 识别结果、TTS 合成请求、延迟指标等多条记录），如果不加限制，单文件增长将消耗磁盘空间并降低日志检索效率。`RotatingLogWriter` 实现了 `std::io::Write` trait，在每次写入前自动检测当前文件体积，超过阈值时触发滚动轮转。

### 结构体字段与职责

```rust
struct RotatingLogWriter {
    path: PathBuf,           // 当前活跃日志文件路径
    max_size_bytes: u64,     // 滚动触发阈值（字节）
    max_age: Option<Duration>, // 保留策略：最大年龄（天数转换为秒数）
    max_files: usize,        // 保留策略：最大保留文件数
    file: std::fs::File,     // 当前打开的文件句柄
    current_size: u64,       // 当前文件已写入字节计数
}
```

Sources: [main.rs](src/main.rs#L56-L63)

### 初始化流程：构造 + 立即执行保留清理

`RotatingLogWriter::new` 的初始化并非简单的文件打开——它是一个 **构造 + 清理** 的复合操作：

1. 通过 `open_log_file` 打开（或创建）目标路径的日志文件，同时自动创建父目录
2. 通过 `file.metadata().len()` 获取当前文件大小，作为 `current_size` 的初始值——这意味着**服务重启后滚动逻辑继续有效**，不会因为进程重启而丢失文件体积信息
3. 构造 `max_age`：通过 `retention_max_age` 将 `max_age_days` 转换为 `Duration`（`0` 天映射为 `None`，表示不设年龄限制）
4. 立即调用 `enforce_retention()`——在进程启动阶段就清理过期和超量文件，确保磁盘空间在日志写入开始前就处于合规状态

Sources: [main.rs](src/main.rs#L66-L85)

### open_log_file：自动创建父目录

`open_log_file` 是一个看似简单却不可忽视的辅助函数。它处理了日志路径的**目录不存在**场景：如果路径包含父目录（如 `logs/service.log` 中的 `logs/`），则自动调用 `std::fs::create_dir_all` 创建整个目录链。文件以 `append` 模式打开，确保滚动后新文件的写入是追加而非覆盖。

Sources: [main.rs](src/main.rs#L48-L54)

### 滚动机制：rotate_if_needed 的触发与执行

`Write::write` 的实现是滚动机制的触发入口——每次写入前都调用 `rotate_if_needed(buf.len())`，检测当前文件体积加上本次写入长度是否超过阈值：

```rust
fn rotate_if_needed(&mut self, incoming_len: usize) -> io::Result<()> {
    if self.max_size_bytes == 0
        || self.max_files == 0
        || self.current_size.saturating_add(incoming_len as u64) <= self.max_size_bytes
    {
        return Ok(());
    }
    // ... 执行滚动
}
```

**短路守卫**值得深入解读：当 `max_size_bytes == 0` 或 `max_files == 0` 时，函数立即返回 `Ok(())`——这并非 bug，而是**显式禁用机制**。用户将 `rotation.max_size_mb` 或 `retention.max_files` 设为 0 时，等于声明"我不需要滚动/保留限制"，写入器遵从这一意图跳过所有滚动逻辑。`saturating_add` 则防止了 `current_size + incoming_len` 的溢出风险。

当条件不满足（文件即将超限），滚动流程按以下步骤执行：

```mermaid
flowchart LR
    A["flush 当前文件"] --> B["rotate_existing_files<br/>编号递增重命名"]
    B --> C["rename 活跃文件 → .1"]
    C --> D["open_log_file 创建新活跃文件"]
    D --> E["current_size = 0"]
    E --> F["enforce_retention<br/>清理过期+超量文件"]
```

Sources: [main.rs](src/main.rs#L87-L105)

### rotate_existing_files：编号递增重命名算法

滚动操作的核心难点在于**编号递增重命名**——必须先重命名高编号文件，再重命名低编号文件，否则会出现编号冲突。算法从 `max_files` 逆序遍历到 `1`：

- 若 `index == max_files`：删除该文件（最老的轮转文件被淘汰）
- 若 `index < max_files`：将 `service.log.{index}` 重命名为 `service.log.{index+1}`

这一逆序策略保证了每一步重命名时目标编号位置都是空的（已被更高编号的步骤清理或推进），避免了 `service.log.1 → service.log.2` 与 `service.log.2 → service.log.3` 之间的竞争条件。

Sources: [main.rs](src/main.rs#L107-L123)

### 轮转文件命名规则

`rotated_log_path` 函数定义了轮转文件的命名约定：在原始文件名后追加 `.{index}` 后缀。例如 `logs/service.log` 的轮转文件依次为 `logs/service.log.1`、`logs/service.log.2`、`logs/service.log.3`...。这一约定简单明确，便于运维人员通过 `ls` 或 `glob` 模式快速定位历史日志。

Sources: [main.rs](src/main.rs#L145-L148)

## 双维保留策略：年龄淘汰与数量上限

日志保留策略由两个独立维度构成，它们在 `enforce_retention` 中被串行执行，形成**双重磁盘防护**：

```rust
fn enforce_retention(&self) -> io::Result<()> {
    let rotated_files = existing_rotated_log_files(&self.path)?;
    remove_expired_rotated_logs(&rotated_files, self.max_age)?;
    remove_excess_rotated_logs(&self.path, self.max_files)
}
```

### 维度一：max_age_days——基于修改时间的年龄淘汰

`remove_expired_rotated_logs` 首先扫描所有轮转文件，获取每个文件的最后修改时间（`metadata().modified()`），然后计算 `now - modified` 是否超过 `max_age`。超过年龄限制的文件被直接删除。

| 配置值 | 行为 |
|--------|------|
| `max_age_days: 7`（默认） | 7 天前的轮转日志被删除 |
| `max_age_days: 0` | `retention_max_age` 返回 `None`，年龄淘汰完全禁用 |

年龄淘汰的可测试性设计值得注意：`remove_expired_rotated_logs_at` 接受一个 `now: SystemTime` 参数，允许单元测试注入任意"当前时间"而不依赖系统时钟，这体现了**依赖注入**的测试设计思想。

Sources: [main.rs](src/main.rs#L125-L129), [main.rs](src/main.rs#L191-L212)

### 维度二：max_files——基于编号的数量上限

`remove_excess_rotated_logs` 是第二个防线：扫描所有轮转文件，删除编号超过 `max_files` 的文件。这条规则确保即使年龄淘汰因某种原因未能生效（如服务器长期停机后重启，所有文件都"年轻"），磁盘上的轮转文件总数也不会无限增长。

| 配置值 | 行为 |
|--------|------|
| `max_files: 7`（默认） | 最多保留 7 个轮转文件（.1 到 .7） |
| `max_files: 0` | 数量上限完全禁用（依赖年龄淘汰单独控制） |

两个维度的**协同语义**：年龄淘汰先执行，数量上限后执行。这意味着即使某个文件尚未达到年龄阈值，如果总文件数超过 `max_files`，它仍会被淘汰。反过来，如果所有文件都在年龄阈值内且总数未超限，则不删除任何文件。

Sources: [main.rs](src/main.rs#L214-L226)

### existing_rotated_log_files：文件发现与排序

`existing_rotated_log_files` 是保留策略的情报基础——它扫描日志文件所在目录，按文件名前缀匹配（`{original_name}.` + 数字后缀）识别所有轮转文件，并提取其编号与修改时间。最终按编号升序排列返回，为后续的淘汰决策提供有序数据视图。该函数对非数字后缀的文件（如 `.bak`、`.tmp`）自然跳过，保证了匹配的精确性。

Sources: [main.rs](src/main.rs#L160-L189)

## 配置映射：YAML 到运行时结构

日志相关配置在 YAML 层与运行时层之间存在一套精心的映射关系。YAML 层使用人类友好的单位（MB、天数），运行时层使用机器友好的单位（字节、`Duration`）：

| YAML 字段 | 运行时字段 | 单位转换 | 默认值 |
|-----------|-----------|---------|--------|
| `logging.rotation.max_size_mb` | `LogRotationConfig.max_size_bytes` | × 1024 × 1024 | 100 MB → 104,857,600 字节 |
| `logging.retention.max_age_days` | `LogRetentionConfig.max_age_days` | × 24 × 60 × 60（在运行时转 `Duration`） | 7 天 |
| `logging.retention.max_files` | `LogRetentionConfig.max_files` | 无转换 | 7 |
| `logging.rotation.max_files`（遗留别名） | `LogRetentionConfig.max_files` | 无转换 | 优先级高于 `retention.max_files` |

**遗留别名机制**：`logging.rotation.max_files` 是一个向后兼容的遗留字段。在 `From<YamlConfig> for AppConfig` 的转换逻辑中，`rotation.max_files`（`Option<usize>`）如果非 `None`，则覆盖 `retention.max_files` 的值。这一设计允许老配置文件继续使用 `rotation.max_files` 而无需迁移到新的 `retention.max_files` 字段。

Sources: [config.rs](src/config.rs#L220-L254), [config.rs](src/config.rs#L444-L458), [config.rs](src/config.rs#L369-L379)

### YAML 配置示例

以下是 `config.example.yaml` 中日志相关的完整配置块，每个字段都附有注释说明：

```yaml
logging:
  level: info                     # 日志级别：trace, debug, info, warn, error
  # filter: sime_asr_tts=debug,tower_http=info  # 可选的 EnvFilter 表达式
  location: false                 # 是否在日志中显示源文件名和行号
  file: false                     # 文件日志路径；false/null/off/none/"" 均为禁用
  rotation:
    max_size_mb: 100              # 滚动触发阈值（MB）
  retention:
    max_age_days: 7               # 超过此天数的轮转文件被删除
    max_files: 7                  # 最多保留此数量的轮转文件
```

Sources: [config.example.yaml](config.example.yaml#L11-L26)

## init_logging：双通道编排与 EnvFilter

`init_logging` 是日志子系统的唯一入口点，它编排了所有组件的连接：

1. **EnvFilter 构建**：`EnvFilter::try_new(&config.log_filter)` 尝试解析配置中的过滤表达式，失败时回退到 `"info"` 级别——这保证了即使配置字符串格式错误，日志系统也不会崩溃
2. **stdout layer**：始终启用，携带 `ShanghaiTimer`、可选的 `with_file` / `with_line_number`（由 `config.log_location` 控制）
3. **file layer**：仅在 `config.log_file` 非 `None` 时启用，额外设置 `with_ansi(false)` 防止文件中出现颜色码，写入器为 `Mutex<RotatingLogWriter>`
4. **registry 组装**：使用 `tracing_subscriber::registry()` 作为底层，通过 `.with(filter).with(layer1).with(layer2).init()` 完成订阅——这一分层架构允许未来无痛添加新的 layer（如 JSON 格式化层、远程推送层）

`log_filter` 的值来源于配置转换逻辑：如果 YAML 中提供了 `logging.filter` 字段且非空，直接使用；否则按 `sime_asr_tts={level}` 格式构造（如 `sime_asr_tts=info`），确保只捕获本 crate 的日志而非所有依赖库的日志。运行时 `RUST_LOG` 环境变量可通过 `apply_runtime_env_overrides` 覆盖此值。

Sources: [main.rs](src/main.rs#L228-L257), [config.rs](src/config.rs#L137-L149), [config.rs](src/config.rs#L431-L435)

## 单元测试验证矩阵

日志子系统的测试覆盖了三个关键行为维度，每个测试都用临时目录隔离，避免污染生产环境：

| 测试名称 | 验证的行为 | 关键断言 |
|----------|-----------|---------|
| `formats_log_time_as_asia_shanghai` | UTC→UTC+8 时间转换 | `2026-05-15T01:23:19 UTC` → `2026-05-15T09:23:19.000000+08:00` |
| `open_log_file_creates_parent_directory` | 自动创建父目录 | 不存在的父目录下成功创建并写入文件 |
| `rotating_log_writer_rotates_by_size_and_retains_max_files` | 滚动+数量保留 | 3 次写入（max_size=10, max_files=2）后：活跃文件="third line"，.1="second line"，.2="first line"，.3 不存在 |
| `retention_removes_rotated_logs_older_than_max_age` | 年龄淘汰 | 8 天前的文件被删除，2 天前的文件保留（max_age=7天） |

测试 `rotating_log_writer_rotates_by_size_and_retains_max_files` 的场景设计尤为精巧：`max_size_bytes: 10` 使得每条 10 字节的写入都触发滚动（因为 `current_size + incoming_len > max_size_bytes`），三次写入后验证了完整的滚动序列——活跃文件始终是最新内容，编号越大的轮转文件越老，且最老的文件被淘汰（`.3` 不存在）。

Sources: [main.rs](src/main.rs#L337-L452)

## 设计权衡与扩展性考量

**为什么不用 `tracing-appender`？** `tracing-apparender` 提供了 `RollingFileAppender`，但它使用基于时间（每小时/每天）的滚动策略，不支持基于体积的滚动，且保留策略较为有限。对于语音服务这种**突发性高吞吐**的场景，基于体积的滚动更合理——一次高峰可能在一小时内产生数 GB 日志，按时间滚动会导致单文件过大。自实现的 `RotatingLogWriter` 提供了更精确的体积控制与更灵活的双维保留策略。

**`std::sync::Mutex` 而非 `tokio::sync::Mutex`？** 文件 I/O 是阻塞操作，`RotatingLogWriter` 的 `Write::write` 实现中包含 `std::fs::rename` 和 `std::fs::remove_file` 等阻塞调用。在 tracing-subscriber 的上下文中，日志写入发生在 span 关闭时，属于短暂持有锁的场景，`std::sync::Mutex` 的无开销锁定比 `tokio::sync::Mutex` 的异步语义更合适——后者在非 async 上下文中无法使用，且其内部也需要 `std::sync::Mutex` 实现实际锁定。

**重启后的滚动连续性**：`current_size` 通过 `file.metadata().len()` 从文件系统获取，而非从零开始计数。这意味着即使服务重启，滚动逻辑依然基于文件的**实际体积**运作——一个已写入 90 MB 的日志文件不会因为进程重启而重新从 0 计数并在 100 MB 处才滚动。

Sources: [main.rs](src/main.rs#L66-L73), [main.rs](src/main.rs#L132-L143)

## 延伸阅读

- 日志配置的 YAML 解析细节与默认值策略详见 [配置加载与解析：YamlConfig 内部结构、serde 反序列化与默认值策略](24-pei-zhi-jia-zai-yu-jie-xi-yamlconfig-nei-bu-jie-gou-serde-fan-xu-lie-hua-yu-mo-ren-zhi-ce-lue)
- 服务启动后日志如何记录优雅关闭流程详见 [优雅关闭：Ctrl+C 信号处理与 destroy_all 会话清理](26-you-ya-guan-bi-ctrl-c-xin-hao-chu-li-yu-destroy_all-hui-hua-qing-li)
- 后台任务中 panic 捕获如何依赖日志系统输出异常信息详见 [spawn_logged 后台任务：panic 捕获与安全任务派发](27-spawn_logged-hou-tai-ren-wu-panic-bu-huo-yu-an-quan-ren-wu-pai-fa)