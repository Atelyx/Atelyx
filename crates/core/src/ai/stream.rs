//! OpenAI 兼容流式客户端：SSE 请求、帧解析与非流式兜底。
//! 解析器为纯函数（喂帧 → 事件序列）；工具调用分片按 `index` 槽位拼装。

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{json, Value};

/// 单个读块的等待上限：首字节前是排队 / 长提示词 / 思考模型的首 token 延迟，
/// 流开始后是两次增量之间的停顿。网关排队常见几十秒，故给足 5 分钟。
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// 线上消息（与 OpenAI chat.completions 消息同构；用户内容为文本段序列，
/// 引用文件内容以文本段内联，图片附件以 image_url 段上行）。
#[derive(Debug, Clone)]
pub enum LlmMessage {
    System { content: String },
    User {
        parts: Vec<String>,
        /// 图片附件的 dataURL（`data:image/...;base64,...`；空 = 无图片）。
        images: Vec<String>,
    },
    Assistant {
        content: Option<String>,
        tool_calls: Vec<ToolCall>,
    },
    Tool { tool_call_id: String, content: String },
}

/// 助手消息里的完整工具调用。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// 原始 JSON 参数文本（空 = "{}"）。
    pub arguments: String,
}

/// 工具声明（function calling 名册项）。
#[derive(Debug, Clone)]
pub struct ToolDecl {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// 推理努力等级（缺省 / off 不下发字段）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReasoningEffort {
    Off,
    Low,
    Medium,
    High,
}

impl ReasoningEffort {
    fn wire(self) -> Option<&'static str> {
        match self {
            ReasoningEffort::Off => None,
            ReasoningEffort::Low => Some("low"),
            ReasoningEffort::Medium => Some("medium"),
            ReasoningEffort::High => Some("high"),
        }
    }

    /// 线格式（覆盖存储 / 请求字段取值）→ 枚举。off = 显式关闭（同样不下发字段）。
    pub fn parse_wire(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }
}

/// 一次流式请求的全部输入。
#[derive(Debug, Clone)]
pub struct StreamRequest {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub messages: Vec<LlmMessage>,
    pub tools: Vec<ToolDecl>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub max_tokens: Option<u32>,
}

/// 停止原因（网关取值归一）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Stop,
    ToolCalls,
    MaxTokens,
}

impl StopReason {
    fn parse(raw: &str) -> Self {
        match raw {
            "tool_calls" | "function_call" => StopReason::ToolCalls,
            "length" => StopReason::MaxTokens,
            _ => StopReason::Stop,
        }
    }
}

/// 解析器产出的增量事件（与网络解耦，供 UI 与循环消费）。
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    /// 参数分片（含 id / name 首片）；参数累积由解析器持有，UI 可据此画「生成中」行。
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        args_delta: String,
    },
    /// 流末一次性发出的完整工具调用（携带流内槽位 index，按槽位序）。
    ToolCall { index: usize, call: ToolCall },
    /// 本帧携带的计费用量（OpenAI `usage`；网关不回则整轮没有该事件）。
    Usage(TokenUsage),
    Finish { reason: StopReason },
}

/// 一次请求的 token 计费：`prompt` 同时就是该次请求的上下文占用。
/// 缓存读与思考 token 是细分项，缺省（网关不回）为 0，total 只含 prompt + completion。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub prompt: u64,
    pub completion: u64,
    /// 命中缓存的前缀 token（`prompt_tokens_details.cached_tokens`）。
    pub cached: u64,
    /// 输出里思考部分的 token（`completion_tokens_details.reasoning_tokens`）。
    pub reasoning: u64,
}

impl TokenUsage {
    pub fn total(&self) -> u64 {
        self.prompt + self.completion
    }

    pub fn add(&mut self, other: &TokenUsage) {
        self.prompt += other.prompt;
        self.completion += other.completion;
        self.cached += other.cached;
        self.reasoning += other.reasoning;
    }

    /// 从帧顶层 `usage` 取值；没有计费字段返回 None（心跳帧 / 普通增量帧）。
    pub fn from_frame(v: &Value) -> Option<TokenUsage> {
        let usage = v.get("usage")?;
        let prompt = usage.get("prompt_tokens").and_then(Value::as_u64);
        let completion = usage.get("completion_tokens").and_then(Value::as_u64);
        if prompt.is_none() && completion.is_none() {
            return None;
        }
        Some(TokenUsage {
            prompt: prompt.unwrap_or(0),
            completion: completion.unwrap_or(0),
            cached: usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            reasoning: usage
                .pointer("/completion_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        })
    }

    /// 落会话的字段形态（缺项不写，读侧按缺省 0 处理）。
    pub fn to_value(&self) -> Value {
        json!({
            "prompt": self.prompt,
            "completion": self.completion,
            "cached": self.cached,
            "reasoning": self.reasoning,
            "total": self.total(),
        })
    }
}

#[derive(Debug, Clone)]
pub enum StreamError {
    /// 请求未建立或未收到任何事件（传输级失败，可重试）。
    Transport(String),
    /// 流已开始后的失败（不可重试）。
    MidStream(String),
    /// HTTP 非 2xx（body 文本与 `Retry-After` 随行）。
    Http {
        status: u16,
        body: String,
        retry_after: Option<Duration>,
    },
    /// 调用方取消。
    Aborted,
}

/// 失败类别：服务未就绪等它起来、短暂故障退避、其余不可重试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    /// 服务还没起来：加载模型、暂无可用槽位，或本机服务端口还没监听
    /// （llama-server / 托管插件在启动窗口内连 HTTP 都接不上）。
    Ready,
    /// 限流与服务端故障。
    Transient,
    /// 终局失败（认证、协议、流内损坏等）。
    None,
}

impl StreamError {
    /// `local` = 目标地址是本机 / 局域网自建服务：这类端点连接被拒、等响应头超时
    /// 都意味着「服务正在加载模型还没开始接请求」，按就绪等待处理而不是有界退避。
    pub fn retry_class(&self, local: bool) -> RetryClass {
        match self {
            StreamError::Transport(_) if local => RetryClass::Ready,
            StreamError::Transport(_) => RetryClass::Transient,
            StreamError::Http { status, body, .. } => http_retry_class(*status, body, local),
            StreamError::MidStream(_) | StreamError::Aborted => RetryClass::None,
        }
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            StreamError::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// HTTP 失败分类：503 且是「服务未就绪」体 → 等就绪，其它 5xx / 429 → 有界退避。
/// 本机服务的 503 一律按未就绪（本地 llama-server 与托管插件的启动期都只回 503）。
fn http_retry_class(status: u16, body: &str, local: bool) -> RetryClass {
    if status == 503 && (local || body_is_unavailable(body)) {
        return RetryClass::Ready;
    }
    match status {
        429 | 500..=599 => RetryClass::Transient,
        _ => RetryClass::None,
    }
}

/// 未就绪体识别：OpenAI 兼容端点用 `unavailable_error`；llama-server 文案是 `Loading model`；
/// 托管插件等不到服务就绪时回 `auto_start_timeout`。
fn body_is_unavailable(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("unavailable_error") || lower.contains("loading model") || lower.contains("auto_start_timeout")
}

/// 重试节奏：有界指数退避；服务未就绪时按固定间隔轮询，总预算封顶。
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub initial_delay: Duration,
    pub max_delay: Duration,
    pub ready_poll: Duration,
    pub ready_budget: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            initial_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(10),
            ready_poll: Duration::from_secs(3),
            ready_budget: Duration::from_secs(300),
        }
    }
}

/// 下一次等待：`ready` = 等服务就绪（无上限，受预算约束），否则是有界退避的第几次。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryWait {
    pub delay: Duration,
    pub attempt: u32,
    /// 有界退避上限；0 = 无上限。
    pub max_attempts: u32,
    pub ready: bool,
}

/// 一次请求的重试预算：两类失败各自记账，耗尽的类别不再给出等待。
pub struct RetryBudget {
    policy: RetryPolicy,
    /// 目标是否本机 / 局域网自建服务（决定传输级失败算就绪等待还是短暂故障）。
    local: bool,
    attempts: u32,
    ready_since: Option<std::time::Instant>,
    ready_attempts: u32,
}

impl RetryBudget {
    pub fn new(policy: RetryPolicy, local: bool) -> Self {
        Self {
            policy,
            local,
            attempts: 0,
            ready_since: None,
            ready_attempts: 0,
        }
    }

    /// 按失败类别给下一次等待；`None` = 该类别预算已尽，按最终失败收场。
    pub fn next_wait(&mut self, error: &StreamError, now: std::time::Instant) -> Option<RetryWait> {
        match error.retry_class(self.local) {
            RetryClass::Ready => {
                let since = *self.ready_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= self.policy.ready_budget {
                    return None;
                }
                self.ready_attempts += 1;
                Some(RetryWait {
                    delay: self.policy.ready_poll,
                    attempt: self.ready_attempts,
                    max_attempts: 0,
                    ready: true,
                })
            }
            RetryClass::Transient => {
                if self.attempts >= self.policy.max_attempts {
                    return None;
                }
                self.attempts += 1;
                let exp = self.attempts.saturating_sub(1).min(10);
                let backoff = self
                    .policy
                    .initial_delay
                    .saturating_mul(1u32 << exp)
                    .min(self.policy.max_delay);
                // 提供方给出的 Retry-After 优先，但仍受上限约束（避免被一条指令挂死）
                let delay = error
                    .retry_after()
                    .map(|d| d.min(self.policy.max_delay))
                    .unwrap_or(backoff);
                Some(RetryWait {
                    delay,
                    attempt: self.attempts,
                    max_attempts: self.policy.max_attempts,
                    ready: false,
                })
            }
            RetryClass::None => None,
        }
    }
}

// ===== 解析器 =====

#[derive(Default)]
struct ToolSlot {
    id: String,
    name: String,
    arguments: String,
}

/// 帧解析累积器：跨帧持有工具调用槽位；`saw_event` 供非流式兜底判定。
#[derive(Default)]
pub struct StreamAccum {
    text: String,
    reasoning: String,
    tool_slots: BTreeMap<usize, ToolSlot>,
    saw_event: bool,
    /// 终止事件只发一次：finish_reason 帧与 `[DONE]` 可能先后或同批到达。
    finish_emitted: bool,
}

impl StreamAccum {
    pub fn new() -> Self {
        Self::default()
    }

    /// 本轮已收到的正文增量（供「流开始后」判定与兜底重组）。
    pub fn has_seen_event(&self) -> bool {
        self.saw_event
    }

    /// 喂入一个 SSE 帧（单个 `data:` 行的内容，已去前缀）；返回产出事件。
    /// `frame` 为 `data: ` 之后的载荷。
    pub fn feed(&mut self, frame: &str) -> Vec<StreamEvent> {
        let frame = frame.trim();
        if frame == "[DONE]" {
            // 收束信号在部分网关替代 finish_reason：补齐终止事件，网络层据此立即返回，
            // 否则要等连接关闭（或读超时）才判定收束，被误报为「空闲超时」中断
            let mut events = self.finish();
            if !self.finish_emitted {
                self.finish_emitted = true;
                let reason = if events.is_empty() {
                    StopReason::Stop
                } else {
                    StopReason::ToolCalls
                };
                events.push(StreamEvent::Finish { reason });
            }
            return events;
        }
        let Ok(v) = serde_json::from_str::<Value>(frame) else {
            return Vec::new(); // 单帧解析失败跳过（网关噪声）
        };
        // HTTP 200 中的错误事件如实上抛（以 [错误] 文本进正文，供面板呈现）
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| err.to_string());
            return vec![
                StreamEvent::TextDelta(format!("[错误]{msg}")),
                StreamEvent::Finish {
                    reason: StopReason::Stop,
                },
            ];
        }
        let Some(choice) = v.get("choices").and_then(Value::as_array).and_then(|c| c.first())
        else {
            // 计费帧通常带空 choices：先把 usage 交出去，别当成噪声丢掉
            return TokenUsage::from_frame(&v)
                .map(StreamEvent::Usage)
                .into_iter()
                .collect();
        };
        let delta = choice.get("delta");
        let mut events = TokenUsage::from_frame(&v)
            .map(StreamEvent::Usage)
            .into_iter()
            .collect::<Vec<_>>();
        if delta.is_none() {
            // 非流式形状（网关忽略 stream:true 返回整 JSON）：按完整消息一次性落地
            if let Some(message) = choice.get("message") {
                if let Some(t) = message.get("content").and_then(Value::as_str) {
                    if !t.is_empty() {
                        self.text.push_str(t);
                        events.push(StreamEvent::TextDelta(t.to_string()));
                    }
                }
                if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                    // 整包兜底只有工具调用、没有正文：也算流已开始（EOF 收尾据此补发调用）
                    self.saw_event = self.saw_event || !calls.is_empty();
                    for call in calls {
                        let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let slot = self.tool_slots.entry(index).or_default();
                        slot.id = call
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        slot.name = call
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        slot.arguments = call
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                    }
                }
            }
        }
        if let Some(d) = delta {
            if let Some(t) = d.get("content").and_then(Value::as_str) {
                if !t.is_empty() {
                    self.text.push_str(t);
                    events.push(StreamEvent::TextDelta(t.to_string()));
                }
            }
            if let Some(r) = reasoning_of(d) {
                self.reasoning.push_str(&r);
                events.push(StreamEvent::ReasoningDelta(r));
            }
            if let Some(calls) = d.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let slot = self.tool_slots.entry(index).or_default();
                    let mut id = None;
                    let mut name = None;
                    if let Some(i) = call.get("id").and_then(Value::as_str) {
                        if !i.is_empty() {
                            slot.id = i.to_string();
                            id = Some(i.to_string());
                        }
                    }
                    if let Some(n) = call
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                    {
                        if !n.is_empty() {
                            slot.name = n.to_string();
                            name = Some(n.to_string());
                        }
                    }
                    let args_delta = call
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if !args_delta.is_empty() {
                        slot.arguments.push_str(&args_delta);
                    }
                    if id.is_some() || name.is_some() || !args_delta.is_empty() {
                        events.push(StreamEvent::ToolCallDelta {
                            index,
                            id,
                            name,
                            args_delta,
                        });
                    }
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            if !reason.is_empty() {
                let mut out = events;
                out.extend(self.finish());
                if !self.finish_emitted {
                    self.finish_emitted = true;
                    out.push(StreamEvent::Finish {
                        reason: StopReason::parse(reason),
                    });
                }
                return out;
            }
        }
        // 纯计费帧不算「流已开始」：超时定级与空响应兜底只看正文 / 推理 / 工具
        self.saw_event = self.saw_event
            || events
                .iter()
                .any(|e| !matches!(e, StreamEvent::Usage(_)));
        events
    }

    /// 流末收敛：发出完整工具调用（携带槽位 index，按槽位序）。
    fn finish(&mut self) -> Vec<StreamEvent> {
        self.saw_event = true;
        let slots = std::mem::take(&mut self.tool_slots);
        slots
            .into_iter()
            .map(|(index, s)| StreamEvent::ToolCall {
                index,
                call: ToolCall {
                    id: s.id,
                    name: s.name,
                    arguments: s.arguments,
                },
            })
            .collect()
    }
}

fn reasoning_of(delta: &Value) -> Option<String> {
    for key in ["reasoning_content", "reasoning", "reasoning_text"] {
        if let Some(s) = delta.get(key).and_then(Value::as_str) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// 请求体组装（ messages / tools / reasoning_effort / max_tokens；流式恒开）。
/// `stream_options.include_usage` 让 OpenAI 兼容端点在收尾帧回计费用量（多数网关本就回；
/// 不认识该字段的实现会忽略它）。
pub fn request_body(req: &StreamRequest) -> Value {
    let mut body = json!({
        "model": req.model,
        "stream": true,
        "stream_options": { "include_usage": true },
        "messages": req.messages.iter().map(message_to_wire).collect::<Vec<_>>(),
    });
    if !req.tools.is_empty() {
        body["tools"] = json!(req
            .tools
            .iter()
            .map(|t| json!({
                "type": "function",
                "function": { "name": t.name, "description": t.description, "parameters": t.parameters }
            }))
            .collect::<Vec<_>>());
    }
    if let Some(effort) = req.reasoning_effort.and_then(|e| e.wire()) {
        body["reasoning_effort"] = json!(effort);
    }
    if let Some(max) = req.max_tokens {
        body["max_tokens"] = json!(max);
    }
    body
}

fn message_to_wire(m: &LlmMessage) -> Value {
    match m {
        LlmMessage::System { content } => json!({ "role": "system", "content": content }),
        LlmMessage::User { parts, images } => {
            // 单文本段且无图片 = 纯字符串 content（部分端点对 multipart 数组更挑剔）；
            // 其余 = 文本段 + 图片段数组
            if images.is_empty() && parts.len() == 1 {
                json!({ "role": "user", "content": parts[0] })
            } else {
                let mut content: Vec<Value> = parts
                    .iter()
                    .map(|p| json!({ "type": "text", "text": p }))
                    .collect();
                content.extend(images.iter().map(|url| {
                    json!({ "type": "image_url", "image_url": { "url": url } })
                }));
                json!({ "role": "user", "content": content })
            }
        }
        LlmMessage::Assistant { content, tool_calls } => {
            let mut obj = serde_json::Map::new();
            obj.insert("role".into(), json!("assistant"));
            // 空串按规范置 null（部分网关对空串 500）
            obj.insert(
                "content".into(),
                content.as_deref().filter(|c| !c.is_empty()).map(|c| json!(c)).unwrap_or(Value::Null),
            );
            if !tool_calls.is_empty() {
                obj.insert(
                    "tool_calls".into(),
                    json!(tool_calls
                        .iter()
                        .map(|c| json!({
                            "id": c.id,
                            "type": "function",
                            "function": { "name": c.name, "arguments": c.arguments }
                        }))
                        .collect::<Vec<_>>()),
                );
            }
            Value::Object(obj)
        }
        LlmMessage::Tool {
            tool_call_id,
            content,
        } => json!({ "role": "tool", "tool_call_id": tool_call_id, "content": content }),
    }
}

// ===== 网络层 =====

/// 执行流式请求：逐帧喂累积器、回调产出事件；返回停止原因。
/// `on_event` 在流期间逐事件回调（错误事件也会经回调送达，随后以 Finish 收敛）。
/// 空闲超时（每读块 `STREAM_IDLE_TIMEOUT`）与取消（future 被 drop / select 竞争）由调用方控制。
pub async fn stream(
    client: &reqwest::Client,
    req: &StreamRequest,
    mut on_event: impl FnMut(StreamEvent),
) -> Result<StopReason, StreamError> {
    let url = format!("{}/chat/completions", req.base_url.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .bearer_auth(&req.api_key)
        .json(&request_body(req))
        .send()
        .await
        .map_err(send_error)?;
    let status = resp.status();
    if !status.is_success() {
        let retry_after = parse_retry_after(resp.headers());
        let body = resp.text().await.unwrap_or_default();
        return Err(StreamError::Http {
            status: status.as_u16(),
            body,
            retry_after,
        });
    }
    let mut accum = StreamAccum::new();
    // 字节缓冲：多字节字符可能被网络块边界切开，只在完整帧边界解码
    let mut buffer: Vec<u8> = Vec::new();
    let mut bytes = resp.bytes_stream();
    let mut finish: Option<StopReason> = None;
    loop {
        let chunk = {
            // 逐块读取（空闲超时包裹；超时按「流是否已开始」定级 Transport/MidStream）
            let fut = futures_util::StreamExt::next(&mut bytes);
            match tokio::time::timeout(STREAM_IDLE_TIMEOUT, fut).await {
                Err(_) => {
                    let secs = STREAM_IDLE_TIMEOUT.as_secs();
                    if accum.has_seen_event() {
                        return Err(StreamError::MidStream(format!("流式响应停顿超过 {secs} 秒")));
                    }
                    return Err(StreamError::Transport(format!("等待模型首个响应超过 {secs} 秒")));
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    return if accum.has_seen_event() {
                        Err(StreamError::MidStream(e.to_string()))
                    } else {
                        Err(StreamError::Transport(e.to_string()))
                    }
                }
                Ok(Some(Ok(bytes))) => bytes,
            }
        };
        buffer.extend_from_slice(&chunk);
        for frame in take_frames(&mut buffer) {
            for event in feed_frame(&mut accum, &frame) {
                match event {
                    StreamEvent::Finish { reason } => finish = Some(reason),
                    other => on_event(other),
                }
            }
            if let Some(reason) = finish {
                return Ok(reason);
            }
        }
    }
    // 流结束但未收到 Finish：残留兜底（网关忽略 stream:true 返回整 JSON 等）
    let tail = String::from_utf8_lossy(&buffer).into_owned();
    if !tail.trim().is_empty() {
        for event in feed_frame(&mut accum, &tail) {
            match event {
                StreamEvent::Finish { reason } => finish = Some(reason),
                other => on_event(other),
            }
        }
    }
    if let Some(reason) = finish {
        return Ok(reason);
    }
    if !accum.has_seen_event() {
        return Err(StreamError::Transport("未收到任何流式事件".into()));
    }
    // 网关未发 finish_reason / [DONE] 直接断流：已拼装的工具调用仍要交付，
    // 否则本轮变成无动作空回复
    let pending = accum.finish();
    let reason = if pending.is_empty() {
        StopReason::Stop
    } else {
        StopReason::ToolCalls
    };
    for event in pending {
        on_event(event);
    }
    Ok(reason)
}

/// 请求阶段的失败：超时按「连不上 / 等不到响应头」分开说，与协议错误区分开，便于界面照实展示。
fn send_error(e: reqwest::Error) -> StreamError {
    if e.is_connect() && e.is_timeout() {
        return StreamError::Transport("连接模型服务超时".into());
    }
    if e.is_timeout() {
        return StreamError::Transport(format!(
            "等待模型首个响应超过 {} 秒",
            STREAM_IDLE_TIMEOUT.as_secs()
        ));
    }
    StreamError::Transport(e.to_string())
}

/// `Retry-After` 只认秒数形态（HTTP-date 形态罕见，忽略后按本地退避）。
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let secs: u64 = value.trim().parse().ok()?;
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// 喂入一个完整 SSE 帧（可能含多个 `data:` 行）。
fn feed_frame(accum: &mut StreamAccum, frame: &str) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    for line in frame.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue; // event:/id:/注释行忽略
        };
        let data = data.strip_prefix(' ').unwrap_or(data);
        if data.is_empty() {
            continue;
        }
        events.extend(accum.feed(data));
    }
    events
}

/// 取出完整帧：只在帧边界解码 UTF-8，跨块被切开的多字节字符不受影响。
/// 完整帧仍解码失败说明上游内容损坏：按 lossy 保留可读文本并留日志，不丢整帧。
fn take_frames(buffer: &mut Vec<u8>) -> Vec<String> {
    let mut out = Vec::new();
    while let Some((end, consume)) = find_frame_end(buffer) {
        let raw = &buffer[..end];
        let frame = match std::str::from_utf8(raw) {
            Ok(frame) => frame.to_string(),
            Err(e) => {
                eprintln!("SSE 帧不是合法 UTF-8（{e}）：按替换字符保留");
                String::from_utf8_lossy(raw).into_owned()
            }
        };
        buffer.drain(..consume);
        out.push(frame);
    }
    out
}

/// 找下一帧边界：返回（内容终点，消费长度），兼容 `\n\n` 与 `\r\n\r\n`。
fn find_frame_end(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\n' {
            if bytes[i + 1] == b'\n' {
                return Some((i, i + 2));
            }
            if bytes[i + 1] == b'\r' && i + 2 < bytes.len() && bytes[i + 2] == b'\n' {
                return Some((i, i + 3));
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(acc: &mut StreamAccum, frame: &str) -> Vec<StreamEvent> {
        feed_frame(acc, frame)
    }

    #[test]
    fn text_and_reasoning_deltas() {
        let mut acc = StreamAccum::new();
        let events = feed(
            &mut acc,
            "data: {\"choices\":[{\"delta\":{\"content\":\"你\",\"reasoning_content\":\"想\"}}]}\n\n",
        );
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("你".into()),
                StreamEvent::ReasoningDelta("想".into()),
            ]
        );
        // reasoning 多字段探测：reasoning / reasoning_text 同样接受；空串拒绝
        let events = feed(
            &mut acc,
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"继续\"}}]}\n\n",
        );
        assert_eq!(events, vec![StreamEvent::ReasoningDelta("继续".into())]);
        let events = feed(
            &mut acc,
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"\"}}]}\n\n",
        );
        assert!(events.is_empty());
    }

    #[test]
    fn tool_call_slots_assemble_and_complete_at_done() {
        let delta_frame = |calls: Value| {
            format!(
                "data: {}\n\n",
                json!({ "choices": [{ "delta": { "tool_calls": [calls] } }] })
            )
        };
        let mut acc = StreamAccum::new();
        let _ = feed(
            &mut acc,
            &delta_frame(json!({
                "index": 0, "id": "c1",
                "function": { "name": "read_file", "arguments": "{\"path\"" }
            })),
        );
        let _ = feed(
            &mut acc,
            &delta_frame(json!({
                "index": 0,
                "function": { "arguments": ":\"a.md\"}" }
            })),
        );
        let _ = feed(
            &mut acc,
            &delta_frame(json!({
                "index": 1, "id": "c2",
                "function": { "name": "glob", "arguments": "{}" }
            })),
        );
        let events = feed(&mut acc, "data: [DONE]\n\n");
        // [DONE] 除落完整工具调用外还要补终止事件：只发 [DONE] 的网关据此立即收束
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall { index: 0, call: ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: "{\"path\":\"a.md\"}".into(),
                } },
                StreamEvent::ToolCall { index: 1, call: ToolCall {
                    id: "c2".into(),
                    name: "glob".into(),
                    arguments: "{}".into(),
                } },
                StreamEvent::Finish { reason: StopReason::ToolCalls },
            ]
        );
    }

    #[test]
    fn pending_tool_calls_flush_when_stream_ends_without_finish() {
        let mut acc = StreamAccum::new();
        let _ = feed(
            &mut acc,
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"glob\",\"arguments\":\"{}\"}}]}}]}\n\n",
        );
        assert!(acc.has_seen_event());
        // 直接断流（无 finish_reason / [DONE]）：收尾仍要交出已拼装的完整调用
        assert_eq!(
            acc.finish(),
            vec![StreamEvent::ToolCall {
                index: 0,
                call: ToolCall {
                    id: "c1".into(),
                    name: "glob".into(),
                    arguments: "{}".into(),
                },
            }]
        );
    }

    #[test]
    fn finish_reason_normalizes_and_flushes_calls() {
        let mut acc = StreamAccum::new();
        let _ = feed(
            &mut acc,
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"glob\",\"arguments\":\"{}\"}}]}}]}\n\n",
        );
        let events = feed(
            &mut acc,
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        );
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall { index: 0, call: ToolCall {
                    id: "c1".into(),
                    name: "glob".into(),
                    arguments: "{}".into(),
                } },
                StreamEvent::Finish {
                    reason: StopReason::ToolCalls
                },
            ]
        );
        let mut acc = StreamAccum::new();
        let events = feed(
            &mut acc,
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
        );
        assert_eq!(
            events.last(),
            Some(&StreamEvent::Finish {
                reason: StopReason::MaxTokens
            })
        );
    }

    #[test]
    fn crlf_frames_and_noise_lines_skipped() {
        let mut acc = StreamAccum::new();
        let events = feed(
            &mut acc,
            "data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\r\n\r\n:keepalive\n\n",
        );
        assert_eq!(events, vec![StreamEvent::TextDelta("a".into())]);
    }

    #[test]
    fn utf8_split_across_chunks_decodes_at_frame_boundary() {
        // 网络块可能在多字节字符中间切开：帧边界出现前不得解码，否则「你」会变替换字符
        let frame = "data: {\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n";
        let bytes = frame.as_bytes();
        let cut = frame.find('你').expect("fixture 含中文") + 1;
        let mut buffer: Vec<u8> = Vec::new();
        buffer.extend_from_slice(&bytes[..cut]);
        assert!(take_frames(&mut buffer).is_empty());
        buffer.extend_from_slice(&bytes[cut..]);
        let frames = take_frames(&mut buffer);
        assert_eq!(frames.len(), 1);
        let mut acc = StreamAccum::new();
        let events = feed_frame(&mut acc, &frames[0]);
        assert_eq!(events, vec![StreamEvent::TextDelta("你好".into())]);
        assert!(buffer.is_empty());
    }

    #[test]
    fn error_event_surfaces_as_text() {
        let mut acc = StreamAccum::new();
        let events = feed(
            &mut acc,
            "data: {\"error\":{\"message\":\"额度不足\"}}\n\n",
        );
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("[错误]额度不足".into()),
                StreamEvent::Finish {
                    reason: StopReason::Stop
                },
            ]
        );
    }

    #[test]
    fn non_stream_body_fallback_reassembles() {
        // 网关忽略 stream:true 返回整 JSON：message 形状按完整消息一次性落地
        let body = "{\"choices\":[{\"message\":{\"role\":\"assistant\",\"content\":\"完整回复\"},\"finish_reason\":\"stop\"}]}";
        let mut acc = StreamAccum::new();
        let events = feed(&mut acc, &format!("data: {body}\n\n"));
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("完整回复".into()),
                StreamEvent::Finish {
                    reason: StopReason::Stop
                },
            ]
        );
    }

    #[test]
    fn request_body_shape() {
        let req = StreamRequest {
            base_url: "https://api.test/v1".into(),
            api_key: "k".into(),
            model: "m".into(),
            messages: vec![
                LlmMessage::System {
                    content: "s".into(),
                },
                LlmMessage::User {
                    parts: vec!["u1".into(), "u2".into()],
                    images: Vec::new(),
                },
                LlmMessage::Assistant {
                    content: Some("".into()),
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "glob".into(),
                        arguments: "{}".into(),
                    }],
                },
                LlmMessage::Tool {
                    tool_call_id: "c1".into(),
                    content: "结果".into(),
                },
            ],
            tools: vec![ToolDecl {
                name: "glob".into(),
                description: "d".into(),
                parameters: json!({"type": "object"}),
            }],
            reasoning_effort: Some(ReasoningEffort::Off),
            max_tokens: Some(512),
        };
        let body = request_body(&req);
        assert_eq!(body["stream"], json!(true));
        assert_eq!(
            body["stream_options"]["include_usage"],
            json!(true),
            "不开 include_usage 网关可能不回计费帧"
        );
        assert!(body.get("reasoning_effort").is_none(), "off 不下发字段");
        assert_eq!(body["max_tokens"], json!(512));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], json!("system"));
        assert_eq!(
            msgs[1]["content"],
            json!([
                { "type": "text", "text": "u1" },
                { "type": "text", "text": "u2" }
            ])
        );
        assert_eq!(msgs[2]["content"], Value::Null, "空正文按规范置 null");
        assert_eq!(msgs[2]["tool_calls"][0]["id"], json!("c1"));
        assert_eq!(msgs[3]["role"], json!("tool"));
        assert_eq!(body["tools"][0]["function"]["name"], json!("glob"));
    }

    #[test]
    fn user_images_wire_as_multipart_and_single_text_stays_string() {
        let wire = |m: &LlmMessage| message_to_wire(m);
        // 图片随消息 → 文本段 + 图片段数组
        let with_img = wire(&LlmMessage::User {
            parts: vec!["看图".into()],
            images: vec!["data:image/png;base64,QUJD".into()],
        });
        assert_eq!(
            with_img["content"],
            json!([
                { "type": "text", "text": "看图" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,QUJD" } }
            ])
        );
        // 单文本段无图片 = 纯字符串
        let plain = wire(&LlmMessage::User {
            parts: vec!["普通".into()],
            images: Vec::new(),
        });
        assert_eq!(plain["content"], json!("普通"));
    }

    #[test]
    fn usage_only_frame_reports_tokens() {
        // 网关在末帧单独回计费（choices 为空）：不能当成空帧丢掉，否则整轮用量清零
        let body = r#"{"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":34,"prompt_tokens_details":{"cached_tokens":1024},"completion_tokens_details":{"reasoning_tokens":12}}}"#;
        let mut acc = StreamAccum::new();
        let events = feed(&mut acc, &format!("data: {body}\n\n"));
        let usage = match events.as_slice() {
            [StreamEvent::Usage(u)] => *u,
            other => panic!("期望单条 usage 事件，实际 {other:?}"),
        };
        assert_eq!(
            usage,
            TokenUsage {
                prompt: 1200,
                completion: 34,
                cached: 1024,
                reasoning: 12
            }
        );
        assert_eq!(usage.total(), 1234);
        // 计费帧不算「流已开始」：首字节超时分级不能被它触发
        assert!(!acc.saw_event);
    }

    #[test]
    fn delta_frame_with_usage_reports_both() {
        let body = r#"{"choices":[{"index":0,"delta":{"content":"嗨"}}],"usage":{"prompt_tokens":10,"completion_tokens":1}}"#;
        let mut acc = StreamAccum::new();
        let events = feed(&mut acc, &format!("data: {body}\n\n"));
        // 计费事件先于增量出：调用方先累加用量再消费正文，末帧只有 usage 时顺序一致
        assert!(matches!(events[0], StreamEvent::Usage(u) if u.total() == 11));
        assert_eq!(events[1], StreamEvent::TextDelta("嗨".into()));
    }

    fn http_error(status: u16, body: &'static str, retry_after: Option<Duration>) -> StreamError {
        StreamError::Http { status, body: body.into(), retry_after }
    }

    #[test]
    fn loading_model_is_classified_as_wait_for_ready() {
        // llama-server 加载期即在端口上回 503：属于「等服务起来」，不是终局失败
        let loading = http_error(503, r#"{"error":{"message":"Loading model","type":"unavailable_error"}}"#, None);
        assert_eq!(loading.retry_class(false), RetryClass::Ready);
        assert_eq!(loading.retry_class(true), RetryClass::Ready);
        // 托管插件等不到服务就绪时回 503 auto_start_timeout：同样按未就绪等待
        let start_timeout = http_error(503, r#"{"error":{"message":"服务在 180s 内未就绪","type":"auto_start_timeout"}}"#, None);
        assert_eq!(start_timeout.retry_class(false), RetryClass::Ready);
        // 公网端点上的无标记 503 按短暂故障有界重试；本机端点上的 503 一律是服务还没起来
        let gateway = http_error(503, "upstream connect error", None);
        assert_eq!(gateway.retry_class(false), RetryClass::Transient);
        assert_eq!(gateway.retry_class(true), RetryClass::Ready);
        assert_eq!(http_error(429, "", None).retry_class(false), RetryClass::Transient);
        assert_eq!(http_error(500, "", None).retry_class(false), RetryClass::Transient);
        assert_eq!(http_error(401, "", None).retry_class(false), RetryClass::None);
        assert_eq!(StreamError::Aborted.retry_class(true), RetryClass::None);
        assert_eq!(StreamError::MidStream("x".into()).retry_class(true), RetryClass::None);
        // 传输级失败：公网端点按短暂故障退避；本机端点是端口还没监听（模型正在加载）
        assert_eq!(StreamError::Transport("x".into()).retry_class(false), RetryClass::Transient);
        assert_eq!(StreamError::Transport("x".into()).retry_class(true), RetryClass::Ready);
    }

    #[test]
    fn local_transport_failure_waits_within_ready_budget() {
        let policy = RetryPolicy {
            ready_poll: Duration::from_secs(3),
            ready_budget: Duration::from_secs(10),
            ..RetryPolicy::default()
        };
        let start = std::time::Instant::now();
        let mut budget = RetryBudget::new(policy, true);
        // 端口还没监听时反复连不上：不消耗有界重试次数，只在就绪预算内持续等待
        for secs in 0..10 {
            let wait = budget
                .next_wait(&StreamError::Transport("connection refused".into()), start + Duration::from_secs(secs))
                .expect("预算内持续等待");
            assert!(wait.ready && wait.max_attempts == 0);
            assert_eq!(wait.delay, policy.ready_poll);
        }
        assert!(
            budget.next_wait(&StreamError::Transport("x".into()), start + Duration::from_secs(10)).is_none(),
            "超出就绪预算即收场"
        );
    }

    #[test]
    fn bounded_backoff_doubles_until_cap_and_stops_after_budget() {
        let policy = RetryPolicy::default();
        let mut budget = RetryBudget::new(policy, false);
        let now = std::time::Instant::now();
        let mut delays = Vec::new();
        while let Some(wait) = budget.next_wait(&StreamError::Transport("x".into()), now) {
            delays.push(wait.delay);
            assert_eq!(wait.max_attempts, policy.max_attempts);
            assert!(!wait.ready);
        }
        assert_eq!(
            delays,
            vec![
                Duration::from_millis(500),
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
            ],
            "指数退避到上限为止，最多重试 max_attempts 次"
        );

        // 提供方 Retry-After 优先，但不超过本地上限
        let mut budget = RetryBudget::new(policy, false);
        let wait = budget
            .next_wait(&http_error(429, "", Some(Duration::from_secs(3))), now)
            .expect("429 可重试");
        assert_eq!(wait.delay, Duration::from_secs(3));
        let mut budget = RetryBudget::new(policy, false);
        let wait = budget
            .next_wait(&http_error(429, "", Some(Duration::from_secs(60))), now)
            .expect("429 可重试");
        assert_eq!(wait.delay, policy.max_delay, "超上限的 Retry-After 被收敛");
    }

    #[test]
    fn ready_wait_is_unbounded_by_attempts_but_bounded_by_time() {
        let policy = RetryPolicy {
            ready_poll: Duration::from_secs(1),
            ready_budget: Duration::from_secs(10),
            ..RetryPolicy::default()
        };
        let loading = http_error(503, r#"{"error":{"message":"Loading model"}}"#, None);
        let start = std::time::Instant::now();
        let mut budget = RetryBudget::new(policy, false);
        // 次数远超有界上限仍然给等待：模型加载不看尝试次数
        for secs in 0..10 {
            let wait = budget
                .next_wait(&loading, start + Duration::from_secs(secs))
                .expect("预算内持续等待");
            assert!(wait.ready && wait.max_attempts == 0);
            assert_eq!(wait.delay, policy.ready_poll);
        }
        assert!(
            budget.next_wait(&loading, start + Duration::from_secs(10)).is_none(),
            "超出就绪预算即收场"
        );
    }
}
