pub const TTS_FRAGMENT_CHAR_LIMIT: usize = 1800;

const TTS_FLUSH_DELIMITERS: [char; 8] = ['。', '！', '？', '!', '?', '；', ';', '\n'];

fn has_speakable_content(text: &str) -> bool {
    text.chars().any(|c| c.is_alphanumeric())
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
            !matches!(
                code,
                // 零宽与双向控制字符
                0x200B..=0x200F | 0x2060..=0x2064 | 0xFEFF
                // 变体选择符（emoji 的 U+FE0F 等）
                | 0xFE00..=0xFE0F
                // emoji 主体（含国旗、肤色修饰）与常见符号区
                | 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF
            )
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

    // 先剔掉 emoji / 零宽字符，再切句：否则符号会跟着句子进入合成请求。
    let sanitized = strip_unspoken_symbols(text);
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
    fn keeps_mixed_punctuation_with_text() {
        let fragments = split_tts_fragments_with_limit("，示例：查询。", 1800);
        assert_eq!(fragments, vec!["，示例：查询。"]);
    }
}
