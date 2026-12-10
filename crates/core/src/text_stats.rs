//! 正文规模统计：字数（中日韩字符逐字 + 西文按词）与有内容的行数。

/// 正文规模。两者都只数有内容的字符，空行与纯空白行不进 `lines`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextStats {
    pub words: usize,
    pub lines: usize,
}

/// 单遍统计：中日韩表意字符每字计 1 词，连续字母 / 数字串计 1 词，
/// 其余标点与空白不计字；`lines` 只数含非空白字符的行。
pub fn count(text: &str) -> TextStats {
    let mut stats = TextStats::default();
    let mut in_word = false;
    let mut line_filled = false;
    for ch in text.chars() {
        if ch == '\n' {
            if line_filled {
                stats.lines += 1;
            }
            line_filled = false;
            in_word = false;
        } else if ch.is_whitespace() {
            in_word = false;
        } else {
            line_filled = true;
            if is_cjk(ch) {
                stats.words += 1;
                in_word = false;
            } else if ch.is_alphanumeric() {
                if !in_word {
                    stats.words += 1;
                    in_word = true;
                }
            } else {
                in_word = false;
            }
        }
    }
    if line_filled {
        stats.lines += 1;
    }
    stats
}

/// 按字计数的一类字符：汉字（含扩展区与兼容区）、假名（含半角与音标扩展）、谚文音节。
fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2E80..=0x2EFF
            | 0x3040..=0x30FF
            | 0x31F0..=0x31FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF66..=0xFF9F
            | 0x20000..=0x2FA1F
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_counts_per_char() {
        let s = count("你好，世界！");
        assert_eq!(s.words, 4);
        assert_eq!(s.lines, 1);
    }

    #[test]
    fn latin_counts_per_word_and_skips_punctuation() {
        assert_eq!(count("hello, world 42").words, 3);
        assert_eq!(count("a-b").words, 2);
    }

    #[test]
    fn mixed_script_and_blank_lines() {
        let text = "# 标题\n\n正文 with English\n\n   \n结尾";
        let s = count(text);
        // 标题(2) + 正文(2) + with(1) + English(1) + 结尾(2)
        assert_eq!(s.words, 8);
        assert_eq!(s.lines, 3);
    }

    #[test]
    fn kana_and_hangul_count_per_char() {
        assert_eq!(count("ひらがな").words, 4);
        assert_eq!(count("ｶﾀｶﾅ").words, 4);
        assert_eq!(count("한국어").words, 3);
    }

    #[test]
    fn empty_and_whitespace_only() {
        assert_eq!(count(""), TextStats::default());
        assert_eq!(count(" \n\t\n"), TextStats::default());
    }
}
