pub const TTS_FRAGMENT_CHAR_LIMIT: usize = 1800;

const TTS_FLUSH_DELIMITERS: [char; 8] = ['。', '！', '？', '!', '?', '；', ';', '\n'];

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
            if !buf.trim().is_empty() {
                out.push(std::mem::take(&mut buf));
            }
            count = 0;
        }
    }

    if !buf.trim().is_empty() {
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
}
