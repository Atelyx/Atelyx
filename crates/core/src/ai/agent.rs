//! Agent 循环运行时：run 是并发单位——同一会话至多一个活跃 run，多会话可并行。
//! 会话变更先经 commit 落真源（模型可见即已记录），再以 `RunEvent` 通知编排方。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::watch;

use crate::ai::{PENDING_RUN_ID_PREFIX};
use crate::ai::session::{AppendBatch, CommitBatch, PatchEntry, SessionStore};
use crate::ai::stream::{
    LlmMessage, ReasoningEffort, RetryBudget, RetryPolicy, RetryWait, StopReason, StreamError,
    StreamEvent, StreamRequest, ToolCall, ToolDecl,
};
use crate::ai::tools::{builtin_tools, resolve_image_attachments, SearchConfig, ToolCtx};

/// 工具并行段上限（同一 parallel_safe 段内最多同时执行的工具数）。
const MAX_PARALLEL_TOOLS: usize = 10;

fn now_ms() -> i64 {
    crate::time::now_ms()
}

fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// 一次 run 的完整配置（供应商路由、模型、Agent 名册、工具环境）。
/// 由调用方（壳 / 插件服务面）从仓库 AI 设置解析后传入，本模块不做配置读取。
#[derive(Clone)]
pub struct RunConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// 系统提示词（Agent 提示词 + 提示词标记注入后的最终文本；None = 无 system）。
    pub system_prompt: Option<String>,
    /// 本次 run 使用的 Agent 身份（历史署名 / 在场展示）。
    pub agent: crate::ai::edit_host::AiIdentity,
    /// Agent 勾选的工具 id 清单（内置工具取工具名，插件工具取 `plugin:<插件 id>:<工具名>`）。
    pub tool_ids: Vec<String>,
    pub search: SearchConfig,
    pub exclude: Vec<String>,
}

impl std::fmt::Debug for RunConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // api_key 不进调试输出（该结构随消息/载荷派生 Debug，明文不得外泄）
        f.debug_struct("RunConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("system_prompt", &self.system_prompt)
            .field("agent", &self.agent)
            .field("tool_ids", &self.tool_ids)
            .field("search", &self.search)
            .field("exclude", &self.exclude)
            .finish()
    }
}

/// 编排方可见的 run 事件（会话 + 消息双重身份携带，防迟到事件串会话）。
#[derive(Debug, Clone)]
pub enum RunEvent {
    Started {
        session_id: String,
        message_id: String,
    },
    /// 一次模型请求已发出、尚无任何输出（界面据此显示等待行与已等时长；新请求会重置）。
    Requesting {
        session_id: String,
        message_id: String,
    },
    TextDelta {
        session_id: String,
        message_id: String,
        text: String,
    },
    ReasoningDelta {
        session_id: String,
        message_id: String,
        text: String,
    },
    ToolStart {
        session_id: String,
        message_id: String,
        run_id: String,
        name: String,
        args_summary: String,
    },
    ToolEnd {
        session_id: String,
        message_id: String,
        run_id: String,
        is_error: bool,
        result_summary: String,
    },
    Finished {
        session_id: String,
        message_id: String,
        /// 收敛原因：`stop` = 正常收敛；`interrupted` = 用户中断（行已归一）。
        reason: String,
    },
    Failed {
        session_id: String,
        message_id: String,
        error: String,
    },
    /// 直写模式的整条消息快照（编排方据此把流式拍写进自有真源；存储模式不发）。
    Snapshot {
        session_id: String,
        message_id: String,
        message: Value,
        rev: u64,
    },
    /// 直写模式的占位消息移除（空回复中断；编排方据此删掉空气泡）。
    MessageRemoved { session_id: String, message_id: String },
    /// 用户插话已进当前 run（编排方据此刷新消息，展示插话块）。
    Steered {
        session_id: String,
        message_id: String,
        text: String,
    },
    /// 失败后即将重试：编排方展示等待态，不写会话。
    Retrying {
        session_id: String,
        message_id: String,
        /// 本次等待序号；`ready` 时按探测次数计，其余按退避次数计。
        attempt: u32,
        /// 有界退避上限；0 = 无上限（等服务就绪）。
        max_attempts: u32,
        delay_ms: u64,
        /// true = 服务未就绪（本地模型加载等），等它起来；false = 短暂故障退避。
        ready: bool,
        /// 一句可读原因（HTTP 状态与响应体摘要 / 传输错误）。
        reason: String,
    },
}

/// run 的落点：会话存储（面板 / 插件会话）或直写（画布卡由编排方持有真源）。
#[derive(Clone)]
pub enum RunPersist {
    Store(Arc<SessionStore>),
    Direct,
}

// ===== 步骤与展示行 =====

#[derive(Debug, Clone)]
enum Step {
    Reasoning(String),
    Narration(String),
    Tool(ToolRow),
    /// 用户插话（run 中途插入；按步骤顺序回填成 `role: user`）。
    Steer(String),
}

impl Step {
    fn to_value(&self) -> Value {
        match self {
            Step::Reasoning(text) => json!({ "kind": "reasoning", "text": text }),
            Step::Narration(text) => json!({ "kind": "text", "text": text }),
            Step::Tool(row) => row.to_value(),
            Step::Steer(text) => json!({ "kind": "steer", "text": text }),
        }
    }
}

/// 工具步行（disk 形状与壳渲染共用）。
#[derive(Debug, Clone)]
pub struct ToolRow {
    pub run_id: String,
    pub name: String,
    pub status: &'static str, // running | done | error
    pub args: String,
    pub args_summary: String,
    pub result_summary: String,
    pub result: String,
    pub is_error: bool,
}

impl ToolRow {
    fn to_value(&self) -> Value {
        let mut run = json!({
            "id": self.run_id,
            "name": self.name,
            "status": self.status,
            "argsSummary": self.args_summary,
            "resultSummary": self.result_summary,
            "isError": self.is_error,
        });
        if !self.args.is_empty() {
            run["args"] = serde_json::from_str::<Value>(&self.args).unwrap_or(json!(self.args));
        }
        if !self.result.is_empty() {
            run["result"] = json!(self.result);
        }
        json!({ "kind": "tool", "run": run })
    }
}

/// 参数摘要（对象键排序、长值截断；数组/标量原样截断）。
pub fn args_summary(args: &Value) -> String {
    match args {
        Value::Object(map) => {
            let mut parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    let s = match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    let mut cut: String = s.chars().take(60).collect();
                    if s.chars().count() > 60 {
                        cut.push('…');
                    }
                    format!("{k}: {cut}")
                })
                .collect();
            parts.sort();
            parts.join("，")
        }
        Value::Null => String::new(),
        other => {
            let mut s = other.to_string();
            if s.chars().count() > 60 {
                s = s.chars().take(60).collect::<String>() + "…";
            }
            s
        }
    }
}

// ===== 历史转换（纯函数）=====

/// 会话消息（disk 形状）→ 线上消息序列。
/// 语义：user 原样；assistant 按 steps 展开——每工具轮一条
/// assistant(tool_calls) + 逐个 role:tool；思考步不进上下文；纯叙述轮降级为普通文本；
/// 最终正文收尾一条 assistant；`[错误]` 占位与 system 角色过滤；压缩注解非破坏折叠
/// （锚点及其前替换为摘要块，锚点缺失退回全历史）。
pub fn history_to_llm_messages(
    messages: &[Value],
    compaction: Option<&Value>,
) -> Vec<LlmMessage> {
    let slice = apply_compaction(messages, compaction);
    let mut out = Vec::new();
    for m in &slice {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let content = m.get("content").and_then(Value::as_str).unwrap_or("");
        match role {
            "system" => {}
            "user" => {
                let parts = vec![content.to_string()];
                // 图片附件：payload 为调用方读回的 dataURL（空/缺 = 读回失败，该附件跳过）
                let images: Vec<String> = m
                    .get("attachments")
                    .and_then(Value::as_array)
                    .map(|atts| {
                        atts.iter()
                            .filter(|a| a.get("kind").and_then(Value::as_str) == Some("image"))
                            .filter_map(|a| a.get("payload").and_then(Value::as_str))
                            .filter(|p| !p.is_empty())
                            .map(|p| p.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(LlmMessage::User { parts, images });
            }
            "assistant" => expand_assistant(content, m.get("steps"), &mut out),
            _ => {}
        }
    }
    out
}

/// 压缩折叠：锚点消息及其之前的内容替换为一条摘要 user 块。
fn apply_compaction(messages: &[Value], compaction: Option<&Value>) -> Vec<Value> {
    let Some(c) = compaction else {
        return messages.to_vec();
    };
    let anchor = c.get("upToMessageId").and_then(Value::as_str);
    let summary = c.get("summary").and_then(Value::as_str).unwrap_or("");
    let (Some(anchor), false) = (anchor, summary.is_empty()) else {
        return messages.to_vec();
    };
    let Some(idx) = messages
        .iter()
        .position(|m| m.get("id").and_then(Value::as_str) == Some(anchor))
    else {
        return messages.to_vec();
    };
    let mut out = Vec::with_capacity(messages.len() - idx);
    out.push(json!({
        "id": "__compaction__",
        "role": "user",
        "content": format!("[以下是本会话早前内容的压缩摘要]\n\n{summary}"),
        "createdAt": 0,
    }));
    out.extend(messages[idx + 1..].iter().cloned());
    out
}

fn expand_assistant(content: &str, steps: Option<&Value>, out: &mut Vec<LlmMessage>) {
    let Some(steps) = steps.and_then(Value::as_array) else {
        if visible_content(content) {
            out.push(LlmMessage::Assistant {
                content: Some(content.to_string()),
                tool_calls: Vec::new(),
            });
        }
        return;
    };
    // 同一轮的连续工具调用必须归进同一条 assistant(tool_calls)：拆开会让续聊请求的历史形状
    // 与实时请求不一致。叙述行是该轮 assistant 的正文；插话是独立的 user 消息，
    // 按步骤顺序落在前后两轮之间——顺序错一步，模型看到的因果就反了。
    let mut narration = String::new();
    let mut round_tools: Vec<&Value> = Vec::new();
    for s in steps {
        match s.get("kind").and_then(Value::as_str) {
            Some("text") => {
                flush_round(&mut narration, &mut round_tools, out, false);
                narration.push_str(s.get("text").and_then(Value::as_str).unwrap_or(""));
            }
            Some("tool") => round_tools.push(s),
            Some("steer") => {
                // 无工具的纯叙述段也要先落成 assistant：否则叙述会排到插话之后
                flush_round(&mut narration, &mut round_tools, out, true);
                let text = s.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() {
                    out.push(LlmMessage::User {
                        parts: vec![text.to_string()],
                        images: Vec::new(),
                    });
                }
            }
            _ => {} // reasoning 不进上下文
        }
    }
    flush_round(&mut narration, &mut round_tools, out, false);
    if visible_content(content) {
        out.push(LlmMessage::Assistant {
            content: Some(content.to_string()),
            tool_calls: Vec::new(),
        });
    } else if !narration.is_empty() {
        out.push(LlmMessage::Assistant {
            content: Some(narration),
            tool_calls: Vec::new(),
        });
    }
}

/// 落一轮工具段：叙述行作 assistant 正文，逐个工具行跟 `role:tool` 回执。
/// 合成行（pending）不可发送；整轮只剩合成行时退化为纯叙述轮。
/// `flush_narration` = 无工具也把叙述落成 assistant（插话切段处必须落，否则顺序颠倒）。
fn flush_round(
    narration: &mut String,
    tools: &mut Vec<&Value>,
    out: &mut Vec<LlmMessage>,
    flush_narration: bool,
) {
    if tools.is_empty() {
        if flush_narration && !narration.is_empty() {
            out.push(LlmMessage::Assistant {
                content: Some(std::mem::take(narration)),
                tool_calls: Vec::new(),
            });
        }
        return;
    }
    let calls: Vec<ToolCall> = tools.iter().filter_map(|t| tool_call_of(t)).collect();
    if calls.is_empty() {
        if !narration.is_empty() {
            out.push(LlmMessage::Assistant {
                content: Some(std::mem::take(narration)),
                tool_calls: Vec::new(),
            });
        }
    } else {
        out.push(LlmMessage::Assistant {
            // 纯工具轮正文置 null（空串部分网关 500）
            content: if narration.is_empty() { None } else { Some(std::mem::take(narration)) },
            tool_calls: calls,
        });
        for t in tools.iter() {
            let Some(run) = t.get("run") else { continue };
            let id = run.get("id").and_then(Value::as_str).unwrap_or("");
            if id.is_empty() || id.starts_with(PENDING_RUN_ID_PREFIX) {
                continue;
            }
            let text = run
                .get("result")
                .and_then(Value::as_str)
                .or_else(|| run.get("resultSummary").and_then(Value::as_str))
                .unwrap_or("（无结果）");
            out.push(LlmMessage::Tool {
                tool_call_id: id.to_string(),
                content: text.to_string(),
            });
        }
    }
    tools.clear();
}

/// 工具行 → 线上调用；合成行（未定 id 的流式占位）返回 None。
fn tool_call_of(t: &Value) -> Option<ToolCall> {
    let run = t.get("run")?;
    let id = run.get("id").and_then(Value::as_str)?;
    if id.starts_with(PENDING_RUN_ID_PREFIX) {
        return None;
    }
    Some(ToolCall {
        id: id.to_string(),
        name: run.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
        arguments: run.get("args").map(|a| a.to_string()).unwrap_or_else(|| "{}".to_string()),
    })
}

fn visible_content(content: &str) -> bool {
    !content.is_empty() && !content.starts_with("[错误]")
}

// ===== 运行枢纽 =====

/// run 注册表：会话 → 运行登记（取消信号 + run 身份 + 插话通道）。收尾摘除按身份比对，
/// 防止旧 run 的收尾摘掉其后继 run 的登记（击穿单 run 不变量）。
pub struct AgentHub {
    runs: std::sync::Mutex<HashMap<String, RunEntry>>,
}

/// 一次 run 的登记项。
struct RunEntry {
    cancel: watch::Sender<bool>,
    run_id: String,
    /// 用户插话通道：run 在下一步边界取走，进步骤与线上历史。
    steer: tokio::sync::mpsc::UnboundedSender<String>,
}

impl Default for AgentHub {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentHub {
    pub fn new() -> Self {
        Self {
            runs: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// 会话是否有活跃 run（同步读；不得在 async 上下文调用）。
    pub fn is_running(&self, session_id: &str) -> bool {
        self.runs.lock().unwrap_or_else(|e| e.into_inner()).contains_key(session_id)
    }

    /// 停止会话的活跃 run（在途流被截断、未启动的工具不再执行）。返回是否有 run 被停。
    pub fn stop(&self, session_id: &str) -> bool {
        let entry = self
            .runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        entry.map(|e| e.cancel.send(true).is_ok()).unwrap_or(false)
    }

    /// 停止全部活跃 run（换仓 / 脱离仓库时调用）。
    pub fn stop_all(&self) {
        for (_, e) in self.runs.lock().unwrap_or_else(|e| e.into_inner()).drain() {
            let _ = e.cancel.send(true);
        }
    }

    /// 向会话的活跃 run 插话（用户运行中再发的消息）。run 在下一步边界取走：进了步骤与线上历史，
    /// 模型下一次请求即可见。没有活跃 run / 已在收尾时返回可读原因。
    pub fn steer(&self, session_id: &str, text: &str) -> Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("插话内容为空".to_string());
        }
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = runs.get(session_id) else {
            return Err("当前没有进行中的回复，无法插话".to_string());
        };
        entry
            .steer
            .send(text.to_string())
            .map_err(|_| "回复正在收尾，插话未送达".to_string())
    }

    /// 启动 run：注册取消信号 → 占位 assistant 消息落真源（存储模式）或随 Started 下发快照（直写模式）
    /// → 起循环任务。返回占位 assistant 消息 id（编排方回执发起方用）。会话已有活跃 run 时拒绝（run 不变量）。
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        self: &Arc<Self>,
        persist: RunPersist,
        events: tokio::sync::mpsc::UnboundedSender<RunEvent>,
        session_id: String,
        compaction: Option<Value>,
        config: RunConfig,
        history: Vec<Value>,
        ctx: ToolCtx,
    ) -> Result<String, String> {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (steer_tx, steer_rx) = tokio::sync::mpsc::unbounded_channel();
        let message_id = uuid_v4();
        let run_id = uuid_v4();
        {
            let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
            if runs.contains_key(&session_id) {
                return Err("该会话已有回复进行中，无法开始".to_string());
            }
            runs.insert(
                session_id.clone(),
                RunEntry { cancel: cancel_tx, run_id: run_id.clone(), steer: steer_tx },
            );
        }
        let created_at = now_ms();
        let placeholder = json!({
            "id": message_id,
            "role": "assistant",
            "content": "",
            "createdAt": created_at,
        });
        // 存储模式占位即落真源（模型可见即已记录的起点）；直写模式由编排方持真源，随 Started 后快照下发
        if let RunPersist::Store(store) = &persist {
            let commit = store.commit(CommitBatch {
                appends: vec![AppendBatch {
                    session_id: session_id.clone(),
                    messages: vec![placeholder.clone()],
                }],
                ..Default::default()
            });
            if let Err(e) = commit {
                self.runs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&session_id);
                return Err(format!("会话占位消息写入失败：{e}"));
            }
        }
        let _ = events.send(RunEvent::Started {
            session_id: session_id.clone(),
            message_id: message_id.clone(),
        });
        if matches!(persist, RunPersist::Direct) {
            let _ = events.send(RunEvent::Snapshot {
                session_id: session_id.clone(),
                message_id: message_id.clone(),
                message: placeholder,
                rev: 0,
            });
        }
        let hub = Arc::clone(self);
        let sid = session_id.clone();
        let reply_message_id = message_id.clone();
        tokio::spawn(async move {
            run_loop(RunParams {
                persist,
                events,
                session_id: sid.clone(),
                message_id,
                created_at,
                config,
                history,
                compaction,
                ctx,
                cancel: cancel_rx,
                steer: steer_rx,
            })
            .await;
            // 收尾按 run 身份摘除：仅当仍是本 run 时移除（防摘掉后继 run 的登记）
            hub.runs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|_, e| e.run_id != run_id);
        });
        Ok(reply_message_id)
    }
}

struct RunParams {
    persist: RunPersist,
    events: tokio::sync::mpsc::UnboundedSender<RunEvent>,
    session_id: String,
    message_id: String,
    created_at: i64,
    config: RunConfig,
    history: Vec<Value>,
    compaction: Option<Value>,
    ctx: ToolCtx,
    cancel: watch::Receiver<bool>,
    steer: tokio::sync::mpsc::UnboundedReceiver<String>,
}

/// 一轮 run 的步骤累积态（内容 / 步骤行 / 补丁 rev / 计费用量）。
struct RunState {
    steps: Vec<Step>,
    content: String,
    rev: u64,
    /// 本轮（一次用户输入触发的整段 run）累计用量：每步请求的 usage 相加。
    usage: crate::ai::stream::TokenUsage,
    /// 当前这一步请求最近一帧的 usage（步结束并入 `usage`；让重试与多帧重复报只算一次）。
    usage_pending: crate::ai::stream::TokenUsage,
    /// 最近一次请求的输入 token = 当前上下文占用（系统提示 + 工具 + 历史 + 本轮）。
    context_tokens: u64,
    /// 本轮请求的模型名（随 usage 落消息，明细面板显示用）。
    model: String,
}

impl RunState {
    fn push_reasoning(&mut self, text: &str) {
        if let Some(Step::Reasoning(prev)) = self.steps.last_mut() {
            prev.push_str(text);
            return;
        }
        self.steps.push(Step::Reasoning(text.to_string()));
    }

    fn steps_value(&self) -> Value {
        Value::Array(self.steps.iter().map(Step::to_value).collect())
    }

    /// 本轮计费用量（网关不回 usage 时为空，消息上不写该字段）。
    fn usage_value(&self) -> Option<Value> {
        if self.usage.total() == 0 {
            return None;
        }
        let mut v = self.usage.to_value();
        v["context"] = json!(self.context_tokens);
        if !self.model.is_empty() {
            v["model"] = json!(self.model);
        }
        Some(v)
    }

    fn commit_patch(
        &self,
        persist: &RunPersist,
        events: &tokio::sync::mpsc::UnboundedSender<RunEvent>,
        session_id: &str,
        message_id: &str,
        created_at: i64,
    ) {
        let usage = self.usage_value();
        match persist {
            RunPersist::Store(store) => {
                if let Err(e) = store.commit(CommitBatch {
                    patches: vec![PatchEntry {
                        session_id: session_id.to_string(),
                        message_id: message_id.to_string(),
                        rev: self.rev,
                        content: Some(self.content.clone()),
                        steps: Some(self.steps_value()),
                        usage: usage.clone(),
                    }],
                    ..Default::default()
                }) {
                    // 真源没有这条补丁：流式内容只存在于界面，重载即消失，必须留可定位原因
                    eprintln!("会话补丁落盘失败（{session_id}/{message_id} rev {}）：{e}", self.rev);
                }
            }
            // 直写：整条消息快照交编排方写自有真源（与存储模式的补丁同节拍）
            RunPersist::Direct => {
                let mut message = json!({
                    "id": message_id,
                    "role": "assistant",
                    "content": self.content,
                    "createdAt": created_at,
                });
                if !self.steps.is_empty() {
                    message["steps"] = self.steps_value();
                }
                if let Some(usage) = usage {
                    message["usage"] = usage;
                }
                let _ = events.send(RunEvent::Snapshot {
                    session_id: session_id.to_string(),
                    message_id: message_id.to_string(),
                    message,
                    rev: self.rev,
                });
            }
        }
    }
}

const ABORTED: &str = "__aborted__";

/// 主循环：请求 → 增量 → 工具轮 → 再请求，直至不再调工具 / 中断 / 失败。
async fn run_loop(p: RunParams) {
    let RunParams {
        persist,
        events,
        session_id,
        message_id,
        created_at,
        config,
        history,
        compaction,
        mut ctx,
        mut cancel,
        mut steer,
    } = p;
    // 执行侧与声明同口径：模型返回的未勾选插件工具不得被派发
    ctx.plugin_tools
        .retain(|t| config.tool_ids.iter().any(|id| id == &t.selection_id()));
    let mut tool_defs: Vec<ToolDecl> = builtin_tools()
        .iter()
        .filter(|t| config.tool_ids.iter().any(|id| id == t.name))
        .map(|t| ToolDecl {
            name: t.name.to_string(),
            description: t.description.to_string(),
            parameters: t.parameters.clone(),
        })
        .collect();
    tool_defs.extend(ctx.plugin_tools.iter().map(|t| ToolDecl {
        name: t.name.clone(),
        description: t.description.clone(),
        parameters: t.parameters.clone(),
    }));
    let mut llm_history = {
        // 先折叠压缩再读回附件：被折叠的消息不再产生读盘 / 网络读取
        let mut folded = apply_compaction(&history, compaction.as_ref());
        resolve_image_attachments(&mut folded, &ctx.repo).await;
        history_to_llm_messages(&folded, None)
    };
    let mut state = RunState {
        steps: Vec::new(),
        content: String::new(),
        rev: 1,
        usage: crate::ai::stream::TokenUsage::default(),
        usage_pending: crate::ai::stream::TokenUsage::default(),
        context_tokens: 0,
        model: config.model.clone(),
    };
    let client = match http_client(&config.base_url) {
        Ok(client) => client,
        Err(e) => {
            // 出网守卫客户端构建失败：按 run 失败收场（不回落无守卫客户端）
            finalize_interrupted(&persist, &events, &session_id, &message_id, created_at, &mut state, &e);
            let _ = events.send(RunEvent::Failed {
                session_id,
                message_id,
                error: e,
            });
            return;
        }
    };
    // 本机 / 局域网自建服务启动期接不上连接：那是在加载模型，按就绪等待而不是快速退避
    let local = crate::net_guard::is_local_service_url(&config.base_url);
    let outcome: Result<(), String> = loop {
        if *cancel.borrow() {
            break Err(ABORTED.to_string());
        }
        // 插话在下一步边界生效：先把已到达的插话收进步骤与线上历史，本轮请求即可见
        absorb_steers(
            take_steers(&mut steer),
            &mut state,
            &mut llm_history,
            &persist,
            &events,
            &session_id,
            &message_id,
            created_at,
        );
        let steps_base = state.steps.len(); // 本轮工具行的起点（回填线上历史用）
        let mut last_commit = std::time::Instant::now() - std::time::Duration::from_millis(50);
        state.rev += 1;
        state.commit_patch(&persist, &events, &session_id, &message_id, created_at);
        // 本轮流式累积：正文增量进 narrations（工具轮叙述），完整调用收集在 calls
        let round_text = Arc::new(Mutex::new(String::new()));
        let calls: Arc<Mutex<Vec<(usize, ToolCall)>>> = Arc::new(Mutex::new(Vec::new()));
        let req = StreamRequest {
            base_url: config.base_url.clone(),
            api_key: config.api_key.clone(),
            model: config.model.clone(),
            messages: system_then(&config.system_prompt, &llm_history),
            tools: tool_defs.clone(),
            reasoning_effort: config.reasoning_effort,
            max_tokens: None,
        };
        {
            let round_text = Arc::clone(&round_text);
            let calls = Arc::clone(&calls);
            let mut on_event = |event: StreamEvent| match event {
                StreamEvent::TextDelta(t) => {
                    round_text.lock().unwrap_or_else(|e| e.into_inner()).push_str(&t);
                    if last_commit.elapsed() >= std::time::Duration::from_millis(50) {
                        last_commit = std::time::Instant::now();
                        state.content = round_text.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        state.commit_patch(&persist, &events, &session_id, &message_id, created_at);
                    }
                    let _ = events.send(RunEvent::TextDelta {
                        session_id: session_id.clone(),
                        message_id: message_id.clone(),
                        text: t,
                    });
                }
                StreamEvent::ReasoningDelta(t) => {
                    state.push_reasoning(&t);
                    if last_commit.elapsed() >= std::time::Duration::from_millis(50) {
                        last_commit = std::time::Instant::now();
                        state.commit_patch(&persist, &events, &session_id, &message_id, created_at);
                    }
                    let _ = events.send(RunEvent::ReasoningDelta {
                        session_id: session_id.clone(),
                        message_id: message_id.clone(),
                        text: t,
                    });
                }
                StreamEvent::ToolCallDelta { index, name, args_delta, .. } => {
                    ensure_pending_row(&mut state, index, name, &args_delta);
                    if last_commit.elapsed() >= std::time::Duration::from_millis(50) {
                        last_commit = std::time::Instant::now();
                        state.commit_patch(&persist, &events, &session_id, &message_id, created_at);
                    }
                }
                StreamEvent::ToolCall { index, call } => {
                    calls.lock().unwrap_or_else(|e| e.into_inner()).push((index, call));
                }
                StreamEvent::Usage(u) => {
                    // 只记本请求最新一帧：部分网关每帧都重复报整段累计值，逐帧相加会翻倍
                    state.usage_pending = u;
                    if u.prompt > 0 {
                        // 本步的输入量就是此刻的上下文占用（系统提示 + 工具 + 历史 + 本轮）
                        state.context_tokens = u.prompt;
                    }
                }
                StreamEvent::Finish { .. } => {}
            };
            let result = stream_with_retry(
                &client,
                &req,
                &mut cancel,
                &mut on_event,
                &mut |wait, error| {
                    let _ = events.send(RunEvent::Retrying {
                        session_id: session_id.clone(),
                        message_id: message_id.clone(),
                        attempt: wait.attempt,
                        max_attempts: wait.max_attempts,
                        delay_ms: wait.delay.as_millis() as u64,
                        ready: wait.ready,
                        reason: retry_reason(error, wait.ready),
                    });
                },
                &mut || {
                    let _ = events.send(RunEvent::Requesting {
                        session_id: session_id.clone(),
                        message_id: message_id.clone(),
                    });
                },
                RetryPolicy::default(),
                local,
            )
            .await;
            // 一步请求结束才并入本轮累计（重试过的尝试由最后一帧覆盖，不重复计费）
            state.usage.add(&state.usage_pending);
            state.usage_pending = crate::ai::stream::TokenUsage::default();
            match result {
                Ok(_) => {}
                Err(crate::ai::stream::StreamError::Aborted) => break Err(ABORTED.to_string()),
                Err(e) => break Err(stream_error_text(e)),
            }
        }
        let done_calls: Vec<(usize, ToolCall)> =
            std::mem::take(&mut *calls.lock().unwrap_or_else(|e| e.into_inner()));
        if done_calls.is_empty() {
            let text = std::mem::take(&mut *round_text.lock().unwrap_or_else(|e| e.into_inner()));
            let steers = take_steers(&mut steer);
            if steers.is_empty() {
                // 最终轮：正文 = 本轮叙述增量
                state.content = text;
                state.rev += 1;
                state.commit_patch(&persist, &events, &session_id, &message_id, created_at);
                break Ok(());
            }
            // 收尾前刚好有插话：本轮文本先固化为叙述步（否则会被下一轮正文覆盖），
            // 再收插话跑下一步——用户插话就该让模型再答一次，而不是被丢掉
            if !text.is_empty() {
                state.steps.push(Step::Narration(text.clone()));
                llm_history.push(LlmMessage::Assistant {
                    content: Some(text),
                    tool_calls: Vec::new(),
                });
            }
            state.content.clear();
            absorb_steers(
                steers,
                &mut state,
                &mut llm_history,
                &persist,
                &events,
                &session_id,
                &message_id,
                created_at,
            );
            continue;
        }
        // 叙述增量固化为叙述步：插到本轮首个工具行之前（保持发生顺序）
        let narration = std::mem::take(&mut *round_text.lock().unwrap_or_else(|e| e.into_inner()));
        // 同一段文本已进步骤：清掉流式期间写进 content 的那份，否则面板与续聊历史各显示一次
        state.content.clear();
        if !narration.is_empty() {
            let insert_at = state.steps[steps_base..]
                .iter()
                .position(|s| matches!(s, Step::Tool(_)))
                .map(|i| steps_base + i)
                .unwrap_or(state.steps.len());
            state.steps.insert(insert_at, Step::Narration(narration.clone()));
        }
        // 占位行固化：pending 行（按流内槽位 index）替换为真实 id 行
        fix_pending_rows(&mut state, &done_calls);
        // 逐个执行：parallel_safe 段并发（上限 MAX_PARALLEL_TOOLS），读写段串行屏障；
        // 用户停止会中止在途工具，本轮按中断收场（不留「停止后工具仍在跑」）
        if execute_calls(
            &ctx,
            &done_calls,
            &mut state,
            &events,
            &session_id,
            &message_id,
            &mut cancel,
        )
        .await
        {
            break Err(ABORTED.to_string());
        }
        state.rev += 1;
        state.commit_patch(&persist, &events, &session_id, &message_id, created_at);
        // 工具结果回填线上历史（下一轮请求可见；只取本轮起点之后的工具行）
        llm_history.push(LlmMessage::Assistant {
            content: if narration.is_empty() { None } else { Some(narration) },
            tool_calls: done_calls.iter().map(|(_, c)| ToolCall {
                id: c.id.clone(),
                name: c.name.clone(),
                arguments: c.arguments.clone(),
            }).collect(),
        });
        for step in state.steps.iter().skip(steps_base) {
            if let Step::Tool(r) = step {
                llm_history.push(LlmMessage::Tool {
                    tool_call_id: r.run_id.clone(),
                    content: if r.result.is_empty() {
                        r.result_summary.clone()
                    } else {
                        r.result.clone()
                    },
                });
            }
        }
    };
    match outcome {
        Ok(()) => {
            let _ = events.send(RunEvent::Finished {
                session_id,
                message_id,
                reason: "stop".to_string(),
            });
        }
        Err(e) => {
            finalize_interrupted(&persist, &events, &session_id, &message_id, created_at, &mut state, &e);
            if e == ABORTED {
                let _ = events.send(RunEvent::Finished {
                    session_id,
                    message_id,
                    reason: "interrupted".to_string(),
                });
            } else {
                let _ = events.send(RunEvent::Failed {
                    session_id,
                    message_id,
                    error: e,
                });
            }
        }
    }
}

/// 取走已到达的插话（按到达顺序；空白丢弃）。
fn take_steers(steer: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(text) = steer.try_recv() {
        let text = text.trim().to_string();
        if !text.is_empty() {
            out.push(text);
        }
    }
    out
}

/// 收下插话：进步骤（界面按发生顺序展示）+ 进线上历史（下一步请求即可见），并落一次补丁。
/// 补丁先落再发事件：编排方收到 `Steered` 就重取消息，晚发会读到还没写进插话块的旧消息。
fn absorb_steers(
    steers: Vec<String>,
    state: &mut RunState,
    llm_history: &mut Vec<LlmMessage>,
    persist: &RunPersist,
    events: &tokio::sync::mpsc::UnboundedSender<RunEvent>,
    session_id: &str,
    message_id: &str,
    created_at: i64,
) {
    if steers.is_empty() {
        return;
    }
    let mut absorbed = Vec::with_capacity(steers.len());
    for text in steers {
        llm_history.push(LlmMessage::User {
            parts: vec![text.clone()],
            images: Vec::new(),
        });
        state.steps.push(Step::Steer(text.clone()));
        absorbed.push(text);
    }
    state.rev += 1;
    state.commit_patch(persist, events, session_id, message_id, created_at);
    for text in absorbed {
        let _ = events.send(RunEvent::Steered {
            session_id: session_id.to_string(),
            message_id: message_id.to_string(),
            text,
        });
    }
}

/// 单轮流式请求（含重试）：失败按 `RetryPolicy` 等待后重跑，每次等待前回调 `announce`，
/// 每次真正发出请求前回调 `on_request`（界面据此把等待行重置到本次请求）。
/// 流一旦产出事件错误就定级为 `MidStream`，不再重试——半截输出重跑会重复计费。
async fn stream_with_retry(
    client: &reqwest::Client,
    req: &StreamRequest,
    cancel: &mut watch::Receiver<bool>,
    on_event: &mut impl FnMut(StreamEvent),
    announce: &mut impl FnMut(RetryWait, &StreamError),
    on_request: &mut impl FnMut(),
    policy: RetryPolicy,
    local: bool,
) -> Result<StopReason, StreamError> {
    let mut budget = RetryBudget::new(policy, local);
    loop {
        // 已停止就不再发新请求（select 两臂同刻就绪时不应赌谁先被轮询）
        if *cancel.borrow() {
            return Err(StreamError::Aborted);
        }
        on_request();
        let result = tokio::select! {
            r = crate::ai::stream::stream(client, req, &mut *on_event) => r,
            _ = cancel.wait_for(|v| *v) => Err(StreamError::Aborted),
        };
        let error = match result {
            Ok(reason) => return Ok(reason),
            Err(e) => e,
        };
        let Some(wait) = budget.next_wait(&error, std::time::Instant::now()) else {
            return Err(error);
        };
        announce(wait, &error);
        // 等待可被用户停止打断：不必等到退避结束才收场
        let cancelled = tokio::select! {
            _ = tokio::time::sleep(wait.delay) => false,
            _ = cancel.wait_for(|v| *v) => true,
        };
        if cancelled {
            return Err(StreamError::Aborted);
        }
    }
}

/// 重试原因一句话（界面折叠态下方明细；不含密钥）。
fn retry_reason(error: &StreamError, ready: bool) -> String {
    match error {
        StreamError::Http { status, body, .. } => {
            let reason = http_error_reason(body);
            if reason.is_empty() {
                format!("HTTP {status}")
            } else {
                format!("HTTP {status}：{reason}")
            }
        }
        StreamError::Transport(m) if ready => format!("服务未就绪：{m}"),
        StreamError::Transport(m) => format!("连接失败：{m}"),
        StreamError::MidStream(m) => m.clone(),
        StreamError::Aborted => ABORTED.to_string(),
    }
}

/// 供应商流式客户端：入口先过地址策略校验，客户端构建失败即返回错误——
/// 不得回落默认客户端（那会摘掉重定向逐跳复检与 DNS 逐 IP 过滤，出网守卫失效）。
fn http_client(base_url: &str) -> Result<reqwest::Client, String> {
    let policy = crate::net_guard::policy_for_configured_url(base_url);
    crate::net_guard::ensure_http_url(base_url, policy)?;
    crate::net_guard::client_for(
        policy,
        // 读超时必须宽于流内的空闲判定：首字节前的排队与思考全算在读里，
        // 先由 `stream` 按「是否已开始输出」给出可读的分级错误，而不是 client 层一句超时
        crate::net_guard::ClientTimeout::ConnectRead {
            connect: 30,
            read: crate::ai::stream::STREAM_IDLE_TIMEOUT.as_secs() + 60,
        },
    )
}

fn system_then(system: &Option<String>, history: &[LlmMessage]) -> Vec<LlmMessage> {
    let mut out = Vec::with_capacity(history.len() + 1);
    if let Some(s) = system {
        if !s.trim().is_empty() {
            out.push(LlmMessage::System { content: s.clone() });
        }
    }
    out.extend(history.iter().cloned());
    out
}

fn ensure_pending_row(state: &mut RunState, index: usize, name: Option<String>, args_delta: &str) {
    let run_id = format!("{PENDING_RUN_ID_PREFIX}{index}");
    if let Some(Step::Tool(row)) = state
        .steps
        .iter_mut()
        .rev()
        .find(|s| matches!(s, Step::Tool(t) if t.run_id == run_id))
    {
        row.args.push_str(args_delta);
        if let Some(n) = name {
            row.name = n;
        }
        row.args_summary =
            args_summary(&serde_json::from_str::<Value>(&row.args).unwrap_or(json!({})));
    } else {
        state.steps.push(Step::Tool(ToolRow {
            run_id,
            name: name.unwrap_or_default(),
            status: "running",
            args: args_delta.to_string(),
            args_summary: String::new(),
            result_summary: String::new(),
            result: String::new(),
            is_error: false,
        }));
    }
}

/// 流末完整调用到达：按流内槽位 index 对位替换占位行（真实 id / 完整参数）。
fn fix_pending_rows(state: &mut RunState, calls: &[(usize, ToolCall)]) {
    for (index, call) in calls {
        let row = ToolRow {
            run_id: call.id.clone(),
            name: call.name.clone(),
            status: "running",
            args: call.arguments.clone(),
            args_summary: args_summary(
                &serde_json::from_str::<Value>(&call.arguments).unwrap_or(json!({})),
            ),
            result_summary: String::new(),
            result: String::new(),
            is_error: false,
        };
        let pending_id = format!("{PENDING_RUN_ID_PREFIX}{index}");
        if let Some(pos) = state
            .steps
            .iter()
            .position(|s| matches!(s, Step::Tool(t) if t.run_id == pending_id))
        {
            state.steps[pos] = Step::Tool(row);
        } else {
            state.steps.push(Step::Tool(row));
        }
    }
}

/// 按调用序执行：连续 parallel_safe 成段并发（有界），读写/未知工具单独串行屏障；
/// 结果按调用序回填对应行。用户停止时中止在途工具并返回 true：已完成的调用先回填真实结果，
/// 未完成的行保持 running，由收尾的 finalize_interrupted 归一为「已中断」。
async fn execute_calls(
    ctx: &ToolCtx,
    calls: &[(usize, ToolCall)],
    state: &mut RunState,
    events: &tokio::sync::mpsc::UnboundedSender<RunEvent>,
    session_id: &str,
    message_id: &str,
    cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    let defs = builtin_tools();
    let is_parallel_safe = |name: &str| {
        defs.iter()
            .find(|d| d.name == name)
            .map(|d| d.parallel_safe)
            .unwrap_or(false)
    };
    let mut i = 0;
    while i < calls.len() {
        let (_, call) = &calls[i];
        if !is_parallel_safe(&call.name) {
            emit_tool_start(events, session_id, message_id, call);
            let args = parse_args(&call.arguments);
            // biased：工具恰好在取消瞬间完成时按实际结果回填，不误报未执行
            let result = tokio::select! {
                biased;
                result = crate::ai::tools::execute(ctx, &call.name, args) => result,
                _ = cancel.wait_for(|v| *v) => return true,
            };
            settle_tool_row(state, events, session_id, message_id, call, &result);
            i += 1;
            continue;
        }
        // 并行段：连续 parallel_safe 调用分块并发（结果按调用序回填）
        let mut j = i;
        while j < calls.len() && is_parallel_safe(&calls[j].1.name) {
            j += 1;
        }
        for chunk in calls[i..j].chunks(MAX_PARALLEL_TOOLS) {
            let mut futs = Vec::with_capacity(chunk.len());
            for (_, call) in chunk {
                emit_tool_start(events, session_id, message_id, call);
                let ctx2 = ctx.clone();
                let call2 = call.clone();
                futs.push(tokio::spawn(async move {
                    let args = parse_args(&call2.arguments);
                    let result = crate::ai::tools::execute(&ctx2, &call2.name, args).await;
                    (call2.id, result)
                }));
            }
            let mut outcomes: Vec<(String, crate::ai::tools::ToolResult)> = Vec::new();
            let mut interrupted = false;
            for fut in futs.iter_mut() {
                // biased：中断瞬间恰好完成的工具按实际结果回填，不误报未执行
                tokio::select! {
                    biased;
                    result = fut => {
                        if let Ok(pair) = result {
                            outcomes.push(pair);
                        }
                    }
                    _ = cancel.wait_for(|v| *v) => {
                        interrupted = true;
                        break;
                    }
                }
            }
            if interrupted {
                // 已收集的结果先回填：工具可能已提交（写入类），丢弃会误报未执行
                for (id, result) in &outcomes {
                    if let Some((_, call)) = chunk.iter().find(|(_, call)| &call.id == id) {
                        settle_tool_row(state, events, session_id, message_id, call, result);
                    }
                }
                // 未完成的工具任务中止等待，行保持 running 由收尾归一为「已中断」
                for fut in futs {
                    fut.abort();
                }
                return true;
            }
            for (_, call) in chunk {
                let result = outcomes
                    .iter()
                    .find(|(id, _)| *id == call.id)
                    .map(|(_, r)| r.clone())
                    .unwrap_or(crate::ai::tools::ToolResult {
                        text: "（结果未回填）".to_string(),
                        is_error: true,
                    });
                settle_tool_row(state, events, session_id, message_id, call, &result);
            }
        }
        i = j;
    }
    false
}

fn parse_args(raw: &str) -> Value {
    serde_json::from_str::<Value>(raw).unwrap_or_else(|_| {
        json!({ "_raw": raw })
    })
}

fn emit_tool_start(
    events: &tokio::sync::mpsc::UnboundedSender<RunEvent>,
    session_id: &str,
    message_id: &str,
    call: &ToolCall,
) {
    let _ = events.send(RunEvent::ToolStart {
        session_id: session_id.to_string(),
        message_id: message_id.to_string(),
        run_id: call.id.clone(),
        name: call.name.clone(),
        args_summary: args_summary(&parse_args(&call.arguments)),
    });
}

fn settle_tool_row(
    state: &mut RunState,
    events: &tokio::sync::mpsc::UnboundedSender<RunEvent>,
    session_id: &str,
    message_id: &str,
    call: &ToolCall,
    result: &crate::ai::tools::ToolResult,
) {
    let summary: String = result.text.chars().take(120).collect();
    let Some(Step::Tool(row)) = state
        .steps
        .iter_mut()
        .rev()
        .find(|s| matches!(s, Step::Tool(t) if t.run_id == call.id))
    else {
        return;
    };
    row.status = if result.is_error { "error" } else { "done" };
    row.is_error = result.is_error;
    row.result = result.text.clone();
    row.result_summary = summary.clone();
    let _ = events.send(RunEvent::ToolEnd {
        session_id: session_id.to_string(),
        message_id: message_id.to_string(),
        run_id: call.id.clone(),
        is_error: result.is_error,
        result_summary: summary,
    });
}

/// 中断 / 失败收敛：running 行归一为已中断；空占位移除；失败以 `[错误]` 落正文。
fn finalize_interrupted(
    persist: &RunPersist,
    events: &tokio::sync::mpsc::UnboundedSender<RunEvent>,
    session_id: &str,
    message_id: &str,
    created_at: i64,
    state: &mut RunState,
    error: &str,
) {
    let aborted = error == ABORTED;
    for step in state.steps.iter_mut() {
        if let Step::Tool(row) = step {
            if row.status == "running" {
                row.status = "error";
                row.result_summary = "（已中断）".to_string();
                row.is_error = true;
            }
        }
    }
    if aborted && state.content.is_empty() && state.steps.is_empty() {
        // 空占位移除（决定清理：不可见内容不留垃圾行）
        match persist {
            RunPersist::Store(store) => {
                if let Err(e) = store.commit(CommitBatch {
                    message_removals: vec![crate::ai::session::MessageRemoval {
                        session_id: session_id.to_string(),
                        message_id: message_id.to_string(),
                    }],
                    ..Default::default()
                }) {
                    eprintln!("空占位消息移除失败（{session_id}/{message_id}）：{e}");
                }
            }
            RunPersist::Direct => {
                let _ = events.send(RunEvent::MessageRemoved {
                    session_id: session_id.to_string(),
                    message_id: message_id.to_string(),
                });
            }
        }
        return;
    }
    if !aborted && state.content.is_empty() {
        state.content = format!("[错误]{error}");
    }
    state.rev += 1;
    state.commit_patch(persist, events, session_id, message_id, created_at);
}

fn stream_error_text(e: crate::ai::stream::StreamError) -> String {
    match e {
        crate::ai::stream::StreamError::Http { status, body, .. } => {
            format!("请求失败：HTTP {status}（{}）", http_error_reason(&body))
        }
        crate::ai::stream::StreamError::Transport(m) => format!("请求失败：{m}"),
        crate::ai::stream::StreamError::MidStream(m) => format!("流式响应中断：{m}"),
        crate::ai::stream::StreamError::Aborted => ABORTED.to_string(),
    }
}

/// HTTP 错误体的可读原因：OpenAI 兼容端点的错误是 JSON（`{"error":{"message":…}}`
/// 或 `{"message":…}`），取其中 message 一句；解析不出就退回压成一行的原文。
fn http_error_reason(body: &str) -> String {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let message = parsed
        .as_ref()
        .and_then(|v| v.get("error").and_then(|e| e.get("message")).or_else(|| v.get("message")))
        .and_then(|m| m.as_str())
        .map(str::to_string);
    match message {
        Some(m) if !m.trim().is_empty() => m.trim().chars().take(300).collect(),
        // 非 JSON 错误体（代理页 / 网关文本）：换行压成空格，别把半屏版面撑开
        _ => one_line_clipped(body, 300),
    }
}

/// 空白压成单空格并截到 `limit` 字符：边扫边停。错误体可能是整页 HTML，
/// 先 split+join 再截会为错误路径复制一份与响应体同量级的字符串。
fn one_line_clipped(body: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut len = 0usize;
    for word in body.split_whitespace() {
        if len >= limit {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
            len += 1;
            if len >= limit {
                break;
            }
        }
        for ch in word.chars() {
            out.push(ch);
            len += 1;
            if len >= limit {
                break;
            }
        }
    }
    out
}

// ===== 辅助调用（命名 / 压缩）：不算 run，不追加 assistant 消息 =====

/// 辅助调用客户端（压缩 / 命名共用；策略按地址形态选择）。
/// 不可用时返回 None 并留日志：调用方以「辅助调用失败」收尾（可见失败 + 可定位原因）。
pub fn aid_client(base_url: &str) -> Option<reqwest::Client> {
    match http_client(base_url) {
        Ok(client) => Some(client),
        Err(e) => {
            eprintln!("辅助调用客户端不可用：{e}");
            None
        }
    }
}

/// 上下文压缩摘要：结构化检查点指令（非流式；失败 None，不写半成品）。
pub async fn compact_summary(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    transcript: &str,
) -> Option<String> {
    let req = StreamRequest {
        base_url: base_url.to_string(),
        api_key: api_key.to_string(),
        model: model.to_string(),
        messages: vec![
            LlmMessage::System {
                content: "你负责压缩对话历史。输出结构化检查点：会话主题 / 已完成 / 关键决策 / 产出文件 / 待办 / 当前状态。只输出检查点本身。".to_string(),
            },
            LlmMessage::User {
                parts: vec![format!("压缩以下对话历史：\n\n{transcript}")],
                images: Vec::new(),
            },
        ],
        tools: Vec::new(),
        reasoning_effort: None,
        max_tokens: Some(2048),
    };
    let mut text = String::new();
    crate::ai::stream::stream(client, &req, |e| {
        if let StreamEvent::TextDelta(t) = e {
            text.push_str(&t);
        }
    })
    .await
    .ok()
    .map(|_| text.trim().to_string())
    .filter(|t| !t.is_empty())
}

/// 话题自动命名：非流式单次调用，返回清洗后的标题（失败 None，不阻塞对话）。
pub async fn auto_title(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    excerpt: &str,
) -> Option<String> {
    let req = StreamRequest {
        base_url: base_url.to_string(),
        api_key: api_key.to_string(),
        model: model.to_string(),
        messages: vec![
            LlmMessage::System {
                content: "你负责为对话生成标题。只输出标题本身（不超过 16 字），不要引号、解释、标点或编号。".to_string(),
            },
            LlmMessage::User {
                parts: vec![format!("为下面的对话起一个简洁的标题：\n\n{excerpt}")],
                images: Vec::new(),
            },
        ],
        tools: Vec::new(),
        reasoning_effort: None,
        max_tokens: Some(512),
    };
    let mut text = String::new();
    crate::ai::stream::stream(client, &req, |e| {
        if let StreamEvent::TextDelta(t) = e {
            text.push_str(&t);
        }
    })
    .await
    .ok()
    .map(|_| clean_title(&text))
    .filter(|s| !s.is_empty())
}

/// 标题清洗：去引号 / 「标题：」前缀 / 编号 / 取首行 / 截 16 字。
pub fn clean_title(raw: &str) -> String {
    let first_line = raw.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut t = first_line.trim();
    for prefix in ["标题：", "标题:"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            t = rest.trim();
        }
    }
    let t = t.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '、' || c == ' ');
    let t = t.trim_matches(|c: char| {
        matches!(c, '"' | '“' | '”' | '「' | '」' | '『' | '』' | '\'' | '‘' | '’' | '　')
    });
    t.chars().take(16).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::stream::request_body;

    #[test]
    fn direct_mode_emits_full_message_snapshots() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let state = RunState {
            steps: Vec::new(),
            content: "你好".into(),
            rev: 3,
            usage: crate::ai::stream::TokenUsage::default(),
            usage_pending: crate::ai::stream::TokenUsage::default(),
            context_tokens: 0,
            model: String::new(),
        };
        state.commit_patch(&RunPersist::Direct, &tx, "s1", "m1", 7);
        match rx.try_recv() {
            Ok(RunEvent::Snapshot { session_id, message_id, message, rev }) => {
                assert_eq!((session_id.as_str(), message_id.as_str(), rev), ("s1", "m1", 3));
                assert_eq!(message["content"], json!("你好"));
                assert_eq!(message["createdAt"], json!(7));
                // 空步骤不写键（消费方按缺键与空数组等价处理）
                assert!(message.get("steps").is_none());
            }
            other => panic!("直写模式应发快照：{other:?}"),
        }
    }

    #[test]
    fn usage_merges_per_step_and_reports_context() {
        use crate::ai::stream::TokenUsage;
        let mut state = RunState {
            steps: Vec::new(),
            content: String::new(),
            rev: 1,
            usage: TokenUsage::default(),
            usage_pending: TokenUsage::default(),
            context_tokens: 0,
            model: "deepseek-chat".into(),
        };
        // 同一步的多帧只取最后一帧（部分网关每帧重复报累计值），步末才并入
        state.usage_pending = TokenUsage { prompt: 100, completion: 5, cached: 0, reasoning: 0 };
        state.usage_pending = TokenUsage { prompt: 300, completion: 50, cached: 200, reasoning: 10 };
        state.context_tokens = state.usage_pending.prompt;
        state.usage.add(&state.usage_pending);
        state.usage_pending = TokenUsage::default();
        assert_eq!(state.usage.total(), 350);
        // 第二步请求带着更长的上下文再累加，占用跟随最后一步
        state.usage_pending = TokenUsage { prompt: 400, completion: 20, cached: 350, reasoning: 0 };
        state.context_tokens = state.usage_pending.prompt;
        state.usage.add(&state.usage_pending);
        state.usage_pending = TokenUsage::default();
        let v = state.usage_value().expect("有用量就该写字段");
        assert_eq!(v["total"], json!(770));
        assert_eq!(v["prompt"], json!(700));
        assert_eq!(v["completion"], json!(70));
        assert_eq!(v["context"], json!(400));
        assert_eq!(v["model"], json!("deepseek-chat"));
        // 一点计费都没收到（网关不回 usage）：不写字段，面板不显示用量行
        state.usage = TokenUsage::default();
        assert!(state.usage_value().is_none());
    }

    #[test]
    fn same_round_tool_calls_share_one_assistant_message() {
        // 同一轮的两个工具调用（并发段）必须归进同一条 assistant(tool_calls)：
        // 拆成多条会让下一轮请求的历史形状与实时请求不一致
        let history = vec![
            json!({ "id": "u1", "role": "user", "content": "读两个文件", "createdAt": 1 }),
            json!({
                "id": "a1", "role": "assistant", "content": "最终回复", "createdAt": 2,
                "steps": [
                    { "kind": "text", "text": "并行读取" },
                    { "kind": "tool", "run": { "id": "c1", "name": "read_file", "status": "done",
                        "args": { "path": "a.md" }, "result": "A", "resultSummary": "a.md" } },
                    { "kind": "tool", "run": { "id": "c2", "name": "read_file", "status": "done",
                        "args": { "path": "b.md" }, "result": "B", "resultSummary": "b.md" } },
                    { "kind": "text", "text": "再查一次" },
                    { "kind": "tool", "run": { "id": "c3", "name": "grep", "status": "done",
                        "args": { "pattern": "x" }, "result": "命中", "resultSummary": "1 命中" } },
                ]
            }),
        ];
        let msgs = history_to_llm_messages(&history, None);
        // user + 第一轮 assistant(2 调用) + 2 条 tool + 第二轮 assistant(1 调用) + 1 条 tool + 最终正文
        assert_eq!(msgs.len(), 7);
        match &msgs[1] {
            LlmMessage::Assistant { content, tool_calls } => {
                assert_eq!(content.as_deref(), Some("并行读取"));
                assert_eq!(tool_calls.len(), 2);
                assert_eq!(tool_calls[0].id, "c1");
                assert_eq!(tool_calls[1].id, "c2");
            }
            other => panic!("{other:?}"),
        }
        match &msgs[4] {
            LlmMessage::Assistant { content, tool_calls } => {
                assert_eq!(content.as_deref(), Some("再查一次"));
                assert_eq!(tool_calls.len(), 1);
                assert_eq!(tool_calls[0].id, "c3");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn history_conversion_expands_tools_and_filters() {
        let history = vec![
            json!({ "id": "u1", "role": "user", "content": "帮我查", "createdAt": 1 }),
            json!({
                "id": "a1", "role": "assistant", "content": "最终回复", "createdAt": 2,
                "steps": [
                    { "kind": "reasoning", "text": "思考" },
                    { "kind": "text", "text": "先查文件" },
                    { "kind": "tool", "run": { "id": "c1", "name": "read_file", "status": "done",
                        "args": { "path": "a.md" }, "result": "内容", "resultSummary": "a.md 10 行" } },
                    { "kind": "tool", "run": { "id": "pending:1:0", "name": "web_search", "status": "error" } }
                ]
            }),
            json!({ "id": "u2", "role": "system", "content": "过滤掉", "createdAt": 3 }),
            json!({ "id": "a2", "role": "assistant", "content": "[错误]请求失败", "createdAt": 4 }),
        ];
        let msgs = history_to_llm_messages(&history, None);
        // user1 + assistant(tool_calls) + tool + assistant(最终回复)；[错误] 与 system 过滤
        assert_eq!(msgs.len(), 4);
        match &msgs[1] {
            LlmMessage::Assistant { content, tool_calls } => {
                assert_eq!(content.as_deref(), Some("先查文件"));
                assert_eq!(tool_calls.len(), 1);
                assert_eq!(tool_calls[0].id, "c1");
                assert_eq!(tool_calls[0].arguments, "{\"path\":\"a.md\"}");
            }
            other => panic!("{other:?}"),
        }
        match &msgs[2] {
            LlmMessage::Tool { tool_call_id, content } => {
                assert_eq!(tool_call_id, "c1");
                assert_eq!(content, "内容");
            }
            other => panic!("{other:?}"),
        }
        match &msgs[3] {
            LlmMessage::Assistant { content, .. } => {
                assert_eq!(content.as_deref(), Some("最终回复"))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn history_conversion_collects_image_payloads_and_skips_failures() {
        let history = vec![json!({
            "id": "u1", "role": "user", "content": "看图", "createdAt": 1,
            "attachments": [
                { "kind": "image", "mime": "image/png", "file": "a.png",
                  "payload": "data:image/png;base64,QUJD" },
                { "kind": "image", "mime": "image/png", "file": "b.png" }
            ]
        })];
        let msgs = history_to_llm_messages(&history, None);
        match &msgs[0] {
            LlmMessage::User { parts, images } => {
                assert_eq!(parts, &["看图".to_string()]);
                // 读回失败的附件（无 payload）不进请求
                assert_eq!(images, &["data:image/png;base64,QUJD".to_string()]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn pure_narration_round_degrades_to_text() {
        let history = vec![json!({
            "id": "a", "role": "assistant", "content": "", "createdAt": 1,
            "steps": [
                { "kind": "reasoning", "text": "想想" },
                { "kind": "text", "text": "叙述行" }
            ]
        })];
        let msgs = history_to_llm_messages(&history, None);
        assert_eq!(msgs.len(), 1);
        match &msgs[0] {
            LlmMessage::Assistant { content, tool_calls } => {
                assert_eq!(content.as_deref(), Some("叙述行"));
                assert!(tool_calls.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn empty_assistant_content_becomes_null_in_wire() {
        let m = LlmMessage::Assistant {
            content: Some(String::new()),
            tool_calls: vec![ToolCall {
                id: "c".into(),
                name: "glob".into(),
                arguments: "{}".into(),
            }],
        };
        let body = request_body(&StreamRequest {
            base_url: "https://x/v1".into(),
            api_key: "k".into(),
            model: "m".into(),
            messages: vec![m],
            tools: Vec::new(),
            reasoning_effort: None,
            max_tokens: None,
        });
        assert_eq!(body["messages"][0]["content"], Value::Null);
    }

    #[test]
    fn compaction_folds_at_anchor_and_falls_back() {
        let history = vec![
            json!({ "id": "u1", "role": "user", "content": "一", "createdAt": 1 }),
            json!({ "id": "a1", "role": "assistant", "content": "二", "createdAt": 2 }),
            json!({ "id": "u2", "role": "user", "content": "三", "createdAt": 3 }),
        ];
        let compaction = json!({ "summary": "之前聊了二三事", "upToMessageId": "a1", "messageCount": 2 });
        let msgs = history_to_llm_messages(&history, Some(&compaction));
        assert_eq!(msgs.len(), 2);
        match &msgs[0] {
            LlmMessage::User { parts, .. } => assert!(parts[0].contains("压缩摘要")),
            other => panic!("{other:?}"),
        }
        let bad = json!({ "summary": "x", "upToMessageId": "不存在" });
        assert_eq!(history_to_llm_messages(&history, Some(&bad)).len(), 3);
    }

    #[test]
    fn steer_lands_between_the_rounds_it_split() {
        // 插话的历史回填必须落在它插入的位置：前一轮工具结果之后、后一轮请求之前
        let history = vec![json!({
            "id": "a1", "role": "assistant", "content": "好了", "createdAt": 2,
            "steps": [
                { "kind": "text", "text": "先看 a" },
                { "kind": "tool", "run": { "id": "c1", "name": "read_file", "status": "done",
                    "args": { "path": "a.md" }, "result": "A", "resultSummary": "a.md" } },
                { "kind": "steer", "text": "顺便看下 b.md" },
                { "kind": "tool", "run": { "id": "c2", "name": "read_file", "status": "done",
                    "args": { "path": "b.md" }, "result": "B", "resultSummary": "b.md" } },
            ]
        })];
        let msgs = history_to_llm_messages(&history, None);
        // assistant(先看 a + c1) → tool c1 → user(插话) → assistant(c2) → tool c2 → 最终正文
        assert_eq!(msgs.len(), 6);
        match &msgs[3] {
            LlmMessage::Assistant { content, tool_calls } => {
                assert!(content.is_none(), "纯工具轮正文置 null");
                assert_eq!(tool_calls[0].id, "c2");
            }
            other => panic!("{other:?}"),
        }
        match &msgs[2] {
            LlmMessage::User { parts, .. } => assert_eq!(parts, &["顺便看下 b.md".to_string()]),
            other => panic!("{other:?}"),
        }
        assert!(matches!(&msgs[1], LlmMessage::Tool { tool_call_id, .. } if tool_call_id == "c1"));
        assert!(matches!(&msgs[4], LlmMessage::Tool { tool_call_id, .. } if tool_call_id == "c2"));
        match &msgs[5] {
            LlmMessage::Assistant { content, .. } => assert_eq!(content.as_deref(), Some("好了")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn narration_before_steer_keeps_its_order() {
        // 插话前只有叙述、没有工具：叙述仍要作为 assistant 落在插话之前
        let history = vec![json!({
            "id": "a1", "role": "assistant", "content": "好了", "createdAt": 2,
            "steps": [
                { "kind": "text", "text": "我看看" },
                { "kind": "steer", "text": "改成看 b" },
            ]
        })];
        let msgs = history_to_llm_messages(&history, None);
        assert_eq!(msgs.len(), 3);
        match &msgs[0] {
            LlmMessage::Assistant { content, tool_calls } => {
                assert_eq!(content.as_deref(), Some("我看看"));
                assert!(tool_calls.is_empty());
            }
            other => panic!("{other:?}"),
        }
        match &msgs[1] {
            LlmMessage::User { parts, .. } => assert_eq!(parts, &["改成看 b".to_string()]),
            other => panic!("{other:?}"),
        }
        match &msgs[2] {
            LlmMessage::Assistant { content, .. } => assert_eq!(content.as_deref(), Some("好了")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn steer_without_running_reply_is_rejected() {
        let hub = AgentHub::new();
        assert!(hub.steer("s1", "看看这个").is_err());
        assert!(hub.steer("s1", "   ").is_err(), "空白插话不该进 run");
    }

    #[test]
    fn http_error_body_yields_readable_reason() {
        // OpenAI 兼容端点：错误体是嵌套 JSON，只留 message 一句
        let nested = r#"{"error":{"message":"Loading model","type":"unavailable_error"}}"#;
        assert_eq!(http_error_reason(nested), "Loading model");
        // 扁平形态（部分网关直接给 message）
        assert_eq!(http_error_reason(r#"{"message":"鉴权失败"}"#), "鉴权失败");
        // 非 JSON 错误体：换行压成空格，不撑开版面
        assert_eq!(http_error_reason("502\nBad Gateway"), "502 Bad Gateway");
    }

    #[test]
    fn clean_title_rules() {
        assert_eq!(clean_title("标题：「关于 Rust 的讨论」\n第二行"), "关于 Rust 的讨论");
        assert_eq!(clean_title("1. 部署方案"), "部署方案");
        assert_eq!(
            clean_title("这是一个非常非常非常非常非常长的标题超出十六字"),
            "这是一个非常非常非常非常非常长的"
        );
        assert_eq!(clean_title(""), "");
    }

    #[test]
    fn args_summary_shapes_objects() {
        assert_eq!(
            args_summary(&json!({ "path": "a.md", "limit": 10 })),
            "limit: 10，path: a.md"
        );
        let long = "很".repeat(61);
        let out = args_summary(&json!({ "query": long }));
        assert!(out.ends_with("…") && out.chars().count() < 70);
    }

    #[test]
    fn tool_row_shape_and_pending_prefix() {
        let row = ToolRow {
            run_id: "c1".into(),
            name: "read_file".into(),
            status: "done",
            args: "{\"path\":\"a.md\"}".into(),
            args_summary: "path: a.md".into(),
            result_summary: "10 行".into(),
            result: "内容".into(),
            is_error: false,
        };
        let v = row.to_value();
        assert_eq!(v["kind"], json!("tool"));
        assert_eq!(v["run"]["status"], json!("done"));
        assert_eq!(v["run"]["args"]["path"], json!("a.md"));
        assert_eq!(v["run"]["result"], json!("内容"));
        assert!(PENDING_RUN_ID_PREFIX.starts_with("pending:"));
    }

    /// 最小假服务：按给定响应逐连接回包（读完请求头即回，body 忽略）。
    fn spawn_http(responses: Vec<&'static str>) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for response in responses {
                let Ok((mut socket, _)) = listener.accept() else { return };
                let mut head = Vec::new();
                let mut buf = [0u8; 512];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match std::io::Read::read(&mut socket, &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = std::io::Write::write_all(&mut socket, response.as_bytes());
                let _ = std::io::Write::flush(&mut socket);
            }
        });
        port
    }

    fn test_request(base_url: String) -> StreamRequest {
        StreamRequest {
            base_url,
            api_key: "k".into(),
            model: "m".into(),
            messages: vec![LlmMessage::User { parts: vec!["hi".into()], images: Vec::new() }],
            tools: Vec::new(),
            reasoning_effort: None,
            max_tokens: None,
        }
    }

    fn local_client(base_url: &str) -> reqwest::Client {
        let policy = crate::net_guard::policy_for_configured_url(base_url);
        crate::net_guard::client_for(policy, crate::net_guard::ClientTimeout::IdleRead(5)).unwrap()
    }

    #[tokio::test]
    async fn loading_model_503_is_retried_until_the_stream_starts() {
        // 回归：llama-server 加载期就在端口上回 503 Loading model，
        // 旧实现把它当终局错误直接失败，用户看到「模型还在加载就报错」。
        let loading = concat!(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\n",
            "Connection: close\r\n\r\n",
            r#"{"error":{"message":"Loading model","type":"unavailable_error","code":503}}"#
        );
        let ok = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let port = spawn_http(vec![loading, ok]);
        let base_url = format!("http://127.0.0.1:{port}/v1");
        let client = local_client(&base_url);
        let req = test_request(base_url);
        let (tx, mut cancel) = watch::channel(false);
        let _keep = tx;

        let mut text = String::new();
        let mut notices: Vec<RetryWait> = Vec::new();
        let mut requests = 0;
        let result = stream_with_retry(
            &client,
            &req,
            &mut cancel,
            &mut |event| {
                if let StreamEvent::TextDelta(t) = event {
                    text.push_str(&t);
                }
            },
            &mut |wait, _| notices.push(wait),
            &mut || requests += 1,
            RetryPolicy { ready_poll: std::time::Duration::from_millis(1), ..RetryPolicy::default() },
            true,
        )
        .await;

        assert!(matches!(result, Ok(StopReason::Stop)));
        assert_eq!(text, "hi");
        assert_eq!(notices.len(), 1, "加载中只等一轮就成功");
        assert!(notices[0].ready && notices[0].max_attempts == 0, "就绪等待不按次数封顶");
        // 每次真实发出请求都要通知一次：界面靠它重置等待态，重试后新一轮同样要显示
        assert_eq!(requests, 2, "503 一轮 + 成功一轮各发一次请求通知");
    }

    #[tokio::test]
    async fn stop_interrupts_the_wait_between_retries() {
        // 停止不能等退避 / 就绪轮询走完：等待期间收到取消即收场
        let loading = concat!(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\n",
            "Connection: close\r\n\r\n",
            r#"{"error":{"message":"Loading model","type":"unavailable_error"}}"#
        );
        let port = spawn_http(vec![loading]);
        let base_url = format!("http://127.0.0.1:{port}/v1");
        let client = local_client(&base_url);
        let req = test_request(base_url);
        let (tx, mut cancel) = watch::channel(false);
        let stop = tx.clone();

        let result = stream_with_retry(
            &client,
            &req,
            &mut cancel,
            &mut |_| {},
            // 第一次等待提示发出即点停止：长轮询（5s）不该真的走完
            &mut |_, _| {
                let _ = stop.send(true);
            },
            &mut || {},
            RetryPolicy {
                ready_poll: std::time::Duration::from_secs(5),
                ..RetryPolicy::default()
            },
            true,
        )
        .await;
        assert!(matches!(result, Err(StreamError::Aborted)));
    }

    #[tokio::test]
    async fn auth_failure_is_not_retried() {
        let unauthorized = concat!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\n",
            "Connection: close\r\n\r\n",
            r#"{"error":{"message":"Invalid API Key"}}"#
        );
        let port = spawn_http(vec![unauthorized]);
        let base_url = format!("http://127.0.0.1:{port}/v1");
        let client = local_client(&base_url);
        let req = test_request(base_url);
        let (tx, mut cancel) = watch::channel(false);
        let _keep = tx;

        let mut notices = Vec::new();
        let result = stream_with_retry(
            &client,
            &req,
            &mut cancel,
            &mut |_| {},
            &mut |wait, _| notices.push(wait),
            &mut || {},
            RetryPolicy::default(),
            true,
        )
        .await;
        match result {
            Err(StreamError::Http { status: 401, .. }) => {}
            other => panic!("401 应按终局失败收场：{other:?}"),
        }
        assert!(notices.is_empty(), "不可重试的失败不该发等待态");
    }
}
