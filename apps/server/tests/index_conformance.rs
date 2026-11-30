//! 索引纯函数跨侧对拍：快照 = 唯一期望源（`fixtures/index_contract/conformance.json`）。
//!
//! 服务端 `index` 与核心库 `vault` 读同一份语料与期望；任一侧语义漂移都会让对拍变红。

use atelyx_server::index::{span_conformance, tag_conformance};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/index_contract/conformance.json")
}

fn snapshot() -> Value {
    let raw = fs::read_to_string(fixture_path())
        .expect("fixtures/index_contract/conformance.json 缺失：对拍快照应随源码入库");
    serde_json::from_str(&raw).expect("夹具不是合法 JSON")
}

fn group<'a>(snap: &'a Value, name: &str) -> &'a [Value] {
    snap[name]["cases"]
        .as_array()
        .unwrap_or_else(|| panic!("夹具缺 {name}.cases 数组"))
}

fn sorted_tags(values: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = values
        .iter()
        .map(|v| v.as_str().expect("标签项须为字符串").to_string())
        .collect();
    out.sort();
    out
}

#[test]
fn aggregate_matches_snapshot() {
    let snap = snapshot();
    for case in group(&snap, "aggregate") {
        let name = case["name"].as_str().unwrap_or_default();
        let sets: Vec<Vec<String>> = case["files"]
            .as_array()
            .expect("files 须为数组")
            .iter()
            .map(|f| {
                f.as_array()
                    .expect("单篇标签须为数组")
                    .iter()
                    .map(|t| t.as_str().expect("标签项须为字符串").to_string())
                    .collect()
            })
            .collect();
        let got = tag_conformance::aggregate(&sets);
        let want: Vec<(String, u32)> = case["rows"]
            .as_array()
            .expect("rows 须为数组")
            .iter()
            .map(|r| {
                let row = r.as_array().expect("row 须为 [tag, count]");
                (
                    row[0].as_str().expect("tag 须为字符串").to_string(),
                    row[1].as_u64().expect("count 须为数字") as u32,
                )
            })
            .collect();
        assert_eq!(got, want, "语料 {name} 聚合结果不一致");
    }
}

#[test]
fn note_tags_matches_snapshot() {
    let snap = snapshot();
    for case in group(&snap, "tags") {
        let name = case["name"].as_str().unwrap_or_default();
        let content = case["content"].as_str().expect("语料缺 content");
        let got = tag_conformance::note_tags(content);
        let want = sorted_tags(case["tags"].as_array().expect("语料缺 tags"));
        assert_eq!(got, want, "语料 {name} 标签不一致：content = {content:?}");
    }
}

#[test]
fn root_indent_matches_snapshot() {
    let snap = snapshot();
    for case in group(&snap, "rootIndent") {
        let name = case["name"].as_str().unwrap_or_default();
        let fm = case["fm"].as_str().expect("语料缺 fm");
        let got = tag_conformance::root_indent(fm);
        let want = case["expect"].as_u64().expect("语料缺 expect") as usize;
        assert_eq!(got, want, "语料 {name} 缩进不一致：fm = {fm:?}");
    }
}

#[test]
fn parse_fm_tags_matches_snapshot() {
    let snap = snapshot();
    for case in group(&snap, "parseFmTags") {
        let name = case["name"].as_str().unwrap_or_default();
        let fm = case["fm"].as_str().expect("语料缺 fm");
        let got = tag_conformance::parse_fm_tags(fm);
        let want = sorted_tags(case["tags"].as_array().expect("语料缺 tags"));
        assert_eq!(got, want, "语料 {name} frontmatter 标签不一致：fm = {fm:?}");
    }
}

#[test]
fn block_list_matches_snapshot() {
    let snap = snapshot();
    for case in group(&snap, "blockList") {
        let name = case["name"].as_str().unwrap_or_default();
        let lines: Vec<&str> = case["lines"]
            .as_array()
            .expect("lines 须为数组")
            .iter()
            .map(|l| l.as_str().expect("行项须为字符串"))
            .collect();
        let got = tag_conformance::block_list(&lines);
        let want = sorted_tags(case["tags"].as_array().expect("语料缺 tags"));
        assert_eq!(got, want, "语料 {name} 块列表不一致");
    }
}

#[test]
fn flow_matches_snapshot() {
    let snap = snapshot();
    for case in group(&snap, "flow") {
        let name = case["name"].as_str().unwrap_or_default();
        let first = case["first"].as_str().expect("语料缺 first");
        let lines: Vec<&str> = case["lines"]
            .as_array()
            .expect("lines 须为数组")
            .iter()
            .map(|l| l.as_str().expect("行项须为字符串"))
            .collect();
        let got = tag_conformance::flow(first, &lines);
        let want = case["value"].as_str().map(|s| s.to_string());
        assert_eq!(got, want, "语料 {name} 流式数组不一致");
    }
}

#[test]
fn tag_at_matches_snapshot() {
    let snap = snapshot();
    for case in group(&snap, "tagAt") {
        let name = case["name"].as_str().unwrap_or_default();
        let body = case["body"].as_str().expect("语料缺 body");
        let at = case["at"].as_u64().expect("语料缺 at") as usize;
        let got = tag_conformance::tag_at(body, at);
        let want = case["tag"].as_str().map(|s| s.to_string());
        assert_eq!(got, want, "语料 {name} 标签起点不一致：body = {body:?}");
    }
}

#[test]
fn fence_close_end_matches_snapshot() {
    let snap = snapshot();
    for case in group(&snap, "fenceClose") {
        let name = case["name"].as_str().unwrap_or_default();
        let rest = case["rest"].as_str().expect("语料缺 rest");
        let open_char = case["openChar"]
            .as_str()
            .expect("语料缺 openChar")
            .chars()
            .next()
            .expect("openChar 不能为空");
        let open_len = case["openLen"].as_u64().expect("语料缺 openLen") as usize;
        let got = span_conformance::fence_close_end(rest, open_char, open_len);
        let want = case["end"].as_u64().map(|v| v as usize);
        assert_eq!(got, want, "语料 {name} 围栏闭合位置不一致");
    }
}

#[test]
fn backtick_close_matches_snapshot() {
    let snap = snapshot();
    for case in group(&snap, "backtickClose") {
        let name = case["name"].as_str().unwrap_or_default();
        let content = case["content"].as_str().expect("语料缺 content");
        let from = case["from"].as_u64().expect("语料缺 from") as usize;
        let n = case["n"].as_u64().expect("语料缺 n") as usize;
        let got = span_conformance::backtick_close(content, from, n);
        let want = case["end"].as_u64().map(|v| v as usize);
        assert_eq!(got, want, "语料 {name} 反引号闭合位置不一致");
    }
}
