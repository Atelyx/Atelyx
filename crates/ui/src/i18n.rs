//! 界面语言：语言档位（跟随系统 / 中文 / 英文）、系统语言探测与英文词条查表。
//!
//! 词条键 = 界面上书写的中文原文，译文随源码内置在 `i18n/en.tsv`（两列：原文、译文）。
//! 查不到译文的文案在英文界面下按原文显示；新增界面文案只需补一行词条。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

/// 语言档位（持久化键：`auto` / `zh` / `en`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguagePreference {
    /// 跟随系统语言：系统语言为中文时中文，其余英文。
    Auto,
    Zh,
    En,
}

impl LanguagePreference {
    /// 档位清单（设置页展示序）。
    pub const ALL: [Self; 3] = [Self::Auto, Self::Zh, Self::En];

    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Zh => "zh",
            Self::En => "en",
        }
    }

    /// 持久化键 → 档位；未知值按「跟随系统」。
    pub fn parse(key: &str) -> Self {
        match key {
            "zh" => Self::Zh,
            "en" => Self::En,
            _ => Self::Auto,
        }
    }

    /// 档位展示名（以该语言自身书写）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => t("跟随系统"),
            Self::Zh => "中文",
            Self::En => "English",
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Zh => 1,
            Self::En => 2,
        }
    }
}

/// 实际渲染语言。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Zh,
    En,
}

/// 当前档位（进程单例，与主题 / 字体族同口径）。
static PREF: AtomicU8 = AtomicU8::new(0);

/// 设定语言档位（启动时按配置、设置页切换时各调用一次）。
pub fn set_preference(pref: LanguagePreference) {
    PREF.store(pref.code(), Ordering::Relaxed);
}

pub fn preference() -> LanguagePreference {
    match PREF.load(Ordering::Relaxed) {
        1 => LanguagePreference::Zh,
        2 => LanguagePreference::En,
        _ => LanguagePreference::Auto,
    }
}

/// 当前生效语言（跟随系统档按系统语言判定，判定结果进程内缓存一次）。
pub fn language() -> Lang {
    match preference() {
        LanguagePreference::Zh => Lang::Zh,
        LanguagePreference::En => Lang::En,
        LanguagePreference::Auto => *SYSTEM.get_or_init(detect_system),
    }
}

/// 当前语言下的译词；中文界面或未收录时返回 `None`（调用方回落原文）。
pub fn translated(src: &str) -> Option<&'static str> {
    if language() == Lang::Zh {
        return None;
    }
    english().get(src).copied()
}

/// 当前语言下的文案：查不到译文返回原文。
pub fn t(src: &'static str) -> &'static str {
    translated(src).unwrap_or(src)
}

/// 按名替换占位符（`{name}` 形态；词条与原文共用同一套占位名）。
pub fn fill(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

/// 系统语言判定结果（只算一次：系统语言运行期不变）。
static SYSTEM: OnceLock<Lang> = OnceLock::new();

fn detect_system() -> Lang {
    #[cfg(target_os = "windows")]
    {
        // LANGID 低 10 位 = 主语言 id；0x04 = 中文
        let langid = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
        return if langid & 0x3ff == 0x04 { Lang::Zh } else { Lang::En };
    }
    #[cfg(not(target_os = "windows"))]
    {
        // POSIX 语言环境变量；未设置按中文（原文语言）
        let value = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .filter_map(|key| std::env::var(key).ok())
            .find(|value| !value.is_empty());
        match value {
            Some(value) if value.to_ascii_lowercase().starts_with("zh") => Lang::Zh,
            Some(_) => Lang::En,
            None => Lang::Zh,
        }
    }
}

fn english() -> &'static HashMap<&'static str, &'static str> {
    static TABLE: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    TABLE.get_or_init(|| parse_catalog(include_str!("i18n/en.tsv")))
}

/// TSV 词条解析：一行为 `原文<TAB>译文`；空行与 `#` 注释行跳过。
fn parse_catalog(source: &'static str) -> HashMap<&'static str, &'static str> {
    let mut table = HashMap::new();
    for line in source.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('\t') else {
            continue;
        };
        table.insert(key, value);
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 词条自检：两列齐全、原文与译文均非空、同一原文只出现一次。
    #[test]
    fn catalog_rows_are_well_formed() {
        let mut seen = std::collections::HashSet::new();
        let mut rows = 0;
        for (index, line) in include_str!("i18n/en.tsv").lines().enumerate() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, value) = line
                .split_once('\t')
                .unwrap_or_else(|| panic!("第 {} 行缺少制表符：{line}", index + 1));
            assert!(!key.trim().is_empty(), "第 {} 行原文为空", index + 1);
            assert!(!value.trim().is_empty(), "第 {} 行译文为空", index + 1);
            assert!(seen.insert(key), "词条重复：{key}");
            rows += 1;
        }
        assert!(rows > 0, "词条表为空");
        assert_eq!(parse_catalog(include_str!("i18n/en.tsv")).len(), rows);
    }

    /// 英文查表命中；中文不查表；未收录回落原文。
    #[test]
    fn translate_hits_misses_and_falls_back() {
        assert_eq!(translated_for(Lang::En, "取消"), Some("Cancel"));
        assert_eq!(translated_for(Lang::Zh, "取消"), None);
        assert_eq!(
            translated_for(Lang::En, "这是一条尚未翻译的文案"),
            None
        );
    }

    /// 占位符按名替换，未知占位原样保留。
    #[test]
    fn fill_replaces_named_placeholders() {
        let out = fill("下载中 {done}/{total} MB", &[("done", "3"), ("total", "9")]);
        assert_eq!(out, "下载中 3/9 MB");
        let out = fill("{a}{b}", &[("a", "x")]);
        assert_eq!(out, "x{b}");
    }

    /// 系统判定与档位解析：未知键回落到跟随系统。
    #[test]
    fn preference_parses_known_keys() {
        assert_eq!(LanguagePreference::parse("zh"), LanguagePreference::Zh);
        assert_eq!(LanguagePreference::parse("en"), LanguagePreference::En);
        assert_eq!(LanguagePreference::parse("auto"), LanguagePreference::Auto);
        assert_eq!(LanguagePreference::parse("fr"), LanguagePreference::Auto);
        assert_eq!(LanguagePreference::Zh.key(), "zh");
        assert_eq!(LanguagePreference::En.label(), "English");
    }

    /// 指定语言查表（测试绕开进程单例，避免并行用例互相污染）。
    fn translated_for(lang: Lang, src: &str) -> Option<&'static str> {
        if lang == Lang::Zh {
            return None;
        }
        english().get(src).copied()
    }
}
