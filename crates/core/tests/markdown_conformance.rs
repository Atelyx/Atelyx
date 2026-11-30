//! Markdown 内核对拍：快照（`fixtures/markdown/parse.json`）= 唯一期望源。
//!
//! 快照里的 from/to 是字节偏移（与解析器同一口径）；语义变更被确认为预期后，
//! 用 `cargo run -p xtask -- fixtures` 重生成期望值，语料与选项保持不动。

use atelyx_core::markdown::{InlineSpan, MarkdownBlock};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/markdown/parse.json")
}

fn snapshot_cases() -> Vec<(String, Value)> {
    let raw = fs::read_to_string(fixture_path()).expect(
        "fixtures/markdown/parse.json 缺失：对拍快照应随源码入库",
    );
    let root: Value = serde_json::from_str(&raw).unwrap();
    let cases = root["cases"].as_array().expect("快照缺 cases 数组");
    assert!(!cases.is_empty(), "对拍快照为空");
    cases
        .iter()
        .map(|value| {
            let name = value["name"].as_str().expect("快照缺 name").to_string();
            (name, value.clone())
        })
        .collect()
}

/// 找出两棵 JSON 树的第一处差异路径（诊断用，避免整树 dump 淹没信息）。
fn first_diff(a: &Value, b: &Value, path: &mut String) -> Option<String> {
    match (a, b) {
        (Value::Object(ma), Value::Object(mb)) => {
            let keys: Vec<&String> = ma.keys().chain(mb.keys()).collect();
            for k in keys {
                let push_len = path.len();
                path.push('.');
                path.push_str(k);
                let ma_v = ma.get(k).unwrap_or(&Value::Null);
                let mb_v = mb.get(k).unwrap_or(&Value::Null);
                if let Some(d) = first_diff(ma_v, mb_v, path) {
                    return Some(d);
                }
                path.truncate(push_len);
            }
            None
        }
        (Value::Array(aa), Value::Array(ab)) => {
            let n = aa.len().max(ab.len());
            for i in 0..n {
                let push_len = path.len();
                path.push_str(&format!("[{i}]"));
                let av = aa.get(i).unwrap_or(&Value::Null);
                let bv = ab.get(i).unwrap_or(&Value::Null);
                if let Some(d) = first_diff(av, bv, path) {
                    return Some(d);
                }
                path.truncate(push_len);
            }
            None
        }
        _ => (a != b).then(|| {
            format!(
                "{path}: 期望 {a}，实际 {b}",
                a = truncate(a),
                b = truncate(b)
            )
        }),
    }
}

fn truncate(v: &Value) -> String {
    let s = v.to_string();
    let t: String = s.chars().take(120).collect();
    if t.len() < s.len() { format!("{t}…") } else { s }
}

#[test]
fn parse_conformance() {
    for (name, value) in snapshot_cases() {
        let source = value["source"].as_str().expect("快照缺 source");
        let expected = value["expected"].clone();

        let mentions: Vec<atelyx_core::markdown::MentionCandidate> =
            serde_json::from_value(value["mentions"].clone()).unwrap_or_default();
        let links: std::collections::HashMap<String, String> =
            serde_json::from_value(value["links"].clone()).unwrap_or_default();

        let options = atelyx_core::markdown::ParseOptions {
            resolve_link: Some(Box::new(move |href: &str| {
                match links.get(href).map(|s| s.as_str()) {
                    Some("external") => atelyx_core::markdown::LinkForm::External,
                    Some("wiki") => atelyx_core::markdown::LinkForm::Wiki,
                    Some("path") => atelyx_core::markdown::LinkForm::Path,
                    Some("create") => atelyx_core::markdown::LinkForm::Create,
                    Some("plain") | None => atelyx_core::markdown::LinkForm::Plain,
                    Some(other) => panic!("未知链接形态编码: {other}"),
                }
            })),
            mentions,
        };
        let actual = atelyx_core::markdown::parse_markdown(source, &options);
        let actual_value = serde_json::to_value(&actual).unwrap();

        if actual_value != expected {
            let mut path = String::from("$");
            let diff = first_diff(&expected, &actual_value, &mut path)
                .unwrap_or_else(|| "结构差异".into());
            panic!("[{name}] {diff}");
        }
    }
}

/// 递归收集块树里的全部标题块（列表项 / 引用块内层也要下钻）。
fn collect_headings<'a>(blocks: &'a [MarkdownBlock], out: &mut Vec<&'a MarkdownBlock>) {
    for block in blocks {
        match block {
            MarkdownBlock::Heading { .. } => out.push(block),
            MarkdownBlock::Blockquote { children, .. } => collect_headings(children, out),
            MarkdownBlock::List { items, .. } => {
                for item in items {
                    collect_headings(&item.children, out);
                }
            }
            _ => {}
        }
    }
}

/// 标题块行内纯文本拼接（按片段区间顺序）。
fn heading_text(block: &MarkdownBlock) -> String {
    let MarkdownBlock::Heading { inline, .. } = block else {
        return String::new();
    };
    inline
        .iter()
        .filter_map(|span| match span {
            InlineSpan::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// 单例期望：标题块核对级别 / 区间 / 行内片段；缩进代码块核对区间与代码文本。
enum Expected {
    Heading {
        level: u8,
        from: usize,
        to: usize,
        inline: &'static [(usize, usize, &'static str)],
    },
    IndentedCode {
        from: usize,
        to: usize,
        code: &'static str,
    },
}

struct Case {
    source: &'static str,
    target: &'static str,
    expect: Expected,
}

#[test]
fn indented_atx_heading_does_not_panic() {
    // 缩进 / 列表项内的 ATX 标题：行内片段偏移必须回加行首缩进，否则偏移落进行首缩进字节、
    // 切进多字节字符而 panic。标题例核对块级别、字节区间与每个行内片段的区间和文本；
    // 片段区间再回切原文对拍。行首 tab 按 4 列计缩进，故第四例落入缩进代码块，单独核对分类与区间。
    let cases = [
        Case {
            source: "- # 顶层\n\t- ## 二级\n\t  # 三级\n",
            target: "三级",
            expect: Expected::Heading {
                level: 1,
                from: 27,
                to: 35,
                inline: &[(29, 35, "三级")],
            },
        },
        Case {
            source: "- 甲\n  # 标题\n",
            target: "标题",
            expect: Expected::Heading {
                level: 1,
                from: 8,
                to: 16,
                inline: &[(10, 16, "标题")],
            },
        },
        Case {
            source: "- 甲\n\t# 😀四字节字符\n",
            target: "😀四字节字符",
            expect: Expected::Heading {
                level: 1,
                from: 7,
                to: 28,
                inline: &[(9, 28, "😀四字节字符")],
            },
        },
        Case {
            source: "\t#### 四级标题\n",
            target: "四级标题",
            expect: Expected::IndentedCode {
                from: 1,
                to: 18,
                code: "#### 四级标题",
            },
        },
    ];
    for case in cases {
        let doc = atelyx_core::markdown::parse_markdown(
            case.source,
            &atelyx_core::markdown::ParseOptions::default(),
        );
        match case.expect {
            Expected::Heading { level, from, to, inline } => {
                let mut headings = Vec::new();
                collect_headings(&doc.blocks, &mut headings);
                let heading = headings
                    .into_iter()
                    .find(|h| heading_text(h) == case.target)
                    .unwrap_or_else(|| panic!("{:?} 缺标题 {:?}", case.source, case.target));
                let MarkdownBlock::Heading {
                    level: got_level,
                    from: got_from,
                    to: got_to,
                    inline: got_inline,
                } = heading
                else {
                    panic!("{:?} 目标块不是标题", case.source);
                };
                assert_eq!(*got_level, level, "{:?} 标题级别", case.source);
                assert_eq!(*got_from, from, "{:?} 标题块起始偏移", case.source);
                assert_eq!(*got_to, to, "{:?} 标题块结束偏移", case.source);
                assert!(*got_to <= case.source.len(), "{:?} 区间越界", case.source);
                assert_eq!(got_inline.len(), inline.len(), "{:?} 行内片段数量", case.source);
                for (span, &(span_from, span_to, span_text)) in got_inline.iter().zip(inline.iter()) {
                    let InlineSpan::Text {
                        from: span_got_from,
                        to: span_got_to,
                        text: span_got_text,
                    } = span
                    else {
                        panic!("{:?} 行内片段应为文本", case.source);
                    };
                    assert_eq!(*span_got_from, span_from, "{:?} 片段起始偏移", case.source);
                    assert_eq!(*span_got_to, span_to, "{:?} 片段结束偏移", case.source);
                    assert_eq!(span_got_text, span_text, "{:?} 片段文本", case.source);
                    assert!(
                        span_got_from >= got_from && span_got_to <= got_to,
                        "{:?} 片段越出标题块",
                        case.source
                    );
                    assert_eq!(
                        &case.source[*span_got_from..*span_got_to],
                        span_text,
                        "{:?} 片段区间未切出原文",
                        case.source
                    );
                }
            }
            Expected::IndentedCode { from, to, code } => {
                let block = doc
                    .blocks
                    .iter()
                    .find(|b| matches!(b, MarkdownBlock::IndentedCode { .. }))
                    .unwrap_or_else(|| panic!("{:?} 缺缩进代码块", case.source));
                let MarkdownBlock::IndentedCode {
                    from: got_from,
                    to: got_to,
                    code: got_code,
                } = block
                else {
                    unreachable!()
                };
                assert_eq!(*got_from, from, "{:?} 代码块起始偏移", case.source);
                assert_eq!(*got_to, to, "{:?} 代码块结束偏移", case.source);
                assert_eq!(got_code, code, "{:?} 代码文本", case.source);
                assert_eq!(
                    &case.source[*got_from..*got_to],
                    code,
                    "{:?} 代码区间未切出原文",
                    case.source
                );
            }
        }
    }
}

#[test]
fn snapshot_contract_roundtrip() {
    // serde 契约自检：快照 → core 类型 → 回 JSON 与原快照逐值相等。
    for (name, value) in snapshot_cases() {
        let expected = value["expected"].clone();
        let doc: atelyx_core::markdown::MarkdownDocument =
            serde_json::from_value(expected.clone())
                .unwrap_or_else(|e| panic!("{name}: 快照与 core 类型不兼容: {e}"));
        let back = serde_json::to_value(&doc).unwrap();
        assert_eq!(back, expected, "{name}: roundtrip 后 JSON 不等");
    }
}

#[test]
fn snapshot_options_contract() {
    // 语料 options（mentions/links 映射）须能被 core 的 ParseOptions 表达。
    for (name, value) in snapshot_cases() {
        if !value["mentions"].is_null() {
            let mentions: Vec<atelyx_core::markdown::MentionCandidate> =
                serde_json::from_value(value["mentions"].clone())
                    .unwrap_or_else(|e| panic!("{name}: mentions 形状不兼容: {e}"));
            assert!(!mentions.is_empty(), "{name}: mentions 不应为空");
        }
        if !value["links"].is_null() {
            assert!(value["links"].as_object().is_some(), "{name}: links 应为映射");
        }
    }
}
