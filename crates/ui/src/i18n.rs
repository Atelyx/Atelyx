//! 界面语言：档位（跟随系统 / 简中 / 繁中 / 英 / 日 / 韩）、系统语言探测与多语言词条查表。
//!
//! 词条键 = 界面上书写的中文原文，译文随源码内置在 `i18n/<code>.tsv`（两列：原文、译文）。
//! 查不到译文的文案回落英文，英文也缺则按原文显示；新增界面文案只需补四份词条。
//! 简中为原文语言，不建词条表。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

/// 语言档位（持久化键：`auto` / `zh` / `zh-hant` / `en` / `ja` / `ko`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguagePreference {
    /// 跟随系统语言：系统语言为简中 / 繁中 / 英 / 日 / 韩时取对应语言，其余英文。
    Auto,
    Zh,
    ZhHant,
    En,
    Ja,
    Ko,
}

impl LanguagePreference {
    /// 档位清单（设置页展示序：跟随系统在最前，其余按简称排）。
    pub const ALL: [Self; 6] = [Self::Auto, Self::Zh, Self::ZhHant, Self::En, Self::Ja, Self::Ko];

    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Zh => "zh",
            Self::ZhHant => "zh-hant",
            Self::En => "en",
            Self::Ja => "ja",
            Self::Ko => "ko",
        }
    }

    /// 持久化键 → 档位；未知值按「跟随系统」。
    pub fn parse(key: &str) -> Self {
        match key {
            "zh" => Self::Zh,
            "zh-hant" | "zh-hant-tw" => Self::ZhHant,
            "en" => Self::En,
            "ja" => Self::Ja,
            "ko" => Self::Ko,
            _ => Self::Auto,
        }
    }

    /// 档位展示名（语言以该语言自身书写）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => t("跟随系统"),
            Self::Zh => "简体中文",
            Self::ZhHant => "繁體中文",
            Self::En => "English",
            Self::Ja => "日本語",
            Self::Ko => "한국어",
        }
    }

    fn lang(self) -> Option<Lang> {
        match self {
            Self::Auto => None,
            Self::Zh => Some(Lang::Zh),
            Self::ZhHant => Some(Lang::ZhHant),
            Self::En => Some(Lang::En),
            Self::Ja => Some(Lang::Ja),
            Self::Ko => Some(Lang::Ko),
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Zh => 1,
            Self::ZhHant => 2,
            Self::En => 3,
            Self::Ja => 4,
            Self::Ko => 5,
        }
    }
}

/// 实际渲染语言。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Zh,
    ZhHant,
    En,
    Ja,
    Ko,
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
        2 => LanguagePreference::ZhHant,
        3 => LanguagePreference::En,
        4 => LanguagePreference::Ja,
        5 => LanguagePreference::Ko,
        _ => LanguagePreference::Auto,
    }
}

/// 当前生效语言（跟随系统档按系统语言判定，判定结果进程内缓存一次）。
pub fn language() -> Lang {
    preference().lang().unwrap_or_else(|| *SYSTEM.get_or_init(detect_system))
}

/// 当前语言下的译词；中文原文语言或未收录时返回 `None`（调用方回落原文）。
///
/// 回退顺序：当前语言 → 英文（日 / 韩界面缺词时）→ 原文。繁中缺词回落原文（简中），
/// 不回落英文——繁中读者读简体原文比读未翻译的英文更顺。
pub fn translated(src: &str) -> Option<&'static str> {
    let lang = language();
    if lang == Lang::Zh {
        return None;
    }
    if let Some(value) = catalog(lang).and_then(|table| table.get(src).copied()) {
        return Some(value);
    }
    if matches!(lang, Lang::Ja | Lang::Ko) {
        return english().get(src).copied();
    }
    None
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

/// 取词并替换占位符：`fill(t(src), args)` 的合并入口，动态文案统一走这里。
pub fn fmt(src: &'static str, args: &[(&str, &str)]) -> String {
    fill(t(src), args)
}

/// 系统语言判定结果（只算一次：系统语言运行期不变）。
static SYSTEM: OnceLock<Lang> = OnceLock::new();

fn detect_system() -> Lang {
    #[cfg(target_os = "windows")]
    {
        // LANGID 低 10 位 = 主语言 id；0x04 = 中文、0x11 = 日文、0x12 = 韩文
        let langid = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
        return match langid & 0x3ff {
            0x04 => match langid {
                // 台湾 / 香港 / 澳门 = 繁体中文
                0x0404 | 0x0c04 | 0x1404 => Lang::ZhHant,
                _ => Lang::Zh,
            },
            0x11 => Lang::Ja,
            0x12 => Lang::Ko,
            _ => Lang::En,
        };
    }
    #[cfg(not(target_os = "windows"))]
    {
        // POSIX 语言环境变量（LANGUAGE 可为冒号分隔的优先级列表）；未设置按英文
        let value = ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .filter_map(|key| std::env::var(key).ok())
            .find(|value| !value.is_empty());
        return match value {
            Some(value) => lang_from_locale(&value),
            None => Lang::En,
        };
    }
}

/// POSIX locale 串（如 `zh_TW.UTF-8`）→ 语言；非前述语言按英文。
#[cfg(not(target_os = "windows"))]
fn lang_from_locale(value: &str) -> Lang {
    let first = value.split(':').next().unwrap_or(value).to_ascii_lowercase();
    if first.starts_with("zh") {
        return if first.contains("hant")
            || first.contains("_tw")
            || first.contains("_hk")
            || first.contains("_mo")
        {
            Lang::ZhHant
        } else {
            Lang::Zh
        };
    }
    if first.starts_with("ja") {
        Lang::Ja
    } else if first.starts_with("ko") {
        Lang::Ko
    } else {
        Lang::En
    }
}

fn english() -> &'static HashMap<&'static str, &'static str> {
    static TABLE: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    TABLE.get_or_init(|| parse_catalog(include_str!("i18n/en.tsv")))
}

fn catalog(lang: Lang) -> Option<&'static HashMap<&'static str, &'static str>> {
    static ZH_HANT: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    static JA: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    static KO: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    match lang {
        Lang::Zh => None,
        Lang::En => Some(english()),
        Lang::ZhHant => Some(ZH_HANT.get_or_init(|| parse_catalog(include_str!("i18n/zh-hant.tsv")))),
        Lang::Ja => Some(JA.get_or_init(|| parse_catalog(include_str!("i18n/ja.tsv")))),
        Lang::Ko => Some(KO.get_or_init(|| parse_catalog(include_str!("i18n/ko.tsv")))),
    }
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

    /// 四份词条自检：两列齐全、原文与译文非空、同一原文只出现一次。
    #[test]
    fn catalogs_are_well_formed() {
        for source in [
            include_str!("i18n/en.tsv"),
            include_str!("i18n/zh-hant.tsv"),
            include_str!("i18n/ja.tsv"),
            include_str!("i18n/ko.tsv"),
        ] {
            let mut seen = std::collections::HashSet::new();
            let mut rows = 0;
            for (index, line) in source.lines().enumerate() {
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
            assert_eq!(parse_catalog(source).len(), rows);
        }
    }

    /// 英文查表命中；中文不查表；未收录回落原文。
    #[test]
    fn translate_hits_misses_and_falls_back() {
        assert_eq!(translated_for(Lang::En, "取消"), Some("Cancel"));
        assert_eq!(translated_for(Lang::Zh, "取消"), None);
        assert_eq!(translated_for(Lang::En, "这是一条尚未翻译的文案"), None);
    }

    /// 占位符按名替换，未知占位原样保留。
    #[test]
    fn fill_replaces_named_placeholders() {
        let out = fill("下载中 {done}/{total} MB", &[("done", "3"), ("total", "9")]);
        assert_eq!(out, "下载中 3/9 MB");
        let out = fill("{a}{b}", &[("a", "x")]);
        assert_eq!(out, "x{b}");
    }

    /// 档位解析：未知键回落跟随系统，新语言键可往返。
    #[test]
    fn preference_parses_known_keys() {
        for pref in LanguagePreference::ALL {
            assert_eq!(LanguagePreference::parse(pref.key()), pref);
        }
        assert_eq!(LanguagePreference::parse("fr"), LanguagePreference::Auto);
        assert_eq!(LanguagePreference::Zh.label(), "简体中文");
        assert_eq!(LanguagePreference::En.label(), "English");
    }

    /// 指定语言查表（测试绕开进程单例，避免并行用例互相污染）。
    fn translated_for(lang: Lang, src: &str) -> Option<&'static str> {
        if lang == Lang::Zh {
            return None;
        }
        catalog(lang).and_then(|table| table.get(src).copied())
    }
}
