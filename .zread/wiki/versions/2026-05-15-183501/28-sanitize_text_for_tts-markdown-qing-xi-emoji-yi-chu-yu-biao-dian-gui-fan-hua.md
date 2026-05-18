在语音合成（TTS）流水线中，输入文本往往来自大语言模型（LLM）的流式输出，其中可能夹杂着 Markdown 格式标记、emoji 表情、特殊括号以及不连续的标点组合。这些字符对于屏幕阅读是友好的，却会让语音合成引擎产生异常停顿、错误发音或刺耳的噪音。`sanitize_text_for_tts` 函数作为 **VoiceSession → TTS Provider** 之间的必经网关，负责在文本进入语音合成引擎之前完成最后一道清洗，确保合成出的语音自然、流畅、符合中文口语习惯。

```mermaid
flowchart LR
    A[LLM 流式输出] --> B[feed_text_chunk]
    B --> C[collect_ready_sentences]
    C --> D[synthesize_sentence]
    D --> E[sanitize_text_for_tts]
    E --> F[TTS Provider<br>start_sentence]
    style E fill:#f9f,stroke:#333,stroke-width:2px
```

该函数被设计为**纯函数**——输入一个 `&str`，输出清洗后的 `String`，不产生副作用、不依赖外部状态，因此可以在单元测试中直接验证其行为，也可以安全地用于多线程环境。

## 调用链路：sanitize_text_for_tts 在 TTS 流水线中的位置

`sanitize_text_for_tts` 并不是在 LLM 流式数据到达时立即执行的。它的调用时机位于**句子切分完成后、向 TTS Provider 提交合成请求之前**：

1. `feed_text_chunk` 接收 LLM 的流式文本片段，将其追加到 `tts_buffer`
2. `collect_ready_sentences` 根据句子边界（`find_sentence_boundary`）和最小/强制长度策略，从缓冲区中提取完整句子
3. `synthesize_many` 遍历提取出的句子列表
4. `synthesize_sentence` 对每个句子调用 `sanitize_text_for_tts`，然后传给 `tts_provider.start_sentence`

这种设计确保清洗操作作用于**语义完整的句子单元**，而非零散的字符片段，避免了在流式拼接过程中因过早清洗导致的数据丢失或边界错位。例如，如果 Markdown 代码块标记被拆分到两个 chunk 中，只有在完整句子组装完成后才能正确识别并移除围栏代码块。

Sources: [voice_session.rs](src/session/voice_session.rs#L408-L535)

## 清洗流程详解：从 Markdown 到口语化文本

`sanitize_text_for_tts` 的执行顺序经过精心设计，每个步骤处理一类特定的文本污染，最终的输出是一串适合中文 TTS 引擎朗读的干净文本。

### 第一步：围栏代码块移除

```rust
while let Some(start) = s.find("```") {
    if let Some(end) = s[start + 3..].find("```") {
        let end = start + 3 + end + 3;
        s.replace_range(start..end, "");
    } else {
        s.replace_range(start.., "");
        break;
    }
}
```

围栏代码块（fenced code block）是 Markdown 中最常见的多行格式化元素，以三个反引号包裹。该步骤采用基于字符串搜索的迭代移除策略：找到起始标记后，向前搜索闭合标记，若找到则整体替换为空字符串；若未找到（不完整的代码块），则删除从起始标记到末尾的所有内容。这种处理方式对于 TTS 场景是合理的——代码内容通常不适合朗读，即使是不完整的代码块也应被丢弃。

### 第二步：Markdown 结构元素清洗（Regex 批量替换）

在函数顶部预编译了 10 个 `LazyLock<regex::Regex>` 正则表达式，它们在程序启动时一次性编译，后续重复使用，避免了每次调用时的编译开销。

| 正则变量 | 模式 | 替换结果 | 处理对象 |
|---|---|---|---|
| `RE_TABLE` | `\|[^\n]*\|` | 空字符串 | Markdown 表格行（如 `\|a\|b\|`） |
| `RE_HEADING` | `#{1,6}\s+` | 空字符串 | 标题标记（`# ` 到 `###### `） |
| `RE_BOLD` | `\*\*(.*?)\*\*` | `$1`（保留内容） | 粗体标记 `**文本**` |
| `RE_ITALIC` | `\* (.*?) \*` | `$1`（保留内容） | 斜体标记 `*文本*` |
| `RE_CODE` | `` `([^`]*)` `` | `$1`（保留内容） | 行内代码 `` `代码` `` |
| `RE_LINK` | `\[([^\]]+)\]\([^)]+\)` | `$1`（保留链接文本） | Markdown 链接 `[文本](url)` |
| `RE_LIST` | `(?m)^[-*+]\s+` | 空字符串 | 无序列表标记 `- `、`* `、`+ ` |
| `RE_QUOTE` | `(?m)^>\s+` | 空字符串 | 引用标记 `> ` |

这里有几个值得注意的设计细节。首先，`RE_TABLE` 使用 `\|[^\n]*\|` 模式，它会匹配同一行中任意被竖线包裹的内容，包括表格单元格的分隔符，但**不会**跨行匹配，这保证了不会误删正常文本中的竖线。其次，`RE_LINK` 保留了方括号中的链接描述文本而丢弃 URL，这是因为朗读链接地址对听众毫无意义，而链接描述文本通常承载了语义信息。最后，`RE_BOLD`、`RE_ITALIC`、`RE_CODE` 都保留了被标记包裹的实际内容，仅移除格式符号，这符合"内容优先"的清洗原则。

Sources: [voice_session.rs](src/session/voice_session.rs#L16-L35) [voice_session.rs](src/session/voice_session.rs#L647-L670)

### 第三步：数字小数点规范化

```rust
s = RE_DECIMAL.replace_all(&s, "${1}点${2}").to_string();
```

`RE_DECIMAL` 匹配形如 `3.14` 的模式，替换为 `3点14`。这是针对中文 TTS 引擎的关键优化——大多数引擎会将 `3.14` 读作"三点一四"或产生停顿，而 `3点14` 能确保被正确朗读为"三点一四"。这种替换仅影响数字后面紧跟小数点的场景，不会误伤句末的句号。

### 第四步：换行符规范化

```rust
s = s.replace("\r\n", "\n");
while s.contains("\n\n") {
    s = s.replace("\n\n", "。");
}
s = s.replace('\n', "，");
```

换行符的处理采用三级策略：首先将 Windows 风格的 `\r\n` 统一为 `\n`；然后将连续的空行（两个或以上 `\n`）替换为句号 `。`，这通常表示段落分隔，在口语中应体现为停顿；最后将单个换行符替换为逗号 `，`。这种处理将 Markdown 的多行结构转换为口语化的标点分隔，确保 TTS 引擎能正确控制语调和停顿。

### 第五步：Emoji 移除

```rust
fn remove_emojis(s: &str) -> String {
    s.chars()
        .filter(|c| {
            let cp = *c as u32;
            !(
                (0x1F300..=0x1F9FF).contains(&cp)
                    || (0x2600..=0x26FF).contains(&cp)
                    // ... 共 18 个 Unicode 区块 + 6 个单码点
                    || cp == 0x00A9
                    || cp == 0x00AE
                    || cp == 0x2122
            )
        })
        .collect()
}
```

`remove_emojis` 采用基于 Unicode 码点范围的过滤策略，覆盖了 emoji 的主要分布区域：

| Unicode 范围 | 描述 |
|---|---|
| `0x1F300..=0x1F9FF` | 杂项符号与象形文字、表情符号补充 |
| `0x2600..=0x26FF` | 杂项符号 |
| `0x2700..=0x27BF` | 装饰符号 |
| `0x1F000..=0x1F02F`、`0x1F0A0..=0x1F0FF` | 麻将牌、扑克牌 |
| `0x1F100..=0x1F64F`、`0x1F680..=0x1F6FF` | 增补符号、交通符号 |
| `0x1F1E0..=0x1F1FF` | 区域指示符（国旗） |
| `0xFE00..=0xFE0F` | 变体选择符 |
| `0x1F900..=0x1F9FF`、`0x1FA00..=0x1FA6F`、`0x1FA70..=0x1FAFF` | 补充符号与象形文字 |
| `0x2300..=0x23FF`、`0x25A0..=0x25FF`、`0x2B50..=0x2B55` | 技术符号、几何图形、星号符号 |
| 单码点 | `0x3297` (㊗)、`0x3299` (㊙)、`0x303D` (〽)、`0x00A9` (©)、`0x00AE` (®)、`0x2122` (™) |

这种基于范围的过滤方式比维护一个 emoji 列表更加高效，且能覆盖绝大多数常见 emoji。需要注意的是，该函数**保留所有 ASCII 字符和中文字符**，包括常见的标点符号，因此不会影响正常文本的可读性。

Sources: [voice_session.rs](src/session/voice_session.rs#L610-L640)

### 第六步：括号和省略号规范化

```rust
s = s.replace('（', " ").replace('）', " ").replace('(', " ").replace(')', " ");
s = s.replace("...", "。").replace("……", "。").replace('…', "。");
```

全角括号 `（` `）` 和半角括号 `(` `)` 在口语中通常不朗读，因此替换为空格。三个点的省略号 `...`、两个全角省略号 `……` 以及单个全角省略号 `…` 统一替换为句号 `。`，这符合中文口语习惯——省略号在朗读时通常表现为停顿，而句号能更好地引导 TTS 引擎的语调。

### 第七步：连续标点去重与纠错

```rust
while s.contains("。。") {
    s = s.replace("。。", "。");
}
while s.contains("，，") {
    s = s.replace("，，", "，");
}
while s.contains("，。") {
    s = s.replace("，。", "。");
}
while s.contains("。，") {
    s = s.replace("。，", "。");
}
```

经过前面的替换操作后，可能会产生连续的标点组合（如 `。。`）或不合语法的排列（如 `，。`）。这四轮循环确保最终输出中不会出现冗余或矛盾的标点序列，提升合成语音的自然度。

### 第八步：空白字符规范化

```rust
s = RE_SPACE.replace_all(&s, " ").trim().to_string();
```

最后，将所有连续的空白字符（包括空格、制表符等）压缩为单个空格，并去除首尾空白，得到最终的清洗结果。

Sources: [voice_session.rs](src/session/voice_session.rs#L642-L699)

## 正则表达式预编译策略

`sanitize_text_for_tts` 依赖的 10 个正则表达式全部采用 `std::sync::LazyLock` 在模块加载时预编译：

```rust
static RE_TABLE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\|[^\n]*\|").expect("valid table regex"));
// ... 其余 9 个
```

这种策略的动机在于：**正则编译是 CPU 密集型操作**，如果在 `sanitize_text_for_tts` 每次调用时动态编译，在 LLM 流式输出的高频场景下会成为性能瓶颈。`LazyLock` 保证正则表达式在**首次访问时编译一次**，之后所有调用共享已编译的 `Regex` 实例。由于这些正则表达式是线程安全的（`Regex` 实现了 `Send + Sync`），可以安全地在多线程环境中并发使用。

Sources: [voice_session.rs](src/session/voice_session.rs#L16-L35)

## 单元测试：行为验证

`sanitize_text_for_tts` 配套了两组单元测试，分别验证 Markdown 清洗和 emoji/特殊标点处理：

### Markdown 清洗测试

```rust
#[test]
fn sanitize_text_removes_markdown_for_tts() {
    let input = "# Title\n**你好** [link](https://example.com)\n`code`\n1.5";
    let output = sanitize_text_for_tts(input);
    assert!(!output.contains('#'));
    assert!(!output.contains("**"));
    assert!(!output.contains("https://"));
    assert!(output.contains("1点5"));
}
```

该测试验证：标题标记被移除、粗体标记被移除但内容保留、链接 URL 被丢弃但文本保留、代码标记被移除但内容保留、小数点被规范化为"点"。

### Emoji 与特殊标点测试

```rust
#[test]
fn sanitize_text_removes_emoji_and_special_punctuation() {
    let input = "🧪测试（括号）执行中...…✅完成";
    let output = sanitize_text_for_tts(input);
    assert!(!output.contains('🧪'));
    assert!(!output.contains('✅'));
    assert!(!output.contains('（'));
    assert!(!output.contains('）'));
    assert!(!output.contains("..."));
    assert!(!output.contains("……"));
    assert!(!output.contains('…'));
    assert!(!output.contains("。。"));
    assert!(output.contains("测试 括号 执行中。完成"));
}
```

该测试验证：emoji 被完全移除、全角括号被替换为空格、多种省略号被统一为句号、连续标点被去重、最终输出符合预期。

Sources: [voice_session.rs](src/session/voice_session.rs#L831-L853)

## 设计权衡与改进空间

### 为什么不用 Markdown 解析器？

`sanitize_text_for_tts` 选择正则表达式而非专用 Markdown 解析器（如 `pulldown-cmark`），核心考量有三点：**启动速度**（无需引入额外依赖）、**执行延迟**（正则匹配比完整 AST 解析更快）、**容错性**（LLM 输出可能不是严格合法的 Markdown，解析器会报错而正则更宽容）。当然，这种方案也有局限——对于嵌套结构（如粗体中包含链接）的处理可能不够完美，但在语音合成场景下，"近似正确"的清洗通常已足够。

### Emoji 过滤的精确性

当前 `remove_emojis` 基于 Unicode 码点范围过滤，这种方式覆盖广、性能高，但可能**过度过滤**。例如，某些数学符号（如 `0x2600` 范围内的 ★）在技术上不是 emoji，却被过滤掉了。如果业务需要保留某些特殊符号，可以考虑将过滤列表从黑名单模式改为白名单模式，或引入更精细的 emoji 判定库（如 `unicode-ident`）。

### 与上游的边界划分

`sanitize_text_for_tts` 的职责是**清洗**而非**分句**。分句逻辑由 `find_sentence_boundary` 和 `collect_ready_sentences` 负责，二者紧密配合但职责分明。这种分层架构使得清洗逻辑可以独立于分句策略演进，也便于在测试中对两者分别验证。

## 与相关组件的关系

`sanitize_text_for_tts` 与 TTS 流水线中的其他组件存在以下协作关系：

| 组件 | 关系 | 链接 |
|---|---|---|
| `feed_text_chunk` | 上游输入来源，提供原始 LLM 流式文本 | [voice_session.rs](src/session/voice_session.rs#L408-L419) |
| `collect_ready_sentences` | 在清洗之前执行分句，确保清洗作用于完整句子 | [voice_session.rs](src/session/voice_session.rs#L443-L486) |
| `synthesize_sentence` | 清洗函数的直接调用方，将结果传给 TTS Provider | [voice_session.rs](src/session/voice_session.rs#L502-L535) |
| `find_sentence_boundary` | 配套的分句函数，定义句子边界字符集 | [voice_session.rs](src/session/voice_session.rs#L600-L608) |
| `split_tts_fragments` | TTS Provider 侧的文本分片策略，接收已清洗文本 | [TTS 文本分片策略](19-tts-wen-ben-fen-pian-ce-lve-split_tts_fragments-yu-biao-dian-bian-jie-qie-fen) |

## 阅读建议

理解 `sanitize_text_for_tts` 的最佳路径是：**先掌握它在 TTS 流水线中的调用位置，再逐个理解每个清洗步骤的设计意图，最后通过单元测试验证行为边界**。如果你在排查 TTS 合成异常（如多余停顿、错误发音），可以检查原始 LLM 输出是否包含未被当前规则覆盖的特殊字符，并考虑在相应位置添加新的清洗规则。

对于希望深入理解 TTS 文本处理完整链路的中级开发者，建议继续阅读下一篇文章：**[流式句子分割：find_sentence_boundary 与最小/强制长度策略](29-liu-shi-ju-zi-fen-ge-find_sentence_boundary-yu-zui-xiao-qiang-zhi-chang-du-ce-lve)**，其中详细讲解了清洗之前的句子切分逻辑，以及 `min_length` 和 `force_length` 参数如何影响用户体验与合成延迟的权衡。