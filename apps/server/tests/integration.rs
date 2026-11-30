//! 服务端集成测试（验收口径）：两个账号共享一个空间；非成员请求被拒；反链 / 标签 / 搜索在空间内容上可用。
//!
//! 每个用例独立临时数据目录 + 真实端口，进程内起服务器，用真实 HTTP / WS 客户端完整打请求链路，
//! 不 mock 路由与鉴权层。

use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use futures_util::future::join_all;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

/// 限额 override（set_size_limit_override）是进程级全局：并行测试互踩（如 1MB 大 value 写入
/// 撞上 1KB 测试上限）。涉及 override 与大 value 的测试都持这把锁串行执行。
static TEST_SERIAL: Mutex<()> = Mutex::new(());

/// 限额 override 的作用域守卫：构造即设置、drop 即复位，panic 路径也不残留脏限额。
struct SizeLimitOverride;
impl SizeLimitOverride {
    fn set(file: Option<usize>, meta: Option<usize>) -> Self {
        atelyx_server::set_size_limit_override(file, meta);
        Self
    }
}
impl Drop for SizeLimitOverride {
    fn drop(&mut self) {
        atelyx_server::set_size_limit_override(None, None);
    }
}

// ===== 脚手架 =====

/// 起一个服务器实例（独立数据目录 + 临时端口），返回 base URL。
async fn spawn_server(data_dir: &Path) -> String {
    let state = atelyx_server::ServerState::open(data_dir);
    let app = atelyx_server::build_app(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("绑定临时端口");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        atelyx_server::serve_on(listener, app, None)
            .await
            .expect("服务器错误");
    });
    format!("http://{addr}")
}

struct Ctx {
    http: reqwest::Client,
    base: String,
}

impl Ctx {
    fn new(base: String) -> Self {
        Self { http: reqwest::Client::new(), base }
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
        query: &[(&str, &str)],
    ) -> (u16, Value) {
        let mut req = self.http.request(method, format!("{}{path}", self.base));
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        if !query.is_empty() {
            req = req.query(query);
        }
        let resp = req.send().await.expect("请求失败");
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let json = if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::Null) };
        (status, json)
    }

    async fn get(&self, path: &str, token: Option<&str>, query: &[(&str, &str)]) -> (u16, Value) {
        self.send(reqwest::Method::GET, path, token, None, query).await
    }

    /// GET 原始响应（页面等非 JSON 资源）：状态码 + content-type + 响应体文本。
    async fn get_page(&self, path: &str) -> (u16, String, String) {
        let resp = self.http.get(format!("{}{path}", self.base)).send().await.expect("请求失败");
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let body = resp.text().await.unwrap_or_default();
        (status, content_type, body)
    }
    async fn post(&self, path: &str, token: Option<&str>, body: Value) -> (u16, Value) {
        self.send(reqwest::Method::POST, path, token, Some(body), &[]).await
    }
    async fn put(&self, path: &str, token: Option<&str>, body: Value) -> (u16, Value) {
        self.send(reqwest::Method::PUT, path, token, Some(body), &[]).await
    }
    async fn delete(&self, path: &str, token: Option<&str>) -> (u16, Value) {
        self.send(reqwest::Method::DELETE, path, token, None, &[]).await
    }
}

/// 注册并返回令牌（用户名唯一由调用方保证）。
async fn register(ctx: &Ctx, username: &str) -> String {
    let (status, body) = ctx
        .post(
            "/api/auth/register",
            None,
            json!({ "username": username, "password": "pass-123456" }),
        )
        .await;
    assert_eq!(status, 200, "注册应成功：{body}");
    body["token"].as_str().expect("注册应返回令牌").to_string()
}

/// 注册并返回令牌，显示名可与账号名不同（署名用例据此区分两者）。
async fn register_named(ctx: &Ctx, username: &str, display_name: &str) -> String {
    let (status, body) = ctx
        .post(
            "/api/auth/register",
            None,
            json!({ "username": username, "password": "pass-123456", "displayName": display_name }),
        )
        .await;
    assert_eq!(status, 200, "注册应成功：{body}");
    body["token"].as_str().expect("注册应返回令牌").to_string()
}

/// A 建空间 + 给 B 签发 editor 邀请码，B 接受。返回 spaceId。
async fn setup_two_members(ctx: &Ctx, a: &str, b: &str) -> String {
    let a_token = register_named(ctx, a, "爱丽丝").await;
    let (_, body) = ctx.post("/api/spaces", Some(&a_token), json!({ "name": "项目空间" })).await;
    let space_id = body["spaceId"].as_str().unwrap().to_string();
    let (_, invite) = ctx
        .post(&format!("/api/spaces/{space_id}/invites"), Some(&a_token), json!({ "role": "editor" }))
        .await;
    let code = invite["code"].as_str().unwrap().to_string();
    let b_token = register(ctx, b).await;
    let (status, accepted) = ctx.post("/api/invites/accept", Some(&b_token), json!({ "code": code })).await;
    assert_eq!(status, 200, "接受邀请应成功：{accepted}");
    assert_eq!(accepted["role"], "editor");
    space_id
}

// ===== 账号与会话 =====

#[tokio::test]
async fn register_login_and_session_management() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);

    let (status, body) = ctx
        .post("/api/auth/register", None, json!({ "username": "alice", "password": "pass-123456", "displayName": "爱丽丝" }))
        .await;
    assert_eq!(status, 200);
    let first_token = body["token"].as_str().unwrap().to_string();
    assert_eq!(body["displayName"], "爱丽丝");

    // 用户名重复 → 409；密码错误 → 401；非法用户名 → 400
    let (status, _) = ctx.post("/api/auth/register", None, json!({ "username": "alice", "password": "x-pass-123" })).await;
    assert_eq!(status, 409);
    let (status, _) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "wrong-pass-1" })).await;
    assert_eq!(status, 401);
    let (status, _) = ctx.post("/api/auth/register", None, json!({ "username": "a b", "password": "x-pass-123" })).await;
    assert_eq!(status, 400);

    // 二次登录 = 新设备会话，两枚令牌并存
    let (status, login) = ctx
        .post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456", "deviceName": "台式机" }))
        .await;
    assert_eq!(status, 200);
    let second_token = login["token"].as_str().unwrap().to_string();
    assert_ne!(first_token, second_token);

    // 设备列表：两枚会话，当前会话有标记
    let (status, devices) = ctx.get("/api/auth/devices", Some(&second_token), &[]).await;
    assert_eq!(status, 200);
    let list = devices.as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert!(list.iter().any(|d| d["deviceName"] == "台式机" && d["current"] == true));

    // 吊销另一枚会话后其令牌失效；未认证 / 伪令牌一律 401
    let other_id = list.iter().find(|d| d["current"] == false).unwrap()["id"].as_str().unwrap().to_string();
    let (status, _) = ctx.delete(&format!("/api/auth/devices/{other_id}"), Some(&second_token)).await;
    assert_eq!(status, 200);
    let (status, _) = ctx.get("/api/auth/devices", Some(&first_token), &[]).await;
    assert_eq!(status, 401);
    let (status, _) = ctx.get("/api/auth/devices", None, &[]).await;
    assert_eq!(status, 401);
    let (status, _) = ctx.get("/api/auth/devices", Some("not-a-token"), &[]).await;
    assert_eq!(status, 401);

    // 登出后当前令牌失效
    let (status, _) = ctx.post("/api/auth/logout", Some(&second_token), json!({})).await;
    assert_eq!(status, 200);
    let (status, _) = ctx.get("/api/auth/devices", Some(&second_token), &[]).await;
    assert_eq!(status, 401);
}

// ===== 登录失败退避 =====

/// 退避参数 override 是进程级全局：与限额 override 一样持串行锁，drop 复位防残留。
struct ThrottleOverride;
impl ThrottleOverride {
    fn set(threshold: Option<u32>, base_secs: Option<i64>) -> Self {
        atelyx_server::throttle::set_backoff_override(threshold, base_secs);
        Self
    }
}
impl Drop for ThrottleOverride {
    fn drop(&mut self) {
        atelyx_server::throttle::set_backoff_override(None, None);
    }
}

/// 连续失败达阈值后锁定：锁定期内回 429 + retryAfter；其他用户名 / 不存在账号不受影响。
#[tokio::test]
async fn login_throttle_locks_after_consecutive_failures() {
    let _serial = TEST_SERIAL.lock().unwrap();
    let _guard = ThrottleOverride::set(Some(3), Some(2));
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    register(&ctx, "alice").await;

    for attempt in 1..=3 {
        let (status, body) = ctx
            .post("/api/auth/login", None, json!({ "username": "alice", "password": "wrong-pass" }))
            .await;
        assert_eq!(status, 401, "第 {attempt} 次失败尚未锁定：{body}");
        assert_eq!(body["error"], "用户名或密码错误");
    }
    let (status, body) = ctx
        .post("/api/auth/login", None, json!({ "username": "alice", "password": "wrong-pass" }))
        .await;
    assert_eq!(status, 429, "达阈值后应锁定：{body}");
    let retry_after = body["retryAfter"].as_i64().expect("429 须带 retryAfter");
    assert!(retry_after >= 1 && retry_after <= 2, "测试覆盖下首档锁定 2s：{retry_after}");

    // 其他用户名未被连带锁定
    let (status, body) = ctx
        .post("/api/auth/login", None, json!({ "username": "bob", "password": "wrong-pass" }))
        .await;
    assert_eq!(status, 401, "异名账号不受本键退避影响：{body}");
}

/// 锁定窗口过后自动恢复：再试回到 401 口径，不被永久封禁。
#[tokio::test]
async fn login_throttle_recovers_after_window() {
    let _serial = TEST_SERIAL.lock().unwrap();
    let _guard = ThrottleOverride::set(Some(3), Some(2));
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    register(&ctx, "alice").await;

    for _ in 0..3 {
        ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "wrong-pass" }))
            .await;
    }
    let (status, _) = ctx
        .post("/api/auth/login", None, json!({ "username": "alice", "password": "wrong-pass" }))
        .await;
    assert_eq!(status, 429, "窗口内应锁定");

    tokio::time::sleep(Duration::from_millis(2500)).await;
    let (status, body) = ctx
        .post("/api/auth/login", None, json!({ "username": "alice", "password": "wrong-pass" }))
        .await;
    assert_eq!(status, 401, "窗口过后应恢复到普通失败口径：{body}");
}

/// 成功登录清零失败计数：清零后重新失败不再触发上一轮累积的锁定。
#[tokio::test]
async fn login_success_clears_failure_counter() {
    let _serial = TEST_SERIAL.lock().unwrap();
    let _guard = ThrottleOverride::set(Some(3), Some(2));
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    register(&ctx, "alice").await;

    for _ in 0..2 {
        let (status, _) = ctx
            .post("/api/auth/login", None, json!({ "username": "alice", "password": "wrong-pass" }))
            .await;
        assert_eq!(status, 401);
    }
    let (status, _) = ctx
        .post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" }))
        .await;
    assert_eq!(status, 200, "正确密码应登录成功");

    // 计数已清零：再失败两次仍低于阈值，不进 429
    for _ in 0..2 {
        let (status, body) = ctx
            .post("/api/auth/login", None, json!({ "username": "alice", "password": "wrong-pass" }))
            .await;
        assert_eq!(status, 401, "成功后计数清零，不应被锁定：{body}");
    }
}

/// 「用户名不存在」与「密码错误」两条路径响应形态一致：同状态码、同错误文案、同返回结构。
#[tokio::test]
async fn login_failure_shapes_match_for_missing_user_and_wrong_password() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    register(&ctx, "alice").await;

    let (wrong_status, wrong_body) = ctx
        .post("/api/auth/login", None, json!({ "username": "alice", "password": "wrong-pass" }))
        .await;
    let (missing_status, missing_body) = ctx
        .post("/api/auth/login", None, json!({ "username": "nobody", "password": "wrong-pass" }))
        .await;
    assert_eq!(wrong_status, 401);
    assert_eq!(missing_status, 401);
    assert_eq!(wrong_body, missing_body, "两条路径响应体必须完全一致：{wrong_body} / {missing_body}");
    assert_eq!(wrong_body["error"], "用户名或密码错误");
    // 不夹带账号存在性相关字段
    assert!(wrong_body.get("retryAfter").is_none());
}

// ===== 同设备登录合并会话 =====

#[tokio::test]
async fn login_merges_sessions_by_device_id() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let (status, _) = ctx.post("/api/auth/register", None, json!({ "username": "alice", "password": "pass-123456" })).await;
    assert_eq!(status, 200);

    let (status, first) = ctx
        .post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456", "deviceName": "台式机", "deviceId": "dev-1" }))
        .await;
    assert_eq!(status, 200);
    let token1 = first["token"].as_str().unwrap().to_string();
    let session1 = first["sessionId"].as_str().unwrap().to_string();

    // 同 deviceId 再次登录：会话条目沿用，令牌换发
    let (status, second) = ctx
        .post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456", "deviceName": "台式机", "deviceId": "dev-1" }))
        .await;
    assert_eq!(status, 200);
    let token2 = second["token"].as_str().unwrap().to_string();
    assert_eq!(second["sessionId"].as_str().unwrap(), session1.as_str());
    assert_ne!(token1, token2);
    let (status, devices) = ctx.get("/api/auth/devices", Some(&token2), &[]).await;
    assert_eq!(status, 200);
    assert_eq!(devices.as_array().unwrap().len(), 1);
    // 旧令牌随换发失效
    let (status, _) = ctx.get("/api/auth/devices", Some(&token1), &[]).await;
    assert_eq!(status, 401);

    // 无 deviceId 的登录（旧版客户端）：照常新增会话
    let (status, legacy) = ctx
        .post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" }))
        .await;
    assert_eq!(status, 200);
    let legacy_token = legacy["token"].as_str().unwrap().to_string();
    let legacy_session = legacy["sessionId"].as_str().unwrap().to_string();

    // 带 deviceId 的新客户端登录：同账号无 deviceId 的残留会话被清理
    let (status, _) = ctx
        .post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456", "deviceId": "dev-2" }))
        .await;
    assert_eq!(status, 200);
    let (status, devices) = ctx.get("/api/auth/devices", Some(&token2), &[]).await;
    assert_eq!(status, 200);
    let list = devices.as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert!(list.iter().all(|d| d["id"].as_str().unwrap() != legacy_session.as_str()));
    // 无 deviceId 的旧会话已清理：其令牌立即失效
    let (status, _) = ctx.get("/api/auth/devices", Some(&legacy_token), &[]).await;
    assert_eq!(status, 401);
}

// ===== 两账号共享空间 + 内容 CRUD =====

#[tokio::test]
async fn two_accounts_share_space_with_content_ops() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    let b_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "bob", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };

    // 成员列表：owner + editor
    let (status, members) = ctx.get(&format!("/api/spaces/{space_id}/members"), Some(&a_token), &[]).await;
    assert_eq!(status, 200);
    assert_eq!(members.as_array().unwrap().len(), 2);
    assert!(members.as_array().unwrap().iter().any(|m| m["role"] == "owner"));
    assert!(members.as_array().unwrap().iter().any(|m| m["role"] == "editor"));

    // B 写、A 读；A 写、B 读（同一份内容，真源在服务端）
    let (status, w) = ctx
        .put(&format!("/api/spaces/{space_id}/file"), Some(&b_token), json!({ "path": "笔记/方案.md", "content": "# 方案\n正文" }))
        .await;
    assert_eq!(status, 200, "editor 写入应成功：{w}");
    assert!(w["updatedAt"].is_number());
    let (status, r) = ctx.get(&format!("/api/spaces/{space_id}/file"), Some(&a_token), &[("path", "笔记/方案.md")]).await;
    assert_eq!(status, 200);
    assert_eq!(r["content"], "# 方案\n正文");

    let (status, _) = ctx
        .put(&format!("/api/spaces/{space_id}/file"), Some(&a_token), json!({ "path": "笔记/方案.md", "content": "# 方案\n改过了" }))
        .await;
    assert_eq!(status, 200);
    let (_, r) = ctx.get(&format!("/api/spaces/{space_id}/file"), Some(&b_token), &[("path", "笔记/方案.md")]).await;
    assert_eq!(r["content"], "# 方案\n改过了");

    // 树：嵌套结构 + isDir + updatedAt
    let (status, tree) = ctx.get(&format!("/api/spaces/{space_id}/tree"), Some(&b_token), &[]).await;
    assert_eq!(status, 200);
    let nodes = tree.as_array().unwrap();
    let dir_node = nodes.iter().find(|n| n["name"] == "笔记").expect("树应含 笔记 目录");
    assert_eq!(dir_node["isDir"], true);
    assert_eq!(dir_node["children"].as_array().unwrap().len(), 1);

    // 建文件夹 / 复制 / 重命名（跨目录移动）/ 删除
    let (status, _) = ctx.post(&format!("/api/spaces/{space_id}/folder"), Some(&b_token), json!({ "path": "归档" })).await;
    assert_eq!(status, 200);
    let (status, _) = ctx.post(&format!("/api/spaces/{space_id}/copy"), Some(&b_token), json!({ "fromPath": "笔记/方案.md", "toPath": "归档/方案副本.md" })).await;
    assert_eq!(status, 200);
    let (status, _) = ctx.post(&format!("/api/spaces/{space_id}/rename"), Some(&a_token), json!({ "oldPath": "归档/方案副本.md", "newPath": "归档/旧方案.md" })).await;
    assert_eq!(status, 200);
    let (status, _) = ctx.get(&format!("/api/spaces/{space_id}/file"), Some(&a_token), &[("path", "归档/旧方案.md")]).await;
    assert_eq!(status, 200);

    // 删除非空文件夹：先回 needsConfirm，force 后删除
    let (status, del) = ctx
        .send(reqwest::Method::DELETE, &format!("/api/spaces/{space_id}/folder"), Some(&a_token), Some(json!({ "path": "归档" })), &[])
        .await;
    assert_eq!(status, 200);
    assert_eq!(del["needsConfirm"], true);
    assert_eq!(del["itemCount"], 1, "非空目录应回报递归条目数：{del}");
    let (status, del) = ctx
        .send(reqwest::Method::DELETE, &format!("/api/spaces/{space_id}/folder"), Some(&a_token), Some(json!({ "path": "归档", "force": true })), &[])
        .await;
    assert_eq!(status, 200);
    assert_eq!(del["deleted"], true);
    assert_eq!(del["itemCount"], 1);
    let (status, _) = ctx.get(&format!("/api/spaces/{space_id}/file"), Some(&a_token), &[("path", "归档/旧方案.md")]).await;
    assert_eq!(status, 404);

    // 删除文件
    let (status, _) = ctx
        .send(reqwest::Method::DELETE, &format!("/api/spaces/{space_id}/file"), Some(&b_token), Some(json!({})), &[("path", "笔记/方案.md")])
        .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn path_traversal_and_invalid_paths_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let a_token = register(&ctx, "alice").await;
    let (_, body) = ctx.post("/api/spaces", Some(&a_token), json!({ "name": "s" })).await;
    let space_id = body["spaceId"].as_str().unwrap().to_string();

    for bad in [
        "../escape.md", "a/../../escape.md", "/abs.md", "C:\\x.md", "",
        "..\\escape.md", "C:x.md",
    ] {
        let (status, _) = ctx
            .put(&format!("/api/spaces/{space_id}/file"), Some(&a_token), json!({ "path": bad, "content": "x" }))
            .await;
        assert_eq!(status, 400, "穿越路径应被拒：{bad}");
        let (status, _) = ctx.get(&format!("/api/spaces/{space_id}/file"), Some(&a_token), &[("path", bad)]).await;
        assert_eq!(status, 400, "穿越路径读应被拒：{bad}");
    }
    // 写入成功后服务器数据目录外不应出现逃逸文件
    assert!(!dir.path().join("escape.md").exists());
    assert!(!dir.path().parent().unwrap().join("escape.md").exists());
}

// ===== 权限边界 =====

#[tokio::test]
async fn non_member_and_insufficient_role_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = register(&ctx, "carol").await; // carol 未加入
    let b_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "bob", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };

    // 非成员摸内容全被拒（403）；未知空间 404
    let (status, _) = ctx.get(&format!("/api/spaces/{space_id}/tree"), Some(&a_token), &[]).await;
    assert_eq!(status, 403);
    let (status, _) = ctx.get("/api/spaces/unknown-id/tree", Some(&a_token), &[]).await;
    assert_eq!(status, 404);
    let (status, _) = ctx
        .put(&format!("/api/spaces/{space_id}/file"), Some(&a_token), json!({ "path": "x.md", "content": "x" }))
        .await;
    assert_eq!(status, 403);
    let (status, _) = ctx.get(&format!("/api/spaces/{space_id}/members"), Some(&a_token), &[]).await;
    assert_eq!(status, 403);

    // 可见性隔离：carol 的空间列表不含别人的空间
    let (status, spaces) = ctx.get("/api/spaces", Some(&a_token), &[]).await;
    assert_eq!(status, 200);
    assert!(spaces.as_array().unwrap().is_empty());

    // editor 的 owner-only 端点全被拒
    let (status, _) = ctx.send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}"), Some(&b_token), Some(json!({ "name": "改名" })), &[]).await;
    assert_eq!(status, 403, "editor 不可改名");
    let (status, _) = ctx.post(&format!("/api/spaces/{space_id}/invites"), Some(&b_token), json!({ "role": "editor" })).await;
    assert_eq!(status, 403, "editor 不可签发邀请");
    let (status, _) = ctx.post(&format!("/api/spaces/{space_id}/transfer"), Some(&b_token), json!({ "toUserId": "x" })).await;
    assert_eq!(status, 403, "editor 不可转让");
    let (status, _) = ctx
        .send(reqwest::Method::DELETE, &format!("/api/spaces/{space_id}/members/whoever"), Some(&b_token), None, &[])
        .await;
    assert_eq!(status, 403, "editor 不可移除成员");
    // editor 可以看成员列表
    let (status, _) = ctx.get(&format!("/api/spaces/{space_id}/members"), Some(&b_token), &[]).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn invite_expiry_max_uses_and_revocation() {
    let dir = tempfile::tempdir().unwrap();
    // 已过期邀请只能由时间流逝产生（签发校验挡住 0/负时长）：启动前预置一条过期记录。
    // 过期判定在空间查找之前，无需预置对应空间与账号。
    std::fs::write(
        dir.path().join("invites.json"),
        serde_json::to_string(&json!([{
            "code": "expired-code",
            "space_id": "space-seed",
            "role": "editor",
            "created_by": "seed",
            "created_at": 0,
            "expires_at": 1,
            "max_uses": null,
            "used_count": 0,
        }]))
        .unwrap(),
    )
    .unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let a_token = register(&ctx, "alice").await;
    let (_, body) = ctx.post("/api/spaces", Some(&a_token), json!({ "name": "s" })).await;
    let space_id = body["spaceId"].as_str().unwrap().to_string();

    // 过期邀请 → 410
    let c_token = register(&ctx, "carol").await;
    let (status, body) = ctx
        .post("/api/invites/accept", Some(&c_token), json!({ "code": "expired-code" }))
        .await;
    assert_eq!(status, 410, "{body}");

    // 次数用尽 → 409
    let (_, invite) = ctx
        .post(&format!("/api/spaces/{space_id}/invites"), Some(&a_token), json!({ "role": "editor", "maxUses": 1 }))
        .await;
    let once = invite["code"].as_str().unwrap().to_string();
    let (status, _) = ctx.post("/api/invites/accept", Some(&c_token), json!({ "code": once })).await;
    assert_eq!(status, 200);
    let d_token = register(&ctx, "dave").await;
    let (status, _) = ctx.post("/api/invites/accept", Some(&d_token), json!({ "code": once })).await;
    assert_eq!(status, 409);

    // 吊销后 → 404；未知码 → 404；非法角色 → 400
    let (_, invite) = ctx.post(&format!("/api/spaces/{space_id}/invites"), Some(&a_token), json!({ "role": "editor" })).await;
    let code = invite["code"].as_str().unwrap().to_string();
    let (status, _) = ctx.delete(&format!("/api/spaces/{space_id}/invites/{code}"), Some(&a_token)).await;
    assert_eq!(status, 200);
    let (status, _) = ctx.post("/api/invites/accept", Some(&d_token), json!({ "code": code })).await;
    assert_eq!(status, 404);
    let (status, _) = ctx.post("/api/invites/accept", Some(&d_token), json!({ "code": "no-such-code" })).await;
    assert_eq!(status, 404);
    let (status, invite) = ctx.post(&format!("/api/spaces/{space_id}/invites"), Some(&a_token), json!({ "role": "viewer" })).await;
    assert_eq!(status, 200, "viewer 角色可签发邀请");
    assert_eq!(invite["role"], "viewer");
}

#[tokio::test]
async fn transfer_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    let (status, members) = ctx.get(&format!("/api/spaces/{space_id}/members"), Some(&a_token), &[]).await;
    assert_eq!(status, 200);
    let bob_id = members.as_array().unwrap().iter().find(|m| m["username"] == "bob").unwrap()["userId"]
        .as_str()
        .unwrap()
        .to_string();
    let b_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "bob", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };

    // 转让给非成员 → 400
    let (status, _) = ctx.post(&format!("/api/spaces/{space_id}/transfer"), Some(&a_token), json!({ "toUserId": "nobody" })).await;
    assert_eq!(status, 400);

    // 转让后：B 是 owner（可改名/邀请），A 降为 editor（不可再邀请，但可读写内容）
    let (status, _) = ctx.post(&format!("/api/spaces/{space_id}/transfer"), Some(&a_token), json!({ "toUserId": bob_id })).await;
    assert_eq!(status, 200);
    let (status, _) = ctx.send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}"), Some(&b_token), Some(json!({ "name": "新名字" })), &[]).await;
    assert_eq!(status, 200, "新 owner 可改名");
    let (status, _) = ctx.post(&format!("/api/spaces/{space_id}/invites"), Some(&b_token), json!({ "role": "editor" })).await;
    assert_eq!(status, 200, "新 owner 可签发邀请");
    let (status, _) = ctx.post(&format!("/api/spaces/{space_id}/invites"), Some(&a_token), json!({ "role": "editor" })).await;
    assert_eq!(status, 403, "原 owner 降为 editor 后不可签发邀请");
    let (status, _) = ctx
        .put(&format!("/api/spaces/{space_id}/file"), Some(&a_token), json!({ "path": "x.md", "content": "x" }))
        .await;
    assert_eq!(status, 200, "降级后仍可读写内容");
}

// ===== 派生索引与扫描 =====

#[tokio::test]
async fn derived_indexes_on_space_content() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };

    let put = |path: String, content: String| {
        let ctx = &ctx;
        let token = a_token.clone();
        let space = space_id.clone();
        async move { ctx.put(&format!("/api/spaces/{space}/file"), Some(&token), json!({ "path": path, "content": content })).await }
    };
    let (status, _) = put("笔记/会议.md".into(), "---\ntags: [工作, 休息]\n---\n# 会议纪要\n见 [[记录]] 与 [文本](笔记/备忘.md)\n#生活\n".into()).await;
    assert_eq!(status, 200);
    let (status, _) = put("笔记/记录.md".into(), "# 记录\n#工作 进行中\n```\n#代码块内不算\n```\n行内代码 `#内联不算` 不算\n#2024 不算\n".into()).await;
    assert_eq!(status, 200);
    let (status, _) = put("笔记/备忘.md".into(), "# 备忘\n#工作 收尾\n".into()).await;
    assert_eq!(status, 200);
    let (status, _) = put(".隐藏/secret.md".into(), "#秘密 不进索引\n".into()).await;
    assert_eq!(status, 200);
    let (status, _) = put("画布.atlx".into(), "{}".into()).await;
    assert_eq!(status, 200);

    // 反链：`[[记录]]` 与 `[文本](笔记/备忘.md)` 两种写法都命中 会议.md
    let (status, rows) = ctx
        .get(&format!("/api/spaces/{space_id}/backlinks"), Some(&a_token), &[("noteName", "记录"), ("noteFile", "笔记/记录.md")])
        .await;
    assert_eq!(status, 200);
    assert!(rows.as_array().unwrap().iter().any(|r| r["file"] == "笔记/会议.md"), "反链应含 会议.md：{rows}");
    let (status, rows) = ctx
        .get(&format!("/api/spaces/{space_id}/backlinks"), Some(&a_token), &[("noteName", "备忘"), ("noteFile", "笔记/备忘.md")])
        .await;
    assert_eq!(status, 200);
    assert!(rows.as_array().unwrap().iter().any(|r| r["file"] == "笔记/会议.md"), "路径式链接应命中反链：{rows}");

    // 标签：frontmatter + 内联合并计数；代码块/行内代码/纯数字不算；隐藏目录不算
    let (status, tags) = ctx.get(&format!("/api/spaces/{space_id}/tags"), Some(&a_token), &[]).await;
    assert_eq!(status, 200);
    let find = |name: &str| tags.as_array().unwrap().iter().find(|t| t["tag"] == name).map(|t| t["count"].as_u64().unwrap());
    assert_eq!(find("工作"), Some(3), "工作 = 会议(frontmatter) + 记录 + 备忘：{tags}");
    assert_eq!(find("休息"), Some(1));
    assert_eq!(find("生活"), Some(1));
    assert_eq!(find("秘密"), None, "隐藏目录不进索引");
    assert!(find("2024").is_none(), "纯数字不算标签");

    // glob：任意深度命中 .md；.atlx 不算（glob 只认模式）；隐藏目录排除
    let (status, g) = ctx.post(&format!("/api/spaces/{space_id}/glob"), Some(&a_token), json!({ "pattern": "*.md" })).await;
    assert_eq!(status, 200);
    assert_eq!(g["total"], 3, "*.md 应命中三篇笔记：{g}");
    assert!(!g["paths"].as_array().unwrap().iter().any(|p| p.as_str().unwrap().contains("secret")));

    // grep：正则 + 行号；include 过滤
    let (status, grep) = ctx
        .post(&format!("/api/spaces/{space_id}/grep"), Some(&a_token), json!({ "pattern": "工作", "include": "*.md" }))
        .await;
    assert_eq!(status, 200);
    let matches = grep["matches"].as_array().unwrap();
    assert!(matches.iter().any(|m| m["path"] == "笔记/记录.md" && m["lineNumber"] == 2), "{grep}");
    assert!(matches.iter().any(|m| m["path"] == "笔记/备忘.md"), "{grep}");
}

// ===== 团队排除文件夹（任意层级同名目录不进树/索引/检索） =====

#[tokio::test]
async fn team_exclusions_hide_folders_across_tree_and_search() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };

    // 可见文件 + 两个同名「草稿」目录（根级与嵌套），各含一篇带标签的笔记
    // + 一个与排除名同名的无扩展名文件（段名匹配与本地个人仓库同口径：同名文件也隐藏）
    //   —— 放在另一父目录，避免与同名目录同父冲突
    for (path, content) in [
        ("笔记/正式.md", "#正式 正文"),
        ("草稿/秘密.md", "#草稿标签 不应出现"),
        ("笔记/草稿/深.md", "#草稿标签 不应出现"),
        ("素材/草稿", "#草稿标签 不应出现"),
    ] {
        let (status, _) = ctx
            .put(&format!("/api/spaces/{space_id}/file"), Some(&a_token), json!({ "path": path, "content": content }))
            .await;
        assert_eq!(status, 200);
    }

    // 未设排除：目录与标签都在
    let (_, tree) = ctx.get(&format!("/api/spaces/{space_id}/tree"), Some(&a_token), &[]).await;
    assert!(tree.as_array().unwrap().iter().any(|n| n["name"] == "草稿"));
    let (_, tags) = ctx.get(&format!("/api/spaces/{space_id}/tags"), Some(&a_token), &[]).await;
    assert!(tags.as_array().unwrap().iter().any(|t| t["tag"] == "草稿标签"));

    // 写入团队层排除名单
    let (status, _) = ctx
        .send(
            reqwest::Method::PATCH,
            &format!("/api/spaces/{space_id}/meta"),
            Some(&a_token),
            Some(json!({ "values": { "exclusions": "[\"草稿\"]" } })),
            &[],
        )
        .await;
    assert_eq!(status, 200, "设置排除名单应成功");

    // 树：任意层级的「草稿」目录都不出现；同名文件（不同父目录）同样不出现
    fn tree_has(nodes: &Value, pred: &dyn Fn(&Value) -> bool) -> bool {
        let mut stack: Vec<&Value> = nodes.as_array().map(|a| a.iter().collect()).unwrap_or_default();
        while let Some(n) = stack.pop() {
            if pred(n) {
                return true;
            }
            if let Some(children) = n["children"].as_array() {
                stack.extend(children.iter());
            }
        }
        false
    }
    let (_, tree) = ctx.get(&format!("/api/spaces/{space_id}/tree"), Some(&a_token), &[]).await;
    assert!(!tree_has(&tree, &|n| n["name"] == "草稿"), "排除目录不应出现在树中：{tree}");
    assert!(
        !tree_has(&tree, &|n| n["path"] == "素材/草稿"),
        "与排除名相同的文件也应被排除：{tree}"
    );

    // 索引：被排除目录里的标签不计入
    let (_, tags) = ctx.get(&format!("/api/spaces/{space_id}/tags"), Some(&a_token), &[]).await;
    assert!(
        !tags.as_array().unwrap().iter().any(|t| t["tag"] == "草稿标签"),
        "排除目录标签不应计入：{tags}"
    );
    assert!(tags.as_array().unwrap().iter().any(|t| t["tag"] == "正式"), "可见文件标签仍在：{tags}");

    // glob：排除目录内文件不命中
    let (_, g) = ctx.post(&format!("/api/spaces/{space_id}/glob"), Some(&a_token), json!({ "pattern": "*.md" })).await;
    assert!(
        !g["paths"].as_array().unwrap().iter().any(|p| p.as_str().unwrap().contains("草稿")),
        "排除目录不应进 glob：{g}"
    );

    // grep：排除目录内内容不命中
    let (_, grep) = ctx
        .post(&format!("/api/spaces/{space_id}/grep"), Some(&a_token), json!({ "pattern": "不应出现", "include": "*.md" }))
        .await;
    assert_eq!(grep["total"], 0, "排除目录内容不应进 grep：{grep}");

    // 清除排名单 → 目录与标签重新出现
    let (status, _) = ctx
        .send(reqwest::Method::DELETE, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), None, &[("key", "exclusions")])
        .await;
    assert_eq!(status, 200);
    let (_, tree) = ctx.get(&format!("/api/spaces/{space_id}/tree"), Some(&a_token), &[]).await;
    assert!(tree_has(&tree, &|n| n["name"] == "草稿"), "清除排除后目录应回来：{tree}");
    let (_, tags) = ctx.get(&format!("/api/spaces/{space_id}/tags"), Some(&a_token), &[]).await;
    assert!(tags.as_array().unwrap().iter().any(|t| t["tag"] == "草稿标签"), "清除排除后标签应回来：{tags}");
}

// ===== 文件历史（追加 / 聚合 / 重命名迁移） =====

#[tokio::test]
async fn history_record_aggregate_and_rename_migration() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    let author = json!({ "id": "dev-1", "name": "甲", "device": "dev-1" });
    let record = |file: &str, content: &str, action: &str, coalesce: i64| {
        let ctx = &ctx;
        let token = a_token.clone();
        let space = space_id.clone();
        let author = author.clone();
        let file = file.to_string();
        let content = content.to_string();
        let action = action.to_string();
        async move {
            ctx.post(
                &format!("/api/spaces/{space}/history/record"),
                Some(&token),
                json!({
                    "kind": "note",
                    "file": file,
                    "content": content,
                    "action": action,
                    "author": author,
                    "summary": "摘要",
                    "coalesceEditMs": coalesce,
                }),
            )
            .await
        }
    };

    // 首版 + 第二版（作者相同、coalesce=0 不合并）
    let (status, _) = record("笔记/a.md", "v1", "edit", 0).await;
    assert_eq!(status, 200, "首次记录应成功");
    let (status, _) = record("笔记/a.md", "v2", "edit", 0).await;
    assert_eq!(status, 200);

    // 内容 no-op：不新增版本
    let (status, body) = record("笔记/a.md", "v2", "edit", 0).await;
    assert_eq!(status, 200);
    assert_eq!(body["skipped"], true, "同内容应跳过：{body}");

    // coalesce 窗口内同作者连续编辑：就地滑动更新（seq 不变、版本数不增）
    let (status, _) = record("笔记/a.md", "v3", "edit", 60_000).await;
    assert_eq!(status, 200);

    // 署名只认令牌身份：客户端自报的 id / name 不落盘（id 由服务端生成，名字取账号显示名）
    let (_, agg) = ctx
        .get(&format!("/api/spaces/{space_id}/history/aggregate"), Some(&a_token), &[])
        .await;
    let first = &agg["entries"].as_array().unwrap()[0];
    assert_eq!(first["authorId"], "space:alice", "署名 id 应由服务端按账号生成：{agg}");
    assert_eq!(first["authorName"], "爱丽丝", "署名应取账号显示名而非账号名：{agg}");

    // 聚合：版本流 + 时间戳（v1 与滑动更新后的 v3 = 两版）
    let (status, agg) = ctx
        .get(&format!("/api/spaces/{space_id}/history/aggregate"), Some(&a_token), &[])
        .await;
    assert_eq!(status, 200);
    let entries = agg["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "v1 + coalesce 后的 v3 = 两版：{agg}");
    assert_eq!(entries[0]["file"], "笔记/a.md");
    assert!(entries[0]["ts"].as_i64().unwrap() >= entries[1]["ts"].as_i64().unwrap(), "ts 倒序");
    assert_eq!(agg["timestamps"].as_array().unwrap().len(), 2);

    // 重命名：侧文件随迁（改名后聚合仍能找到该文件的新路径）
    let (status, _) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a_token),
            json!({ "path": "笔记/a.md", "content": "v3" }),
        )
        .await;
    assert_eq!(status, 200, "先落内容文件，重命名需源存在");
    let (status, _) = ctx
        .post(
            &format!("/api/spaces/{space_id}/rename"),
            Some(&a_token),
            json!({ "oldPath": "笔记/a.md", "newPath": "笔记/b.md" }),
        )
        .await;
    assert_eq!(status, 200);
    let (_, agg) = ctx
        .get(&format!("/api/spaces/{space_id}/history/aggregate"), Some(&a_token), &[])
        .await;
    assert_eq!(agg["entries"].as_array().unwrap().len(), 2, "改名后历史应随迁：{agg}");
    assert!(
        agg["entries"].as_array().unwrap().iter().all(|e| e["file"] == "笔记/b.md"),
        "历史文件路径应指向新名：{agg}"
    );

    // 文件夹改名：其下文件的侧文件按目录前缀迁移（聚合里的路径同步改写）
    let (status, _) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a_token),
            json!({ "path": "笔记/子/c.md", "content": "c1" }),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = ctx
        .post(
            &format!("/api/spaces/{space_id}/history/record"),
            Some(&a_token),
            json!({
                "kind": "note", "file": "笔记/子/c.md", "content": "c1", "action": "edit", "author": author
            }),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = ctx
        .post(
            &format!("/api/spaces/{space_id}/rename"),
            Some(&a_token),
            json!({ "oldPath": "笔记/子", "newPath": "笔记/孙" }),
        )
        .await;
    assert_eq!(status, 200, "目录改名应成功");
    let (_, agg) = ctx
        .get(&format!("/api/spaces/{space_id}/history/aggregate"), Some(&a_token), &[])
        .await;
    assert!(
        agg["entries"].as_array().unwrap().iter().any(|e| e["file"] == "笔记/孙/c.md"),
        "目录改名后子文件历史应随迁：{agg}"
    );
    assert!(
        !agg["entries"].as_array().unwrap().iter().any(|e| e["file"] == "笔记/子/c.md"),
        "不应残留旧目录路径的历史：{agg}"
    );
}


/// 文本读严格 UTF-8：非 UTF-8 字节 400 并提示改用 base64，base64 读仍拿得到原始字节；
/// base64 写回后字节不变（不得被有损解码改掉）。
#[tokio::test]
async fn text_read_rejects_non_utf8_and_base64_keeps_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = login_as(&ctx, "alice").await;
    let raw: &[u8] = &[0x66, 0x6f, 0x80, 0xfe, 0x6f];
    let (status, _) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a_token),
            json!({ "path": "坏字节.bin", "content": B64.encode(raw), "encoding": "base64" }),
        )
        .await;
    assert_eq!(status, 200, "二进制写应成功");

    let (status, body) = ctx
        .get(&format!("/api/spaces/{space_id}/file"), Some(&a_token), &[("path", "坏字节.bin")])
        .await;
    assert_eq!(status, 400, "非 UTF-8 文本读应 400：{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("base64"),
        "错误须提示改用 base64 读：{body}"
    );

    let (status, body) = ctx
        .get(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a_token),
            &[("path", "坏字节.bin"), ("encoding", "base64")],
        )
        .await;
    assert_eq!(status, 200, "base64 读应成功：{body}");
    assert_eq!(B64.decode(body["content"].as_str().unwrap()).unwrap(), raw, "原始字节必须原样返回");
    // 合法 UTF-8 文本读不受影响
    let (status, _) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a_token),
            json!({ "path": "正常.md", "content": "正文" }),
        )
        .await;
    assert_eq!(status, 200);
    let (status, body) = ctx
        .get(&format!("/api/spaces/{space_id}/file"), Some(&a_token), &[("path", "正常.md")])
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["content"], "正文");
}

/// 递归深度超限：复制与树列举都返回明确错误，且失败的复制不留半份副本。
#[tokio::test]
async fn deep_tree_rejected_and_copy_failure_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = login_as(&ctx, "alice").await;
    let space_root = dir.path().join("spaces").join(&space_id);
    // 80 层嵌套（超过统一上限 64），底层放一个文件
    let mut deep = space_root.join("深");
    std::fs::create_dir_all(&deep).unwrap();
    for _ in 0..80 {
        deep = deep.join("d");
        std::fs::create_dir_all(&deep).unwrap();
    }
    std::fs::write(deep.join("底.md"), b"x").unwrap();

    let (status, body) = ctx
        .get(&format!("/api/spaces/{space_id}/tree"), Some(&a_token), &[])
        .await;
    assert_eq!(status, 500, "超深目录不得整树返回：{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("目录层级超过上限"),
        "错误须点明层级超限：{body}"
    );

    let (status, body) = ctx
        .post(
            &format!("/api/spaces/{space_id}/copy"),
            Some(&a_token),
            json!({ "fromPath": "深", "toPath": "深副本" }),
        )
        .await;
    assert_eq!(status, 500, "超深复制应失败：{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("目录层级超过上限"),
        "错误须点明层级超限：{body}"
    );
    assert!(!space_root.join("深副本").exists(), "失败的复制必须清掉已复制部分");
}

/// 侧文件在磁盘上的路径（默认布局：数据目录下 spaces/<id>/ + 编码后的侧文件名）。
fn history_side_path(data_dir: &Path, space_id: &str, file: &str) -> std::path::PathBuf {
    let encoded: String = file
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '%' => format!("%{:02X}", c as u32),
            c => c.to_string(),
        })
        .collect();
    data_dir.join("spaces").join(space_id).join(".atelyx/history").join(format!("{encoded}.json"))
}

/// 侧文件读不出来（这里用同名目录制造非 NotFound 的读失败）时，追加必须整笔拒绝，
/// 不得把空列表当基线覆盖掉该文件的全部历史。
#[tokio::test]
async fn history_record_refuses_to_clear_history_when_side_file_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = login_as(&ctx, "alice").await;
    let record = |content: &str| {
        let ctx = &ctx;
        let token = a_token.clone();
        let space = space_id.clone();
        let content = content.to_string();
        async move {
            ctx.post(
                &format!("/api/spaces/{space}/history/record"),
                Some(&token),
                json!({
                    "kind": "note", "file": "笔记/a.md", "content": content, "action": "edit",
                    "author": { "device": "dev" },
                }),
            )
            .await
        }
    };
    let (status, _) = record("v1").await;
    assert_eq!(status, 200, "首次记录应成功");

    // 把侧文件换成同名目录：读侧文件得到非 NotFound 的 IO 错误
    let side = history_side_path(dir.path(), &space_id, "笔记/a.md");
    std::fs::remove_file(&side).unwrap();
    std::fs::create_dir(&side).unwrap();
    let marker = side.join("marker.txt");
    std::fs::write(&marker, b"keep").unwrap();

    let (status, body) = record("v2").await;
    assert_eq!(status, 500, "读不出历史必须拒绝写入，而不是当空历史重建：{body}");
    assert!(
        body["error"].as_str().unwrap_or_default().contains("历史读取失败"),
        "错误信息须点明读失败：{body}"
    );
    assert!(marker.is_file(), "被占位的历史侧文件不得被覆盖/删除");
    assert_eq!(std::fs::read(&marker).unwrap(), b"keep");
}

/// 侧文件解析失败要能自愈：原文改名留档，本次照常记录，下一笔从空列表重建。
#[tokio::test]
async fn history_record_backs_up_corrupt_side_file_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = login_as(&ctx, "alice").await;
    let side = history_side_path(dir.path(), &space_id, "笔记/a.md");
    std::fs::create_dir_all(side.parent().unwrap()).unwrap();
    let corrupt = b"{\"versions\": [{\"seq\": 1";
    std::fs::write(&side, corrupt).unwrap();

    let record = |content: &str| {
        let ctx = &ctx;
        let token = a_token.clone();
        let space = space_id.clone();
        let content = content.to_string();
        async move {
            ctx.post(
                &format!("/api/spaces/{space}/history/record"),
                Some(&token),
                json!({
                    "kind": "note", "file": "笔记/a.md", "content": content, "action": "edit",
                    "author": { "device": "dev" },
                }),
            )
            .await
        }
    };

    let (status, body) = record("新内容").await;
    assert_eq!(status, 200, "解析失败应留档后照常记录：{body}");
    assert!(!body["skipped"].as_bool().unwrap_or(false), "不应被当作重复版本跳过：{body}");

    // 原文必须完整留在备份文件里（名字带 .corrupt- 后缀），主文件已按空列表重建
    let dir_entries = std::fs::read_dir(side.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    let backup_name = dir_entries
        .iter()
        .find(|n| n.contains(".corrupt-"))
        .unwrap_or_else(|| panic!("损坏原文应被改名留档：{dir_entries:?}"));
    let backup = side.parent().unwrap().join(backup_name);
    assert_eq!(std::fs::read(&backup).unwrap(), corrupt, "备份须逐字节保留损坏原文");

    // 自愈后侧文件只有本次一版；下一笔继续正常追加
    let record_side: Value = serde_json::from_slice(&std::fs::read(&side).unwrap()).unwrap();
    assert_eq!(record_side["versions"].as_array().unwrap().len(), 1, "从空列表重建：{record_side}");
    let (status, _) = record("再一笔").await;
    assert_eq!(status, 200, "自愈后应能持续记录");
    let record_side: Value = serde_json::from_slice(&std::fs::read(&side).unwrap()).unwrap();
    assert_eq!(record_side["versions"].as_array().unwrap().len(), 2, "{record_side}");
}

/// 历史记录入参（editor 传 null = 人类编辑）；固定同作者 + 60s 合并窗口。
async fn record_note_with_editor(
    ctx: &Ctx,
    token: &str,
    space: &str,
    content: &str,
    editor: Value,
) -> (u16, Value) {
    ctx.post(
        &format!("/api/spaces/{space}/history/record"),
        Some(token),
        json!({
            "kind": "note",
            "file": "a.md",
            "content": content,
            "action": "edit",
            "author": { "id": "dev-1", "name": "甲", "device": "dev-1" },
            "editor": editor,
            "coalesceEditMs": 60_000,
        }),
    )
    .await
}

#[tokio::test]
async fn history_editor_is_stored_and_never_coalesced() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let token = login_as(&ctx, "alice").await;

    // 人工版 → AI 版（窗口内同作者也不并入）→ 人工版（也不并入 AI 版）
    let (status, _) = record_note_with_editor(&ctx, &token, &space_id, "v1", Value::Null).await;
    assert_eq!(status, 200);
    let ai = json!({ "agentId": "builtin-agent", "agentName": "Agent" });
    let (status, _) = record_note_with_editor(&ctx, &token, &space_id, "v2", ai).await;
    assert_eq!(status, 200);
    let (status, _) = record_note_with_editor(&ctx, &token, &space_id, "v3", Value::Null).await;
    assert_eq!(status, 200);

    let (status, agg) = ctx
        .get(&format!("/api/spaces/{space_id}/history/aggregate"), Some(&token), &[])
        .await;
    assert_eq!(status, 200);
    let entries = agg["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3, "AI 版本不参与连续编辑合并：{agg}");
    let ai_entries: Vec<&Value> = entries
        .iter()
        .filter(|e| e.get("editor").is_some_and(|x| !x.is_null()))
        .collect();
    assert_eq!(ai_entries.len(), 1, "只有 AI 版带 editor：{agg}");
    assert_eq!(ai_entries[0]["editor"]["agentName"], "Agent");
    assert_eq!(ai_entries[0]["editor"]["agentId"], "builtin-agent");

    // 形状非法（非对象）的 editor 被拒：聚合侧客户端按严格类型解码，脏形状不得落盘
    let (status, _) = ctx
        .post(
            &format!("/api/spaces/{space_id}/history/record"),
            Some(&token),
            json!({
                "kind": "note", "file": "a.md", "content": "v4", "action": "edit",
                "author": { "id": "dev-1", "name": "甲", "device": "dev-1" },
                "editor": "not-an-object",
            }),
        )
        .await;
    // 反序列化拒绝（axum Json 提取失败 400/422 均属拒绝），关键是不得落盘
    assert!(
        status == 400 || status == 422,
        "editor 形状非法应拒绝，实际 {status}"
    );
}

#[tokio::test]
async fn history_record_rejected_for_viewer() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let (_owner_token, _b_token, viewer_token) = add_viewer(&ctx, &space_id).await;
    let (status, _) = ctx
        .post(
            &format!("/api/spaces/{space_id}/history/record"),
            Some(&viewer_token),
            json!({
                "kind": "note", "file": "a.md", "content": "x", "action": "edit",
                "author": { "id": "v", "name": "查看者", "device": "d" }
            }),
        )
        .await;
    assert_eq!(status, 403, "查看者不得写历史");
}

// ===== 带日期笔记 =====

#[tokio::test]
async fn dated_notes_scans_frontmatter() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    for (path, content) in [
        ("会议.md", "---\ndate: 2024-05-01\ndue: \"2024-05-03\"\n---\n正文"),
        ("无日期.md", "---\ntitle: x\n---\n正文"),
        ("草稿/隐藏.md", "---\ndate: 2024-06-01\n---\n正文"),
    ] {
        let (status, _) = ctx
            .put(&format!("/api/spaces/{space_id}/file"), Some(&a_token), json!({ "path": path, "content": content }))
            .await;
        assert_eq!(status, 200);
    }
    let (status, notes) = ctx
        .get(&format!("/api/spaces/{space_id}/dated-notes"), Some(&a_token), &[])
        .await;
    assert_eq!(status, 200);
    let arr = notes.as_array().unwrap();
    // 未设排除：两篇带日期笔记都入选（无日期那篇不入选）
    assert_eq!(arr.len(), 2, "带日期的笔记入选、无日期的不入选：{notes}");
    let meeting = arr.iter().find(|n| n["file"] == "会议.md").expect("会议.md 应入选");
    assert_eq!(meeting["date"], "2024-05-01");
    assert_eq!(meeting["due"], "2024-05-03");
    assert!(arr.iter().any(|n| n["file"] == "草稿/隐藏.md"), "未设排除时草稿也入选：{notes}");

    // 设置排除后：排除目录内的带日期笔记不入选
    let (status, _) = ctx
        .send(
            reqwest::Method::PATCH,
            &format!("/api/spaces/{space_id}/meta"),
            Some(&a_token),
            Some(json!({ "values": { "exclusions": "[\"草稿\"]" } })),
            &[],
        )
        .await;
    assert_eq!(status, 200);
    let (_, notes) = ctx
        .get(&format!("/api/spaces/{space_id}/dated-notes"), Some(&a_token), &[])
        .await;
    let arr = notes.as_array().unwrap();
    assert_eq!(arr.len(), 1, "排除后仅剩会议.md：{notes}");
    assert!(arr.iter().all(|n| n["file"] != "草稿/隐藏.md"));
}

// ===== WS 空间频道 =====

type WsStream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
async fn ws_connect(base: &str, path: &str, hello: Value) -> WsStream {
    let url = format!("{}{path}", base.replacen("http", "ws", 1));
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.expect("WS 连接失败");
    ws.send(Message::text(hello.to_string())).await.expect("发送 hello 失败");
    ws
}

async fn next_frame(ws: &mut WsStream) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("等待帧超时")
        .expect("流结束")
        .expect("帧错误");
    serde_json::from_str(&frame.to_string()).expect("帧须为 JSON")
}

#[tokio::test]
async fn ws_space_channel_auth_and_presence() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    let b_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "bob", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    let c_token = register(&ctx, "carol").await;

    // 两个成员入频道：各自收到 hello-ack，且 peers 快照含双方
    let mut a = ws_connect(&ctx.base, "/ws/space", json!({ "type": "hello", "spaceId": space_id, "token": a_token, "nickname": "爱丽丝", "color": "#ff0000", "deviceName": "A机", "platform": "windows", "version": "0.6.1" })).await;
    let ack = next_frame(&mut a).await;
    assert_eq!(ack["type"], "hello-ack");
    let mut b = ws_connect(&ctx.base, "/ws/space", json!({ "type": "hello", "spaceId": space_id, "token": b_token, "nickname": "鲍勃", "color": "#00ff00", "deviceName": "B机" })).await;
    let ack_b = next_frame(&mut b).await;
    assert_eq!(ack_b["type"], "hello-ack");
    // peers 快照广播给全员（含自己）：A 收过 size1（自己入房）后，等 size2（B 入房）
    let mut peers = next_frame(&mut a).await;
    for _ in 0..3 {
        if peers["type"] == "peers" && peers["peers"].as_array().unwrap().len() == 2 {
            break;
        }
        peers = next_frame(&mut a).await;
    }
    assert_eq!(peers["peers"].as_array().unwrap().len(), 2);
    // hello 的客户端身份字段随 peers 快照透传（旧端不报 = 字段缺省）
    let alice = peers["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["nickname"] == "爱丽丝")
        .expect("快照应含爱丽丝");
    assert_eq!(alice["deviceName"], "A机");
    assert_eq!(alice["platform"], "windows");
    assert_eq!(alice["version"], "0.6.1");
    let bob = peers["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["nickname"] == "鲍勃")
        .expect("快照应含鲍勃");
    assert!(bob.get("platform").is_none());
    assert!(bob.get("version").is_none());

    // presence 转发：A 发，B 收（不含自己）。B 先 drain 掉自己入房触发的 peers 快照
    a.send(Message::text(json!({ "type": "presence", "file": "笔记/会议.md" }).to_string())).await.unwrap();
    let mut presence = next_frame(&mut b).await;
    for _ in 0..3 {
        if presence["type"] == "presence" {
            break;
        }
        presence = next_frame(&mut b).await;
    }
    assert_eq!(presence["type"], "presence");
    assert_eq!(presence["presence"]["file"], "笔记/会议.md");

    // 非成员与伪令牌：error 帧后连接被关闭
    let mut c = ws_connect(&ctx.base, "/ws/space", json!({ "type": "hello", "spaceId": space_id, "token": c_token, "nickname": "c" })).await;
    let err = next_frame(&mut c).await;
    assert_eq!(err["type"], "error");
    // 服务端回 error 帧后关闭连接：读到 Close 帧或流结束都算断开
    let mut closed = false;
    for _ in 0..3 {
        match tokio::time::timeout(Duration::from_secs(5), c.next()).await {
            Ok(None) => { closed = true; break; }
            Ok(Some(Ok(Message::Close(_)))) => { closed = true; break; }
            Ok(Some(Ok(_))) => continue,
            // 传输层错误（服务端 drop socket 的硬断）也算断开；只有超时才是「仍连着」
            Ok(Some(Err(_))) => { closed = true; break; }
            Err(_) => break,
        }
    }
    assert!(closed, "非成员应被断开");
    let mut fake = ws_connect(&ctx.base, "/ws/space", json!({ "type": "hello", "spaceId": space_id, "token": "bogus", "nickname": "x" })).await;
    let err = next_frame(&mut fake).await;
    assert_eq!(err["type"], "error");
}

// ===== 持久化 =====

#[tokio::test]
async fn state_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let base = spawn_server(dir.path()).await;
    let ctx = Ctx::new(base);
    let (status, reg) = ctx.post("/api/auth/register", None, json!({ "username": "alice", "password": "pass-123456" })).await;
    assert_eq!(status, 200);
    let token = reg["token"].as_str().unwrap().to_string();
    let (_, body) = ctx.post("/api/spaces", Some(&token), json!({ "name": "长期空间" })).await;
    let space_id = body["spaceId"].as_str().unwrap().to_string();
    let (status, _) = ctx.put(&format!("/api/spaces/{space_id}/file"), Some(&token), json!({ "path": "a.md", "content": "重启后仍在" })).await;
    assert_eq!(status, 200);

    // 同一数据目录起第二个实例：账号可登录、令牌仍有效、内容仍在
    let ctx2 = Ctx::new(spawn_server(dir.path()).await);
    let (status, _) = ctx2.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
    assert_eq!(status, 200, "重启后账号仍可登录");
    let (status, spaces) = ctx2.get("/api/spaces", Some(&token), &[]).await;
    assert_eq!(status, 200, "重启后会话令牌仍有效");
    assert_eq!(spaces.as_array().unwrap().len(), 1);
    let (status, file) = ctx2.get(&format!("/api/spaces/{space_id}/file"), Some(&token), &[("path", "a.md")]).await;
    assert_eq!(status, 200);
    assert_eq!(file["content"], "重启后仍在");
}

// ===== 可选 TLS =====

#[tokio::test]
async fn tls_enabled_with_cert_paths() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    // 自签证书（部署方提供正式证书；此处只验证 TLS 链路本身可用）
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
        .expect("生成自签证书失败");
    let cert_path = dir.path().join("cert.pem");
    let key_path = dir.path().join("key.pem");
    std::fs::write(&cert_path, cert.cert.pem()).unwrap();
    std::fs::write(&key_path, cert.key_pair.serialize_pem()).unwrap();

    let state = atelyx_server::ServerState::open(&data_dir);
    let app = atelyx_server::build_app(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        atelyx_server::serve_on(
            listener,
            app,
            Some(atelyx_server::TlsPaths { cert: cert_path, key: key_path }),
        )
        .await
        .expect("服务器错误");
    });

    let http = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .build()
        .unwrap();
    let resp = http
        .post(format!("https://{addr}/api/auth/register"))
        .json(&json!({ "username": "alice", "password": "pass-123456" }))
        .send()
        .await
        .expect("TLS 请求失败");
    assert_eq!(resp.status().as_u16(), 200, "TLS 链路上注册应成功");
}

// ===== 收编既有目录 =====

#[tokio::test]
async fn adopt_existing_folder_as_space() {
    let dir = tempfile::tempdir().unwrap();
    // 模拟 NAS 上已按仓库结构组织的文件夹（含遗留 .atelyx 与旧文件）
    let vault = tempfile::tempdir().unwrap();
    let vault_root = dunce::canonicalize(vault.path()).unwrap();
    std::fs::create_dir_all(vault_root.join("笔记")).unwrap();
    std::fs::create_dir_all(vault_root.join(".atelyx")).unwrap();
    std::fs::write(vault_root.join("笔记/旧笔记.md"), "# 旧笔记\n#收编内容\n").unwrap();
    std::fs::write(vault_root.join("画布.atlx"), "{}").unwrap();
    std::fs::write(vault_root.join(".atelyx/config.json"), "{}").unwrap();

    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let a_token = register(&ctx, "alice").await;
    let vault_str = vault_root.to_string_lossy().to_string();
    let (status, body) = ctx
        .post("/api/spaces", Some(&a_token), json!({ "name": "收编空间", "path": vault_str }))
        .await;
    assert_eq!(status, 200, "收编应成功：{body}");
    assert_eq!(body["rootPath"].as_str().unwrap(), vault_str);
    let space_id = body["spaceId"].as_str().unwrap().to_string();

    // 原有内容立即可见：树、读、索引；.atelyx 不出现
    let (status, tree) = ctx.get(&format!("/api/spaces/{space_id}/tree"), Some(&a_token), &[]).await;
    assert_eq!(status, 200);
    let names: Vec<&str> = tree.as_array().unwrap().iter().filter_map(|n| n["name"].as_str()).collect();
    assert!(names.contains(&"笔记") && names.contains(&"画布.atlx"), "{tree}");
    assert!(!names.iter().any(|n| n.starts_with('.')), "隐藏目录不进树：{tree}");
    let (status, file) = ctx
        .get(&format!("/api/spaces/{space_id}/file"), Some(&a_token), &[("path", "笔记/旧笔记.md")])
        .await;
    assert_eq!(status, 200);
    assert_eq!(file["content"], "# 旧笔记\n#收编内容\n");
    let (status, tags) = ctx.get(&format!("/api/spaces/{space_id}/tags"), Some(&a_token), &[]).await;
    assert_eq!(status, 200);
    assert!(tags.as_array().unwrap().iter().any(|t| t["tag"] == "收编内容"), "{tags}");

    // 写入真实落到原目录（真源 = 收编位置，不是数据目录）
    let (status, _) = ctx
        .put(&format!("/api/spaces/{space_id}/file"), Some(&a_token), json!({ "path": "新文件.md", "content": "写入收编目录" }))
        .await;
    assert_eq!(status, 200);
    assert_eq!(std::fs::read_to_string(vault_root.join("新文件.md")).unwrap(), "写入收编目录");
    assert!(!dir.path().join("spaces").join(&space_id).exists(), "收编空间不得在数据目录落内容");

    // 校验：相对路径 / 不存在目录 / 数据目录内 → 400；已被占用的目录 → 409
    let (status, _) = ctx.post("/api/spaces", Some(&a_token), json!({ "name": "x", "path": "relative/path" })).await;
    assert_eq!(status, 400);
    let (status, _) = ctx.post("/api/spaces", Some(&a_token), json!({ "name": "x", "path": "/no/such/dir" })).await;
    assert_eq!(status, 400);
    let (status, _) = ctx
        .post("/api/spaces", Some(&a_token), json!({ "name": "x", "path": dir.path().join("spaces").to_string_lossy() }))
        .await;
    assert_eq!(status, 400, "数据目录内不可收编");
    let (status, _) = ctx.post("/api/spaces", Some(&a_token), json!({ "name": "x", "path": vault_str })).await;
    assert_eq!(status, 409, "同一目录不可被两个空间使用");
    let (status, _) = ctx
        .post("/api/spaces", Some(&a_token), json!({ "name": "x", "path": vault_root.join("笔记").to_string_lossy() }))
        .await;
    assert_eq!(status, 400, "与其他空间内容根互相嵌套应被拒");
}

// ===== 空间配置落点（键值元数据） =====

/// 在共享空间内签发 viewer 邀请并让第四人接受，返回其令牌。A 为 owner，B 为 editor。
async fn add_viewer(ctx: &Ctx, space_id: &str) -> (String, String, String) {
    let a = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    let b = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "bob", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    let (_, invite) = ctx
        .post(&format!("/api/spaces/{space_id}/invites"), Some(&a), json!({ "role": "viewer" }))
        .await;
    let code = invite["code"].as_str().unwrap().to_string();
    let d_token = register(ctx, "dave").await;
    let (status, accepted) = ctx.post("/api/invites/accept", Some(&d_token), json!({ "code": code })).await;
    assert_eq!(status, 200);
    assert_eq!(accepted["role"], "viewer");
    (a, b, d_token)
}

#[tokio::test]
async fn space_meta_write_read_merge_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let (a_token, b_token, _) = add_viewer(&ctx, &space_id).await;

    // 写多个键 → 读回一致
    let (status, w) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), Some(json!({ "values": { "theme": "dark", "sync": "on" } })), &[])
        .await;
    assert_eq!(status, 200, "owner 写空间元信息应成功：{w}");
    let (status, r) = ctx.get(&format!("/api/spaces/{space_id}/meta"), Some(&b_token), &[]).await;
    assert_eq!(status, 200);
    assert_eq!(r["values"]["theme"], "dark");
    assert_eq!(r["values"]["sync"], "on");

    // PATCH 合并：只更新 sync，theme 保留
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), Some(json!({ "values": { "sync": "off" } })), &[])
        .await;
    assert_eq!(status, 200);
    let (_, r) = ctx.get(&format!("/api/spaces/{space_id}/meta"), Some(&b_token), &[]).await;
    assert_eq!(r["values"]["theme"], "dark", "未提及键应保留");
    assert_eq!(r["values"]["sync"], "off", "提及键应被覆盖");

    // 删单键 → 读不到
    let (status, _) = ctx
        .send(reqwest::Method::DELETE, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), None, &[("key", "theme")])
        .await;
    assert_eq!(status, 200);
    let (_, r) = ctx.get(&format!("/api/spaces/{space_id}/meta"), Some(&b_token), &[]).await;
    assert!(r["values"].get("theme").is_none(), "删除后不应存在：{r}");
    assert_eq!(r["values"]["sync"], "off");
    // 删不存在的键 → 404
    let (status, _) = ctx
        .send(reqwest::Method::DELETE, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), None, &[("key", "nope")])
        .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn meta_permission_and_user_scope_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let (a_token, b_token, d_token) = add_viewer(&ctx, &space_id).await;
    let c_token = register(&ctx, "carol").await; // 非成员

    // 非成员全部 meta 操作被拒
    for m in [reqwest::Method::GET, reqwest::Method::PATCH, reqwest::Method::DELETE] {
        let (status, _) = match m {
            reqwest::Method::GET => ctx.get(&format!("/api/spaces/{space_id}/meta"), Some(&c_token), &[]).await,
            reqwest::Method::PATCH => ctx
                .send(m.clone(), &format!("/api/spaces/{space_id}/meta"), Some(&c_token), Some(json!({ "values": { "x": "1" } })), &[])
                .await,
            _ => ctx
                .send(m.clone(), &format!("/api/spaces/{space_id}/meta"), Some(&c_token), None, &[("key", "x")])
                .await,
        };
        assert_eq!(status, 403, "非成员应被拒：{m}");
    }

    // viewer：读可以，写/删被拒
    let (status, _) = ctx.get(&format!("/api/spaces/{space_id}/meta"), Some(&d_token), &[]).await;
    assert_eq!(status, 200, "viewer 可读");
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&d_token), Some(json!({ "values": { "x": "1" } })), &[])
        .await;
    assert_eq!(status, 403, "viewer 不可写空间元信息");
    let (status, _) = ctx
        .send(reqwest::Method::DELETE, &format!("/api/spaces/{space_id}/meta"), Some(&d_token), None, &[("key", "x")])
        .await;
    assert_eq!(status, 403, "viewer 不可删空间元信息");

    // meta/me：两人同名键互不可见、互不可写（目录按成员 id 隔离）
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta/me"), Some(&a_token), Some(json!({ "values": { "theme": "alice-dark" } })), &[])
        .await;
    assert_eq!(status, 200);
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta/me"), Some(&b_token), Some(json!({ "values": { "theme": "bob-light" } })), &[])
        .await;
    assert_eq!(status, 200);
    let (_, ra) = ctx.get(&format!("/api/spaces/{space_id}/meta/me"), Some(&a_token), &[]).await;
    assert_eq!(ra["values"]["theme"], "alice-dark", "只应见本人键");
    let (_, rb) = ctx.get(&format!("/api/spaces/{space_id}/meta/me"), Some(&b_token), &[]).await;
    assert_eq!(rb["values"]["theme"], "bob-light");
    // B 用自己令牌读不到 A 的键内容（目录隔离，天然互不可写他人命名空间）
    let (_, rb2) = ctx.get(&format!("/api/spaces/{space_id}/meta/me"), Some(&b_token), &[]).await;
    assert_ne!(rb2["values"]["theme"], "alice-dark");
}

#[tokio::test]
async fn meta_key_validation_rejects_traversal_and_illegal() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    for bad in ["../escape", "a/../../b", "/abs", "C:\\x", ".hidden", "a/..", "a//b", "sp ace", "a/.. ", "a./b", "tailing.", "a/con/b", "COM1", "lpt3/x"] {
        let (status, _) = ctx
            .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), Some(json!({ "values": { bad: "v" } })), &[])
            .await;
        assert_eq!(status, 400, "非法 key 应被拒：{bad}");
    }
    // 合法含层级/点的键通过（段中/段尾的点允许，仅以 . 开头/结尾的段被禁）
    for ok in ["chat/abc", "config.json", "a.b/c", "notes/v1"] {
        let (status, _) = ctx
            .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), Some(json!({ "values": { ok: "v" } })), &[])
            .await;
        assert_eq!(status, 200, "合法 key 应通过：{ok}");
    }
    // 尾点键 roundtrip 被拒：Windows 会剥离文件名尾点，原样落盘会让回读与原 key 错位
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), Some(json!({ "values": { "tailing.": "v" } })), &[])
        .await;
    assert_eq!(status, 400, "尾点键写入应被拒");
}

#[tokio::test]
async fn meta_value_roundtrip_newline_chinese_and_large() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    // 换行 + 中文；value 原文落盘（非 JSON 包装）
    let value = "第一行\n第二行\t制表\n中文标点：，。、\n{\"json\":\"可整体当字符串存\"}";
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), Some(json!({ "values": { "config": value } })), &[])
        .await;
    assert_eq!(status, 200);
    let (_, r) = ctx.get(&format!("/api/spaces/{space_id}/meta"), Some(&a_token), &[]).await;
    assert_eq!(r["values"]["config"], value, "含换行/中文/类 JSON 的 value 应原样回读");

    // 1MB 大字符串往返一致
    let big = "x".repeat(1024 * 1024);
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), Some(json!({ "values": { "big": big } })), &[])
        .await;
    assert_eq!(status, 200, "1MB value 应在 10MB 上限内通过");
    let (_, r) = ctx.get(&format!("/api/spaces/{space_id}/meta"), Some(&a_token), &[]).await;
    assert_eq!(r["values"]["big"], "x".repeat(1024 * 1024));
}

#[tokio::test]
async fn content_and_meta_size_limits_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    let b_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "bob", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };

    // 内容写：覆盖单文件上限为 1KB，超限被拒且消息明确
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let _override = SizeLimitOverride::set(Some(1024), None);
    let big = "y".repeat(2048);
    let (status, body) = ctx
        .put(&format!("/api/spaces/{space_id}/file"), Some(&a_token), json!({ "path": "big.md", "content": big }))
        .await;
    assert_eq!(status, 400, "超限写入应被拒");
    assert!(body["error"].as_str().unwrap().contains("文件过大"), "错误消息应明确：{body}");
    // 限额内通过
    let (status, _) = ctx
        .put(&format!("/api/spaces/{space_id}/file"), Some(&b_token), json!({ "path": "small.md", "content": "ok" }))
        .await;
    assert_eq!(status, 200, "限额内写入应成功");
    drop(_override);

    // meta value：覆盖单键值上限为 1KB，超限被拒且消息明确
    let _override = SizeLimitOverride::set(None, Some(1024));
    let big = "z".repeat(2048);
    let (status, body) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), Some(json!({ "values": { "k": big } })), &[])
        .await;
    assert_eq!(status, 400, "超限配置值应被拒");
    assert!(body["error"].as_str().unwrap().contains("配置值过大"), "错误消息应明确：{body}");
    // 限额内通过
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), Some(json!({ "values": { "k": "ok" } })), &[])
        .await;
    assert_eq!(status, 200);
    drop(_override);
}

#[tokio::test]
async fn viewer_role_read_only_semantics() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let (a_token, _, d_token) = add_viewer(&ctx, &space_id).await;

    // owner 先写一份内容供 viewer 读
    let (status, _) = ctx
        .put(&format!("/api/spaces/{space_id}/file"), Some(&a_token), json!({ "path": "笔记/方案.md", "content": "# 方案" }))
        .await;
    assert_eq!(status, 200);

    // viewer 写内容被拒（403），读内容放行（200）
    let (status, w) = ctx
        .put(&format!("/api/spaces/{space_id}/file"), Some(&d_token), json!({ "path": "笔记/越权.md", "content": "x" }))
        .await;
    assert_eq!(status, 403, "viewer 写内容应被拒：{w}");
    let (status, r) = ctx.get(&format!("/api/spaces/{space_id}/file"), Some(&d_token), &[("path", "笔记/方案.md")]).await;
    assert_eq!(status, 200, "viewer 读内容应放行");
    assert_eq!(r["content"], "# 方案");

    // viewer 写团队 meta 被拒（403），写自己 meta/me 放行（200）
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&d_token), Some(json!({ "values": { "sort": "x" } })), &[])
        .await;
    assert_eq!(status, 403, "viewer 写团队元信息应被拒");
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta/me"), Some(&d_token), Some(json!({ "values": { "theme": "viewer-dark" } })), &[])
        .await;
    assert_eq!(status, 200, "viewer 写自身 user 元信息应放行");

    // viewer 可读成员名册（对空间内成员可见，viewer 只读）
    let (status, members) = ctx.get(&format!("/api/spaces/{space_id}/members"), Some(&d_token), &[]).await;
    assert_eq!(status, 200, "viewer 读成员名册应放行");
    let rows = members.as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().any(|m| m["role"] == "viewer"));
}

// ===== 内容写入中心化（补丁端点 / 定序 / 广播）=====

/// 登录既有账号取令牌（用户名/密码由建号处保证）。
async fn login_as(ctx: &Ctx, username: &str) -> String {
    let (status, body) = ctx
        .post("/api/auth/login", None, json!({ "username": username, "password": "pass-123456" }))
        .await;
    assert_eq!(status, 200);
    body["token"].as_str().unwrap().to_string()
}

fn canvas_doc(id: &str, title: &str, nodes: Value) -> Value {
    json!({
        "schema": "atelyx-canvas/v1",
        "id": id,
        "title": title,
        "nodes": nodes,
        "edges": [],
        "createdAt": 1000,
        "updatedAt": 1000
    })
}

fn text_node(id: &str, x: f64) -> Value {
    json!({ "id": id, "type": "text", "x": x, "y": 0.0, "data": { "bodyMd": format!("节点{id}") } })
}

fn table_doc(id: &str, title: &str, fields: Value, rows: Value) -> Value {
    json!({
        "schema": "atelyx-table/v1",
        "id": id,
        "title": title,
        "fields": fields,
        "rows": rows,
        "createdAt": 1000,
        "updatedAt": 1000
    })
}

/// 读空间文件并按 JSON 解析（画布/表格用例的内容断言入口）。
async fn read_json(ctx: &Ctx, token: &str, space_id: &str, path: &str) -> Value {
    let (status, body) = ctx
        .get(&format!("/api/spaces/{space_id}/file"), Some(token), &[("path", path)])
        .await;
    assert_eq!(status, 200, "读取 {path} 应成功：{body}");
    serde_json::from_str(body["content"].as_str().expect("内容须为字符串")).expect("文件须为合法 JSON")
}

#[tokio::test]
async fn canvas_patch_merge_and_rename() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let (_, _, viewer) = add_viewer(&ctx, &space_id).await;

    let file = "画布/设计.atlx";
    let (status, _) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a),
            json!({ "path": file, "content": canvas_doc("cv-1", "设计", json!([text_node("n1", 1.0)])).to_string() }),
        )
        .await;
    assert_eq!(status, 200);
    let url = format!("/api/spaces/{space_id}/patches/canvas");

    // upsert 新节点：按 id 追加
    let patch = json!({ "id": "cv-1", "upsertNodes": [text_node("n2", 2.0)] });
    let (status, resp) = ctx.post(&url, Some(&a), json!({ "path": file, "patch": patch })).await;
    assert_eq!(status, 200, "补丁应成功：{resp}");
    assert_eq!(resp["file"], file, "无改名时路径不变：{resp}");
    assert!(resp["updatedAt"].is_number());
    let doc = read_json(&ctx, &a, &space_id, file).await;
    let ids: Vec<&str> = doc["nodes"].as_array().unwrap().iter().map(|n| n["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["n1", "n2"]);

    // upsert 更新既有节点：整节点替换（非字段级合并）
    let mut updated = text_node("n1", 10.0);
    updated["data"] = json!({ "bodyMd": "替换后" });
    let patch = json!({ "id": "cv-1", "upsertNodes": [updated] });
    let (status, _) = ctx.post(&url, Some(&a), json!({ "path": file, "patch": patch })).await;
    assert_eq!(status, 200);
    let doc = read_json(&ctx, &a, &space_id, file).await;
    assert_eq!(doc["nodes"].as_array().unwrap().len(), 2);
    let n1 = doc["nodes"].as_array().unwrap().iter().find(|n| n["id"] == "n1").unwrap();
    assert_eq!(n1["x"], 10.0);
    assert_eq!(n1["data"]["bodyMd"], "替换后");

    // 删除（含不存在的 id：幂等不报错）
    let patch = json!({ "id": "cv-1", "removedNodeIds": ["n2", "ghost"], "removedEdgeIds": ["ghost-edge"] });
    let (status, body) = ctx.post(&url, Some(&a), json!({ "path": file, "patch": patch })).await;
    assert_eq!(status, 200, "含不存在 id 的删除应幂等成功：{body}");
    let doc = read_json(&ctx, &a, &space_id, file).await;
    let ids: Vec<&str> = doc["nodes"].as_array().unwrap().iter().map(|n| n["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["n1"]);

    // patch.id 与文件内画布 id 不符 → 400
    let patch = json!({ "id": "other-canvas", "upsertNodes": [text_node("n9", 9.0)] });
    let (status, body) = ctx.post(&url, Some(&a), json!({ "path": file, "patch": patch })).await;
    assert_eq!(status, 400, "补丁与文件不匹配应 400：{body}");

    // title 变更 → 同目录改名，返回新路径，旧文件不存在
    let patch = json!({ "id": "cv-1", "title": "新设计", "upsertNodes": [] });
    let (status, resp) = ctx.post(&url, Some(&a), json!({ "path": file, "patch": patch })).await;
    assert_eq!(status, 200, "改名补丁应成功：{resp}");
    assert_eq!(resp["file"], "画布/新设计.atlx");
    let (status, _) = ctx.get(&format!("/api/spaces/{space_id}/file"), Some(&a), &[("path", file)]).await;
    assert_eq!(status, 404, "旧路径应不存在");
    let doc = read_json(&ctx, &a, &space_id, "画布/新设计.atlx").await;
    assert_eq!(doc["title"], "新设计");

    // 目标文件损坏 → 400 明确报错，不静默覆盖
    let bad = "坏文件.atlx";
    let (status, _) = ctx
        .put(&format!("/api/spaces/{space_id}/file"), Some(&a), json!({ "path": bad, "content": "not json{{{" }))
        .await;
    assert_eq!(status, 200);
    let patch = json!({ "id": "cv-1", "upsertNodes": [] });
    let (status, body) = ctx.post(&url, Some(&a), json!({ "path": bad, "patch": patch })).await;
    assert_eq!(status, 400, "损坏文件应 400：{body}");
    assert!(body["error"].is_string());

    // viewer 发补丁 → 403
    let patch = json!({ "id": "cv-1", "upsertNodes": [] });
    let (status, _) = ctx
        .post(&url, Some(&viewer), json!({ "path": "画布/新设计.atlx", "patch": patch }))
        .await;
    assert_eq!(status, 403, "viewer 发补丁应被拒");
}

#[tokio::test]
async fn table_patch_merge_order() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;

    let file = "表格/任务.atb";
    let fields = json!([
        { "id": "f1", "name": "名称", "type": "text" },
        { "id": "f2", "name": "状态", "type": "text" }
    ]);
    let rows = json!([
        { "id": "r1", "values": { "f1": "任务一" } },
        { "id": "r2", "values": { "f1": "任务二" } }
    ]);
    let (status, _) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a),
            json!({ "path": file, "content": table_doc("tb-1", "任务", fields, rows).to_string() }),
        )
        .await;
    assert_eq!(status, 200);
    let url = format!("/api/spaces/{space_id}/patches/table");

    // upsert 字段/行 + rowOrder：未出现 id（r2）保持相对顺序置尾
    let patch = json!({
        "id": "tb-1",
        "upsertFields": [ { "id": "f3", "name": "优先级", "type": "text" } ],
        "upsertRows": [ { "id": "r3", "values": { "f1": "任务三" } } ],
        "rowOrder": ["r3", "r1"]
    });
    let (status, resp) = ctx.post(&url, Some(&a), json!({ "path": file, "patch": patch })).await;
    assert_eq!(status, 200, "补丁应成功：{resp}");
    assert_eq!(resp["file"], file);
    let doc = read_json(&ctx, &a, &space_id, file).await;
    let row_ids: Vec<&str> = doc["rows"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(row_ids, vec!["r3", "r1", "r2"], "rowOrder 未出现 id 应置尾：{doc}");
    let field_ids: Vec<&str> = doc["fields"].as_array().unwrap().iter().map(|f| f["id"].as_str().unwrap()).collect();
    assert_eq!(field_ids, vec!["f1", "f2", "f3"]);

    // fieldOrder 重排：未出现 id 置尾
    let patch = json!({ "id": "tb-1", "fieldOrder": ["f3", "f2"] });
    let (status, _) = ctx.post(&url, Some(&a), json!({ "path": file, "patch": patch })).await;
    assert_eq!(status, 200);
    let doc = read_json(&ctx, &a, &space_id, file).await;
    let field_ids: Vec<&str> = doc["fields"].as_array().unwrap().iter().map(|f| f["id"].as_str().unwrap()).collect();
    assert_eq!(field_ids, vec!["f3", "f2", "f1"]);

    // 两个未出现 id 保持相对顺序置尾：当前行序 [r3, r1, r2]，rowOrder 只含 r2 → r2, r3, r1
    let patch = json!({ "id": "tb-1", "rowOrder": ["r2"] });
    let (status, _) = ctx.post(&url, Some(&a), json!({ "path": file, "patch": patch })).await;
    assert_eq!(status, 200);
    let doc = read_json(&ctx, &a, &space_id, file).await;
    let row_ids: Vec<&str> = doc["rows"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(row_ids, vec!["r2", "r3", "r1"]);

    // 删行
    let patch = json!({ "id": "tb-1", "removedRowIds": ["r1"] });
    let (status, _) = ctx.post(&url, Some(&a), json!({ "path": file, "patch": patch })).await;
    assert_eq!(status, 200);
    let doc = read_json(&ctx, &a, &space_id, file).await;
    let row_ids: Vec<&str> = doc["rows"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(row_ids, vec!["r2", "r3"]);

    // patch.id 不匹配 → 400
    let patch = json!({ "id": "other-table", "upsertRows": [] });
    let (status, body) = ctx.post(&url, Some(&a), json!({ "path": file, "patch": patch })).await;
    assert_eq!(status, 400, "补丁与文件不匹配应 400：{body}");
}

#[tokio::test]
async fn content_patch_never_renames_by_stale_title() {
    // 文件内标题落后于文件名（改名只走重命名端点）：内容补丁必须落在请求路径上。
    // 按陈旧标题推导路径会把已改名的文件漂回旧名，旧名被另一张表占用时保存永久 409。
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;

    let fields = json!([{ "id": "f1", "name": "名称", "type": "text" }]);
    let rows = json!([{ "id": "r1", "values": { "f1": "任务一" } }]);
    let file_url = format!("/api/spaces/{space_id}/file");
    let patch_url = format!("/api/spaces/{space_id}/patches/table");

    // 旧名由另一张表占用（id 不同）
    let (status, _) = ctx
        .put(
            &file_url,
            Some(&a),
            json!({ "path": "表格/动画分镜模板.atb", "content": table_doc("tb-other", "动画分镜模板", fields.clone(), rows.clone()).to_string() }),
        )
        .await;
    assert_eq!(status, 200);
    // 已改名的文件：内部标题仍停在旧名
    let file = "表格/分镜模板.atb";
    let (status, _) = ctx
        .put(
            &file_url,
            Some(&a),
            json!({ "path": file, "content": table_doc("tb-1", "动画分镜模板", fields.clone(), rows.clone()).to_string() }),
        )
        .await;
    assert_eq!(status, 200);

    let patch = json!({ "id": "tb-1", "upsertRows": [{ "id": "r2", "values": { "f1": "任务二" } }] });
    let (status, resp) = ctx.post(&patch_url, Some(&a), json!({ "path": file, "patch": patch })).await;
    assert_eq!(status, 200, "内容补丁不得因陈旧标题报名冲突：{resp}");
    assert_eq!(resp["file"], file, "内容补丁不改名：{resp}");
    let doc = read_json(&ctx, &a, &space_id, file).await;
    assert_eq!(doc["rows"].as_array().unwrap().len(), 2, "内容应落盘：{doc}");
    assert_eq!(doc["title"], "分镜模板", "内嵌标题随文件名收口：{doc}");
    let other = read_json(&ctx, &a, &space_id, "表格/动画分镜模板.atb").await;
    assert_eq!(other["id"], "tb-other", "同名旧表应原样保留：{other}");
}

#[tokio::test]
async fn rename_and_patch_concurrent_no_duplicate_files() {
    // 改名与补丁并发（多轮压测）：两者互斥（结构锁 + 双路径锁），旧路径不得被在途补丁的
    // 「检查→读→写」窗口原样重建——那会产生同 id 双文件（旧文件名复活）
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;

    let fields = json!([{ "id": "f1", "name": "名称", "type": "text" }]);
    let rows = json!([{ "id": "r1", "values": { "f1": "任务一" } }]);
    let patch = json!({
        "id": "tb-1",
        "upsertRows": [ { "id": "r2", "values": { "f1": "任务二" } } ]
    });
    let file_url = format!("/api/spaces/{space_id}/file");
    let patch_url = format!("/api/spaces/{space_id}/patches/table");
    let rename_url = format!("/api/spaces/{space_id}/rename");

    // 多轮压测（竞态窗口极窄，确定性复现以客户端测试为准；本测试作回归守卫）
    for round in 0..30u32 {
        // 文件名与内部 title 一致：内容补丁不按标题推导路径，改名只走重命名端点
        let path_a = format!("表格/表{round}.atb");
        let path_b = format!("表格/表{round}改.atb");
        let (status, body) = ctx
            .put(
                &file_url,
                Some(&a),
                json!({ "path": path_a.clone(), "content": table_doc("tb-1", &format!("表{round}"), fields.clone(), rows.clone()).to_string() }),
            )
            .await;
        assert_eq!(status, 200, "建表应成功：{body}");

        // 同一文件上并发改名 + 补丁
        let rename_fut = ctx.post(
            &rename_url,
            Some(&a),
            json!({ "oldPath": &path_a, "newPath": &path_b }),
        );
        let patch_fut = ctx.post(&patch_url, Some(&a), json!({ "path": &path_a, "patch": patch }));
        let (rename_result, patch_result) = futures_util::future::join(rename_fut, patch_fut).await;
        assert_eq!(rename_result.0, 200, "改名应成功：{}", rename_result.1);
        assert!(
            patch_result.0 == 200 || patch_result.0 == 404,
            "补丁应成功或报文件不存在：{}",
            patch_result.1
        );

        // 收敛不变式：旧路径必须消失、新路径恰有一份同 id 文件
        let (a_status, _) = ctx.get(&file_url, Some(&a), &[("path", &path_a)]).await;
        assert_eq!(a_status, 404, "旧路径 {path_a} 不得被并发补丁重建");
        let doc = read_json(&ctx, &a, &space_id, &path_b).await;
        assert_eq!(doc["id"], "tb-1");
        if patch_result.0 == 200 {
            // 补丁先于改名落地：改名把补丁结果一并搬走，r2 必须在场
            let row_ids: Vec<&str> = doc["rows"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
            assert!(row_ids.contains(&"r2"), "补丁先落地时 r2 不应丢失：{doc}");
        }
    }
}

#[tokio::test]
async fn rename_same_path_is_noop_without_deadlock() {
    // 路径锁按 key 复用同一把不可重入的异步锁：同路径改名若走到取锁分支会取两次同一把锁
    // 永久挂起，且挂起时仍持结构锁 → 该空间此后全部改名/补丁阻塞
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;

    let file = "笔记/同路径.md";
    let (status, body) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a),
            json!({ "path": file, "content": "内容" }),
        )
        .await;
    assert_eq!(status, 200, "建文件应成功：{body}");

    let rename_url = format!("/api/spaces/{space_id}/rename");
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        ctx.post(&rename_url, Some(&a), json!({ "oldPath": file, "newPath": file })),
    )
    .await
    .expect("同路径改名不得挂起");
    assert_eq!(result.0, 200, "同路径改名应为无操作成功：{}", result.1);

    // 结构锁未被占用：后续改名与读取照常
    let (status, body) = ctx
        .post(&rename_url, Some(&a), json!({ "oldPath": file, "newPath": "笔记/改名后.md" }))
        .await;
    assert_eq!(status, 200, "同路径改名后应仍可正常改名：{body}");
    let (status, _) = ctx
        .get(&format!("/api/spaces/{space_id}/file"), Some(&a), &[("path", "笔记/改名后.md")])
        .await;
    assert_eq!(status, 200, "改名结果应落在新路径");

    // 源不存在时同路径改名仍报 404（无操作不等于无校验）
    let (status, _) = ctx
        .post(&rename_url, Some(&a), json!({ "oldPath": "笔记/不存在.md", "newPath": "笔记/不存在.md" }))
        .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn rename_retitles_entity_file() {
    // 改名换了主名：内嵌标题随文件名改写——标题落后于文件名时内容补丁会被当成改名意图，
    // 把文件漂回旧名（旧名被占则永久名冲突）。目录改名不动文件名，标题不动。
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let file_url = format!("/api/spaces/{space_id}/file");
    let rename_url = format!("/api/spaces/{space_id}/rename");

    let fields = json!([{ "id": "f1", "name": "名称", "type": "text" }]);
    // 副本场景：文件内标题停在原件的名字
    let (status, _) = ctx
        .put(
            &file_url,
            Some(&a),
            json!({ "path": "表格/动画分镜模板-2.atb", "content": table_doc("tb-2", "动画分镜模板", fields, json!([])).to_string() }),
        )
        .await;
    assert_eq!(status, 200);

    let (status, body) = ctx
        .post(&rename_url, Some(&a), json!({ "oldPath": "表格/动画分镜模板-2.atb", "newPath": "表格/分镜模板.atb" }))
        .await;
    assert_eq!(status, 200, "改名应成功：{body}");
    let doc = read_json(&ctx, &a, &space_id, "表格/分镜模板.atb").await;
    assert_eq!(doc["title"], "分镜模板", "内嵌标题随新文件名：{doc}");
    assert_eq!(doc["id"], "tb-2", "id 不随改名变化：{doc}");

    // 目录改名：文件名未变，标题保持
    let (status, _) = ctx.post(&rename_url, Some(&a), json!({ "oldPath": "表格", "newPath": "数据" })).await;
    assert_eq!(status, 200);
    let doc = read_json(&ctx, &a, &space_id, "数据/分镜模板.atb").await;
    assert_eq!(doc["title"], "分镜模板", "目录改名不动内嵌标题：{doc}");
}

#[tokio::test]
async fn same_path_writes_serialize_no_lost_update() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;

    let file = "并发.atlx";
    let (status, _) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a),
            json!({ "path": file, "content": canvas_doc("cv-1", "并发", json!([text_node("n1", 1.0)])).to_string() }),
        )
        .await;
    assert_eq!(status, 200);

    // 同路径并发 8 个补丁各 upsert 一个新节点：串行读改写 → 全部保留（无丢失更新）
    let url = format!("/api/spaces/{space_id}/patches/canvas");
    let patch_futs = (0..8u32).map(|i| {
        let ctx = &ctx;
        let a = &a;
        let url = &url;
        async move {
            let patch = json!({ "id": "cv-1", "upsertNodes": [text_node(&format!("p{i}"), i as f64)] });
            ctx.post(url, Some(a), json!({ "path": file, "patch": patch })).await
        }
    });
    let results = join_all(patch_futs).await;
    for (status, body) in &results {
        assert_eq!(*status, 200, "并发补丁应全部成功：{body}");
    }
    let doc = read_json(&ctx, &a, &space_id, file).await;
    let ids: Vec<&str> = doc["nodes"].as_array().unwrap().iter().map(|n| n["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 9, "n1 + 8 个并发新增节点应全部在场（串行合并不丢更新）：{ids:?}");
    for i in 0..8u32 {
        assert!(ids.contains(&&*format!("p{i}")), "p{i} 不应丢失：{ids:?}");
    }

    // 补丁与整写混发同路径：最终文件为某一写者的完整内容（原子写无交叉），始终可解析且 id 不变
    let whole = canvas_doc("cv-1", "并发", json!([text_node("n1", 1.0), text_node("pW", 50.0)])).to_string();
    let file_url = format!("/api/spaces/{space_id}/file");
    let put_fut = ctx.put(&file_url, Some(&a), json!({ "path": file, "content": whole }));
    let patch_fut = async {
        let patch = json!({ "id": "cv-1", "upsertNodes": [text_node("pM", 60.0)] });
        ctx.post(&url, Some(&a), json!({ "path": file, "patch": patch })).await
    };
    let (put_result, patch_result) = futures_util::future::join(put_fut, patch_fut).await;
    for (status, body) in [put_result, patch_result] {
        assert_eq!(status, 200, "混发写应全部成功：{body}");
    }
    let doc = read_json(&ctx, &a, &space_id, file).await;
    assert_eq!(doc["id"], "cv-1", "文件始终完整（无交叉损坏）：{doc}");
    let ids: Vec<&str> = doc["nodes"].as_array().unwrap().iter().map(|n| n["id"].as_str().unwrap()).collect();
    let patch_won = ids.contains(&"pM");
    let whole_won = ids.contains(&"pW") && ids.len() == 2;
    assert!(patch_won || whole_won, "最终内容应为补丁结果或整写结果之一：{ids:?}");

    // 同路径并发整写：最终内容 = 某一写者的完整内容，无交叉拼接
    let put_futs = (0..6u32).map(|i| {
        let ctx = &ctx;
        let a = &a;
        let space_id = &space_id;
        async move {
            let content = format!("内容-{i}");
            (
                content.clone(),
                ctx.put(
                    &format!("/api/spaces/{space_id}/file"),
                    Some(a),
                    json!({ "path": "并发笔记.md", "content": content }),
                )
                .await,
            )
        }
    });
    for (_, (status, body)) in join_all(put_futs).await {
        assert_eq!(status, 200, "并发整写应全部成功：{body}");
    }
    let (_, body) = ctx.get(&format!("/api/spaces/{space_id}/file"), Some(&a), &[("path", "并发笔记.md")]).await;
    let final_content = body["content"].as_str().unwrap();
    assert!(
        (0..6u32).map(|i| format!("内容-{i}")).any(|c| c == final_content),
        "最终内容应为某一写者的完整内容：{final_content}"
    );
}

#[tokio::test]
async fn create_only_write_never_overwrites_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let file_url = format!("/api/spaces/{space_id}/file");

    // 首次只新建：created = true
    let (status, body) = ctx
        .put(&file_url, Some(&a), json!({ "path": "表格/排期.atb", "content": "初版", "createOnly": true }))
        .await;
    assert_eq!(status, 200, "首次只新建应成功：{body}");
    assert_eq!(body["created"], true);

    // 再只新建同一路径：409 且磁盘内容不变（不覆盖并发方已写入的内容）
    let (status, body) = ctx
        .put(&file_url, Some(&a), json!({ "path": "表格/排期.atb", "content": "覆盖尝试", "createOnly": true }))
        .await;
    assert_eq!(status, 409, "已存在应拒绝：{body}");
    let (_, read) = ctx.get(&file_url, Some(&a), &[("path", "表格/排期.atb")]).await;
    assert_eq!(read["content"], "初版", "并发方内容不得被覆盖");

    // 覆盖写（缺省 createOnly = false）照常可用
    let (status, body) = ctx
        .put(&file_url, Some(&a), json!({ "path": "表格/排期.atb", "content": "改写" }))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["created"], false);
    let (_, read) = ctx.get(&file_url, Some(&a), &[("path", "表格/排期.atb")]).await;
    assert_eq!(read["content"], "改写");
}

#[tokio::test]
async fn patch_landing_broadcasts_frame_to_room() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;

    // WS 客户端入房（同一令牌 = 模拟发起成员自己的实时频道连接：广播含发送方自身）
    let mut ws = ws_connect(
        &ctx.base,
        "/ws/space",
        json!({ "type": "hello", "spaceId": space_id, "token": a, "nickname": "爱丽丝", "color": "#ff0000", "deviceName": "A机" }),
    )
    .await;
    let ack = next_frame(&mut ws).await;
    assert_eq!(ack["type"], "hello-ack");

    let file = "广播.atlx";
    let (status, _) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a),
            json!({ "path": file, "content": canvas_doc("cv-1", "广播", json!([text_node("n1", 1.0)])).to_string() }),
        )
        .await;
    assert_eq!(status, 200);

    // HTTP 画布补丁落地 → 房间收到同形状帧 {type, file, patch}
    let patch = json!({ "id": "cv-1", "upsertNodes": [text_node("n2", 2.0)] });
    let (status, _) = ctx
        .post(&format!("/api/spaces/{space_id}/patches/canvas"), Some(&a), json!({ "path": file, "patch": patch }))
        .await;
    assert_eq!(status, 200);
    let mut frame = next_frame(&mut ws).await;
    for _ in 0..5 {
        if frame["type"] == "canvas-patch" {
            break;
        }
        frame = next_frame(&mut ws).await;
    }
    assert_eq!(frame["type"], "canvas-patch", "应收到画布补丁广播帧：{frame}");
    assert_eq!(frame["file"], file);
    assert_eq!(frame["patch"]["id"], "cv-1");
    assert_eq!(frame["patch"]["upsertNodes"].as_array().unwrap().len(), 1);
    assert_eq!(frame["patch"]["upsertNodes"][0]["id"], "n2");
    // 发起者有房间连接（同令牌）：落地帧回填其 peerId + landed 标记——客户端据此识别
    // 自声回声（跳过远端合入与撤销栈作废）
    assert_eq!(frame["peerId"], ack["peerId"], "落地帧应回填发起者 peerId");
    assert_eq!(frame["landed"], true);

    // 表格补丁同型（文件名与标题一致，无改名路径漂移）
    let tfile = "广播表.atb";
    let (status, _) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a),
            json!({ "path": tfile, "content": table_doc("tb-1", "广播表", json!([{ "id": "f1", "name": "名称", "type": "text" }]), json!([])).to_string() }),
        )
        .await;
    assert_eq!(status, 200);
    let tpatch = json!({ "id": "tb-1", "upsertRows": [ { "id": "r1", "values": { "f1": "一行" } } ] });
    let (status, _) = ctx
        .post(&format!("/api/spaces/{space_id}/patches/table"), Some(&a), json!({ "path": tfile, "patch": tpatch }))
        .await;
    assert_eq!(status, 200);
    let mut frame = next_frame(&mut ws).await;
    for _ in 0..5 {
        if frame["type"] == "table-patch" {
            break;
        }
        frame = next_frame(&mut ws).await;
    }
    assert_eq!(frame["type"], "table-patch", "应收到表格补丁广播帧：{frame}");
    assert_eq!(frame["file"], tfile);
    assert_eq!(frame["patch"]["id"], "tb-1");
}

/// 内容改名/移动落地 → 房间收到 renamed 帧（含发起者自身）：客户端据此把打开中的文件
/// 即时切到新路径，不再依赖滞后的文件树刷新（滞后感知会误判删除并静默关闭打开的文件）。
#[tokio::test]
async fn rename_landing_broadcasts_renamed_frame() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;

    let mut ws = ws_connect(
        &ctx.base,
        "/ws/space",
        json!({ "type": "hello", "spaceId": space_id, "token": a, "nickname": "爱丽丝", "color": "#ff0000", "deviceName": "A机" }),
    )
    .await;
    let ack = next_frame(&mut ws).await;
    assert_eq!(ack["type"], "hello-ack");

    let (status, _) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a),
            json!({ "path": "表格/旧名.atb", "content": "x" }),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = ctx
        .post(
            &format!("/api/spaces/{space_id}/rename"),
            Some(&a),
            json!({ "oldPath": "表格/旧名.atb", "newPath": "表格/新名.atb" }),
        )
        .await;
    assert_eq!(status, 200);

    let mut frame = next_frame(&mut ws).await;
    for _ in 0..5 {
        if frame["type"] == "renamed" {
            break;
        }
        frame = next_frame(&mut ws).await;
    }
    assert_eq!(frame["type"], "renamed", "应收到改名落地广播帧：{frame}");
    assert_eq!(frame["payload"]["oldPath"], "表格/旧名.atb");
    assert_eq!(frame["payload"]["newPath"], "表格/新名.atb");
}

/// 结构变更落地 → 房间收到 fs-changed 帧（含发起者自身）：客户端重拉整树刷新文件面板。
#[tokio::test]
async fn fs_landing_broadcasts_fs_changed_frame() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;

    let mut ws = ws_connect(
        &ctx.base,
        "/ws/space",
        json!({ "type": "hello", "spaceId": space_id, "token": a, "nickname": "爱丽丝", "color": "#ff0000", "deviceName": "A机" }),
    )
    .await;
    let ack = next_frame(&mut ws).await;
    assert_eq!(ack["type"], "hello-ack");

    let (status, _) = ctx
        .post(&format!("/api/spaces/{space_id}/folder"), Some(&a), json!({ "path": "新建目录" }))
        .await;
    assert_eq!(status, 200);

    let mut frame = next_frame(&mut ws).await;
    for _ in 0..5 {
        if frame["type"] == "fs-changed" {
            break;
        }
        frame = next_frame(&mut ws).await;
    }
    assert_eq!(frame["type"], "fs-changed", "应收到结构变更广播帧：{frame}");
    // 纯类型帧：无载荷字段（客户端直接重拉整树）
    assert_eq!(frame.as_object().map(|o| o.len()), Some(1));
}

/// 表格补丁 title 漂移（同目录改名）→ 先 renamed 帧后补丁帧：打开中文件先跟随换路，
/// 否则只收 table-patch（file=新路径）会被整帧丢弃，滞留旧路径后每次保存 404。
#[tokio::test]
async fn table_patch_title_drift_broadcasts_renamed_then_patch() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;

    let mut ws = ws_connect(
        &ctx.base,
        "/ws/space",
        json!({ "type": "hello", "spaceId": space_id, "token": a, "nickname": "爱丽丝", "color": "#ff0000", "deviceName": "A机" }),
    )
    .await;
    let ack = next_frame(&mut ws).await;
    assert_eq!(ack["type"], "hello-ack");

    let (status, _) = ctx
        .put(
            &format!("/api/spaces/{space_id}/file"),
            Some(&a),
            json!({ "path": "表.atb", "content": table_doc("tb-9", "旧名", json!([{ "id": "f1", "name": "名称", "type": "text" }]), json!([])).to_string() }),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = ctx
        .post(
            &format!("/api/spaces/{space_id}/patches/table"),
            Some(&a),
            json!({ "path": "表.atb", "patch": { "id": "tb-9", "title": "新名" } }),
        )
        .await;
    assert_eq!(status, 200);

    let mut frame = next_frame(&mut ws).await;
    for _ in 0..5 {
        if frame["type"] == "renamed" {
            break;
        }
        frame = next_frame(&mut ws).await;
    }
    assert_eq!(frame["type"], "renamed", "title 漂移应先广播 renamed 帧：{frame}");
    assert_eq!(frame["payload"]["oldPath"], "表.atb");
    assert_eq!(frame["payload"]["newPath"], "新名.atb");
    let mut frame = next_frame(&mut ws).await;
    for _ in 0..5 {
        if frame["type"] == "table-patch" {
            break;
        }
        frame = next_frame(&mut ws).await;
    }
    assert_eq!(frame["type"], "table-patch", "renamed 后应随补丁帧：{frame}");
    assert_eq!(frame["file"], "新名.atb");
    assert_eq!(frame["peerId"], ack["peerId"], "落地帧应回填发起者 peerId");
    assert_eq!(frame["landed"], true);
}

/// 表格/画布的历史记录随改名迁移 + 改名后继续记录（编辑→记录→改名→迁移→再编辑→再记录→聚合可见）。
#[tokio::test]
async fn table_and_canvas_history_follows_rename() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let author = json!({ "id": "dev-1", "name": "甲", "device": "dev-1" });
    let file_url = format!("/api/spaces/{space_id}/file");
    let record_url = format!("/api/spaces/{space_id}/history/record");
    let record = |file: String, content: String| {
        let ctx = &ctx;
        let a = a.clone();
        let url = record_url.clone();
        let author = author.clone();
        async move {
            ctx.post(
                &url,
                Some(&a),
                json!({
                    "kind": "table", "file": file, "content": content,
                    "action": "edit", "author": author, "coalesceEditMs": 0
                }),
            )
            .await
        }
    };

    let path_a = "表格/旧名.atb";
    let fields = json!([{ "id": "f1", "name": "名称", "type": "text" }]);
    let rows = json!([{ "id": "r1", "values": { "f1": "一" } }]);
    let (status, body) = ctx
        .put(
            &file_url,
            Some(&a),
            json!({ "path": path_a, "content": table_doc("tb-1", "旧名", fields, rows).to_string() }),
        )
        .await;
    assert_eq!(status, 200, "建表应成功：{body}");
    // 改名前两次编辑记录
    let (status, _) = record(path_a.to_string(), "v1".to_string()).await;
    assert_eq!(status, 200);
    let (status, _) = record(path_a.to_string(), "v2".to_string()).await;
    assert_eq!(status, 200);

    // 改名（客户端 renameTable 语义：title 已写入文件内容 → 文件名与 title 一致）
    let path_b = "表格/新名.atb";
    let (status, _) = ctx
        .post(
            &format!("/api/spaces/{space_id}/rename"),
            Some(&a),
            json!({ "oldPath": path_a, "newPath": path_b }),
        )
        .await;
    assert_eq!(status, 200);

    // 改名后继续编辑记录：新路径侧文件应包含迁移来的旧版本 + 新版本
    let (status, _) = record(path_b.to_string(), "v3".to_string()).await;
    assert_eq!(status, 200);
    let (_, agg) = ctx
        .get(&format!("/api/spaces/{space_id}/history/aggregate"), Some(&a), &[])
        .await;
    let entries = agg["entries"].as_array().unwrap();
    let table_entries: Vec<&Value> = entries.iter().filter(|e| e["file"] == path_b).collect();
    assert!(
        !table_entries.is_empty(),
        "改名后表格历史应随迁且新编辑可记录：{agg}"
    );
    assert!(
        !entries.iter().any(|e| e["file"] == path_a),
        "旧路径不应残留历史侧文件：{agg}"
    );

    // 画布同构抽查：改名后记录 + 聚合可见
    let canvas_a = "画布/画.atlx";
    let (status, _) = ctx
        .put(
            &file_url,
            Some(&a),
            json!({ "path": canvas_a, "content": canvas_doc("cv-1", "画", json!([])).to_string() }),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = ctx
        .post(
            &record_url,
            Some(&a),
            json!({
                "kind": "canvas", "file": canvas_a, "content": "c1",
                "action": "edit", "author": author, "coalesceEditMs": 0
            }),
        )
        .await;
    assert_eq!(status, 200);
    let canvas_b = "画布/新画.atlx";
    let (status, _) = ctx
        .post(
            &format!("/api/spaces/{space_id}/rename"),
            Some(&a),
            json!({ "oldPath": canvas_a, "newPath": canvas_b }),
        )
        .await;
    assert_eq!(status, 200);
    let (_, agg) = ctx
        .get(&format!("/api/spaces/{space_id}/history/aggregate"), Some(&a), &[])
        .await;
    assert!(
        agg["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["file"] == canvas_b),
        "画布改名后历史应随迁：{agg}"
    );
}

/// 团队 meta 写/删落地 → 房间收到 meta-changed 帧（含写入者自身，只带键名）；
/// user 层（meta/me）写不广播。
#[tokio::test]
async fn team_meta_landing_broadcasts_meta_changed_frame() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;

    let mut ws = ws_connect(
        &ctx.base,
        "/ws/space",
        json!({ "type": "hello", "spaceId": space_id, "token": a, "nickname": "爱丽丝", "color": "#ff0000", "deviceName": "A机" }),
    )
    .await;
    let ack = next_frame(&mut ws).await;
    assert_eq!(ack["type"], "hello-ack");

    // 团队层 PATCH 落地 → 房间收到 meta-changed（逐键一帧）
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&a), Some(json!({ "values": { "calendar": "{\"items\":[]}", "sort": "\"name-asc\"" } })), &[])
        .await;
    assert_eq!(status, 200);
    let mut seen: Vec<String> = Vec::new();
    for _ in 0..10 {
        let frame = next_frame(&mut ws).await;
        if frame["type"] == "meta-changed" {
            seen.push(frame["key"].as_str().unwrap().to_string());
            if seen.len() == 2 {
                break;
            }
        }
    }
    seen.sort();
    assert_eq!(seen, vec!["calendar".to_string(), "sort".to_string()], "应逐键收到 meta-changed 帧");

    // 团队层删单键 → 一帧 meta-changed
    let (status, _) = ctx
        .send(reqwest::Method::DELETE, &format!("/api/spaces/{space_id}/meta"), Some(&a), None, &[("key", "calendar")])
        .await;
    assert_eq!(status, 200);
    let mut frame = next_frame(&mut ws).await;
    for _ in 0..5 {
        if frame["type"] == "meta-changed" {
            break;
        }
        frame = next_frame(&mut ws).await;
    }
    assert_eq!(frame["type"], "meta-changed", "删除落地应广播 meta-changed：{frame}");
    assert_eq!(frame["key"], "calendar");

    // user 层写（meta/me）不广播
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta/me"), Some(&a), Some(json!({ "values": { "chat/messages/x": "m" } })), &[])
        .await;
    assert_eq!(status, 200);
    let quiet = tokio::time::timeout(std::time::Duration::from_millis(300), next_frame(&mut ws)).await;
    assert!(quiet.is_err(), "user 层写不应产生广播帧");
}

/// 改名边界：Windows 保留名净化（与客户端同口径）、同名异 id 拒绝覆盖、case-only 改名豁免。
#[tokio::test]
async fn rename_edges_reserved_name_id_conflict_and_case_only() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let put = |path: String, id: String, title: String| {
        let ctx = &ctx;
        let a = &a;
        let space_id = &space_id;
        async move {
            ctx.put(
                &format!("/api/spaces/{space_id}/file"),
                Some(a),
                json!({ "path": path, "content": canvas_doc(&id, &title, json!([])).to_string() }),
            )
            .await
        }
    };
    let patch_title = |path: String, id: String, title: String| {
        let ctx = &ctx;
        let a = &a;
        let url = format!("/api/spaces/{space_id}/patches/canvas");
        async move {
            ctx.post(&url, Some(a), json!({ "path": path, "patch": { "id": id, "title": title } }))
                .await
        }
    };

    // title = "con"（Windows 保留名）：落地文件名净化为 _CON.atlx，与客户端 sanitize 同口径
    //（保留名不能直接建文件，走 title 改名触发 sanitize）
    let (status, _) = put("画布/旧名.atlx".into(), "cv-con".into(), "旧名".into()).await;
    assert_eq!(status, 200);
    let (status, resp) = patch_title("画布/旧名.atlx".into(), "cv-con".into(), "CON".into()).await;
    assert_eq!(status, 200, "保留名补丁应成功：{resp}");
    assert_eq!(resp["file"], "画布/_CON.atlx", "保留名应加前缀净化：{resp}");

    // title 尾部的点原样保留：拼扩展名后点不再是文件尾，不落成「尾点._.atlx」
    let (status, _) = put("画布/尾点.atlx".into(), "cv-dot".into(), "尾点".into()).await;
    assert_eq!(status, 200);
    let (status, resp) = patch_title("画布/尾点.atlx".into(), "cv-dot".into(), "尾点.".into()).await;
    assert_eq!(status, 200, "尾点标题应成功：{resp}");
    assert_eq!(resp["file"], "画布/尾点..atlx", "尾点应保留，不得补 `_`：{resp}");

    // 同名异 id：乙改名撞上甲已占用的名称 → 409，不静默覆盖
    let (status, _) = put("画布/甲.atlx".into(), "cv-a".into(), "甲".into()).await;
    assert_eq!(status, 200);
    let (status, _) = put("画布/乙.atlx".into(), "cv-b".into(), "乙".into()).await;
    assert_eq!(status, 200);
    let (status, body) = patch_title("画布/乙.atlx".into(), "cv-b".into(), "甲".into()).await;
    assert_eq!(status, 409, "同名异 id 改名应 409：{body}");
    assert!(body["error"].as_str().unwrap().contains("名冲突"), "409 body 应说明名冲突：{body}");
    let doc = read_json(&ctx, &a, &space_id, "画布/甲.atlx").await;
    assert_eq!(doc["id"], "cv-a", "被撞名的既有画布不得被覆盖：{doc}");

    // case-only 改名（Case → case）：大小写不敏感文件系统上指向同一物理文件，豁免名冲突成功
    let (status, _) = put("画布/Case.atlx".into(), "cv-case".into(), "Case".into()).await;
    assert_eq!(status, 200);
    let (status, resp) = patch_title("画布/Case.atlx".into(), "cv-case".into(), "case".into()).await;
    assert_eq!(status, 200, "case-only 改名应成功（同一物理文件豁免）：{resp}");
    assert_eq!(resp["file"], "画布/case.atlx");
    let doc = read_json(&ctx, &a, &space_id, "画布/case.atlx").await;
    assert_eq!(doc["title"], "case");
    // 画布列表口径：同目录只剩一个物理文件（无同 id 双文件歧义）
    let (_, tree) = ctx.get(&format!("/api/spaces/{space_id}/tree"), Some(&a), &[]).await;
    let dir_node = tree
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["path"] == "画布")
        .expect("画布目录应在树中");
    let names: Vec<&str> = dir_node["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    let case_count = names.iter().filter(|n| n.eq_ignore_ascii_case("case.atlx")).count();
    assert_eq!(case_count, 1, "case-only 改名后应只有一个物理文件：{names:?}");
}

#[tokio::test]
async fn meta_single_key_read() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "alice", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };
    let b_token = {
        let (status, body) = ctx.post("/api/auth/login", None, json!({ "username": "bob", "password": "pass-123456" })).await;
        assert_eq!(status, 200);
        body["token"].as_str().unwrap().to_string()
    };

    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta"), Some(&a_token), Some(json!({ "values": { "theme": "dark", "sync": "on" } })), &[])
        .await;
    assert_eq!(status, 200);

    // 单键读：存在 → { value }
    let (status, r) = ctx.get(&format!("/api/spaces/{space_id}/meta"), Some(&b_token), &[("key", "theme")]).await;
    assert_eq!(status, 200);
    assert_eq!(r["value"], "dark", "单键读应返回 value 字段：{r}");
    // 不存在 → 404
    let (status, _) = ctx.get(&format!("/api/spaces/{space_id}/meta"), Some(&b_token), &[("key", "nope")]).await;
    assert_eq!(status, 404, "单键读不存在的键应 404");
    // 非法 key → 400（与写路径同口径）
    let (status, _) = ctx.get(&format!("/api/spaces/{space_id}/meta"), Some(&b_token), &[("key", "bad key")]).await;
    assert_eq!(status, 400, "单键读非法 key 应 400");

    // meta/me 同口径：写本人键后单键读回
    let (status, _) = ctx
        .send(reqwest::Method::PATCH, &format!("/api/spaces/{space_id}/meta/me"), Some(&b_token), Some(json!({ "values": { "mine": "yes" } })), &[])
        .await;
    assert_eq!(status, 200);
    let (status, r) = ctx.get(&format!("/api/spaces/{space_id}/meta/me"), Some(&b_token), &[("key", "mine")]).await;
    assert_eq!(status, 200);
    assert_eq!(r["value"], "yes");
    let (status, _) = ctx.get(&format!("/api/spaces/{space_id}/meta/me"), Some(&b_token), &[("key", "nope")]).await;
    assert_eq!(status, 404);

    // 不带 key 保持全量 {values}
    let (status, r) = ctx.get(&format!("/api/spaces/{space_id}/meta"), Some(&b_token), &[]).await;
    assert_eq!(status, 200);
    assert_eq!(r["values"]["theme"], "dark");
    assert_eq!(r["values"]["sync"], "on");
}

// ===== 二进制附件（base64 读写 / 保留目录）=====

#[tokio::test]
async fn binary_file_base64_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let url = format!("/api/spaces/{space_id}/file");

    // 混合字节：0x00 / 0xFF / PNG 魔数片段 / 中文 UTF-8
    let mut bytes: Vec<u8> = vec![0x00, 0xFF, 0x89, b'P', b'N', b'G', 0x0D, 0x0A];
    bytes.extend_from_slice("中文混合字节".as_bytes());
    bytes.push(0xFF);
    bytes.push(0x00);
    let encoded = B64.encode(&bytes);

    let (status, w) = ctx
        .put(&url, Some(&a), json!({ "path": "附件/图片.png", "content": encoded, "encoding": "base64" }))
        .await;
    assert_eq!(status, 200, "base64 写入应成功：{w}");
    assert!(w["updatedAt"].is_number());

    let (status, r) = ctx
        .get(&url, Some(&a), &[("path", "附件/图片.png"), ("encoding", "base64")])
        .await;
    assert_eq!(status, 200);
    assert_eq!(r["encoding"], "base64");
    assert!(r["updatedAt"].is_number());
    let decoded = B64.decode(r["content"].as_str().expect("content 须为字符串")).unwrap();
    assert_eq!(decoded, bytes, "base64 读写应逐字节一致");

    // 磁盘真相：落盘字节与写入字节逐字节一致
    let on_disk = std::fs::read(
        dir.path().join("spaces").join(&space_id).join("附件").join("图片.png"),
    )
    .unwrap();
    assert_eq!(on_disk, bytes);

    // 缺省读是文本读：非 UTF-8 字节 400 并提示改用 base64，不静默替换字节
    let (status, r) = ctx.get(&url, Some(&a), &[("path", "附件/图片.png")]).await;
    assert_eq!(status, 400, "缺省读遇非 UTF-8 字节应拒绝：{r}");
    assert!(
        r["error"].as_str().unwrap_or_default().contains("base64"),
        "错误须提示改用 base64 读：{r}"
    );
    // 纯 UTF-8 文本的缺省读形状不变（无 encoding 字段）
    let (status, _) = ctx
        .put(&url, Some(&a), json!({ "path": "附件/说明.txt", "content": "文本" }))
        .await;
    assert_eq!(status, 200);
    let (status, r) = ctx.get(&url, Some(&a), &[("path", "附件/说明.txt")]).await;
    assert_eq!(status, 200);
    assert!(r.get("encoding").is_none(), "缺省读不应带 encoding 字段：{r}");
    assert_eq!(r["content"], "文本");
    assert!(r["updatedAt"].is_number());

    // 非法 base64 / 未知编码 → 400，不静默
    let (status, body) = ctx
        .put(&url, Some(&a), json!({ "path": "坏.png", "content": "!!!不是base64!!!", "encoding": "base64" }))
        .await;
    assert_eq!(status, 400, "非法 base64 应 400：{body}");
    let (status, body) = ctx
        .put(&url, Some(&a), json!({ "path": "x.md", "content": "t", "encoding": "hex" }))
        .await;
    assert_eq!(status, 400, "写未知编码应 400：{body}");
    let (status, _) = ctx.get(&url, Some(&a), &[("path", "附件/图片.png"), ("encoding", "hex")]).await;
    assert_eq!(status, 400, "读未知编码应 400");
}

/// base64 写与文本写共用同一把路径锁：同路径并发混写不交叉损坏、限额按解码后字节。
#[tokio::test]
async fn base64_write_shares_path_lock_and_limit() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let url = format!("/api/spaces/{space_id}/file");
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());

    // 同路径 base64 写与文本写并发混发：最终内容 = 某一写者的完整内容（路径锁互斥，无交叉拼接）
    let file = "混发.bin";
    let text_payload = "文本写者完整内容-".repeat(40);
    let mut bin: Vec<u8> = vec![0x00, 0xFF];
    bin.extend_from_slice("二进制写者完整内容".as_bytes());
    let bin_b64 = B64.encode(&bin);
    let futs = (0..8u32).map(|i| {
        let ctx = &ctx;
        let a = &a;
        let url = &url;
        let text = format!("{}{}", text_payload, i);
        let bin_b64 = bin_b64.clone();
        async move {
            if i % 2 == 0 {
                ctx.put(url, Some(a), json!({ "path": file, "content": text })).await
            } else {
                ctx.put(url, Some(a), json!({ "path": file, "content": bin_b64, "encoding": "base64" })).await
            }
        }
    });
    for (status, body) in join_all(futs).await {
        assert_eq!(status, 200, "并发混写应全部成功：{body}");
    }
    let (_, r) = ctx.get(&url, Some(&a), &[("path", file), ("encoding", "base64")]).await;
    let final_bytes = B64.decode(r["content"].as_str().expect("content 须为字符串")).unwrap();
    let mut expected: HashSet<Vec<u8>> = (0..8u32)
        .step_by(2)
        .map(|i| format!("{}{}", text_payload, i).into_bytes())
        .collect();
    expected.insert(bin.clone());
    assert!(expected.contains(&final_bytes), "最终内容应为某一写者的完整内容（无交叉损坏）");

    // 限额按解码后字节生效：override 1KB，2048 字节二进制（base64 串约 2.7KB）被拒且消息明确
    let _override = SizeLimitOverride::set(Some(1024), None);
    let big = vec![0xABu8; 2048];
    let (status, body) = ctx
        .put(&url, Some(&a), json!({ "path": "超限.bin", "content": B64.encode(&big), "encoding": "base64" }))
        .await;
    assert_eq!(status, 400, "超限 base64 写应按解码后字节被拒：{body}");
    assert!(body["error"].as_str().unwrap().contains("文件过大"), "错误消息应明确：{body}");
    drop(_override);
    drop(_serial);
}

/// 保留目录：树 / glob / grep / 标签索引不出现；文件读写 API 正常可达（含 base64 二进制）。
#[tokio::test]
async fn reserved_media_dir_hidden_but_reachable() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let url = format!("/api/spaces/{space_id}/file");
    let media = atelyx_server::fsops::RESERVED_MEDIA_DIR;

    // 文本写与 base64 写进保留目录照常可达
    let (status, _) = ctx
        .put(&url, Some(&a), json!({ "path": format!("{media}/index.json"), "content": "{\"v\":1}" }))
        .await;
    assert_eq!(status, 200, "保留目录文本写应可达");
    let bin: Vec<u8> = vec![0x00, 0xFF, 0x89, b'P', b'N', b'G'];
    let (status, _) = ctx
        .put(&url, Some(&a), json!({ "path": format!("{media}/图片.png"), "content": B64.encode(&bin), "encoding": "base64" }))
        .await;
    assert_eq!(status, 200, "保留目录 base64 写应可达");
    let (status, _) = ctx
        .put(&url, Some(&a), json!({ "path": format!("{media}/标签.md"), "content": "#媒体\n#内部标签\n" }))
        .await;
    assert_eq!(status, 200);

    // 读写可达：二进制逐字节一致，文本原样回读
    let (status, r) = ctx
        .get(&url, Some(&a), &[("path", &format!("{media}/图片.png")), ("encoding", "base64")])
        .await;
    assert_eq!(status, 200);
    assert_eq!(B64.decode(r["content"].as_str().unwrap()).unwrap(), bin);
    let (status, r) = ctx.get(&url, Some(&a), &[("path", &format!("{media}/index.json"))]).await;
    assert_eq!(status, 200);
    assert_eq!(r["content"], "{\"v\":1}");

    // 树不出现
    let (status, tree) = ctx.get(&format!("/api/spaces/{space_id}/tree"), Some(&a), &[]).await;
    assert_eq!(status, 200);
    let tree_str = serde_json::to_string(&tree).unwrap();
    assert!(!tree_str.contains(media), "保留目录不进树：{tree_str}");

    // glob 不出现；显式指向保留目录被拒（与隐藏目录同口径）
    let (status, g) = ctx.post(&format!("/api/spaces/{space_id}/glob"), Some(&a), json!({ "pattern": "*.png" })).await;
    assert_eq!(status, 200);
    assert_eq!(g["total"], 0, "保留目录不进 glob：{g}");
    let (status, _) = ctx
        .post(&format!("/api/spaces/{space_id}/glob"), Some(&a), json!({ "pattern": "*.png", "path": media }))
        .await;
    assert_eq!(status, 400, "检索不可显式指向保留目录");

    // grep 不出现
    let (status, grep) = ctx
        .post(&format!("/api/spaces/{space_id}/grep"), Some(&a), json!({ "pattern": "内部标签" }))
        .await;
    assert_eq!(status, 200);
    assert_eq!(grep["total"], 0, "保留目录不进 grep：{grep}");

    // 标签索引不出现
    let (status, tags) = ctx.get(&format!("/api/spaces/{space_id}/tags"), Some(&a), &[]).await;
    assert_eq!(status, 200);
    assert!(
        !tags.as_array().unwrap().iter().any(|t| t["tag"] == "内部标签"),
        "保留目录不进标签索引：{tags}"
    );
}

/// 保留媒体目录枚举端点：递归列文件（name 相对查询前缀 + 字节大小）、空目录 / 不存在
/// 返回空 entries、穿越与普通内容路径 400、viewer 可读。
#[tokio::test]
async fn media_list_enumerates_reserved_dir_safely() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let (_, _, viewer) = add_viewer(&ctx, &space_id).await;
    let file_url = format!("/api/spaces/{space_id}/file");
    let url = format!("/api/spaces/{space_id}/media/list");
    let media = atelyx_server::fsops::RESERVED_MEDIA_DIR;

    // 造数据：保留目录根一个文件 + 子目录两层各一个文件（size = 内容字节数）+ 一个空目录
    for (path, content) in [
        (format!("{media}/top.bin"), "12345"),
        (format!("{media}/临时/inner.txt"), "xy"),
        (format!("{media}/临时/sub/deep.txt"), "abcdef"),
    ] {
        let (status, w) = ctx.put(&file_url, Some(&a), json!({ "path": path, "content": content })).await;
        assert_eq!(status, 200, "保留目录写应可达：{w}");
    }
    let (status, _) = ctx
        .post(&format!("/api/spaces/{space_id}/folder"), Some(&a), json!({ "path": format!("{media}/empty") }))
        .await;
    assert_eq!(status, 200);

    // 全量枚举：递归含子目录，只列文件不列目录，name 相对保留目录根
    let (status, body) = ctx.get(&url, Some(&a), &[]).await;
    assert_eq!(status, 200, "全量枚举应成功：{body}");
    let entries = body["entries"].as_array().unwrap();
    let find = |name: &str| {
        entries
            .iter()
            .find(|e| e["name"] == name)
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(find("top.bin")["size"], 5);
    assert_eq!(find("临时/inner.txt")["size"], 2);
    assert_eq!(find("临时/sub/deep.txt")["size"], 6);
    assert_eq!(entries.len(), 3, "只列文件不列目录：{entries:?}");

    // 带 path 枚举子目录：name 相对查询前缀
    let (status, body) = ctx.get(&url, Some(&a), &[("path", &format!("{media}/临时"))]).await;
    assert_eq!(status, 200, "子目录枚举应成功：{body}");
    let names: Vec<&str> = body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["inner.txt", "sub/deep.txt"]);

    // 空目录与不存在的路径 → 空 entries
    let (status, body) = ctx.get(&url, Some(&a), &[("path", &format!("{media}/empty"))]).await;
    assert_eq!(status, 200);
    assert_eq!(body["entries"].as_array().unwrap().len(), 0, "空目录应空 entries：{body}");
    let (status, body) = ctx.get(&url, Some(&a), &[("path", &format!("{media}/不存在"))]).await;
    assert_eq!(status, 200);
    assert_eq!(body["entries"].as_array().unwrap().len(), 0, "不存在的路径应空 entries：{body}");

    // 越界 path：穿越段 400
    let (status, body) = ctx.get(&url, Some(&a), &[("path", "../../notes/x")]).await;
    assert_eq!(status, 400, "穿越路径应 400：{body}");

    // 普通内容路径不可由此端点访问：存在的普通目录与文件、不存在的普通路径均 400
    let (status, _) = ctx
        .put(&file_url, Some(&a), json!({ "path": "笔记/普通.md", "content": "普通" }))
        .await;
    assert_eq!(status, 200);
    for p in ["笔记/普通.md", "笔记", "普通区"] {
        let (status, body) = ctx.get(&url, Some(&a), &[("path", p)]).await;
        assert_eq!(status, 400, "普通内容路径 {p} 应被拒：{body}");
    }
    // 保留目录名的相似前缀不误放行
    let (status, body) = ctx.get(&url, Some(&a), &[("path", &format!("{media}X/f"))]).await;
    assert_eq!(status, 400, "保留目录名相似前缀应被拒：{body}");

    // viewer 可读（与内容读一致）
    let (status, body) = ctx.get(&url, Some(&viewer), &[]).await;
    assert_eq!(status, 200, "viewer 应可枚举保留目录：{body}");
    assert_eq!(body["entries"].as_array().unwrap().len(), 3);

    // 非成员 403
    let (status, _) = ctx.get(&url, None, &[]).await;
    assert_eq!(status, 401);
}

// ===== CORS（跨源直连）=====

/// 跨源请求先发预检 OPTIONS：服务端必须 200 应答并放行
/// POST / content-type / authorization；实际跨源请求的响应须携带 allow-origin，
/// 否则浏览器引擎直接中断请求（Failed to fetch）。
#[tokio::test]
async fn cors_preflight_and_cross_origin_requests_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);

    // 预检：模拟跨源 origin + 实际请求形态（JSON 体 + Bearer 头）
    let pre = ctx
        .http
        .request(reqwest::Method::OPTIONS, format!("{}/api/auth/register", ctx.base))
        .header("Origin", "http://tauri.localhost")
        .header("Access-Control-Request-Method", "POST")
        .header("Access-Control-Request-Headers", "content-type, authorization")
        .send()
        .await
        .expect("预检请求失败");
    assert_eq!(pre.status(), 200, "预检必须 200 放行");
    let h = pre.headers();
    assert_eq!(h.get("access-control-allow-origin").and_then(|v| v.to_str().ok()), Some("*"));
    let methods = h.get("access-control-allow-methods").and_then(|v| v.to_str().ok()).unwrap_or("");
    assert!(methods == "*" || methods.split(',').any(|m| m.trim() == "POST"), "预检应放行 POST：{methods}");
    let allow = h
        .get("access-control-allow-headers")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(allow.contains("content-type"), "预检应放行 content-type：{allow}");
    assert!(allow.contains("authorization"), "预检应放行 authorization：{allow}");

    // 实际跨源请求：响应必须携带 allow-origin，否则浏览器引擎丢弃响应
    let res = ctx
        .http
        .post(format!("{}/api/auth/register", ctx.base))
        .header("Origin", "http://tauri.localhost")
        .json(&json!({ "username": "cors_user", "password": "pass-123456" }))
        .send()
        .await
        .expect("跨源注册请求失败");
    assert!(res.status().is_success(), "跨源注册应成功");
    assert_eq!(
        res.headers().get("access-control-allow-origin").and_then(|v| v.to_str().ok()),
        Some("*"),
        "实际响应应携带 allow-origin"
    );
}

// ===== 内置管理台（WebUI）与服务器管理员 =====

/// 管理台页面：`GET /` 返回完整 HTML（浏览器打开服务器地址即达）。
#[tokio::test]
async fn webui_page_served_at_root() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let (status, content_type, body) = ctx.get_page("/").await;
    assert_eq!(status, 200);
    assert!(content_type.starts_with("text/html"), "页面应按 HTML 返回：{content_type}");
    assert!(body.contains("<html"), "应返回完整页面文档");
}

/// 管理员认定：用户数组首位（最早注册者）。status 登录即可见并回报 isAdmin；
/// 管理员端点对首位放行、后来者与未登录拒绝。
#[tokio::test]
async fn first_registered_user_is_admin() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let a = register(&ctx, "alice").await;
    let b = register(&ctx, "bob").await;

    // status：登录可见；首个注册者即管理员
    let (status, body) = ctx.get("/api/server/status", Some(&a), &[]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["isAdmin"], true);
    assert!(!body["version"].as_str().unwrap().is_empty());
    assert!(body["startedAt"].is_number());
    assert!(body["onlineConnections"].is_number(), "在线连接数字段应存在：{body}");
    let (status, body) = ctx.get("/api/server/status", Some(&b), &[]).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["isAdmin"], false);
    let (status, _) = ctx.get("/api/server/status", None, &[]).await;
    assert_eq!(status, 401);

    // 全服用户列表：首位可读，含管理员标注与会话/空间计数；后来者与未登录拒绝
    let (status, users) = ctx.get("/api/admin/users", Some(&a), &[]).await;
    assert_eq!(status, 200, "{users}");
    let rows = users.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|u| u["username"] == "alice" && u["isAdmin"] == true));
    assert!(rows.iter().any(|u| u["username"] == "bob" && u["isAdmin"] == false));
    assert!(rows.iter().all(|u| u.get("passwordHash").is_none()), "不得泄露哈希字段：{rows:?}");
    let (status, _) = ctx.get("/api/admin/users", Some(&b), &[]).await;
    assert_eq!(status, 403);
    let (status, _) = ctx.get("/api/admin/users", None, &[]).await;
    assert_eq!(status, 401);
}

/// 管理员重置密码：参数与目标校验（过短 400 / 不存在 404 / 非管理员 403）；
/// 重置联动吊销目标用户全部会话，新密码可登录、旧密码不可用。
#[tokio::test]
async fn admin_reset_password_revokes_all_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let a = register(&ctx, "alice").await;
    let (status, reg) = ctx
        .post("/api/auth/register", None, json!({ "username": "bob", "password": "pass-123456" }))
        .await;
    assert_eq!(status, 200);
    let bob_id = reg["userId"].as_str().unwrap().to_string();
    let b1 = reg["token"].as_str().unwrap().to_string();
    let (status, login) = ctx
        .post("/api/auth/login", None, json!({ "username": "bob", "password": "pass-123456", "deviceName": "第二台" }))
        .await;
    assert_eq!(status, 200);
    let b2 = login["token"].as_str().unwrap().to_string();
    for t in [&b1, &b2] {
        let (status, _) = ctx.get("/api/auth/devices", Some(t), &[]).await;
        assert_eq!(status, 200, "重置前会话应有效");
    }

    // 参数与权限校验
    let (status, _) = ctx
        .post(&format!("/api/admin/users/{bob_id}/reset-password"), Some(&a), json!({ "newPassword": "123" }))
        .await;
    assert_eq!(status, 400, "过短密码应 400");
    let (status, _) = ctx
        .post(&format!("/api/admin/users/{bob_id}/reset-password"), Some(&a), json!({ "newPassword": "x".repeat(129) }))
        .await;
    assert_eq!(status, 400, "过长密码应 400");
    let (status, _) = ctx
        .post("/api/admin/users/no-such-user/reset-password", Some(&a), json!({ "newPassword": "new-pass-888" }))
        .await;
    assert_eq!(status, 404, "目标不存在应 404");
    let (status, _) = ctx
        .post(&format!("/api/admin/users/{bob_id}/reset-password"), Some(&b1), json!({ "newPassword": "new-pass-888" }))
        .await;
    assert_eq!(status, 403, "非管理员应 403");

    // 重置 → 全部旧会话失效，新密码可登录，旧密码不可用
    let (status, body) = ctx
        .post(&format!("/api/admin/users/{bob_id}/reset-password"), Some(&a), json!({ "newPassword": "new-pass-888" }))
        .await;
    assert_eq!(status, 200, "{body}");
    for t in [&b1, &b2] {
        let (status, _) = ctx.get("/api/auth/devices", Some(t), &[]).await;
        assert_eq!(status, 401, "重置密码后旧会话应失效");
    }
    let (status, body) = ctx
        .post("/api/auth/login", None, json!({ "username": "bob", "password": "new-pass-888" }))
        .await;
    assert_eq!(status, 200, "新密码应可登录：{body}");
    let (status, _) = ctx.post("/api/auth/login", None, json!({ "username": "bob", "password": "pass-123456" })).await;
    assert_eq!(status, 401, "旧密码应失效");
}

/// 管理员吊销某用户全部会话：返回吊销数，目标会话全部失效；非管理员 403、目标不存在 404。
#[tokio::test]
async fn admin_revoke_user_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let a = register(&ctx, "alice").await;
    let (status, reg) = ctx
        .post("/api/auth/register", None, json!({ "username": "bob", "password": "pass-123456" }))
        .await;
    assert_eq!(status, 200);
    let bob_id = reg["userId"].as_str().unwrap().to_string();
    let b1 = reg["token"].as_str().unwrap().to_string();
    let (status, login) = ctx
        .post("/api/auth/login", None, json!({ "username": "bob", "password": "pass-123456" }))
        .await;
    assert_eq!(status, 200);
    let b2 = login["token"].as_str().unwrap().to_string();

    let (status, _) = ctx.delete(&format!("/api/admin/users/{bob_id}/sessions"), Some(&b1)).await;
    assert_eq!(status, 403, "非管理员应 403");
    let (status, _) = ctx.delete("/api/admin/users/no-such-user/sessions", Some(&a)).await;
    assert_eq!(status, 404, "目标不存在应 404");

    let (status, body) = ctx.delete(&format!("/api/admin/users/{bob_id}/sessions"), Some(&a)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revoked"], 2, "应回报吊销数：{body}");
    for t in [&b1, &b2] {
        let (status, _) = ctx.get("/api/auth/devices", Some(t), &[]).await;
        assert_eq!(status, 401, "吊销后原会话应失效");
    }

    // 二次吊销幂等：无可吊销会话，revoked = 0
    let (status, body) = ctx.delete(&format!("/api/admin/users/{bob_id}/sessions"), Some(&a)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revoked"], 0, "二次吊销应幂等：{body}");
}

/// 管理员空间视图：全部空间 + 成员数 + 目录占用字节（含已写文件）；非管理员 403。
#[tokio::test]
async fn admin_spaces_list_all_with_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let b = login_as(&ctx, "bob").await;
    let (status, _) = ctx
        .put(&format!("/api/spaces/{space_id}/file"), Some(&a), json!({ "path": "方案.md", "content": "# 方案\n正文内容" }))
        .await;
    assert_eq!(status, 200);

    let (status, spaces) = ctx.get("/api/admin/spaces", Some(&a), &[]).await;
    assert_eq!(status, 200, "{spaces}");
    let rows = spaces.as_array().unwrap();
    assert_eq!(rows.len(), 1, "管理员应看到全服空间：{rows:?}");
    let row = &rows[0];
    assert_eq!(row["spaceId"], space_id);
    assert_eq!(row["memberCount"], 2);
    assert_eq!(row["ownerUsername"], "alice");
    assert!(row["sizeBytes"].as_u64().unwrap() > 0, "占用应含已写文件：{row}");
    assert!(!row["rootPath"].as_str().unwrap().is_empty());

    let (status, _) = ctx.get("/api/admin/spaces", Some(&b), &[]).await;
    assert_eq!(status, 403, "非管理员应 403");
    let (status, _) = ctx.get("/api/admin/spaces", None, &[]).await;
    assert_eq!(status, 401);
}

/// 服务日志端点：仅管理员可读（未登录 401 / 非管理员 403，实时流同口径）；
/// 级别参数非法即 400，limit 越界被夹取不报错。
#[tokio::test]
async fn admin_logs_endpoint_guards_access() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let a = register(&ctx, "alice").await;
    let b = register(&ctx, "bob").await;

    let (status, body) = ctx.get("/api/admin/logs", Some(&a), &[]).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["entries"].is_array(), "应返回日志窗口：{body}");
    assert!(body["latest"].is_u64() && body["first"].is_u64(), "应回报游标边界：{body}");

    let (status, body) = ctx.get("/api/admin/logs", Some(&a), &[("level", "warn")]).await;
    assert_eq!(status, 200, "合法级别应放行：{body}");
    let (status, body) = ctx.get("/api/admin/logs", Some(&a), &[("level", "verbose")]).await;
    assert_eq!(status, 400, "非法级别应 400：{body}");
    let (status, body) = ctx.get("/api/admin/logs", Some(&a), &[("limit", "0")]).await;
    assert_eq!(status, 200, "limit 越界应夹取而非报错：{body}");

    for path in ["/api/admin/logs", "/api/admin/logs/stream"] {
        let (status, _) = ctx.get(path, Some(&b), &[]).await;
        assert_eq!(status, 403, "{path} 非管理员应 403");
        let (status, _) = ctx.get(path, None, &[]).await;
        assert_eq!(status, 401, "{path} 未登录应 401");
    }
}

/// 服务日志采集与实时流：注册等操作产生的 tracing 事件可经窗口端点读回，
/// 实时流按 SSE 帧逐条下发（帧负载即日志条目）。
#[tokio::test]
async fn admin_logs_capture_and_stream() {
    ensure_log_capture();
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let a = register(&ctx, "alice").await;

    let (status, body) = ctx.get("/api/admin/logs", Some(&a), &[("level", "info")]).await;
    assert_eq!(status, 200, "{body}");
    let entries = body["entries"].as_array().unwrap();
    assert!(!entries.is_empty(), "应采集到服务端已产生的事件：{body}");
    let entry = &entries[entries.len() - 1];
    assert!(entry["seq"].as_u64().unwrap() > 0);
    assert!(entry["ts"].as_i64().unwrap() > 0);
    let level = entry["level"].as_str().unwrap();
    assert!(["info", "warn", "error"].contains(&level), "info 下限不应出现更低级别：{level}");
    assert!(!entry["message"].as_str().unwrap().is_empty());

    // 实时流：先建流，再触发一条日志，读取到对应 SSE 帧
    let resp = ctx
        .http
        .get(format!("{}/api/admin/logs/stream?level=info", ctx.base))
        .bearer_auth(&a)
        .send()
        .await
        .expect("连接日志流失败");
    assert_eq!(resp.status(), 200);
    let ctype = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default();
    assert!(ctype.starts_with("text/event-stream"), "应按 SSE 返回：{ctype}");
    let mut stream = resp.bytes_stream();
    let (status, _) = ctx.post("/api/spaces", Some(&a), json!({ "name": "日志流空间" })).await;
    assert_eq!(status, 200);

    let mut buf = String::new();
    let mut frame: Option<Value> = None;
    while frame.is_none() {
        let chunk = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("等待日志帧超时")
            .expect("日志流意外结束")
            .expect("日志流读取失败");
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(end) = buf.find("\n\n") {
            let raw = buf[..end].to_string();
            buf = buf[end + 2..].to_string();
            // 只认 data 帧（keep-alive 是注释帧，首个完整帧之前的半截帧解析失败即跳过）
            if let Some(rest) = raw.strip_prefix("data:") {
                if let Ok(v) = serde_json::from_str::<Value>(rest.trim()) {
                    frame = Some(v);
                    break;
                }
            }
        }
    }
    let frame = frame.unwrap();
    assert!(frame["seq"].as_u64().unwrap() > 0, "帧应带序号：{frame}");
    assert!(!frame["message"].as_str().unwrap().is_empty(), "帧应带消息：{frame}");
}

/// 采集层挂在进程级订阅器上：日志事件默认被丢弃，测试里挂一次才能验证采集与流式下发。
fn ensure_log_capture() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        let _ = tracing_subscriber::registry().with(atelyx_server::logs::layer()).try_init();
    });
}

/// 管理台页面安全响应头：CSP 最小集 + nosniff + DENY + no-referrer。
#[tokio::test]
async fn webui_page_sends_security_headers() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let resp = ctx.http.get(format!("{}/", ctx.base)).send().await.expect("请求失败");
    let h = resp.headers();
    let csp = h.get("content-security-policy").and_then(|v| v.to_str().ok()).unwrap_or_default();
    assert!(csp.contains("default-src 'none'"), "CSP 应含 default-src 'none'：{csp}");
    assert!(csp.contains("frame-ancestors 'none'"), "CSP 应禁被嵌入：{csp}");
    assert!(csp.contains("connect-src 'self'"), "CSP 应限接口直连：{csp}");
    assert_eq!(h.get("x-content-type-options").and_then(|v| v.to_str().ok()), Some("nosniff"));
    assert_eq!(h.get("x-frame-options").and_then(|v| v.to_str().ok()), Some("DENY"));
    assert_eq!(h.get("referrer-policy").and_then(|v| v.to_str().ok()), Some("no-referrer"));
}

/// 邀请码有效时长边界：0 / 负数 / 超上限 / 客户端典型溢出量级 400，边界值 1 与 87600 放行。
#[tokio::test]
async fn invite_duration_range_validated() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let url = format!("/api/spaces/{space_id}/invites");
    for hours in [0i64, -5, 87_601, 9_000_000_000_000_000] {
        let (status, body) = ctx.post(&url, Some(&a), json!({ "role": "viewer", "expiresInHours": hours })).await;
        assert_eq!(status, 400, "非法时长 {hours} 应 400：{body}");
    }
    for hours in [1i64, 87_600] {
        let (status, body) = ctx.post(&url, Some(&a), json!({ "role": "viewer", "expiresInHours": hours })).await;
        assert_eq!(status, 200, "边界时长 {hours} 应放行：{body}");
    }
}

/// 吊销会话踢实时连接：已建立的 `/ws/space` 连接在其所属会话被吊销后收到失效
/// error 帧并被断开（管理台重置密码 / 吊销会话共用同一踢连接机制）。
#[tokio::test]
async fn session_revocation_kicks_live_ws_connections() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await; // 首位注册者 = 管理员
    let b = login_as(&ctx, "bob").await;
    let (_, users) = ctx.get("/api/admin/users", Some(&a), &[]).await;
    let bob_id = users
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == "bob")
        .expect("用户列表应含 bob")["userId"]
        .as_str()
        .unwrap()
        .to_string();

    let mut b_ws = ws_connect(
        &ctx.base,
        "/ws/space",
        json!({ "type": "hello", "spaceId": space_id, "token": b, "nickname": "鲍勃", "color": "#00ff00", "deviceName": "B机" }),
    )
    .await;
    let ack = next_frame(&mut b_ws).await;
    assert_eq!(ack["type"], "hello-ack", "{ack}");

    // 吊销 bob 全部会话 → 在途 WS 连接收到失效帧后断开（先排掉入房触发的 peers 快照）
    let (status, body) = ctx.delete(&format!("/api/admin/users/{bob_id}/sessions"), Some(&a)).await;
    assert_eq!(status, 200, "{body}");
    let mut kicked = None;
    for _ in 0..10 {
        let f = next_frame(&mut b_ws).await;
        if f["type"] == "peers" {
            // peers 快照不得携带所属会话 id（仅服务端踢连接用，不外泄）
            assert!(
                f["peers"].as_array().unwrap().iter().all(|p| p.get("sessionId").is_none()),
                "peers 帧不应含 sessionId：{f}"
            );
            continue;
        }
        if f["type"] == "error" {
            kicked = Some(f);
            break;
        }
    }
    let frame = kicked.expect("被吊销会话的连接应收到失效 error 帧");
    assert!(frame["message"].as_str().unwrap().contains("登录状态已失效"), "{frame}");
    let mut closed = false;
    for _ in 0..3 {
        match tokio::time::timeout(Duration::from_secs(5), b_ws.next()).await {
            Ok(None) => { closed = true; break; }
            Ok(Some(Ok(Message::Close(_)))) => { closed = true; break; }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) => { closed = true; break; }
            Err(_) => break,
        }
    }
    assert!(closed, "被吊销会话的连接应被断开");

    // 已吊销会话的令牌重连必须被拒（会话已删时鉴权层回「无效令牌」；鉴权与入房之间
    // 被吊销的窄窗口由入房回查回「登录状态已失效」——两层取决于时序，只锁最终语义）
    let mut rejoin = ws_connect(
        &ctx.base,
        "/ws/space",
        json!({ "type": "hello", "spaceId": space_id, "token": b, "nickname": "鲍勃", "color": "#00ff00", "deviceName": "B机" }),
    )
    .await;
    let first = next_frame(&mut rejoin).await;
    assert_eq!(first["type"], "error", "已吊销会话重连应被拒：{first}");
    let mut closed = false;
    for _ in 0..3 {
        match tokio::time::timeout(Duration::from_secs(5), rejoin.next()).await {
            Ok(None) => { closed = true; break; }
            Ok(Some(Ok(Message::Close(_)))) => { closed = true; break; }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) => { closed = true; break; }
            Err(_) => break,
        }
    }
    assert!(closed, "已吊销会话的重连应被断开");
}

#[tokio::test]
async fn removed_member_ws_kicked_and_rejoin_rejected() {
    // 成员资格只在入房时校验：移除成员必须同时踢掉其已建立的实时连接，
    // 否则其继续接收房间内的笔记同步/补丁广播（含笔记正文），也可继续向房间注入帧
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let b = login_as(&ctx, "bob").await;

    let (status, members) = ctx.get(&format!("/api/spaces/{space_id}/members"), Some(&a), &[]).await;
    assert_eq!(status, 200, "{members}");
    let bob_id = members
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["username"] == "bob")
        .expect("名册应含 bob")["userId"]
        .as_str()
        .unwrap()
        .to_string();

    let mut b_ws = ws_connect(
        &ctx.base,
        "/ws/space",
        json!({ "type": "hello", "spaceId": space_id, "token": b, "nickname": "鲍勃", "color": "#00ff00", "deviceName": "B机" }),
    )
    .await;
    let ack = next_frame(&mut b_ws).await;
    assert_eq!(ack["type"], "hello-ack", "{ack}");

    let (status, body) = ctx.delete(&format!("/api/spaces/{space_id}/members/{bob_id}"), Some(&a)).await;
    assert_eq!(status, 200, "{body}");

    // 被移除者收到失效帧（文案区分于会话吊销）后连接断开
    let mut kicked = None;
    for _ in 0..10 {
        let f = next_frame(&mut b_ws).await;
        if f["type"] == "peers" {
            continue;
        }
        if f["type"] == "error" {
            kicked = Some(f);
            break;
        }
    }
    let frame = kicked.expect("被移除成员的连接应收到失效 error 帧");
    assert!(frame["message"].as_str().unwrap().contains("不在该空间"), "{frame}");
    let mut closed = false;
    for _ in 0..3 {
        match tokio::time::timeout(Duration::from_secs(5), b_ws.next()).await {
            Ok(None) => { closed = true; break; }
            Ok(Some(Ok(Message::Close(_)))) => { closed = true; break; }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) => { closed = true; break; }
            Err(_) => break,
        }
    }
    assert!(closed, "被移除成员的连接应被断开");

    // 账号令牌仍有效（未吊销会话），但重连因成员校验失败被拒
    let mut rejoin = ws_connect(
        &ctx.base,
        "/ws/space",
        json!({ "type": "hello", "spaceId": space_id, "token": b, "nickname": "鲍勃", "color": "#00ff00", "deviceName": "B机" }),
    )
    .await;
    let first = next_frame(&mut rejoin).await;
    assert_eq!(first["type"], "error", "被移除成员重连应被拒：{first}");
    assert!(first["message"].as_str().unwrap().contains("不是该空间成员"), "{first}");
}

// ===== 插件消息通道（二进制直传 + seq 可靠补投） =====

/// 按客户端上行格式编码二进制插件帧（kind=1，seq/sender 置 0，可选定向目标）。
fn client_plugin_binary(channel: &str, payload: &[u8], target: Option<u64>) -> Vec<u8> {
    let name = channel.as_bytes();
    let mut out = Vec::with_capacity(4 + name.len() + 16 + payload.len());
    out.push(1u8);
    out.push(if target.is_some() { 0b1 } else { 0 });
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(&0u64.to_le_bytes()); // seq：服务端分配
    if let Some(t) = target {
        out.extend_from_slice(&t.to_le_bytes());
    }
    out.extend_from_slice(&0u64.to_le_bytes()); // senderPeerId：服务端回填
    out.extend_from_slice(payload);
    out
}

/// 读下一帧，跳过无关帧（peers/pong 等）直到指定 type。
async fn next_frame_of(ws: &mut WsStream, kind: &str) -> Value {
    for _ in 0..20 {
        let frame = next_frame(ws).await;
        if frame["type"] == kind {
            return frame;
        }
    }
    panic!("等待 {kind} 帧超时");
}

/// 读下一帧并按服务端下行二进制插件帧布局解析（kind=1，不带定向目标）。
async fn next_binary_plugin_frame(ws: &mut WsStream) -> (String, Vec<u8>, u64, u64) {
    for _ in 0..20 {
        let raw = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("等待二进制帧超时")
            .expect("流结束")
            .expect("帧错误");
        let data = match raw {
            Message::Binary(data) => data,
            _ => continue,
        };
        assert_eq!(data[0], 1, "二进制插件帧 kind 应为 1");
        let name_len = u16::from_le_bytes([data[2], data[3]]) as usize;
        let channel = String::from_utf8(data[4..4 + name_len].to_vec()).unwrap();
        let seq = u64::from_le_bytes(data[4 + name_len..12 + name_len].try_into().unwrap());
        let sender = u64::from_le_bytes(data[12 + name_len..20 + name_len].try_into().unwrap());
        return (channel, data[20 + name_len..].to_vec(), seq, sender);
    }
    panic!("等待二进制插件帧超时");
}

#[tokio::test]
async fn ws_plugin_msg_binary_and_reliable_replay() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let a_token = register(&ctx, "alice").await;
    let (_, body) = ctx.post("/api/spaces", Some(&a_token), json!({ "name": "项目空间" })).await;
    let space_id = body["spaceId"].as_str().unwrap().to_string();
    let (_, invite) = ctx
        .post(&format!("/api/spaces/{space_id}/invites"), Some(&a_token), json!({ "role": "editor" }))
        .await;
    let code = invite["code"].as_str().unwrap().to_string();
    let b_token = register(&ctx, "bob").await;
    ctx.post("/api/invites/accept", Some(&b_token), json!({ "code": code })).await;
    let mut a = ws_connect(&ctx.base, "/ws/space", json!({ "type": "hello", "spaceId": space_id, "token": a_token, "nickname": "爱丽丝" })).await;
    let ack = next_frame(&mut a).await;
    assert_eq!(ack["type"], "hello-ack");
    let a_peer = ack["peerId"].as_u64().unwrap();
    let mut b = ws_connect(&ctx.base, "/ws/space", json!({ "type": "hello", "spaceId": space_id, "token": b_token, "nickname": "鲍勃" })).await;
    let ack_b = next_frame(&mut b).await;
    assert_eq!(ack_b["type"], "hello-ack");
    let b_peer = ack_b["peerId"].as_u64().unwrap();

    // JSON 广播：B 收到的转发帧带房间级 seq（从 1 起单调）与发送方 peerId
    a.send(Message::text(json!({ "type": "plugin-msg", "channel": "com.a:ch", "payload": { "n": 1 } }).to_string())).await.unwrap();
    let msg = next_frame_of(&mut b, "plugin-msg").await;
    assert_eq!(msg["peerId"], a_peer);
    assert_eq!(msg["channel"], "com.a:ch");
    assert_eq!(msg["payload"], json!({ "n": 1 }));
    assert_eq!(msg["seq"], 1);
    // 广播不含发送方：给 A 回一条同序号回执，供其推进序号
    let ack_a = next_frame_of(&mut a, "plugin-msg-ack").await;
    assert_eq!(ack_a["seq"], 1);

    // 二进制广播：载荷原样还原，seq 递进，sender 回填
    let payload: Vec<u8> = (0u8..=255).collect();
    a.send(Message::Binary(client_plugin_binary("com.a:bin", &payload, None))).await.unwrap();
    let (channel, got, seq, sender) = next_binary_plugin_frame(&mut b).await;
    assert_eq!(channel, "com.a:bin");
    assert_eq!(got, payload, "二进制载荷往返无损");
    assert_eq!(seq, 2);
    assert_eq!(sender, a_peer);
    // 二进制广播与 JSON 同口径回执发送方
    let ack_bin = next_frame_of(&mut a, "plugin-msg-ack").await;
    assert_eq!(ack_bin["seq"], 2);

    // 定向单播（JSON 与二进制）：只发目标 peer；单播帧不携带房间级 seq
    a.send(Message::text(json!({ "type": "plugin-msg", "channel": "com.a:ch", "payload": "hi", "targetPeerId": b_peer }).to_string())).await.unwrap();
    let unicast = next_frame_of(&mut b, "plugin-msg").await;
    assert_eq!(unicast["payload"], "hi");
    assert!(unicast.get("seq").is_none(), "单播帧不占房间序号");
    a.send(Message::Binary(client_plugin_binary("com.a:bin", &[7u8], Some(b_peer)))).await.unwrap();
    let (_, got, seq, sender) = next_binary_plugin_frame(&mut b).await;
    assert_eq!(got, vec![7u8]);
    assert_eq!(seq, 0, "单播二进制帧 seq 置 0");
    assert_eq!(sender, a_peer);

    // 断线重连补投：B 离线期间 A 再广播两条（seq 3、4），B 重连后按 after=2 补齐且按序到达
    drop(b);
    a.send(Message::text(json!({ "type": "plugin-msg", "channel": "com.a:ch", "payload": { "n": 3 } }).to_string())).await.unwrap();
    a.send(Message::Binary(client_plugin_binary("com.a:bin", &[1, 2, 3], None))).await.unwrap();
    // 等 B 旧连接离场（离场不影响已分配的 seq：广播帧恒入缓存）
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut b2 = ws_connect(&ctx.base, "/ws/space", json!({ "type": "hello", "spaceId": space_id, "token": b_token, "nickname": "鲍勃2" })).await;
    let ack_re = next_frame(&mut b2).await;
    assert_eq!(ack_re["type"], "hello-ack");
    assert_eq!(ack_re["pluginSeq"], 4, "序号头 = B 离线期间已推进的房间序号");
    b2.send(Message::text(json!({ "type": "plugin-replay", "after": 2 }).to_string())).await.unwrap();
    let replay_json = next_frame_of(&mut b2, "plugin-msg").await;
    assert_eq!(replay_json["seq"], 3);
    assert_eq!(replay_json["payload"], json!({ "n": 3 }));
    let (_, replay_payload, replay_seq, _) = next_binary_plugin_frame(&mut b2).await;
    assert_eq!(replay_seq, 4);
    assert_eq!(replay_payload, vec![1, 2, 3]);

    // 补投不回放请求者自己的帧：A 请求全量补投后收到的第一条广播是 B 的直播帧
    a.send(Message::text(json!({ "type": "plugin-replay", "after": 0 }).to_string())).await.unwrap();
    b2.send(Message::text(json!({ "type": "plugin-msg", "channel": "com.b:ch", "payload": { "n": 5 } }).to_string())).await.unwrap();
    let live = next_frame_of(&mut a, "plugin-msg").await;
    assert_eq!(live["seq"], 5, "缓存里 A 自己的帧不回放给 A");
    assert_eq!(live["peerId"], ack_re["peerId"]);
}

/// 瞬时通道：按房间转发（不含自己）、不占房间插件序号、支持定向单播；关闭握手有应答。
#[tokio::test]
async fn ws_ephemeral_forwarding_and_close_handshake() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let a_token = register(&ctx, "alice").await;
    let (_, body) = ctx.post("/api/spaces", Some(&a_token), json!({ "name": "项目空间" })).await;
    let space_id = body["spaceId"].as_str().unwrap().to_string();
    let (_, invite) = ctx
        .post(&format!("/api/spaces/{space_id}/invites"), Some(&a_token), json!({ "role": "editor" }))
        .await;
    let code = invite["code"].as_str().unwrap().to_string();
    let b_token = register(&ctx, "bob").await;
    ctx.post("/api/invites/accept", Some(&b_token), json!({ "code": code })).await;
    let mut a = ws_connect(&ctx.base, "/ws/space", json!({ "type": "hello", "spaceId": space_id, "token": a_token, "nickname": "爱丽丝" })).await;
    let ack = next_frame(&mut a).await;
    let a_peer = ack["peerId"].as_u64().unwrap();
    let mut b = ws_connect(&ctx.base, "/ws/space", json!({ "type": "hello", "spaceId": space_id, "token": b_token, "nickname": "鲍勃" })).await;
    let ack_b = next_frame(&mut b).await;
    let b_peer = ack_b["peerId"].as_u64().unwrap();

    // 广播：B 收到转发帧（回填发送方 peerId），不带房间序号
    a.send(Message::text(json!({
        "type": "ephemeral", "channel": "host.table",
        "payload": { "clientId": 7, "clock": 1, "state": { "v": 1 } },
    }).to_string())).await.unwrap();
    let got = next_frame_of(&mut b, "ephemeral").await;
    assert_eq!(got["peerId"], a_peer);
    assert_eq!(got["channel"], "host.table");
    assert_eq!(got["payload"], json!({ "clientId": 7, "clock": 1, "state": { "v": 1 } }));
    assert!(got.get("seq").is_none(), "瞬时帧不占房间序号");

    // 不占序号：随后一条插件广播的序号仍是 1
    a.send(Message::text(json!({ "type": "plugin-msg", "channel": "com.a:ch", "payload": { "n": 1 } }).to_string())).await.unwrap();
    assert_eq!(next_frame_of(&mut b, "plugin-msg").await["seq"], 1);
    assert_eq!(next_frame_of(&mut a, "plugin-msg-ack").await["seq"], 1);

    // 定向单播：只到目标连接
    a.send(Message::text(json!({
        "type": "ephemeral", "channel": "host.table", "payload": { "clientId": 8 }, "targetPeerId": b_peer,
    }).to_string())).await.unwrap();
    let unicast = next_frame_of(&mut b, "ephemeral").await;
    assert_eq!(unicast["peerId"], a_peer);
    assert_eq!(unicast["payload"], json!({ "clientId": 8 }));

    // 空通道名与超长通道名都不转发：随后一条合法帧作为分界，B 先收到的必须是它
    a.send(Message::text(json!({ "type": "ephemeral", "channel": "", "payload": {} }).to_string())).await.unwrap();
    a.send(Message::text(json!({
        "type": "ephemeral", "channel": "h".repeat(257), "payload": {},
    }).to_string())).await.unwrap();
    a.send(Message::text(json!({
        "type": "ephemeral", "channel": "host.table", "payload": { "clientId": 9 },
    }).to_string())).await.unwrap();
    let after = next_frame_of(&mut b, "ephemeral").await;
    assert_eq!(after["payload"], json!({ "clientId": 9 }), "被拒的帧不得转发");

    // 关闭握手：客户端发 Close，服务端必须回应答后断开（未回应答即 EOF 视为失败）
    a.send(Message::Close(None)).await.unwrap();
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), a.next())
            .await
            .expect("等待关闭应答超时");
        match frame {
            Some(Ok(Message::Close(_))) => break,
            Some(Ok(Message::Text(text))) => {
                let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                assert_ne!(value["type"], "error", "正常关闭不应触发错误帧");
            }
            Some(Ok(_)) => continue,
            Some(Err(e)) => panic!("关闭握手异常：{e}"),
            None => panic!("服务端未回应 Close 就断开"),
        }
    }
}

/// 树默认过滤隐藏项；`includeHidden=1` 放行 `.` 开头条目（原子写残留 `.tmp` 仍不出现）。
#[tokio::test]
async fn tree_include_hidden_lists_dot_entries_but_not_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let url = format!("/api/spaces/{space_id}/file");
    for path in [".hidden/secret.md", "visible.md", "pending.tmp"] {
        let (status, _) = ctx.put(&url, Some(&a), json!({ "path": path, "content": "x" })).await;
        assert_eq!(status, 200, "写入应成功：{path}");
    }
    let (status, tree) = ctx.get(&format!("/api/spaces/{space_id}/tree"), Some(&a), &[]).await;
    assert_eq!(status, 200);
    let text = tree.to_string();
    assert!(!text.contains(".hidden"), "默认树过滤隐藏项：{text}");
    assert!(!text.contains("pending.tmp"), "默认树过滤原子写残留：{text}");
    assert!(text.contains("visible.md"), "普通条目恒可见：{text}");

    let (status, tree) = ctx
        .get(&format!("/api/spaces/{space_id}/tree"), Some(&a), &[("includeHidden", "1")])
        .await;
    assert_eq!(status, 200);
    let text = tree.to_string();
    assert!(text.contains(".hidden") && text.contains("secret.md"), "隐藏目录应列出：{text}");
    assert!(!text.contains("pending.tmp"), ".tmp 残留不进树：{text}");
}

/// 树查询的 `includeHidden` 只认 1/true/0/false；`dir` 限定子树；`stat` 按文件判存在性。
#[tokio::test]
async fn tree_scope_and_stat_path() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let url = format!("/api/spaces/{space_id}/file");
    for path in [".hidden/secret.md", "sub/a.md", "other.md"] {
        let (status, _) = ctx.put(&url, Some(&a), json!({ "path": path, "content": "x" })).await;
        assert_eq!(status, 200, "写入应成功：{path}");
    }

    let (status, tree) = ctx
        .get(&format!("/api/spaces/{space_id}/tree"), Some(&a), &[("includeHidden", "0")])
        .await;
    assert_eq!(status, 200);
    assert!(!tree.to_string().contains(".hidden"), "includeHidden=0 仍过滤隐藏项");

    let (status, _) = ctx
        .get(&format!("/api/spaces/{space_id}/tree"), Some(&a), &[("includeHidden", "maybe")])
        .await;
    assert_eq!(status, 400, "非法布尔值应拒绝");

    let (status, tree) = ctx
        .get(
            &format!("/api/spaces/{space_id}/tree"),
            Some(&a),
            &[("includeHidden", "true"), ("dir", "sub")],
        )
        .await;
    assert_eq!(status, 200);
    let text = tree.to_string();
    assert!(text.contains("a.md"), "子树条目应列出：{text}");
    assert!(!text.contains("other.md"), "子树之外不得出现：{text}");

    for (path, expected) in [("other.md", true), ("missing.md", false), ("sub", false)] {
        let (status, body) = ctx
            .get(
                &format!("/api/spaces/{space_id}/stat"),
                Some(&a),
                &[("path", path)],
            )
            .await;
        assert_eq!(status, 200, "stat 应成功：{path}");
        assert_eq!(body["exists"], expected, "stat 判定错误：{path}");
    }
    let (status, _) = ctx
        .get(
            &format!("/api/spaces/{space_id}/stat"),
            Some(&a),
            &[("path", "../escape.md")],
        )
        .await;
    assert_eq!(status, 400, "越界路径应拒绝");
}


#[tokio::test]
async fn write_file_conditional_version_conflicts_instead_of_overwriting() {
    // 两端基于同一祖先并发写：后到的一方拿到 409 而不是整文覆盖（条件写 If-Match）
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx::new(spawn_server(dir.path()).await);
    let space_id = setup_two_members(&ctx, "alice", "bob").await;
    let a = login_as(&ctx, "alice").await;
    let file_url = format!("/api/spaces/{space_id}/file");
    let read_url = format!("/api/spaces/{space_id}/file?path={}", "并发.md");

    let (status, _) = ctx
        .put(&file_url, Some(&a), json!({ "path": "并发.md", "content": "v1" }))
        .await;
    assert_eq!(status, 200);

    let (status, body) = ctx.get(&read_url, Some(&a), &[]).await;
    assert_eq!(status, 200);
    let version = body["version"].as_str().expect("读回执应带内容版本").to_string();
    assert_eq!(body["content"], "v1");

    // 读到写之间另一笔落盘：旧版本条件写必须冲突，且不覆盖对方内容
    let (status, _) = ctx
        .put(&file_url, Some(&a), json!({ "path": "并发.md", "content": "v2" }))
        .await;
    assert_eq!(status, 200);
    let (status, body) = ctx
        .put(
            &file_url,
            Some(&a),
            json!({ "path": "并发.md", "content": "v1-旧", "ifMatch": version }),
        )
        .await;
    assert_eq!(status, 409, "旧版本条件写应冲突：{body}");
    let (_, body) = ctx.get(&read_url, Some(&a), &[]).await;
    assert_eq!(body["content"], "v2", "冲突写不得覆盖对方内容");

    // 最新版本条件写成功
    let version = body["version"].as_str().unwrap().to_string();
    let (status, _) = ctx
        .put(
            &file_url,
            Some(&a),
            json!({ "path": "并发.md", "content": "v3", "ifMatch": version }),
        )
        .await;
    assert_eq!(status, 200);
    let (_, body) = ctx.get(&read_url, Some(&a), &[]).await;
    assert_eq!(body["content"], "v3");

    // 期待不存在的条件写撞上已存在文件：409（不静默覆盖）
    let (status, _) = ctx
        .put(&file_url, Some(&a), json!({ "path": "并发.md", "content": "v4", "ifMatch": "" }))
        .await;
    assert_eq!(status, 409);
    // 不带版本的请求保持最后写入者胜（未升级客户端兼容）
    let (status, _) = ctx
        .put(&file_url, Some(&a), json!({ "path": "并发.md", "content": "v5" }))
        .await;
    assert_eq!(status, 200);
}
