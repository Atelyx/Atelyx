//! 空间后端全链路 e2e：本地起假 HTTP 服务端（与 space_client 同一套端点契约），
//! 走 `RepoAccess::Space` 执行工具 / 文档补丁链，并验证路径守卫（`..` 逃逸 / 隐藏段）在两侧一致。

use atelyx_core::ai::tools::{RepoAccess, ToolCtx};
use atelyx_core::space_client::SpaceClient;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

/// 假服务端状态：文件表（路径 → 文本）+ 用户元数据表。
#[derive(Default)]
struct FakeSpace {
    files: Mutex<HashMap<String, String>>,
    meta: Mutex<HashMap<String, String>>,
    /// 「读到不存在之后被他人建出」的路径：GET 未命中即插入该内容（模拟并发新建）。
    race: Mutex<HashMap<String, String>>,
}

/// 逐请求回 `Connection: close` 的回环服务端（reqwest 每请求新建连接，串行处理即足够）。
fn spawn_server(state: Arc<FakeSpace>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("回环端口可绑");
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            if handle(stream, &state).is_err() {
                break;
            }
        }
    });
    format!("http://{addr}")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() + 1 && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    body: Value,
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Request> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    loop {
        let mut head = String::new();
        if reader.read_line(&mut head)? == 0 {
            break;
        }
        let head = head.trim_end();
        if head.is_empty() {
            break;
        }
        if let Some(v) = head.strip_prefix("Content-Length:").or(head.strip_prefix("content-length:")) {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    let (path, query_raw) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let mut query = HashMap::new();
    for pair in query_raw.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(percent_decode(k), percent_decode(v));
    }
    Ok(Request {
        method,
        path,
        query,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    })
}

fn respond(stream: &mut TcpStream, status: u16, body: Value) -> std::io::Result<()> {
    let body = serde_json::to_string(&body).unwrap_or_default();
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Bad Request",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn ok(stream: &mut TcpStream, v: Value) -> std::io::Result<()> {
    respond(stream, 200, v)
}

fn not_found(stream: &mut TcpStream) -> std::io::Result<()> {
    respond(stream, 404, json!({ "error": "not found" }))
}

fn handle(mut stream: TcpStream, state: &FakeSpace) -> std::io::Result<()> {
    let req = read_request(&mut stream)?;
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", p) if p.ends_with("/file") => {
            let path = req.query.get("path").cloned().unwrap_or_default();
            // 并发新建模拟：本次读到不存在，但对端内容随即落地（本次写入必然撞上）
            let raced = state.race.lock().unwrap().remove(&path);
            let hit = state.files.lock().unwrap().get(&path).cloned();
            match (hit, raced) {
                (None, Some(content)) => {
                    state.files.lock().unwrap().insert(path, content);
                    not_found(&mut stream)?;
                }
                (Some(content), _) => ok(&mut stream, json!({ "content": content }))?,
                (None, None) => not_found(&mut stream)?,
            }
        }
        ("PUT", p) if p.ends_with("/file") => {
            let path = req.body.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
            let content = req.body.get("content").and_then(Value::as_str).unwrap_or_default().to_string();
            let create_only = req.body.get("createOnly").and_then(Value::as_bool).unwrap_or(false);
            let mut files = state.files.lock().unwrap();
            // 与真服务端同口径：只新建写在锁内判存在性，已存在即 409（不覆盖）
            if create_only && files.contains_key(&path) {
                drop(files);
                respond(&mut stream, 409, json!({ "error": format!("目标已存在：{path}") }))?;
                return Ok(());
            }
            let created = files.insert(path, content).is_none();
            drop(files);
            ok(&mut stream, json!({ "updatedAt": 1, "created": created }))?;
        }
        ("DELETE", p) if p.ends_with("/file") => {
            let path = req.query.get("path").cloned().unwrap_or_default();
            state.files.lock().unwrap().remove(&path);
            ok(&mut stream, json!({}))?;
        }
        ("DELETE", p) if p.ends_with("/folder") => {
            let path = req.body.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
            let mut files = state.files.lock().unwrap();
            files.retain(|k, _| !k.starts_with(&path));
            ok(&mut stream, json!({ "needsConfirm": false }))?;
        }
        ("POST", p) if p.ends_with("/rename") => {
            let old = req.body.get("oldPath").and_then(Value::as_str).unwrap_or_default().to_string();
            let new = req.body.get("newPath").and_then(Value::as_str).unwrap_or_default().to_string();
            let mut files = state.files.lock().unwrap();
            if let Some(content) = files.remove(&old) {
                files.insert(new, content);
            }
            ok(&mut stream, json!({}))?;
        }
        ("POST", p) if p.ends_with("/glob") => {
            // 简化匹配：pattern 精确路径或 `*.md` 全表过滤
            let pattern = req.body.get("pattern").and_then(Value::as_str).unwrap_or_default();
            let paths: Vec<String> = state
                .files
                .lock()
                .unwrap()
                .keys()
                .filter(|p| (pattern.ends_with(".md") && p.ends_with(".md")) || p.as_str() == pattern)
                .cloned()
                .collect();
            let total = paths.len() as u64;
            ok(&mut stream, json!({ "paths": paths, "total": total, "capped": false }))?;
        }
        ("POST", p) if p.ends_with("/grep") => {
            let pattern = req.body.get("pattern").and_then(Value::as_str).unwrap_or_default();
            let files = state.files.lock().unwrap();
            let mut matches: Vec<Value> = Vec::new();
            for (path, content) in files.iter() {
                for (i, line) in content.lines().enumerate() {
                    if line.contains(pattern) {
                        matches.push(json!({ "path": path, "lineNumber": i + 1, "line": line }));
                    }
                }
            }
            let total = matches.len() as u64;
            ok(&mut stream, json!({ "matches": matches, "total": total, "capped": false }))?;
        }
        ("GET", p) if p.ends_with("/tree") => {
            // 平铺文件表 → 两层树（顶层目录 → 文件），与工具的目录过滤口径对齐
            let files = state.files.lock().unwrap();
            let mut dirs: Vec<(String, Vec<Value>)> = Vec::new();
            let mut roots: Vec<Value> = Vec::new();
            for path in files.keys() {
                match path.split_once('/') {
                    Some((dir, _)) => {
                        if let Some(slot) = dirs.iter_mut().find(|(d, _)| d == dir) {
                            slot.1.push(json!({ "name": path.rsplit('/').next().unwrap_or(path), "path": path, "isDir": false, "updatedAt": 1, "children": [] }));
                        } else {
                            dirs.push((dir.to_string(), vec![json!({ "name": path.rsplit('/').next().unwrap_or(path), "path": path, "isDir": false, "updatedAt": 1, "children": [] })]));
                        }
                    }
                    None => roots.push(json!({ "name": path, "path": path, "isDir": false, "updatedAt": 1, "children": [] })),
                }
            }
            for (dir, children) in dirs {
                roots.push(json!({ "name": dir, "path": dir, "isDir": true, "updatedAt": 1, "children": children }));
            }
            ok(&mut stream, Value::Array(roots))?;
        }
        ("POST", p) if p.ends_with("/patches/table") => {
            let path = req.body.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
            let raw = req.body.get("patch").cloned().unwrap_or(Value::Null);
            let patch: atelyx_core::vault::TablePatch =
                serde_json::from_value(raw).expect("表格补丁应可解码");
            let mut files = state.files.lock().unwrap();
            let Some(text) = files.get(&path) else {
                drop(files);
                not_found(&mut stream)?;
                return Ok(());
            };
            let mut table: atelyx_core::vault::TableFile =
                serde_json::from_str(text).expect("表格文件应可解码");
            // 与真服务端同口径：补丁 id 与文件 id 不符即拒绝（防串文件）
            if patch.id != table.id {
                drop(files);
                respond(&mut stream, 400, json!({ "error": "补丁与文件不匹配" }))?;
                return Ok(());
            }
            atelyx_core::vault::apply_table_patch(&mut table, &patch);
            files.insert(path.clone(), serde_json::to_string(&table).unwrap());
            drop(files);
            ok(&mut stream, json!({ "file": path, "updatedAt": 1 }))?;
        }
        ("POST", p) if p.ends_with("/patches/canvas") => {
            let path = req.body.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
            let raw = req.body.get("patch").cloned().unwrap_or(Value::Null);
            let patch: atelyx_core::vault::CanvasPatch =
                serde_json::from_value(raw).expect("画布补丁应可解码");
            let mut files = state.files.lock().unwrap();
            let Some(text) = files.get(&path) else {
                drop(files);
                not_found(&mut stream)?;
                return Ok(());
            };
            let mut canvas: atelyx_core::vault::CanvasFile =
                serde_json::from_str(text).expect("画布文件应可解码");
            if patch.id != canvas.id {
                drop(files);
                respond(&mut stream, 400, json!({ "error": "补丁与文件不匹配" }))?;
                return Ok(());
            }
            atelyx_core::vault::apply_canvas_patch(&mut canvas, &patch);
            files.insert(path.clone(), serde_json::to_string(&canvas).unwrap());
            drop(files);
            ok(&mut stream, json!({ "file": path, "updatedAt": 1 }))?;
        }
        ("GET", p) if p.ends_with("/meta/me") => {
            let key = req.query.get("key").cloned().unwrap_or_default();
            match state.meta.lock().unwrap().get(&key) {
                Some(v) => ok(&mut stream, json!({ "value": v }))?,
                None => not_found(&mut stream)?,
            }
        }
        ("PATCH", p) if p.ends_with("/meta/me") => {
            let values = req.body.get("values").and_then(Value::as_object);
            // 与真服务端同口径的键校验：隐藏段 / 空段 / 非法字符一律 400，键位错误在单测里就能暴露
            if let Some(values) = values {
                if let Some(reason) = values.keys().find_map(|key| meta_key_guard(key)) {
                    respond(&mut stream, 400, json!({ "error": reason }))?;
                    return Ok(());
                }
                let mut meta = state.meta.lock().unwrap();
                for (k, v) in values {
                    if let Some(s) = v.as_str() {
                        meta.insert(k.clone(), s.to_string());
                    }
                }
            }
            ok(&mut stream, json!({}))?;
        }
        _ => not_found(&mut stream)?,
    }
    Ok(())
}

/// 元数据键守卫（与 `apps/server/src/meta.rs::validate_key` 同口径的段规则）：返回拒绝原因。
fn meta_key_guard(key: &str) -> Option<String> {
    if key.is_empty() || key.starts_with('/') || key.ends_with('/') {
        return Some(format!("键不合法：{key}"));
    }
    for seg in key.split('/') {
        let bad = seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.starts_with('.')
            || seg.ends_with('.')
            || is_windows_reserved_name(seg)
            || !seg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if bad {
            return Some(format!("键段不合法：{seg}（键 {key}）"));
        }
    }
    None
}

/// Windows 保留设备名（与真服务端同口径：这类键段在数据目录落盘时会被系统改写，回读错位）。
fn is_windows_reserved_name(seg: &str) -> bool {
    let up = seg.to_ascii_uppercase();
    matches!(
        up.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    )
}

fn space_ctx(server_url: &str) -> ToolCtx {
    let client = Arc::new(SpaceClient::new(server_url, "test-token".to_string()).expect("回环地址应放行"));
    ToolCtx {
        repo: RepoAccess::Space { client, space_id: "s1".to_string() },
        search: atelyx_core::ai::tools::SearchConfig::default(),
        exclude: Vec::new(),
        plugin_tools: Vec::new(),
        plugins: None,
        host: None,
        actor: None,
    }
}

fn err_text(r: atelyx_core::ai::tools::ToolResult) -> String {
    assert!(r.is_error, "应失败，结果反而成功：{}", r.text);
    r.text
}

fn ok_text(r: atelyx_core::ai::tools::ToolResult) -> String {
    assert!(!r.is_error, "应成功，结果反而失败：{}", r.text);
    r.text
}

#[tokio::test]
async fn 写读改删检索全链路() {
    let state = Arc::new(FakeSpace::default());
    let url = spawn_server(state.clone());
    let ctx = space_ctx(&url);

    // 写 → 读（行号渲染）
    let out = atelyx_core::ai::tools::execute(
        &ctx,
        "write_file",
        json!({ "path": "notes/a.md", "content": "第一行\n第二行" }),
    )
    .await;
    assert!(ok_text(out).contains("已写入"));
    let out = atelyx_core::ai::tools::execute(&ctx, "read_file", json!({ "path": "notes/a.md" })).await;
    let text = ok_text(out);
    assert!(text.contains("1| 第一行") && text.contains("2| 第二行"), "实际：{text}");

    // 追加 → 编辑
    let out = atelyx_core::ai::tools::execute(&ctx, "append_file", json!({ "path": "notes/a.md", "content": "\n第三行" })).await;
    assert!(ok_text(out).contains("已追加"));
    let out = atelyx_core::ai::tools::execute(
        &ctx,
        "edit_file",
        json!({ "path": "notes/a.md", "find": "第二行", "replace": "改过的行" }),
    )
    .await;
    assert!(ok_text(out).contains("已编辑"));
    assert!(state.files.lock().unwrap()["notes/a.md"].contains("改过的行"));

    // 检索：glob + grep
    let out = atelyx_core::ai::tools::execute(&ctx, "glob", json!({ "pattern": "*.md" })).await;
    assert!(ok_text(out).contains("notes/a.md"));
    let out = atelyx_core::ai::tools::execute(&ctx, "grep", json!({ "pattern": "改过的行" })).await;
    let text = ok_text(out);
    assert!(text.contains("notes/a.md:2: 改过的行"), "实际：{text}");

    // 目录列举（树 → 直接子项）
    let out = atelyx_core::ai::tools::execute(&ctx, "list_dir", json!({ "dir": "notes" })).await;
    assert!(ok_text(out).contains("a.md"));

    // 历史（假服务端无侧文件 → 尽力而为空列表）
    let out = atelyx_core::ai::tools::execute(&ctx, "read_history", json!({ "path": "notes/a.md" })).await;
    assert_eq!(ok_text(out), "无历史版本");

    // 改名（同目录 move）→ 删除
    let out = atelyx_core::ai::tools::execute(
        &ctx,
        "move",
        json!({ "from": "notes/a.md", "to": "notes/b.md" }),
    )
    .await;
    assert!(ok_text(out).contains("已移动"));
    assert!(state.files.lock().unwrap().contains_key("notes/b.md"));
    let out = atelyx_core::ai::tools::execute(&ctx, "delete", json!({ "path": "notes/b.md" })).await;
    assert!(ok_text(out).contains("已删除"));
    assert!(!state.files.lock().unwrap().contains_key("notes/b.md"));
}

#[tokio::test]
async fn 任务清单落用户元数据() {
    let state = Arc::new(FakeSpace::default());
    let url = spawn_server(state.clone());
    let ctx = space_ctx(&url);

    let out = atelyx_core::ai::tools::execute(
        &ctx,
        "todo_write",
        json!({ "todos": [ { "id": "t1", "text": "调研", "done": false } ] }),
    )
    .await;
    assert!(ok_text(out).contains("任务清单已更新"));
    // 元数据键不得含隐藏段（服务端按段校验拒绝 `.` 开头的段），与本地落点路径分开命名
    let key = atelyx_core::ai::tools::TODO_META_KEY;
    assert!(!key.split('/').any(|seg| seg.starts_with('.')), "元数据键不能含隐藏段：{key}");
    let stored = state
        .meta
        .lock()
        .unwrap()
        .get(key)
        .cloned()
        .expect("todo 内容应写入 meta");
    assert!(stored.contains("调研"));
}

#[tokio::test]
async fn 路径守卫在空间后端同样生效() {
    let state = Arc::new(FakeSpace::default());
    let url = spawn_server(state.clone());
    let ctx = space_ctx(&url);

    // `..` 逃逸
    let e = err_text(atelyx_core::ai::tools::execute(&ctx, "read_file", json!({ "path": "../secrets" })).await);
    assert!(e.contains("非法路径"), "实际：{e}");
    // 隐藏段（密钥不回传模型）
    let e = err_text(
        atelyx_core::ai::tools::execute(&ctx, "read_file", json!({ "path": ".atelyx/config.json" })).await,
    );
    assert!(e.contains("隐藏"), "实际：{e}");
    // 绝对路径
    let e = err_text(
        atelyx_core::ai::tools::execute(&ctx, "write_file", json!({ "path": "C:/Windows/x", "content": "x" })).await,
    );
    assert!(e.contains("非法路径"), "实际：{e}");
    // 守卫在请求之前：服务端零命中
    assert!(state.files.lock().unwrap().is_empty());
}

/// 表格 / 画布在空间侧的编辑：文件不存在时「只新建」再按补丁上行；读到不存在之后被他人建出
/// 时不整份覆盖（假服务端在 GET 未命中时插入对端内容，模拟并发新建窗口）。
#[tokio::test]
async fn 空间表格编辑按补丁上行且不覆盖并发新建() {
    let state = Arc::new(FakeSpace::default());
    let url = spawn_server(state.clone());
    let ctx = space_ctx(&url);

    // 新建：服务端没有该文件 → 先只新建空模型，再上行补丁
    let out = atelyx_core::ai::tools::execute(
        &ctx,
        "table_edit",
        json!({ "path": "表格/排期.atb", "ops": [{ "op": "add_row", "cells": {} }] }),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let text = state.files.lock().unwrap().get("表格/排期.atb").cloned().expect("表格应已落盘");
    let table: atelyx_core::vault::TableFile = serde_json::from_str(&text).unwrap();
    assert_eq!(table.title, "排期");
    assert_eq!(table.rows.len(), 1, "ops 应作用在新建的空表上");

    // 并发新建：读到不存在 → 对端先建出并写入一行 → 本次只新建被拒（409），
    // 重读对端真源后按补丁上行：对端内容保留，本次操作叠加在其上
    let mut raced = atelyx_core::vault::TableFile::new_file("并发");
    raced.rows.push(atelyx_core::vault::TableRow {
        id: "对端".into(),
        values: Default::default(),
        height: None,
        styles: None,
        ai: None,
    });
    state
        .race
        .lock()
        .unwrap()
        .insert("表格/并发.atb".into(), serde_json::to_string(&raced).unwrap());
    let out = atelyx_core::ai::tools::execute(
        &ctx,
        "table_edit",
        json!({ "path": "表格/并发.atb", "ops": [{ "op": "add_row", "cells": {} }] }),
    )
    .await;
    assert!(!out.is_error, "并发新建应重读后合并而不是失败：{}", out.text);
    let text = state.files.lock().unwrap().get("表格/并发.atb").cloned().expect("对端文件仍在");
    let table: atelyx_core::vault::TableFile = serde_json::from_str(&text).unwrap();
    assert_eq!(table.rows.len(), 2, "对端行 + 本次新增行并存：{}", table.rows.len());
    assert_eq!(table.rows[0].id, "对端", "对端内容不得被覆盖");
}

/// 画布口径同表格：新建走只新建 + 补丁，坏文件不得当空画布覆盖。
#[tokio::test]
async fn 空间画布编辑新建后按补丁上行() {
    let state = Arc::new(FakeSpace::default());
    let url = spawn_server(state.clone());
    let ctx = space_ctx(&url);
    let out = atelyx_core::ai::tools::execute(
        &ctx,
        "canvas_edit",
        json!({ "path": "画布/方案.atlx", "ops": [{ "op": "add_text_card", "text": "首卡" }] }),
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let text = state.files.lock().unwrap().get("画布/方案.atlx").cloned().expect("画布应已落盘");
    let canvas: atelyx_core::vault::CanvasFile = serde_json::from_str(&text).unwrap();
    assert_eq!(canvas.title, "方案");
    assert_eq!(canvas.nodes.len(), 1);

    // 存在但解析失败：报错且磁盘原样
    state.files.lock().unwrap().insert("画布/坏.atlx".into(), "{不是 JSON".into());
    let out = atelyx_core::ai::tools::execute(
        &ctx,
        "canvas_edit",
        json!({ "path": "画布/坏.atlx", "ops": [{ "op": "add_text_card", "text": "x" }] }),
    )
    .await;
    assert!(out.is_error, "{}", out.text);
    assert_eq!(state.files.lock().unwrap()["画布/坏.atlx"], "{不是 JSON");
}

/// 文档补丁矩阵（空间）：未打开新建 / 已打开按基线合入 / 未变化不产生补丁 / 坏文件如实报错 /
/// 补丁 id 不符按「已被他人修改」回执且不覆盖内容。
#[tokio::test]
async fn 空间文档补丁矩阵按基线合入并如实报错() {
    use atelyx_core::ai::doc_edit::{self, DocModel};
    use atelyx_core::ai::edit_host::{CanvasOp, RowPlacement, TableOp};
    use atelyx_core::vault::{CanvasFile, TableFile};

    let state = Arc::new(FakeSpace::default());
    let url = spawn_server(state.clone());
    let client = SpaceClient::new(&url, "test-token".to_string()).expect("回环地址应放行");
    let path = "表/排期.atb";

    // 未打开（服务端无文件）：先只新建再按补丁上行
    let ops = vec![TableOp::AddRow { cells: vec![], placement: RowPlacement::End }];
    let outcome = doc_edit::apply_space::<TableFile>(&client, "s1", path, "排期", 7, &ops, "表格")
        .await
        .expect("未打开应成功")
        .expect("应产生补丁");
    assert_eq!(outcome.file, path);
    assert_eq!(outcome.after.rows.len(), 1, "操作作用在新建空表上");

    // 已打开：基线 = 上次落盘、模型 = 含用户未保存编辑；补丁同时覆盖两侧，服务端按 id 合并
    let baseline: TableFile = serde_json::from_str(state.files.lock().unwrap()[path].as_str()).unwrap();
    let mut opened = baseline.clone();
    opened.rows[0].values.insert(baseline.fields[0].id.clone(), json!("用户改的"));
    let ops = vec![TableOp::AddRow { cells: vec![], placement: RowPlacement::End }];
    let planned = doc_edit::plan(&baseline, &opened, &ops, "排期", 8).expect("应产出计划");
    let file = <TableFile as DocModel>::submit_patch(&client, "s1", path, &planned.patch)
        .await
        .expect("补丁应上行");
    assert_eq!(file, path);
    let table: TableFile = serde_json::from_str(state.files.lock().unwrap()[path].as_str()).unwrap();
    assert_eq!(table.rows.len(), 2, "用户编辑行 + AI 新增行");
    assert_eq!(table.rows[0].values[&baseline.fields[0].id], json!("用户改的"));
    assert_eq!(table.title, "排期", "标题随文件名走，补丁不改名");

    // 操作与现值相同：不产生补丁（不写盘、不记版本）
    let same = vec![TableOp::SetCell {
        row_id: table.rows[1].id.clone(),
        field_id: table.fields[0].id.clone(),
        value: table.rows[1].values.get(&table.fields[0].id).cloned().unwrap_or(Value::Null),
    }];
    let unchanged = doc_edit::apply_space::<TableFile>(&client, "s1", path, "排期", 9, &same, "表格")
        .await
        .expect("无变化不算失败");
    assert!(unchanged.is_none(), "操作与现值相同不写盘");

    // 补丁 id 与文件不符（他端已换入另一份表）：按「已被他人修改」回执，内容不覆盖
    let foreign = TableFile::new_file("别的");
    let ops = vec![TableOp::AddRow { cells: vec![], placement: RowPlacement::End }];
    let planned = doc_edit::plan(&foreign, &foreign, &ops, "别的", 1).expect("应产出计划");
    let err = <TableFile as DocModel>::submit_patch(&client, "s1", path, &planned.patch)
        .await
        .expect_err("补丁 id 不符应被拒");
    assert_eq!(
        doc_edit::patch_error(err, "表格"),
        "表格已被他人修改，请刷新后重试（补丁与文件不匹配）"
    );
    assert_eq!(state.files.lock().unwrap()[path], serde_json::to_string(&table).unwrap(), "被拒时不改动服务端");

    // 坏文件：如实报解析失败，不当空表覆盖
    state.files.lock().unwrap().insert("表/坏.atb".into(), "{不是 JSON".into());
    let err = match doc_edit::apply_space::<TableFile>(&client, "s1", "表/坏.atb", "坏", 1, &ops, "表格").await {
        Ok(_) => panic!("坏文件应报错"),
        Err(e) => e.reason().to_string(),
    };
    assert!(err.contains("表格解析失败"), "实际：{err}");
    assert_eq!(state.files.lock().unwrap()["表/坏.atb"], "{不是 JSON");

    // 画布口径同表格（新建 → 补丁）
    let ops = vec![CanvasOp::AddTextCard { text: "首卡".into(), x: Some(1.0), y: Some(1.0) }];
    let outcome = doc_edit::apply_space::<CanvasFile>(&client, "s1", "画/方案.atlx", "方案", 3, &ops, "画布")
        .await
        .expect("画布应成功")
        .expect("应产生补丁");
    assert_eq!(outcome.after.nodes.len(), 1);
    assert_eq!(outcome.patch.upsert_nodes.len(), 1);
}
