use std::sync::LazyLock;

use regex::Regex;

pub const TTS_FRAGMENT_CHAR_LIMIT: usize = 1800;

const TTS_FLUSH_DELIMITERS: [char; 8] = ['。', '！', '？', '!', '?', '；', ';', '\n'];

/// 零宽与双向控制字符（Unicode 15）。
const ZERO_WIDTH_RANGES: [(u32, u32); 3] = [(0x200B, 0x200F), (0x2060, 0x2064), (0xFEFF, 0xFEFF)];
/// 变体选择符（emoji 的 U+FE0F、U+FE0E 等）。
const VARIATION_SELECTOR_RANGE: (u32, u32) = (0xFE00, 0xFE0F);
/// emoji 主体（含国旗、肤色修饰）与常见符号区。
const PICTOGRAPH_RANGES: [(u32, u32); 3] = [(0x1F000, 0x1FAFF), (0x2600, 0x27BF), (0x2B00, 0x2BFF)];

/// 括号里的舞台动作/拟声词，例如「（笑）」「(叹气)」「（哈哈）」。
///
/// 只匹配「整段括号内容就是这类词」的情况（后面允许跟少量语气词），
/// 避免误删「（北京）」这种实义括注；中英文括号都覆盖。
static RE_STAGE_DIRECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"[（(]\s*(?:笑|大笑|微笑|苦笑|哈哈+|嘿嘿+|呵呵+|叹气|轻叹|长叹|叹了?口?气|哭|抽泣|呋咽|咳嗽|清嗓|哼+|沉默|停顿?|喘气|吸气|呼气|旁白|画外音|音效|鼓掌|laughs?|sighs?|chuckles?|coughs?)[了的地]?\s*[）)]",
    )
    .expect("stage direction regex must compile")
});

fn in_ranges(code: u32, ranges: &[(u32, u32)]) -> bool {
    ranges
        .iter()
        .any(|(start, end)| (*start..=*end).contains(&code))
}

fn has_speakable_content(text: &str) -> bool {
    text.chars().any(|c| c.is_alphanumeric())
}

/// 去掉括号里的动作/拟声词。
///
/// 模型会把「（笑）」当成表演提示：实测固定 seed 后它仍稳定生成 8.88 秒的怪声，
/// 而这段文字本来就不该被朗读。
pub(crate) fn strip_stage_directions(text: &str) -> String {
    RE_STAGE_DIRECTION.replace_all(text, "").into_owned()
}

/// 去掉 TTS 不该“读”的符号：emoji、变体选择符与零宽字符。
///
/// 模型会把 emoji 当成情绪提示：实测同一句末尾加一个 😄，合成时长从 0.64s 变成
/// 1.84s（多出来的就是笑声、拖长的语气）。上游随时会生成 emoji，所以这里直接剔除，
/// 而不是指望调用方先清洗干净。
fn strip_unspoken_symbols(text: &str) -> String {
    text.chars()
        .filter(|ch| {
            let code = *ch as u32;
            let in_variation_selector =
                (VARIATION_SELECTOR_RANGE.0..=VARIATION_SELECTOR_RANGE.1).contains(&code);
            !in_variation_selector
                && !in_ranges(code, &ZERO_WIDTH_RANGES)
                && !in_ranges(code, &PICTOGRAPH_RANGES)
        })
        .collect()
}

pub fn split_tts_fragments(text: &str) -> Vec<String> {
    split_tts_fragments_with_limit(text, TTS_FRAGMENT_CHAR_LIMIT)
}

fn split_tts_fragments_with_limit(text: &str, limit: usize) -> Vec<String> {
    if text.is_empty() || limit == 0 {
        return Vec::new();
    }

    // 先剔掉「（笑）」这类动作词与 emoji / 零宽字符，再切句：
    // 否则它们会跟着句子进入合成请求，被模型当成表演提示。
    let stripped = strip_stage_directions(text);
    let sanitized = strip_unspoken_symbols(&stripped);
    let text = sanitized.as_str();

    let mut out = Vec::new();
    let mut buf = String::new();
    let mut count = 0usize;

    for ch in text.chars() {
        buf.push(ch);
        count += 1;
        if count >= limit || TTS_FLUSH_DELIMITERS.contains(&ch) {
            if has_speakable_content(&buf) {
                out.push(std::mem::take(&mut buf));
            } else {
                buf.clear();
            }
            count = 0;
        }
    }

    if has_speakable_content(&buf) {
        out.push(buf);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_sentence_delimiters() {
        let fragments = split_tts_fragments_with_limit("你好。继续说。", 1800);
        assert_eq!(fragments, vec!["你好。", "继续说。"]);
    }

    #[test]
    fn splits_long_text_by_char_limit() {
        let fragments = split_tts_fragments_with_limit("abcdef", 3);
        assert_eq!(fragments, vec!["abc", "def"]);
    }

    #[test]
    fn handles_multibyte_text_by_char_count() {
        let fragments = split_tts_fragments_with_limit("一二三四五", 2);
        assert_eq!(fragments, vec!["一二", "三四", "五"]);
    }

    #[test]
    fn filters_pure_punctuation_fragments() {
        let fragments = split_tts_fragments_with_limit("你好。---。再见。", 1800);
        assert_eq!(fragments, vec!["你好。", "再见。"]);
    }

    #[test]
    fn filters_all_unspeakable_returns_empty() {
        let fragments = split_tts_fragments_with_limit("---。***。", 1800);
        assert!(fragments.is_empty());
    }

    #[test]
    fn strips_emoji_before_splitting() {
        let fragments = split_tts_fragments_with_limit("好的，没问题。😄", 1800);
        assert_eq!(fragments, vec!["好的，没问题。"]);
    }

    #[test]
    fn emoji_only_text_produces_no_fragments() {
        assert!(split_tts_fragments_with_limit("😄😄👨‍👩‍👧", 1800).is_empty());
    }

    #[test]
    fn keeps_cjk_punctuation_while_stripping_variation_selector() {
        let fragments = split_tts_fragments_with_limit("你好，世界。\u{FE0F}", 1800);
        assert_eq!(fragments, vec!["你好，世界。"]);
    }

    #[test]
    fn strips_stage_directions() {
        assert_eq!(
            split_tts_fragments_with_limit("（笑）你好。", 1800),
            vec!["你好。"]
        );
        assert_eq!(
            split_tts_fragments_with_limit("(叹气)好吧。", 1800),
            vec!["好吧。"]
        );
        assert_eq!(
            split_tts_fragments_with_limit("他说（笑）没关系。", 1800),
            vec!["他说没关系。"]
        );
    }

    #[test]
    fn keeps_meaningful_parentheses() {
        assert_eq!(
            split_tts_fragments_with_limit("（北京）欢迎你。", 1800),
            vec!["（北京）欢迎你。"]
        );
    }

    #[test]
    fn keeps_mixed_punctuation_with_text() {
        let fragments = split_tts_fragments_with_limit("，示例：查询。", 1800);
        assert_eq!(fragments, vec!["，示例：查询。"]);
    }
}
