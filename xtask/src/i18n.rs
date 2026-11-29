//! 界面词条校验：扫描源码里的 `i18n::t` / `translated` 键，核对四套译文目录是否齐全。
//!
//! `cargo run -p xtask -- i18n` 打印各语言缺失键（有缺失退出码 1）；
//! `cargo test --workspace` 经本模块的测试锁住「新增文案必须同时补齐四套译文」。

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// 译文目录（简中为原文语言，不设目录）。
pub const CATALOGS: [(&str, &str); 4] = [
    ("en", "crates/ui/src/i18n/en.tsv"),
    ("zh-hant", "crates/ui/src/i18n/zh-hant.tsv"),
    ("ja", "crates/ui/src/i18n/ja.tsv"),
    ("ko", "crates/ui/src/i18n/ko.tsv"),
];

/// 扫描源码中用到的词条键（只认字面量：`i18n::t("…")` 与 `translated("…")`）。
pub fn source_keys(root: &Path) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for dir in ["apps/atelyx/src", "crates/ui/src"] {
        collect_dir(&root.join(dir), &mut keys);
    }
    keys
}

fn collect_dir(dir: &Path, keys: &mut BTreeSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_dir(&path, keys);
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        for (_, key) in string_calls(&source) {
            keys.insert(key);
        }
    }
}

/// 抽取 `i18n::t("…")` / `translated("…")` 的首个字符串字面量（按出现顺序）。
fn string_calls(source: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for needle in ["i18n::t(\"", "i18n::fmt(\"", "translated(\""] {
        let mut from = 0;
        while let Some(pos) = source[from..].find(needle) {
            let start = from + pos + needle.len();
            if let Some((key, end)) = read_literal(source, start) {
                out.push((from + pos, key));
                from = end;
            } else {
                from = start;
            }
        }
    }
    out.sort_by_key(|(pos, _)| *pos);
    out
}

/// 从字符串字面量内容起点读到收尾引号（跳过 `\"` 转义）。
fn read_literal(source: &str, start: usize) -> Option<(String, usize)> {
    let bytes = source.as_bytes();
    let mut i = start;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            return Some((source[start..i].to_string(), i + 1));
        }
        i += 1;
    }
    None
}

/// 读取一份 TSV 词条表（原文 → 译文）。
pub fn parse_catalog(path: &Path) -> BTreeMap<String, String> {
    let source = std::fs::read_to_string(path).unwrap_or_default();
    let mut table = BTreeMap::new();
    for line in source.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('\t') {
            table.insert(key.to_string(), value.to_string());
        }
    }
    table
}

/// 键与译文里的 `{占位名}` 集合；用于核对翻译没漏占位符。
pub fn placeholders(text: &str) -> BTreeSet<&str> {
    let mut out = BTreeSet::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let Some(close_rel) = rest[open + 1..].find('}') else {
            break;
        };
        let close = open + 1 + close_rel;
        out.insert(&rest[open + 1..close]);
        rest = &rest[close + 1..];
    }
    out
}

/// 单语言缺失键（源码用到但目录里没有）。
pub fn missing(root: &Path, catalog: &str) -> Vec<String> {
    let keys = source_keys(root);
    let table = parse_catalog(&root.join(catalog));
    keys.into_iter().filter(|key| !table.contains_key(key)).collect()
}

/// 单语言译文占位符与原文不一致的词条。
pub fn placeholder_mismatches(root: &Path, catalog: &str) -> Vec<String> {
    let table = parse_catalog(&root.join(catalog));
    let mut out = Vec::new();
    for (key, value) in table {
        if placeholders(&key) != placeholders(&value) {
            out.push(key);
        }
    }
    out
}

/// 报告用：各语言缺失键（按 CATALOGS 顺序）。
pub fn report(root: &Path) -> Vec<(&'static str, Vec<String>)> {
    CATALOGS
        .iter()
        .map(|(code, path)| (*code, missing(root, path)))
        .collect()
}
