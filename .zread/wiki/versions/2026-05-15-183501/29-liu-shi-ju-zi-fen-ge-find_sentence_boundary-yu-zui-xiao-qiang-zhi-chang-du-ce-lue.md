本页聚焦 **VoiceSession** 内部的 TTS 文本流式切分机制。当 LLM 以流式（streaming）方式返回文本时，服务端不能等到整段文本结束再发送给 TTS 引擎，否则会带来显著的合成延迟。为此，系统采用了一种**即时切分策略**：在文本流入的同时，按句子边界快速提取可独立合成的片段，并通过最小长度与强制长度双重阈值控制切分粒度，兼顾语音的自然度与实时性。这一机制与上游的文本清洗（[sanitize_text_for_tts：Markdown 清洗、emoji 移除与标点规范化](28-sanitize_text_for_tts-markdown-qing-xi-emoji-yi-chu-yu-biao-dian-gui-fan-hua)）以及下游的 Provider 片段拆分（[TTS 文本分片策略：split_tts_fragments 与标点边界切分](19-tts-wen-ben-fen-pian-ce-lue-split_tts_fragments-yu-biao-dian-bian-jie-qie-fen)）形成完整的文本处理链路，分别解决"何时切"与"切多长"的问题。

Sources: [voice_session.rs](src/session/voice_session.rs#L408-L486), [tts_text.rs](src/providers/tts_text.rs#L1-L34)

## 架构定位：流式 TTS 数据流中的切分层

在整体语音会话数据流中，句子分割位于 LLM 输出与 TTS Provider 输入之间，扮演着"流量整形器"的角色。下图展示了这一环节在整个链路中的位置：

```mermaid
flowchart LR
    subgraph Session["VoiceSession"]
        A[tts_buffer: 文本累积] --> B["collect_ready_sentences()"]
        B --> C[find_sentence_boundary()]
        C --> D["min_length / force_length 策略判断"]
        D --> E["synthesize_many()"]
    end
    
    LLM["LLM 流式输出"] -->|"feed_text_chunk()"| A
    E -->|"start_sentence()"| F["TTS Provider<br/>vLLM / 阿里云"]
    F -->|"split_tts_fragments()"| G["TTS 引擎"]
```

**`tts_buffer`** 是 VoiceSession 中用于累积流式文本的核心字段。每次 LLM 输出新片段时，`feed_text_chunk()` 将其追加到缓冲区，随即触发 `take_ready_sentences()` 尝试提取可独立合成的完整句子。提取出的句子通过 `synthesize_many()` 批量送入 TTS Provider，最终到达底层 TTS 引擎。缓冲区与 `tts_send_index` 的组合，确保了即使在流式场景下，每个句子也能获得稳定的唯一标识。

Sources: [voice_session.rs](src/session/voice_session.rs#L83-L85), [voice_session.rs](src/session/voice_session.rs#L408-L446)

## find_sentence_boundary：基于标点的硬边界检测

`find_sentence_boundary` 是一个纯函数，负责在文本中定位**句子结束符的位置**。它遍历输入文本的每个字符，一旦遇到以下任意一种结束符，即返回该字符之后的位置索引（`byte offset`），表示一个完整句子的边界：

```rust
fn find_sentence_boundary(text: &str) -> Option<usize> {
    for (i, ch) in text.char_indices() {
        if matches!(ch, '。' | '！' | '？' | '!' | '?' | '\n') {
            return Some(i + ch.len_utf8());
        }
    }
    None
}
```

该函数仅识别六种硬边界符：`。` `！` `？` `!` `?` `\n`。当缓冲区中存在这些字符时，说明文本已构成一个语义完整的句子，具备了独立合成的条件。函数返回的 `Option<usize>` 中的 `Some` 值为切分点之后的字节偏移量，而非字符索引，这确保了在 UTF-8 编码下能安全地进行字符串切片操作。若缓冲区中未找到任何边界符，则返回 `None`，表示当前文本尚不构成完整句子，需要继续等待更多输入。

Sources: [voice_session.rs](src/session/voice_session.rs#L600-L608)

## 双重阈值策略：最小长度与强制长度

仅有标点检测还不足以应对流式场景。例如，LLM 刚输出"好的"就立即触发 TTS 合成，会导致过度碎片化、语气断裂。因此，`collect_ready_sentences()` 引入了两组动态阈值来**控制切分的激进程度**：

| 策略维度 | 首句（`is_first`） | 后续句 | 作用 |
|---|---|---|---|
| **最小长度** `min_length` | 15 字节 | 30 字节 | 缓冲区在边界符之前必须累积足够长度，才允许按边界切分 |
| **强制长度** `force_length` | 80 字节 | 200 字节 | 即使没有边界符，缓冲区超过此长度也必须强制切分，避免无限等待 |

这两组值的设定体现了对首句延迟与后续流畅度的平衡考量。首句的最小长度较低（15 字节），是为了让第一个响应尽快到达用户耳朵，降低感知延迟；后续句的最小长度提升到 30 字节，则是因为用户已经"开始收听"，更长的片段有助于保持语流连贯。强制长度则作为兜底机制，防止在 LLM 输出长段落但缺少标点的极端情况下，缓冲区无限膨胀。

Sources: [voice_session.rs](src/session/voice_session.rs#L449-L486)

### 切分逻辑的三阶段决策

`collect_ready_sentences` 采用递归方式工作，每次调用最多完成一个句子的提取，并通过递归调用处理缓冲区中剩余的后续句子。其核心逻辑可分为以下三个阶段：

**第一阶段：正常边界切分（优先路径）**

```rust
if let Some(idx) = find_sentence_boundary(&buf) {
    let sentence = buf[..idx].trim().to_string();
    if sentence.len() >= min_length {
        self.tts_buffer = buf[idx..].to_string();
        sentences.push((sentence, self.tts_send_index));
        self.tts_send_index += 1;
        self.collect_ready_sentences(sentences); // 递归处理剩余
        return;
    }
}
```

当缓冲区中存在边界符，且边界之前的文本长度达到 `min_length` 时，立即切分并送入合成队列。这是最常见、最理想的切分路径，能够保证合成的句子既完整又不过于短促。

**第二阶段：强制长度兜底**

```rust
if buf.len() >= force_length {
    if let Some(idx) = find_sentence_boundary(&buf) {
        let sentence = buf[..idx].trim().to_string();
        if sentence.len() >= std::cmp::min(min_length, 10) {
            // ... 按边界切分 ...
            return;
        }
    }
    sentences.push((buf, self.tts_send_index));
    self.tts_send_index += 1;
    self.tts_buffer.clear();
}
```

当缓冲区累积超过 `force_length` 时，进入兜底路径。系统放宽对 `min_length` 的要求，使用 `std::cmp::min(min_length, 10)` 作为最低阈值，尝试在文本中寻找边界进行切分。如果此时仍找不到合适的边界（例如一段极长的无标点列表），则将整个缓冲区作为一个强制片段直接输出，避免阻塞后续流程。

**第三阶段：递归收集**

每次成功切分后，方法通过递归调用 `collect_ready_sentences` 继续检查更新后的缓冲区，直到缓冲区为空或无法满足任何切分条件为止。这种递归设计使得在一次 `feed_text_chunk` 调用中，可以连续提取出多个完整句子，提升了流式处理的吞吐量。

Sources: [voice_session.rs](src/session/voice_session.rs#L449-L486)

## 与下游 split_tts_fragments 的协作关系

需要明确区分 `collect_ready_sentences` 与 `split_tts_fragments` 的层次差异。前者是**会话层（Session）** 的流式切分，目标是"何时合成"；后者是**Provider 层**的静态分片，目标是"如何发送给 TTS 引擎"。

两者的协作关系如下表所示：

| 维度 | `collect_ready_sentences` | `split_tts_fragments` |
|---|---|---|
| **所在层次** | `VoiceSession`（会话层） | `tts_text.rs`（Provider 层） |
| **触发时机** | LLM 流式输出过程中实时触发 | `start_sentence` 时一次性触发 |
| **核心目标** | 降低首包延迟，保证句子语义完整 | 防止单条请求超过 Provider 限制 |
| **切分依据** | 句子边界符 + min/force 长度 | 标点边界 + 1800 字符硬上限 |
| **状态管理** | 维护 `tts_buffer` 和 `tts_send_index` | 无状态，纯函数处理 |

具体来说，`collect_ready_sentences` 从流式文本中提取出的句子，会通过 `synthesize_sentence` 调用 `tts_provider.start_sentence()`。而在 vLLM TTS Provider 的实现中，`start_sentence` 内部会调用 `split_tts_fragments(text)` 将句子进一步拆分为不超过 `TTS_FRAGMENT_CHAR_LIMIT`（1800 字符）的片段，再批量发送到 WebSocket。这种分层设计使得会话层无需关心 Provider 的协议细节，而 Provider 也能专注于自身的传输优化。

Sources: [voice_session.rs](src/session/voice_session.rs#L502-L535), [vllm_tts.rs](src/providers/vllm_tts.rs#L476-L549), [tts_text.rs](src/providers/tts_text.rs#L1-L7)

## 状态流转与边界条件

`tts_buffer` 和 `tts_send_index` 的组合管理是这一机制正确性的关键。`tts_buffer` 作为文本累积容器，`tts_send_index` 作为句子序号生成器，两者在以下场景中被统一重置：

- **`flush_text` 时**：流结束，将剩余文本作为最后一个句子发送后，缓冲区清空。
- **`stop_synthesis` / `handle_barge_in` 时**：用户打断或主动停止合成时，立即丢弃缓冲区内容并重置索引。
- **`speak_full_text` 前**：先调用 `stop_synthesis` 确保旧状态完全清理，避免新旧文本混淆。

此外，当文本经过 `sanitize_text_for_tts` 清洗后（如移除 Markdown、emoji 转换、连续标点合并等），原始文本中的 `\n\n` 会被替换为句号 `。`，这间接增加了 `find_sentence_boundary` 命中边界的概率，从而提升了流式切分的效率。

Sources: [voice_session.rs](src/session/voice_session.rs#L543-L563), [voice_session.rs](src/session/voice_session.rs#L350-L358)

## 延伸阅读与后续阅读

流式句子分割作为连接 LLM 与 TTS 的关键枢纽，其设计直接影响用户感知的响应速度。理解其背后的阈值策略后，建议继续阅读以下相关内容：

- 了解上游文本如何被清洗以适应语音合成场景，请阅读 [sanitize_text_for_tts：Markdown 清洗、emoji 移除与标点规范化](28-sanitize_text_for_tts-markdown-qing-xi-emoji-yi-chu-yu-biao-dian-gui-fan-hua)
- 了解 Provider 层如何将句子进一步拆分为 TTS 引擎可接受的片段，请阅读 [TTS 文本分片策略：split_tts_fragments 与标点边界切分](19-tts-wen-ben-fen-pian-ce-lue-split_tts_fragments-yu-biao-dian-bian-jie-qie-fen)
- 了解 vLLM TTS Provider 如何通过延迟批量提交优化传输效率，请阅读 [vLLM TTS：WebSocket 持久连接、延迟批量提交与 sentence_id 映射](18-vllm-tts-websocket-chi-jiu-lian-jie-yan-chi-pi-liang-ti-jiao-yu-sentence_id-ying-she)
- 了解 VoiceSession 如何管理 ASR/TTS 的生命周期与状态转换，请阅读 [VoiceSession：单连接状态机与 ASR/TTS 生命周期编排](8-voicesession-dan-lian-jie-zhuang-tai-ji-yu-asr-tts-sheng-ming-zhou-qi-bian-pai)