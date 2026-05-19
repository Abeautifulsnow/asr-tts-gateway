pub const TTS_FRAGMENT_CHAR_LIMIT: usize = 1800;

const TTS_FLUSH_DELIMITERS: [char; 8] = ['。', '！', '？', '!', '?', '；', ';', '\n'];

fn has_speakable_content(text: &str) -> bool {
    text.chars().any(|c| c.is_alphanumeric())
}

pub fn split_tts_fragments(text: &str) -> Vec<String> {
    split_tts_fragments_with_limit(text, TTS_FRAGMENT_CHAR_LIMIT)
}

fn split_tts_fragments_with_limit(text: &str, limit: usize) -> Vec<String> {
    if text.is_empty() || limit == 0 {
        return Vec::new();
    }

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
    fn keeps_mixed_punctuation_with_text() {
        let fragments = split_tts_fragments_with_limit("，示例：查询。", 1800);
        assert_eq!(fragments, vec!["，示例：查询。"]);
    }
}
