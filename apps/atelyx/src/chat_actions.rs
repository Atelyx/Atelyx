//! AI 对话面板编排：会话投影、run 事件泵与发送 / 停止 / 重生成 / 压缩 / 命名链。
//! 磁盘真源在 `SessionStore`（只经 commit/load），展示投影由编排动作直接更新、不读回。
//! run 循环在 core，事件经通道进 Elm 循环并按会话身份守卫后应用。

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};


use serde_json::{json, Value};
use tokio::sync::mpsc;

use atelyx_core::ai::{
    agent::{self, AgentHub, RunConfig, RunEvent},
    chat_send,
    edit_host::AiIdentity,
    refs as ai_refs,
    session::{
        AppendBatch, CommitBatch, DeleteEntry, MetaPatch, OverridesPatch, SessionDef, SessionStore,
        StoreSnapshot, TruncateEntry, WriteChainConfig,
    },
    tools::{RepoAccess, SearchConfig, ToolCtx},
};
use atelyx_core::plugin_runtime::{
    ChatChangeKind, ChatEvent, ChatEventParams, ChatHistoryResult, ChatSendParams,
    ChatSessionSummary, ChatSessionWire,
};

use crate::chat_input;
use crate::text_preedit;
use crate::Message;
use crate::App;
use crate::RepoKind;
use crate::ui::i18n;

// ===== 进程级共享运行时 =====

static STORE: OnceLock<Arc<SessionStore>> = OnceLock::new();
static HUB: OnceLock<Arc<AgentHub>> = OnceLock::new();
/// 事件通道槽：发送端常驻 + 接收端由订阅流一次性取走。
/// 接收端槽用 std 锁：订阅流跑在 tokio worker 内，tokio Mutex 的阻塞取用会 panic；
/// 取走仅发生一次且无竞争，std 锁即足够。
type EventSlot<T> = (
    mpsc::UnboundedSender<T>,
    std::sync::Mutex<Option<mpsc::UnboundedReceiver<T>>>,
);

static RUN_EVENTS: OnceLock<EventSlot<RunEvent>> = OnceLock::new();
static CONTROL: OnceLock<EventSlot<ChatMsg>> = OnceLock::new();

fn store() -> &'static Arc<SessionStore> {
    STORE.get_or_init(|| {
        let store = Arc::new(SessionStore::new(WriteChainConfig::default()));
        // 落盘失败观察者 → 控制通道 → Elm（写链线程回调，不得反压）
        let tx = control_channel().0.clone();
        store.install_status_hook(move |status| {
            let _ = tx.send(ChatMsg::PersistStatus(status.map(|e| (e.message, e.at))));
        });
        store.spawn_writer();
        store
    })
}

pub(crate) fn hub() -> &'static Arc<AgentHub> {
    HUB.get_or_init(|| Arc::new(AgentHub::new()))
}

/// 消息流滚动容器 id（视图挂载与滚动命令共用）。
pub fn chat_flow_id() -> iced::widget::Id {
    iced::widget::Id::new("chat-flow")
}

/// 消息流滚到底（跟随与回底浮钮共用；超大偏移由滚动容器钳制到末端）。
pub fn scroll_flow_bottom() -> iced::Task<Message> {
    iced::widget::operation::scroll_to(
        chat_flow_id(),
        iced::widget::scrollable::AbsoluteOffset { x: Some(0.0), y: Some(1.0e9) },
    )
}

pub(crate) fn run_event_channel() -> &'static EventSlot<RunEvent> {
    RUN_EVENTS.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, std::sync::Mutex::new(Some(rx)))
    })
}

/// 控制通道发送端：写盘工作线程等非 Elm 线程用它投递消息（不得阻塞）。
pub(crate) fn control_channel_sender() -> mpsc::UnboundedSender<ChatMsg> {
    control_channel().0.clone()
}

fn control_channel() -> &'static EventSlot<ChatMsg> {
    CONTROL.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, std::sync::Mutex::new(Some(rx)))
    })
}

/// 订阅流取走 run 事件接收端（每进程一次；订阅重建不重复取）。
pub fn take_run_event_receiver() -> Option<mpsc::UnboundedReceiver<RunEvent>> {
    run_event_channel().1.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// 订阅流取走控制事件接收端（persistError 等）。
pub fn take_control_receiver() -> Option<mpsc::UnboundedReceiver<ChatMsg>> {
    control_channel().1.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// run 事件订阅流（core run 循环 → Elm）。
pub fn run_events_subscription() -> iced::Subscription<Message> {
    iced::Subscription::run_with(String::from("chat-run-events"), |_: &String| {
        iced::stream::channel(64, async move |mut output| {
            if let Some(mut rx) = take_run_event_receiver() {
                while let Some(event) = rx.recv().await {
                    let sent = iced::futures::SinkExt::send(&mut output, Message::Chat(ChatMsg::Run(event))).await;
                    if sent.is_err() {
                        break;
                    }
                }
            }
        })
    })
}

/// 控制事件订阅流（写链 persistError 观察者 → Elm）。
pub fn control_subscription() -> iced::Subscription<Message> {
    iced::Subscription::run_with(String::from("chat-control-events"), |_: &String| {
        iced::stream::channel(16, async move |mut output| {
            if let Some(mut rx) = take_control_receiver() {
                while let Some(msg) = rx.recv().await {
                    let sent = iced::futures::SinkExt::send(&mut output, Message::Chat(msg)).await;
                    if sent.is_err() {
                        break;
                    }
                }
            }
        })
    })
}

// ===== 面板状态 =====

/// 面板状态（跨窗口共享一份；会话真源在 store）。
#[derive(Default)]
pub struct ChatState {
    /// 已装载真源的身份键（本地 = 仓库根；空间 = 「服务器地址/空间 id」；None = 未装载）。
    pub session_key: Option<String>,
    /// 会话出线投影（store snapshot 快照；显示真相）。
    pub sessions: Vec<Value>,
    /// 消息正文的 markdown 解析缓存（键 = 源文本哈希；按会话刷新时收敛）。
    pub docs: std::collections::HashMap<u64, atelyx_core::markdown::MarkdownDocument>,
    /// 消息正文选区（按消息段隔离；选区所在正文被替换即作废）。
    pub selection: Option<crate::markdown_select::ChatSelection>,
    /// 发送 / 重生成在等 Agent 提示词取回（空间模式：提示词文件在服务端）。
    pub pending_action: Option<PendingChatAction>,
    /// 已取回待用的 Agent 提示词正文（一次性，随本次发送消费）。
    pub pending_prompt: Option<String>,
    /// 面板级模型选择（None = 未选择，发送前检查拒绝；值形如 `{providerId, model}`）。
    pub model_override: Option<Value>,
    /// 面板级推理等级覆盖（None = 跟随默认不发送；值 = 线格式 low/medium/high）。
    pub effort: Option<String>,
    /// 消息流贴底跟随（true = 新内容自动滚到底；上翻即脱离，回底浮钮恢复）。
    pub follow_bottom: bool,
    /// 会话列表悬停行（操作钮显形用）。
    pub row_hover: Option<String>,
    /// 当前会话（None = 新对话态，首条消息发出时创建会话）。
    pub active: Option<String>,
    /// 输入草稿（自绘输入面真相：文本 / 光标 / 选区 / 组合串 / 撤销栈）。
    pub input: chat_input::Draft,
    /// 本草稿已登记的 # 引用（发送时按正文命中注入；标签删除即作废）。
    pub mention_refs: Vec<atelyx_core::ai::refs::RefEntry>,
    /// # 引用候选浮层（None = 收起）。
    pub mention_picker: Option<MentionPicker>,
    /// 同批按压落在输入面内的标志（外点失焦判定，全局按压消息消费）。
    pub press_inside: bool,
    /// 待发送图片托盘（拖入 / 粘贴 / 选择器；发送时落临时区）。
    pub pending_images: Vec<PendingImage>,
    /// 新对话待固化 Agent（发送首条消息时落会话 agentId）。
    pub draft_agent_id: Option<String>,
    /// 面板级 Agent 选择（上次选择，随面板覆盖持久化；新建会话继承）。
    pub agent_override: Option<String>,
    /// 标题重生成转圈动画节拍（UiTick 在命名在途时递增；视图按计数取旋转角）。
    pub spin_tick: u32,
    /// 活跃 run 的会话集合。
    pub streaming: HashSet<String>,
    /// 请求重试等待态（键 = 消息 id；瞬时，不写会话）。
    pub retrying: std::collections::HashMap<String, crate::chat_stream::RetryNotice>,
    /// 已发出、尚无输出的模型请求（键 = 消息 id，值 = 发出时刻；界面据此显示等待行）。
    pub waiting: std::collections::HashMap<String, std::time::Instant>,
    /// 压缩中的会话。
    pub compacting: Option<String>,
    /// 请求级错误（顶部行展示；X 清除）。
    pub error: Option<String>,
    /// 展开集（键 = 消息 id + 块标识：步骤块「:步骤序」、用户气泡「:user」、助手正文「:body」）。
    pub expanded: HashSet<String>,
    /// 落盘失败（写链观察者回填；恢复自动清除）。
    pub persist_error: Option<(String, i64)>,
    pub sidebar_open: bool,
    pub sidebar_search: String,
    /// 展开行内菜单的会话（重命名 / 删除）。
    pub session_menu: Option<String>,
    /// 删除二段确认（会话 id；与 rollback 同交互模式）。
    pub delete_confirm: Option<String>,
    /// 重新命名请求在途的会话集合（多会话并行，按会话防重）。
    pub renaming: HashSet<String>,
    /// 投影刷新节流（流式增量事件按间隔取样，避免每 token 全量重建）。
    pub last_refresh: Option<std::time::Instant>,
    /// 回滚二段确认（messageId）。
    pub rollback_confirm: Option<String>,
    /// 插件发起的会话 → 发起插件 id（事件转发路由；换仓 / 脱离时清空）。
    pub plugin_sessions: std::collections::HashMap<String, String>,
    /// 插件对话事件序号（快照 rev，单调递增；插件只比较同会话内的先后）。
    pub plugin_event_seq: u64,
}

impl ChatState {
    pub fn new() -> Self {
        // 会话侧栏默认收起：面板初始为「新对话」态，历史会话由用户主动展开
        Self::default()
    }

    /// 当前生效的 Agent：活跃会话严格取会话值（存量会话未设 agentId 不被面板
    /// 上次选择接管）；无活跃会话时回落新对话草稿 → 面板上次选择。
    pub fn active_agent_id(&self) -> Option<String> {
        if let Some(id) = &self.active {
            if let Some(s) = self.sessions.iter().find(|s| s["id"] == json!(id)) {
                return s.get("agentId").and_then(Value::as_str).map(str::to_string);
            }
        }
        self.draft_agent_id
            .clone()
            .or_else(|| self.agent_override.clone())
    }

    fn session_mut(&mut self, id: &str) -> Option<&mut Value> {
        self.sessions.iter_mut().find(|s| s["id"] == json!(id))
    }

    /// 从 store 拉取单会话最新投影（run 事件 / 提交后调用），并预解析消息正文。
    /// 解析缓存按「本会话 ∪ 当前显示会话」收敛——流式期间正文每拍换哈希，只增不删会让
    /// 长对话把整段历史常驻内存；而后台会话的节流刷新不得清掉正在显示的会话缓存。
    fn refresh_session(&mut self, session_id: &str) {
        // 画布卡会话：消息真源在节点 data.messages，解析缓存由画布侧同步
        if crate::canvas_chat::node_of_session(session_id).is_some() {
            return;
        }
        let store = store();
        let messages = store.session_messages(session_id);
        match messages {
            Some(messages) => {
                let mut used: HashSet<u64> = HashSet::new();
                for m in &messages {
                    // user 消息显示原文里的引用标签按 mention 胶囊渲染（refs 作候选传入；
                    // 缓存键并入 refs 签名，防同文不同引用串档）
                    let user_mentions = message_mentions(m);
                    let sources = [
                        m.get("displayContent").and_then(Value::as_str),
                        m.get("content").and_then(Value::as_str),
                    ];
                    for src in sources.into_iter().flatten() {
                        if src.is_empty() {
                            continue;
                        }
                        let is_user_display = m["role"] == json!("user")
                            && !user_mentions.is_empty()
                            && m.get("displayContent").and_then(Value::as_str) == Some(src);
                        let (key, parse) = if is_user_display {
                            let sig: Vec<String> =
                                user_mentions.iter().map(|mn| mn.label.clone()).collect();
                            let _ = &sig;
                            let mns = user_mentions.clone();
                            let src = src.to_string();
                            (
                                doc_key(src.as_str(), &sig),
                                Box::new(move || {
                                    crate::markdown_view::parse_document_with_mentions(&src, mns)
                                })
                                    as Box<dyn FnOnce() -> atelyx_core::markdown::MarkdownDocument>,
                            )
                        } else {
                            let src = src.to_string();
                            (
                                source_hash(src.as_str()),
                                Box::new(move || crate::markdown_view::parse_document(&src))
                                    as Box<dyn FnOnce() -> atelyx_core::markdown::MarkdownDocument>,
                            )
                        };
                        used.insert(key);
                        self.docs.entry(key).or_insert_with(parse);
                    }
                    if let Some(steps) = m.get("steps").and_then(Value::as_array) {
                        for st in steps {
                            // 叙述行与插话块都按 Markdown 渲染
                            if matches!(
                                st.get("kind").and_then(Value::as_str),
                                Some("text") | Some("steer")
                            ) {
                                if let Some(text) = st.get("text").and_then(Value::as_str) {
                                    if !text.is_empty() {
                                        let key = source_hash(text);
                                        used.insert(key);
                                        self.docs.entry(key).or_insert_with(|| {
                                            crate::markdown_view::parse_document(text)
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(active) = self.active.clone() {
                    if active != session_id {
                        // 并行 run 的后台刷新：把显示中会话引用的哈希并入保留集
                        if let Some(active_msgs) = store.session_messages(&active) {
                            collect_doc_keys(&active_msgs, &mut used);
                        }
                    }
                }
                // 面板可同时绑定画布会话：其解析键不在 store 投影里，收敛会误删；
                // 画布会话显示期间暂不裁剪（切回 store 会话时由下一次刷新收敛）。
                let active_is_canvas = self
                    .active
                    .as_deref()
                    .and_then(crate::canvas_chat::node_of_session)
                    .is_some();
                if !active_is_canvas && self.docs.len() > used.len() {
                    self.docs.retain(|hash, _| used.contains(hash));
                }
                // 选区按正文源偏移持有：所选正文被替换（流式增长 / 消息变化）后偏移失效
                if self.selection.is_some_and(|sel| !used.contains(&sel.doc_key)) {
                    self.selection = None;
                }
                let wire = session_wire(session_id, messages);
                match self.session_mut(session_id) {
                    Some(slot) => *slot = wire,
                    None => self.sessions.push(wire),
                }
            }
            None => {
                self.sessions.retain(|s| s["id"] != json!(session_id));
                if self.active.as_deref() == Some(session_id) {
                    self.active = None;
                    // 显示中会话已消失：选区随正文离场作废
                    self.selection = None;
                }
            }
        }
    }
}

fn session_wire(session_id: &str, messages: Vec<Value>) -> Value {
    let mut wire = store()
        .session_meta(session_id)
        .unwrap_or_else(|| {
            json!({ "id": session_id, "file": "", "createdAt": 0, "updatedAt": 0 })
        });
    wire["messages"] = Value::Array(messages);
    wire
}

fn latest_session_id(sessions: &[Value]) -> Option<String> {
    sessions
        .iter()
        .max_by_key(|s| s.get("updatedAt").and_then(Value::as_i64).unwrap_or(0))
        .and_then(|s| s.get("id").and_then(Value::as_str))
        .map(str::to_string)
}

// ===== 消息 =====

#[derive(Debug, Clone)]
pub enum ChatMsg {
    /// 落盘失败状态（写链观察者；None = 恢复）。
    PersistStatus(Option<(String, i64)>),
    /// 写盘慢作业（写盘工作线程回调投递）：文件名 + 已耗时秒数。
    SlowWrite { name: String, secs: f32 },
    SessionPicked(String),
    NewSession,
    DeleteSession(String),
    DeleteCancel,
    ToggleSidebar,
    SidebarSearch(String),
    SessionMenu(Option<String>),
    /// Agent 选择（选择固化到当前会话 / 新对话草稿；None = 缺省「对话」）。
    AgentPick(Option<String>),
    /// 自绘输入面事件（文本突变 / 选区 / 焦点 / 发送 / 浮层转交）。
    Input(chat_input::InputEvent),
    /// # 候选浮层内点击某条候选。
    MentionPick(usize),
    /// 工具栏「添加上下文」：光标处插入 `#` 并唤起候选浮层。
    TriggerMention,
    /// 工具栏「上传附件」：系统文件选择器选图片进托盘。
    UploadAttachment,
    /// 文件选择器 / 拖入的文件路径回执（按扩展名过滤图片进托盘）。
    AttachmentsPicked(Vec<std::path::PathBuf>),
    /// 附件字节落盘回执（两段式发送第二段；Err = 附件未能落盘，图片与引用原样归还）。
    SendReady {
        payload: SendPayload,
        images: Vec<PendingImage>,
        result: Result<Vec<serde_json::Value>, String>,
    },
    /// 从托盘移除一张待发送图片（下标）。
    RemoveAttachment(usize),
    /// 外部文件拖入窗口（优先落到悬停的对话卡，否则按对话面板是否开着判定）。
    FileDropped { window: iced::window::Id, path: std::path::PathBuf },
    Send,
    Stop,
    /// 重新生成最后一条回复（截断到最后一条 user 后重跑）。
    Regenerate,
    /// 删除此消息之后的全部消息（二段确认：首次按下进入确认态，再按执行）。
    Rollback(String),
    RollbackCancel,
    /// 输入区 `/` 命令：压缩会话历史（先摘掉触发段再走压缩）。
    SlashCompact,
    /// 展开 / 收起一个折叠块（步骤块与长正文共用；键见展开集）。
    ToggleFold(String),
    /// 面板级模型选择（None = 清除选择）。
    ModelPicked(Option<(String, String)>),
    /// 面板级推理等级覆盖（None = 清除覆盖，跟随默认不发送）。
    EffortPicked(Option<String>),
    /// 消息流滚动位置回报（y 相对偏移；贴底 = 跟随开启）。
    FlowScrolled(f32),
    /// 会话行悬停态（操作钮显形）。
    RowHover(Option<String>),
    /// 回到底部浮钮。
    ScrollToBottom,
    /// 按压落在盖层侧栏面板内（吞掉事件，防触发底层的「点外部收起」）。
    OverlayPress,
    /// 盖层侧栏打开时对话内容区被按下（收起侧栏；正文文本的 Text 光标交互与输入面的按压捕获
    /// 会让下层捕获层收不到事件，只能由内容区自己上报）。
    ContentPress,
    /// 重新生成当前会话标题（AI 命名，手动触发）。
    RegenTitle,
    /// 清除顶部行的错误提示。
    ClearError,
    /// run 循环事件（core → Elm）。
    Run(RunEvent),
    /// 会话真源装载完成（空间模式在自建线程上装载，回执经控制通道回 Elm）。
    RepoLoaded(u64, Result<(), String>),
    /// Agent 提示词取回（空间模式发送前置步骤）。
    PromptReady(u64, Result<String, String>),
    /// 退出前落盘回执。
    FlushDone(Result<(), String>),
    /// 辅助调用收尾（压缩 / 手动命名完成；携带结果）。
    AidDone(AidKind, String, Option<String>),
    /// 插件请求发起 / 续聊一轮对话（ai.chat.send 的宿主编排）。
    PluginSend {
        request_id: u64,
        plugin_id: String,
        params: ChatSendParams,
    },
    /// 插件发送的空间前置回执（Agent 提示词取回 + 图片存在性确认）。
    PluginSendReady {
        gen: u64,
        plan: Box<PluginSendPlan>,
        result: Result<PluginSendPrepared, String>,
    },
    /// 插件图片归档回执：临时区图片复制进会话附件目录后继续发送（会话已就位）。
    PluginImagesArchived {
        gen: u64,
        plan: Box<PluginSendPlan>,
        space_prompt: Option<String>,
        result: Result<Vec<Value>, String>,
    },
    /// 插件请求中断一个会话的活跃 run（ai.chat.stop）。
    PluginStop { request_id: u64, session_id: String },
    /// 插件请求读会话清单或单会话消息（ai.chat.history）。
    PluginHistory {
        request_id: u64,
        session_id: Option<String>,
        limit: Option<u32>,
        offset: Option<u32>,
        query: Option<String>,
    },
    /// 插件请求重命名一个会话（ai.chat.rename）。
    PluginRename { request_id: u64, session_id: String, title: String },
    /// 插件请求删除一个会话（ai.chat.delete）。
    PluginDelete { request_id: u64, session_id: String },
    /// 插件请求压缩一个会话（ai.chat.compact；回执 = 已受理）。
    PluginCompact { request_id: u64, session_id: String },
}

/// 用户发起的对话动作（决定提示词补齐后回到哪个入口续跑）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingChatAction {
    Send,
    Regenerate,
}

/// 辅助调用类别（不算 run）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AidKind {
    Compact,
    AutoRename,
}

// ===== 仓库装载 =====

/// 进仓 / 切仓调用（本地）：装载磁盘真源并刷新投影。
pub fn load_vault(app: &mut App, root: &std::path::Path) {
    prepare_load(app);
    let ticket = store().begin_load();
    match store().load(ticket, atelyx_core::ai::session_io::local_io(root)) {
        Ok(Some(snap)) => apply_snapshot(app, snap),
        // 已被更新的装载取代：真源状态归那次装载，本次不再回填投影
        Ok(None) => {}
        // 壳侧真源已切到新仓库，但会话源未装载：如实说明状态并给可执行下一步
        Err(e) => {
            app.chat.error = Some(i18n::fmt("会话装载失败：{e} · 该仓库已打开，对话列表未载入；可切回原仓库或重启应用", &[("e", &e.to_string())]))
        }
    }
}

/// 进协作空间调用：装载空间真源（用户元数据：`chat/messages` 等键）。
/// 空间后端是阻塞 HTTP，装载落在自建线程上（tokio 线程上阻塞会 panic），回执经控制通道回 Elm。
pub fn load_space_sessions(app: &mut App) -> iced::Task<Message> {
    prepare_load(app);
    let Some(session) = crate::space_actions::session_of(app) else {
        app.chat.error = Some("会话装载失败：协作空间会话缺失 · 请重新进入空间".to_string());
        return iced::Task::none();
    };
    let Some(token) = app.space_token.clone() else {
        app.chat.error = Some("会话装载失败：协作空间未登录 · 请重新登录后重试".to_string());
        return iced::Task::none();
    };
    let io = match atelyx_core::ai::session_io::space_io(
        &session.server_url,
        token,
        session.space_id.clone(),
    ) {
        Ok(io) => io,
        Err(e) => {
            app.chat.error = Some(i18n::fmt("会话装载失败：{e} · 请重新进入空间或重试", &[("e", &e.to_string())]));
            return iced::Task::none();
        }
    };
    let gen = app.epoch();
    let ticket = store().begin_load();
    let store = Arc::clone(store());
    let tx = control_channel().0.clone();
    std::thread::spawn(move || {
        let result = store.load(ticket, io).map(|_| ());
        let _ = tx.send(ChatMsg::RepoLoaded(gen, result));
    });
    iced::Task::none()
}

/// 装载前置：停全部在途 run（在途提交随换源失效）、清插件会话归属与上一容器的投影。
fn prepare_load(app: &mut App) {
    hub().stop_all();
    app.chat.plugin_sessions.clear();
    app.chat.session_key = None;
    app.chat.sessions.clear();
    app.chat.active = None;
    app.chat.streaming.clear();
    app.chat.compacting = None;
    app.chat.docs.clear();
    app.chat.selection = None;
    app.chat.delete_confirm = None;
    app.chat.rollback_confirm = None;
    app.chat.pending_action = None;
    app.chat.pending_prompt = None;
    app.chat.model_override = None;
    app.chat.effort = None;
    app.chat.agent_override = None;
}

/// 装载就绪：投影快照 + 活动会话按最近更新回落 + 历史消息解析缓存重建。
fn apply_snapshot(app: &mut App, snap: StoreSnapshot) {
    app.chat.session_key = Some(snap.session_vault_key.clone());
    app.chat.sessions = snap.sessions;
    app.chat.persist_error = snap.persist_error.map(|e| (e.message, e.at));
    app.chat.model_override = snap.model_override.filter(|v| !v.is_null());
    app.chat.effort = snap.effort_override;
    app.chat.agent_override = snap.agent_override;
    // 装载后回到「新对话」态：不自动选中最近会话、不展开会话侧栏——历史会话由用户主动选取
    app.chat.active = None;
    app.chat.sidebar_open = false;
    app.chat.error = None;
    app.chat.streaming.clear();
    app.chat.compacting = None;
    app.chat.docs.clear();
    app.chat.selection = None;
    app.chat.delete_confirm = None;
    app.chat.rollback_confirm = None;
    app.chat.follow_bottom = true;
    app.chat.row_hover = None;
    app.chat.expanded.clear();
    app.chat.session_menu = None;
}

/// 无真源（离开空间 / 未进仓）：清投影，防跨源读写。
pub fn detach_vault(app: &mut App) {
    prepare_load(app);
    // 跨源后上一容器的错误条不再适用
    app.chat.error = None;
    app.chat.persist_error = None;
}

/// 消息集引用的正文解析缓存键（与 `refresh_session` 的入库键同口径：
/// 带引用的 user 显示正文按「源 + 引用签名」计键，否则后台刷新会把在显会话的胶囊文档当陈旧键清掉）。
fn collect_doc_keys(messages: &[Value], keys: &mut HashSet<u64>) {
    for m in messages {
        let sig = mention_sig(m);
        let sources = [
            m.get("displayContent").and_then(Value::as_str),
            m.get("content").and_then(Value::as_str),
        ];
        for src in sources.into_iter().flatten() {
            if src.is_empty() {
                continue;
            }
            let user_display = m["role"] == json!("user")
                && !sig.is_empty()
                && m.get("displayContent").and_then(Value::as_str) == Some(src);
            keys.insert(if user_display { doc_key(src, &sig) } else { source_hash(src) });
        }
        if let Some(steps) = m.get("steps").and_then(Value::as_array) {
            for st in steps {
                // 叙述行与插话块都按 Markdown 渲染
                if matches!(st.get("kind").and_then(Value::as_str), Some("text") | Some("steer")) {
                    if let Some(text) = st.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            keys.insert(source_hash(text));
                        }
                    }
                }
            }
        }
    }
}

/// 退出前落盘会话真源：写链是防抖的，未 flush 的变更会随进程结束丢失。
/// 先停 AI run，让中断收尾（工具行归一、空占位移除）有机会赶在进程退出前落盘。
pub fn flush_sessions() -> iced::Task<Message> {
    hub().stop_all();
    let store = Arc::clone(store());
    iced::Task::perform(async move { store.flush().await }, |result| {
        Message::Chat(ChatMsg::FlushDone(result))
    })
}

// ===== 配置解析 =====

/// 解析 run 配置（供应商路由 / 模型 / Agent 名册）。配置缺失 = Err（面板提示）。
/// `space_prompt`：空间模式下已取回的 Agent 提示词正文（本地模式自取，传 None）。
/// `for_run`：辅助调用（压缩 / 命名）不消费提示词，传 false 跳过提示词解析，
/// 空间模式下带提示词文件的 Agent 不因此报错。
/// `model_pick`：调用方显式指定的（供应商 id, 模型 id）；None = 面板当前选择。
pub(crate) fn resolve_run_config(
    app: &App,
    agent_id: Option<&str>,
    space_prompt: Option<String>,
    for_run: bool,
    model_pick: Option<(&str, &str)>,
) -> Result<RunConfig, String> {
    // 面板当前选择（上次选择随面板覆盖持久化）
    let override_pick = app.chat.model_override.as_ref().and_then(|v| {
        let provider_id = v.get("providerId").and_then(Value::as_str)?;
        let model = v.get("model").and_then(Value::as_str)?;
        Some((provider_id.to_string(), model.to_string()))
    });
    // 显式指定优先于面板选择；都缺 = 报错拒绝
    let pick = model_pick
        .map(|(provider_id, model)| (provider_id.to_string(), model.to_string()))
        .or(override_pick);
    let Some((provider_id, model)) = pick else {
        return Err("未选择模型：点击输入区下方的模型按钮选择".to_string());
    };
    // 面板级推理等级只对面板所选模型有意义；插件显式指定模型时不沿用
    let reasoning_effort = match model_pick {
        Some(_) => None,
        None => app
            .chat
            .effort
            .as_deref()
            .and_then(atelyx_core::ai::stream::ReasoningEffort::parse_wire),
    };
    let Some(provider) = app
        .repo_config
        .providers
        .as_ref()
        .and_then(|ps| ps.iter().find(|p| p.id == provider_id))
    else {
        return Err("所选模型的供应商已失效，请重新选择模型".to_string());
    };
    let api_key = match &provider.api_key {
        Some(k) if !k.is_empty() => k.clone(),
        _ => key_scope(app)
            .and_then(|scope| {
                crate::credentials::load_provider_key(&scope, &provider.id).ok().flatten()
            })
            .filter(|k| !k.is_empty())
            .ok_or_else(|| {
                "API key 未配置或密钥链不可用：到「设置 → AI 设置 → 供应商」检查".to_string()
            })?,
    };
    // Agent 名册：缺省预置「对话」（无提示词 + 只读工具）；指定 id 缺失时同样降级
    let agent = app.agents.iter().find(|a| Some(a.id.as_str()) == agent_id);
    let system_prompt = match agent.and_then(|a| a.system_prompt_file.clone()) {
        None => None,
        // 辅助调用不消费提示词：直接跳过解析（空间下该文件需异步预取，这里没有）
        Some(file) if for_run => {
            Some(prompt_text(app, &file, space_prompt)?).filter(|s| !s.trim().is_empty())
        }
        Some(_) => None,
    };
    // 无 Agent = 内置「对话」的工具集（单一维护点在 core builtin_agents）
    let tool_ids = agent.map(|a| a.tools.clone()).unwrap_or_else(|| {
        atelyx_core::vault::builtin_agents()
            .into_iter()
            .next()
            .map(|a| a.tools)
            .unwrap_or_default()
    });
    // 本次 run 的 Agent 身份（历史署名 / 在场展示）；缺省 = 内置「对话」
    let agent_identity = agent
        .map(|a| AiIdentity { agent_id: a.id.clone(), agent_name: a.name.clone() })
        .unwrap_or_else(|| {
            // 缺省 = 内置「对话」Agent：名字与工具集同源取名册，改名后署名一致
            let builtin = atelyx_core::vault::builtin_agents().into_iter().next();
            AiIdentity {
                agent_id: builtin
                    .as_ref()
                    .map(|a| a.id.clone())
                    .unwrap_or_else(|| atelyx_core::vault::BUILTIN_AGENT_CHAT_ID.to_string()),
                agent_name: builtin.map(|a| a.name).unwrap_or_else(|| "对话".to_string()),
            }
        });
    // 工具使用引导按名册拼接（缺某工具则对应条目不下发）；辅助调用不带工具，不下发
    let system_prompt = if for_run {
        let guidance = ai_refs::tool_guidance(&tool_ids);
        match system_prompt {
            None => (!guidance.is_empty()).then_some(guidance),
            Some(mut prompt) => {
                if !guidance.is_empty() {
                    if !prompt.trim().is_empty() {
                        prompt.push_str("\n\n");
                    }
                    prompt.push_str(&guidance);
                }
                Some(prompt)
            }
        }
    } else {
        system_prompt
    };
    Ok(RunConfig {
        base_url: provider.base_url.clone(),
        api_key,
        model,
        reasoning_effort,
        system_prompt,
        agent: agent_identity,
        tool_ids,
        search: search_config(app),
        exclude: app.repo_config.exclude_folders.clone().unwrap_or_default(),
    })
}

/// Agent 提示词正文：本地经 core 出口读仓库内文件（路径越界被拒）；
/// 空间由调用方先行取回（服务端读，见 `prompt_prefetch`）。
fn prompt_text(app: &App, file: &str, space_prompt: Option<String>) -> Result<String, String> {
    match &app.repo_kind {
        RepoKind::Local => {
            let root = app
                .vault_root
                .as_ref()
                .ok_or_else(|| "仓库未打开".to_string())?;
            atelyx_core::vault::read_note(root, file)
                .map_err(|e| i18n::fmt("提示词文件读取失败（{file}）：{e}", &[("file", file), ("e", &e.to_string())]))
        }
        RepoKind::Space(_) => {
            space_prompt.ok_or_else(|| i18n::fmt("提示词文件未取到（{file}）", &[("file", file)]))
        }
    }
}

/// 空间模式下 Agent 提示词文件在服务端：发送 / 重生成前异步取一次。
/// 返回 Some(task) = 已在取（回执 `ChatMsg::PromptReady` 后回到同一入口续跑）。
fn prompt_prefetch(
    app: &mut App,
    action: PendingChatAction,
) -> Option<iced::Task<Message>> {
    let RepoKind::Space(session) = &app.repo_kind else {
        return None;
    };
    let file = app
        .agents
        .iter()
        .find(|a| Some(a.id.as_str()) == app.chat.active_agent_id().as_deref())
        .and_then(|a| a.system_prompt_file.clone())?;
    let gen = app.epoch();
    let client = session.client.clone();
    let space_id = session.space_id.clone();
    app.chat.pending_action = Some(action);
    Some(iced::Task::perform(
        async move {
            client
                .get_file_text(&space_id, &file)
                .await
                .map_err(|e| e.to_string())
        },
        move |result| Message::Chat(ChatMsg::PromptReady(gen, result)),
    ))
}

fn search_config(app: &App) -> SearchConfig {
    let search = app.repo_config.search.clone().unwrap_or_default();
    let tavily_key = if search.provider == "tavily" {
        key_scope(app)
            .and_then(|scope| crate::credentials::load_provider_key(&scope, "tavily").ok().flatten())
    } else {
        None
    };
    SearchConfig {
        provider: if search.provider.is_empty() { None } else { Some(search.provider.clone()) },
        tavily_key,
        searxng_url: Some(search.searxng_url.clone()).filter(|s| !s.is_empty()),
    }
}

/// 密钥链条目 scope：与 AI 设置页同口径（本地 = 仓库根路径；空间 = 「服务器地址/空间 id」）。
/// 空间仓库当前无本地会话真源（发送被前置拦截），该口径保证未来开放时不换锁位。
fn key_scope(app: &App) -> Option<String> {
    match &app.repo_kind {
        crate::RepoKind::Local => {
            app.vault_root.as_ref().map(|r| r.to_string_lossy().into_owned())
        }
        crate::RepoKind::Space(s) => Some(format!("{}/{}", s.server_url, s.space_id)),
    }
}

/// 工具执行环境：按容器身份选仓库访问后端（本地 = 仓库根 + 写盘队列；空间 = 服务端客户端），
/// 并注入内容写入出口与本次 run 的身份（操作者 + Agent）。
pub(crate) fn tool_ctx(app: &App, agent: &AiIdentity) -> ToolCtx {
    let repo = match &app.repo_kind {
        RepoKind::Local => RepoAccess::Local {
            root: app.vault_root.clone().unwrap_or_default(),
            queue: app.vault.writes.clone(),
        },
        RepoKind::Space(session) => RepoAccess::Space {
            client: session.client.clone(),
            space_id: session.space_id.clone(),
        },
    };
    ToolCtx {
        repo,
        search: search_config(app),
        exclude: app.repo_config.exclude_folders.clone().unwrap_or_default(),
        plugin_tools: app.plugins.plugin_tools(),
        plugins: Some(app.plugins.clone()),
        host: Some(Arc::new(crate::ai_edit::ShellEditHost::new(app))),
        actor: Some(atelyx_core::ai::edit_host::EditActor {
            author: crate::history_author(app),
            agent: agent.clone(),
        }),
    }
}

// ===== 更新循环 =====

pub fn update(app: &mut App, msg: ChatMsg) -> iced::Task<Message> {
    let task = update_inner(app, msg);
    // 附件缩略图按需载入（挂接在每次面板消息处理尾部；去重由缓存与在途集合承担）
    ensure_chat_images(app).chain(task)
}

fn update_inner(app: &mut App, msg: ChatMsg) -> iced::Task<Message> {
    match msg {
        m @ (ChatMsg::PersistStatus(..)
            | ChatMsg::SlowWrite { .. }
            | ChatMsg::ModelPicked(..)
            | ChatMsg::EffortPicked(..)
            | ChatMsg::FlowScrolled(..)
            | ChatMsg::RowHover(..)
            | ChatMsg::OverlayPress
            | ChatMsg::ContentPress
            | ChatMsg::RegenTitle
            | ChatMsg::ScrollToBottom
            | ChatMsg::ToggleFold(..)
            | ChatMsg::ClearError
            | ChatMsg::FlushDone(..)
            | ChatMsg::ToggleSidebar
            | ChatMsg::SidebarSearch(..)
            | ChatMsg::SessionMenu(..)
            | ChatMsg::AgentPick(..)
            | ChatMsg::SessionPicked(..)
            | ChatMsg::NewSession
            | ChatMsg::DeleteSession(..)
            | ChatMsg::DeleteCancel) => on_panel(app, m),
        m @ (ChatMsg::Input(..)
            | ChatMsg::MentionPick(..)
            | ChatMsg::TriggerMention
            | ChatMsg::UploadAttachment
            | ChatMsg::AttachmentsPicked(..)
            | ChatMsg::RemoveAttachment(..)
            | ChatMsg::FileDropped { .. }) => on_composer(app, m),
        m @ (ChatMsg::Stop
            | ChatMsg::Send
            | ChatMsg::Regenerate
            | ChatMsg::SendReady { .. }
            | ChatMsg::RepoLoaded(..)
            | ChatMsg::PromptReady(..)
            | ChatMsg::Rollback(..)
            | ChatMsg::RollbackCancel
            | ChatMsg::SlashCompact
            | ChatMsg::Run(..)
            | ChatMsg::AidDone(..)) => on_send(app, m),
        m @ (ChatMsg::PluginSend { .. }
            | ChatMsg::PluginSendReady { .. }
            | ChatMsg::PluginImagesArchived { .. }
            | ChatMsg::PluginStop { .. }
            | ChatMsg::PluginHistory { .. }
            | ChatMsg::PluginRename { .. }
            | ChatMsg::PluginDelete { .. }
            | ChatMsg::PluginCompact { .. }) => on_plugin(app, m),
    }
}

fn on_panel(app: &mut App, msg: ChatMsg) -> iced::Task<Message> {
    match msg {
        ChatMsg::PersistStatus(status) => {
            app.chat.persist_error = status;
            iced::Task::none()
        }
        // 写盘慢作业：用户在等一次落盘，给一条可定位的提醒（节流在写盘线程侧完成）
        ChatMsg::SlowWrite { name, secs } => {
            app.notify(
                crate::NoticeLevel::Warning,
                i18n::fmt(
                    "写盘缓慢：{name} 已耗时 {secs}，请检查磁盘",
                    &[("name", &name), ("secs", &format!("{secs:.1}s"))],
                ),
            );
            iced::Task::none()
        }
        ChatMsg::ModelPicked(pick) => {
            app.dismiss_popup();
            let value = pick
                .map(|(provider_id, model)| json!({ "providerId": provider_id, "model": model }));
            if store()
                .commit(CommitBatch {
                    overrides: OverridesPatch {
                        model_override: Some(value.clone()),
                        effort_override: None,
                        agent_override: None,
                    },
                    ..Default::default()
                })
                .is_err()
            {
                app.chat.error = Some("模型选择保存失败".to_string());
                return iced::Task::none();
            }
            app.chat.model_override = value;
            iced::Task::none()
        }
        ChatMsg::EffortPicked(pick) => {
            app.dismiss_popup();
            if store()
                .commit(CommitBatch {
                    overrides: OverridesPatch {
                        model_override: None,
                        effort_override: Some(pick.clone()),
                        agent_override: None,
                    },
                    ..Default::default()
                })
                .is_err()
            {
                app.chat.error = Some("推理等级保存失败".to_string());
                return iced::Task::none();
            }
            app.chat.effort = pick;
            iced::Task::none()
        }
        ChatMsg::FlowScrolled(y) => {
            app.chat.follow_bottom = y >= 0.995;
            iced::Task::none()
        }
        ChatMsg::RowHover(id) => {
            app.chat.row_hover = id;
            iced::Task::none()
        }
        ChatMsg::OverlayPress => iced::Task::none(),
        ChatMsg::ContentPress => {
            app.chat.sidebar_open = false;
            iced::Task::none()
        }
        ChatMsg::RegenTitle => regenerate_title(app),
        ChatMsg::ScrollToBottom => {
            app.chat.follow_bottom = true;
            scroll_flow_bottom()
        }
        ChatMsg::ToggleFold(key) => {
            if !app.chat.expanded.remove(&key) {
                app.chat.expanded.insert(key);
            }
            iced::Task::none()
        }
        ChatMsg::ClearError => {
            // 只清瞬时错误；未落盘状态由写链恢复后自行消失
            app.chat.error = None;
            iced::Task::none()
        }
        ChatMsg::FlushDone(result) => {
            if let Err(e) = result {
                // 退出前的最后一次落盘失败：提示可见（若窗口已关，至少留下可定位原因）
                eprintln!("会话落盘失败（退出前）：{e}");
                app.notify(crate::ui::notify::Level::Error, i18n::fmt("会话落盘失败：{e}", &[("e", &e.to_string())]));
            }
            iced::Task::none()
        }
        ChatMsg::ToggleSidebar => {
            app.chat.sidebar_open = !app.chat.sidebar_open;
            iced::Task::none()
        }
        ChatMsg::SidebarSearch(text) => {
            app.chat.sidebar_search = text;
            iced::Task::none()
        }
        ChatMsg::SessionMenu(menu) => {
            app.chat.session_menu = menu;
            iced::Task::none()
        }
        ChatMsg::AgentPick(id) => {
            app.dismiss_popup();
            // 选择同时固化为面板覆盖（新建会话继承上次选择）
            app.chat.agent_override = id.clone();
            app.chat.draft_agent_id = id.clone();
            if let Some(session_id) = app.chat.active.clone() {
                if let Some(s) = app.chat.session_mut(&session_id) {
                    s["agentId"] = id.clone().map(|v| serde_json::json!(v)).unwrap_or(Value::Null);
                }
                if store()
                    .commit(CommitBatch {
                        metas: vec![MetaPatch {
                            id: session_id.clone(),
                            title: None,
                            agent_id: Some(id.clone()),
                            compaction: None,
                            updated_at: None,
                        }],
                        overrides: OverridesPatch {
                            agent_override: Some(id),
                            ..Default::default()
                        },
                        ..Default::default()
                    })
                    .is_err()
                {
                    app.chat.error = Some("Agent 选择保存失败".to_string());
                } else {
                    app.plugins.on_chat_changed(&session_id, ChatChangeKind::Meta);
                }
            } else if store()
                .commit(CommitBatch {
                    overrides: OverridesPatch {
                        agent_override: Some(id),
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .is_err()
            {
                app.chat.error = Some("Agent 选择保存失败".to_string());
            }
            iced::Task::none()
        }
        ChatMsg::SessionPicked(id) => {
            app.chat.active = Some(id.clone());
            app.chat.rollback_confirm = None;
            app.chat.delete_confirm = None;
            app.chat.session_menu = None;
            app.chat.error = None;
            app.chat.selection = None;
            // 切换会话即重建该会话的解析缓存
            app.chat.refresh_session(&id);
            // 切会话直接呈现到最新消息（贴底跟随一并复位）
            app.chat.follow_bottom = true;
            scroll_flow_bottom()
        }
        ChatMsg::NewSession => {
            app.chat.active = None;
            app.chat.selection = None;
            app.chat.delete_confirm = None;
            app.chat.session_menu = None;
            // 新会话继承上次使用的 Agent（面板覆盖；未选过 = 内置「对话」走名册缺省）
            app.chat.draft_agent_id = app.chat.agent_override.clone();
            app.chat.error = None;
            app.chat.rollback_confirm = None;
            iced::Task::none()
        }
        ChatMsg::DeleteSession(id) => {
            if app.chat.delete_confirm.as_deref() != Some(id.as_str()) {
                app.chat.delete_confirm = Some(id);
                return iced::Task::none();
            }
            app.chat.delete_confirm = None;
            app.chat.session_menu = None;
            if let Err(e) = delete_session_now(app, &id) {
                app.notify(crate::NoticeLevel::Error, i18n::fmt("会话删除失败：{e}", &[("e", &e.to_string())]));
            }
            iced::Task::none()
        }
        ChatMsg::DeleteCancel => {
            app.chat.delete_confirm = None;
            iced::Task::none()
        }
        _ => iced::Task::none(),
    }
}

fn on_composer(app: &mut App, msg: ChatMsg) -> iced::Task<Message> {
    match msg {
        ChatMsg::Input(event) => on_input(app, event),
        ChatMsg::MentionPick(index) => {
            // 点选浮层行不算外点：保持输入面焦点，继续键入接在插入的标签之后
            app.chat.input.focused = true;
            app.chat.press_inside = true;
            commit_mention(app, index);
            iced::Task::none()
        }
        ChatMsg::TriggerMention => {
            app.dismiss_popup();
            trigger_mention(app)
        }
        ChatMsg::UploadAttachment => {
            app.dismiss_popup();
            upload_attachment()
        }
        ChatMsg::AttachmentsPicked(paths) => {
            add_attachments(app, paths);
            iced::Task::none()
        }
        ChatMsg::RemoveAttachment(index) => {
            if index < app.chat.pending_images.len() {
                app.chat.pending_images.remove(index);
            }
            iced::Task::none()
        }
        ChatMsg::FileDropped { window, path } => {
            // 画布对话卡悬停 / 选中优先：拖到卡输入面 = 该卡附件
            if let Some(node) = crate::canvas_chat::hovered_conversation(app) {
                crate::canvas_chat::add_attachments(app, &node, vec![path]);
            } else if crate::layout_view::window_shows_view(app, window, "aichat") {
                add_attachments(app, vec![path]);
            }
            iced::Task::none()
        }
        _ => iced::Task::none(),
    }
}

fn on_send(app: &mut App, msg: ChatMsg) -> iced::Task<Message> {
    match msg {
        ChatMsg::Stop => {
            if let Some(id) = app.chat.active.clone() {
                hub().stop(&id);
            }
            iced::Task::none()
        }
        ChatMsg::Send => chat_entry(app, PendingChatAction::Send),
        ChatMsg::Regenerate => chat_entry(app, PendingChatAction::Regenerate),
        ChatMsg::SendReady { payload, images, result } => match result {
            Ok(attachments) => finish_send(app, payload, attachments),
            Err(e) => {
                // materialize 失败时图片原样带回（托盘恢复原样）；引用一并归还
                app.chat.pending_images = images;
                app.chat.mention_refs = payload.refs;
                app.notify(crate::NoticeLevel::Warning, i18n::fmt("图片发送失败：{e}", &[("e", &e.to_string())]));
                iced::Task::none()
            }
        },
        ChatMsg::RepoLoaded(gen, result) => {
            if gen != app.epoch() {
                // 装载在途期间换了容器：旧真源快照整体丢弃
                return iced::Task::none();
            }
            match result {
                Ok(()) => apply_snapshot(app, store().snapshot()),
                Err(e) => {
                    app.chat.error = Some(i18n::fmt("会话装载失败：{e} · 对话列表未载入；可重新进入空间或重启应用", &[("e", &e.to_string())]))
                }
            }
            iced::Task::none()
        }
        ChatMsg::PromptReady(gen, result) => {
            if gen != app.epoch() {
                app.chat.pending_action = None;
                app.chat.pending_prompt = None;
                return iced::Task::none();
            }
            let Some(action) = app.chat.pending_action.take() else {
                return iced::Task::none(); // 已被更早的回执消费（重复请求）
            };
            match result {
                Ok(text) => {
                    app.chat.pending_prompt = Some(text);
                    chat_entry(app, action)
                }
                Err(e) => {
                    app.chat.pending_prompt = None;
                    app.chat.error = Some(i18n::fmt("Agent 提示词读取失败，已取消本次操作：{e}", &[("e", &e.to_string())]));
                    iced::Task::none()
                }
            }
        }
        ChatMsg::Rollback(message_id) => {
            if app.chat.rollback_confirm.as_deref() == Some(message_id.as_str()) {
                app.chat.rollback_confirm = None;
                rollback(app, &message_id)
            } else {
                app.chat.rollback_confirm = Some(message_id);
                iced::Task::none()
            }
        }
        ChatMsg::RollbackCancel => {
            app.chat.rollback_confirm = None;
            iced::Task::none()
        }
        ChatMsg::SlashCompact => slash_compact(app),
        ChatMsg::Run(event) => on_run_event(app, event),
        ChatMsg::AidDone(kind, session_id, result) => {
            match kind {
                AidKind::Compact => {
                    // 画布卡会话：摘要写节点 data.compaction，错误提示进卡；
                    // 压缩中标志各自持有（面板标志不被卡会话回执误清）
                    if let Some(node) =
                        crate::canvas_chat::node_of_session(&session_id).map(str::to_string)
                    {
                        crate::canvas_chat::compact_done(app, &node, result);
                    } else {
                        flow::compact_done(app, &flow::PanelStore::new(session_id.clone()), result);
                    }
                }
                AidKind::AutoRename => {
                    // 命名失败静默：标题只补空标题，失败时界面保持原名，原因留日志
                    app.chat.renaming.remove(&session_id);
                    if let Some(title) = result.clone() {
                        match store().commit(CommitBatch {
                            metas: vec![MetaPatch {
                                id: session_id.clone(),
                                title: Some(title),
                                agent_id: None,
                                compaction: None,
                                updated_at: None,
                            }],
                            ..Default::default()
                        }) {
                            Ok(()) => app.plugins.on_chat_changed(&session_id, ChatChangeKind::Meta),
                            Err(e) => app.chat.error = Some(i18n::fmt("标题保存失败：{e}", &[("e", &e.to_string())])),
                        }
                    }
                }
            }
            app.chat.refresh_session(&session_id);
            if kind == AidKind::AutoRename {
                // 命名结果对发起会话的插件补一发 Titled（无映射则无操作）
                let title = app
                    .chat
                    .sessions
                    .iter()
                    .find(|s| s["id"] == json!(session_id))
                    .and_then(|s| s.get("title").and_then(Value::as_str).map(str::to_string));
                notify_plugin_chat(
                    app,
                    &session_id,
                    String::new(),
                    ChatEvent::Titled { title },
                );
            }
            iced::Task::none()
        }
        _ => iced::Task::none(),
    }
}

fn on_plugin(app: &mut App, msg: ChatMsg) -> iced::Task<Message> {
    match msg {
        ChatMsg::PluginSend { request_id, plugin_id, params } => {
            plugin_chat_send(app, request_id, &plugin_id, params)
        }
        ChatMsg::PluginSendReady { gen, plan, result } => {
            if gen != app.epoch() {
                // 仓库已切换：前置结果属于旧仓库，不再落消息
                app.plugins.resolve_shell_call(plan.request_id, Err("仓库已切换，发送已取消".into()));
                return iced::Task::none();
            }
            match result {
                Ok(prepared) => {
                    plugin_chat_send_now(app, *plan, prepared.space_prompt, prepared.attachments)
                }
                Err(e) => {
                    app.plugins.resolve_shell_call(plan.request_id, Err(e));
                    iced::Task::none()
                }
            }
        }
        ChatMsg::PluginImagesArchived { gen, plan, space_prompt, result } => {
            if gen != app.epoch() {
                app.plugins.resolve_shell_call(plan.request_id, Err("仓库已切换，发送已取消".into()));
                return iced::Task::none();
            }
            match result {
                Ok(attachments) => plugin_chat_send_now(app, *plan, space_prompt, attachments),
                Err(e) => {
                    // 归档失败 = 本条消息未发出：本次新建的会话（无消息）一并回收
                    recycle_created_session(app, &plan);
                    app.plugins.resolve_shell_call(plan.request_id, Err(e));
                    iced::Task::none()
                }
            }
        }
        ChatMsg::PluginStop { request_id, session_id } => {
            hub().stop(&session_id);
            app.plugins.resolve_shell_call(request_id, Ok(json!({})));
            iced::Task::none()
        }
        ChatMsg::PluginHistory { request_id, session_id, limit, offset, query } => {
            let result = plugin_history(&session_id, limit, offset, query.as_deref());
            app.plugins.resolve_shell_call(request_id, result);
            iced::Task::none()
        }
        ChatMsg::PluginRename { request_id, session_id, title } => {
            let result = plugin_rename(app, &session_id, &title);
            app.plugins.resolve_shell_call(request_id, result);
            iced::Task::none()
        }
        ChatMsg::PluginDelete { request_id, session_id } => {
            let result = plugin_delete(app, &session_id);
            app.plugins.resolve_shell_call(request_id, result);
            iced::Task::none()
        }
        ChatMsg::PluginCompact { request_id, session_id } => {
            match plugin_compact_check(app, &session_id) {
                Ok(()) => {
                    app.plugins.resolve_shell_call(request_id, Ok(json!({})));
                    compact(app, &session_id)
                }
                Err(e) => {
                    app.plugins.resolve_shell_call(request_id, Err(e));
                    iced::Task::none()
                }
            }
        }
        _ => iced::Task::none(),
    }
}

/// 源文本哈希（markdown 解析缓存键；冲突仅回落纯文本渲染）。
pub(crate) fn source_hash(s: &str) -> u64 {
    use std::hash::Hash;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    std::hash::Hasher::finish(&h)
}

/// 文档缓存键（并入引用签名：同文不同引用的 mention 解析结果不同，防串档）。
pub(crate) fn doc_key(source: &str, mention_sig: &[String]) -> u64 {
    source_hash(&format!("{source}\u{1}{}", mention_sig.join("\u{1}")))
}

pub(crate) fn now_ms() -> i64 {
    atelyx_core::time::now_ms()
}

pub(crate) fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// 发送 / 重生成共用入口：空间模式先取 Agent 提示词文件，取回后回到本入口执行本体。
fn chat_entry(app: &mut App, action: PendingChatAction) -> iced::Task<Message> {
    // 画布卡会话：提示词按卡片 Agent 在卡侧预取，这里不按面板 Agent 先取一次
    if let Some(node) = app
        .chat
        .active
        .as_deref()
        .and_then(crate::canvas_chat::node_of_session)
        .map(str::to_string)
    {
        return match action {
            PendingChatAction::Send => crate::canvas_chat::send_from_panel(app, &node),
            PendingChatAction::Regenerate => crate::canvas_chat::regenerate_card(app, &node),
        };
    }
    if app.chat.pending_prompt.is_none() {
        if let Some(task) = prompt_prefetch(app, action) {
            return task;
        }
    }
    let prompt = app.chat.pending_prompt.take();
    app.chat.pending_action = None;
    match action {
        PendingChatAction::Send => send_now(app, prompt),
        PendingChatAction::Regenerate => regenerate_now(app, prompt),
    }
}

fn regenerate_now(app: &mut App, space_prompt: Option<String>) -> iced::Task<Message> {
    let Some(session_id) = app.chat.active.clone() else {
        return iced::Task::none();
    };
    if let Some(node) = crate::canvas_chat::node_of_session(&session_id).map(str::to_string) {
        return crate::canvas_chat::regenerate_card(app, &node);
    }
    // 会话不在投影里 = 没有可重发的会话
    if !app.chat.sessions.iter().any(|s| s["id"] == json!(session_id)) {
        return iced::Task::none();
    }
    flow::regenerate(app, &flow::PanelStore::new(session_id), space_prompt, None)
}

/// 重建一条 user 消息的引用路径块（重生成路径）：按 displayContent 重扫命中重拼，
/// 无原始输入可依据的旧消息原样保留。
fn rebuild_user_injection(message: &mut Value) {
    let Some(display) = message
        .get("displayContent")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return;
    };
    let refs = message_refs(message);
    let hits = ai_refs::scan_hits(&display, &refs);
    let path_block = ai_refs::reference_path_block(&hits);
    message["content"] = json!(chat_send::message_content(&path_block, "", &display));
}

/// 消息的引用标签签名（缓存键与解析候选同源：前缀：标签，与正文逐字一致）。
pub(crate) fn mention_sig(message: &Value) -> Vec<String> {
    message_mentions(message).into_iter().map(|mn| mn.label).collect()
}

/// 消息 refs → mention 候选（标签文本 = 前缀：标签，与正文中的引用标签逐字一致）。
pub(crate) fn message_mentions(message: &Value) -> Vec<atelyx_core::markdown::MentionCandidate> {
    message_refs(message)
        .iter()
        .map(|r| atelyx_core::markdown::MentionCandidate {
            key: r.path.clone(),
            label: format!("{}：{}", r.kind.prefix(), r.label),
        })
        .collect()
}

/// 消息 refs 字段 → 内存引用条目（畸形条目跳过）。
pub(crate) fn message_refs(message: &Value) -> Vec<ai_refs::RefEntry> {
    message
        .get("refs")
        .and_then(Value::as_array)
        .map(|refs| {
            refs.iter()
                .filter_map(|r| {
                    let node_id = r.get("nodeId").and_then(Value::as_str).map(str::to_string);
                    // 画布卡引用只有 nodeId；文件引用只有 path
                    let path = r
                        .get("path")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| node_id.clone())?;
                    let label = r.get("label").and_then(Value::as_str)?;
                    let kind = ai_refs::RefKind::parse_key(
                        r.get("refKind").and_then(Value::as_str).unwrap_or(""),
                    )?;
                    Some(ai_refs::RefEntry {
                        path,
                        label: label.to_string(),
                        kind,
                        node_id,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn send_now(app: &mut App, space_prompt: Option<String>) -> iced::Task<Message> {
    // 面板绑定画布卡会话：输入落到卡片真源（同一会话双视图）
    if let Some(node) = app
        .chat
        .active
        .as_deref()
        .and_then(crate::canvas_chat::node_of_session)
        .map(str::to_string)
    {
        return crate::canvas_chat::send_from_panel(app, &node);
    }
    let display = app.chat.input.text.trim().to_string();
    let images = std::mem::take(&mut app.chat.pending_images);
    let refs = std::mem::take(&mut app.chat.mention_refs);
    // 任何早退路径都要把托盘与引用原样归还（半发状态不可接受）
    macro_rules! restore {
        () => {{
            app.chat.pending_images = images;
            app.chat.mention_refs = refs;
        }};
    }
    if display.is_empty() && images.is_empty() {
        restore!();
        return iced::Task::none();
    }
    // 运行中再发 = 插话：进当前 run 的下一步边界（另起 run 会撞「同会话单 run」不变量）
    if let Some(session_id) = app.chat.active.clone() {
        if app.chat.streaming.contains(&session_id) || hub().is_running(&session_id) {
            return steer_now(app, &session_id, display, images, refs);
        }
    }
    // 压缩按会话单飞：别的会话在压缩不应阻塞本会话发送
    if app
        .chat
        .compacting
        .as_deref()
        .is_some_and(|id| Some(id) == app.chat.active.as_deref())
    {
        app.chat.error = Some("该会话正在压缩，消息未发送".to_string());
        restore!();
        return iced::Task::none();
    }
    // 只读空间写不了空间内容：图片附件在会话创建前先拦；纯文本对话写本人元数据，不受限
    if !images.is_empty()
        && matches!(&app.repo_kind, crate::RepoKind::Space(space) if !space.role.can_write())
    {
        app.notify(crate::NoticeLevel::Warning, i18n::t("只读身份，无法发送图片"));
        restore!();
        return iced::Task::none();
    }
    if let Err(e) = check_ready(app) {
        app.chat.error = Some(e);
        restore!();
        return iced::Task::none();
    }
    let config = match resolve_run_config(app, app.chat.active_agent_id().as_deref(), space_prompt, true, None) {
        Ok(c) => c,
        Err(e) => {
            app.chat.error = Some(e);
            restore!();
            return iced::Task::none();
        }
    };
    // 图片落盘后端先解析：失败在创建会话前返回，不留空会话；无图片则不解析
    let backend = if images.is_empty() {
        None
    } else {
        match image_backend(app) {
            Ok(backend) => Some(backend),
            Err(e) => {
                app.chat.error = Some(e);
                restore!();
                return iced::Task::none();
            }
        }
    };
    // 会话就位：新对话态首条消息创建会话
    let session_id = match app.chat.active.clone() {
        Some(id) => id,
        None => {
            let id = uuid_v4();
            if store()
                .commit(CommitBatch {
                    created: vec![SessionDef {
                        id: id.clone(),
                        file: atelyx_core::ai::session::chat_message_file(&id),
                        title: None,
                        agent_id: app.chat.draft_agent_id.clone(),
                        compaction: None,
                        created_at: now_ms(),
                        updated_at: now_ms(),
                        messages: Vec::new(),
                    }],
                    ..Default::default()
                })
                .is_err()
            {
                app.chat.error = Some("会话创建失败".to_string());
                restore!();
                return iced::Task::none();
            }
            app.chat.active = Some(id.clone());
            app.chat.draft_agent_id = None;
            app.plugins.on_chat_changed(&id, ChatChangeKind::Created);
            id
        }
    };
    if app.chat.streaming.contains(&session_id) || hub().is_running(&session_id) {
        restore!();
        return iced::Task::none(); // run 不变量：同会话单 run（以 hub 注册表为准）
    }
    // 附件字节先落仓库临时区（两段式：回执后落消息并启动 run；落盘失败不产生消息）
    let payload = SendPayload { session_id, config, display, refs };
    let Some(backend) = backend else {
        // 纯文本：不经图片写盘后端，直接续跑
        return iced::Task::done(Message::Chat(ChatMsg::SendReady {
            payload,
            images: Vec::new(),
            result: Ok(Vec::new()),
        }));
    };
    let sid = payload.session_id.clone();
    iced::Task::perform(
        materialize_images(backend, sid, images),
        move |result| match result {
            Ok(attachments) => Message::Chat(ChatMsg::SendReady {
                payload: payload.clone(),
                images: Vec::new(),
                result: Ok(attachments),
            }),
            Err((images, e)) => Message::Chat(ChatMsg::SendReady {
                payload: payload.clone(),
                images,
                result: Err(e),
            }),
        },
    )
}

/// 运行中再发：正文插进当前 run 的下一步边界。
/// 带图 / 引用的消息无法在 run 中重放（图片要落盘、引用要注入界面态），直接拒绝并保留输入。
fn steer_now(
    app: &mut App,
    session_id: &str,
    text: String,
    images: Vec<PendingImage>,
    refs: Vec<ai_refs::RefEntry>,
) -> iced::Task<Message> {
    if !images.is_empty() || !refs.is_empty() {
        app.chat.pending_images = images;
        app.chat.mention_refs = refs;
        app.notify(crate::NoticeLevel::Warning, i18n::t("插话只支持纯文字"));
        return iced::Task::none();
    }
    match hub().steer(session_id, &text) {
        Ok(()) => {
            app.chat.input.clear();
            // 插话要等到下一步边界才进消息，先给一次受理反馈，免得像是被吞掉
            app.notify(crate::NoticeLevel::Info, i18n::t("已插话，下一步生效"));
            iced::Task::none()
        }
        // 失败不清输入：内容还在，用户可直接改走重新发送
        Err(_) => {
            app.notify(crate::NoticeLevel::Warning, i18n::t("插话未送达，请重试"));
            iced::Task::none()
        }
    }
}

/// 两段式发送的续跑包（附件落盘回执后消费）。
#[derive(Debug, Clone)]
pub struct SendPayload {
    pub session_id: String,
    pub config: RunConfig,
    /// 用户原始输入（trim 后；含 # 标签文本）。
    pub display: String,
    /// 本草稿登记的引用（发送时按正文命中筛选）。
    pub refs: Vec<ai_refs::RefEntry>,
}

/// 附件落盘后端（本地写盘队列 / 空间端点）。
pub(crate) enum ImageBackend {
    Local {
        root: std::path::PathBuf,
        queue: atelyx_core::write_queue::WriteQueue,
    },
    Space {
        client: Arc<atelyx_core::space_client::SpaceClient>,
        space_id: String,
    },
}

pub(crate) fn image_backend(app: &App) -> Result<ImageBackend, String> {
    match &app.repo_kind {
        RepoKind::Space(_) => {
            let session =
                crate::space_actions::session_of(app).ok_or_else(|| "协作空间未连接".to_string())?;
            if !session.role.can_write() {
                return Err("只读身份，无法发送图片".to_string());
            }
            Ok(ImageBackend::Space { client: session.client, space_id: session.space_id })
        }
        RepoKind::Local => {
            let root = app.vault_root.clone().ok_or_else(|| "仓库未打开".to_string())?;
            Ok(ImageBackend::Local { root, queue: app.vault.writes.clone() })
        }
    }
}

/// 托盘图片逐张落临时区（`img-<nanoid>.<ext>` 每次新文件名，重发不覆盖），
/// 返回消息 attachments 元数据（路径引用；字节不进消息）。
/// 任一张失败 = 已处理图片与余量整体原样带回（托盘恢复原样，不产生半发消息）。
pub(crate) async fn materialize_images(
    backend: ImageBackend,
    session_id: String,
    images: Vec<PendingImage>,
) -> Result<Vec<Value>, (Vec<PendingImage>, String)> {
    let mut attachments = Vec::new();
    let mut pending: std::collections::VecDeque<PendingImage> = images.into_iter().collect();
    while let Some(img) = pending.pop_front() {
        let rel = match atelyx_core::vault::chat_image_rel_path(&session_id, &img.file_name) {
            Ok(rel) => rel,
            Err(e) => return Err((pending.into_iter().collect(), e)),
        };
        let write = match &backend {
            ImageBackend::Local { root, queue } => {
                let path = match atelyx_core::vault::safe_join(root, &rel, true) {
                    Ok(path) => path,
                    Err(e) => return Err((pending.into_iter().collect(), e)),
                };
                queue.write_bytes(path, img.bytes.clone()).await
            }
            ImageBackend::Space { client, space_id } => client
                .put_file_bytes(space_id, &rel, &img.bytes)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
        };
        if let Err(e) = write {
            let mut restore: Vec<PendingImage> = pending.into_iter().collect();
            restore.insert(0, img);
            return Err((restore, i18n::fmt("图片落盘失败（{rel}）：{e}", &[("rel", &rel.to_string()), ("e", &e.to_string())])));
        }
        attachments.push(json!({ "kind": "image", "mime": img.mime, "file": rel }));
    }
    Ok(attachments)
}

/// 附件落盘回执：成功 = 消息落真源并启动 run；失败 = 引用原样归还并通知
/// （输入草稿本就未清；落盘成功的临时文件随会话删除回收）。
fn finish_send(app: &mut App, payload: SendPayload, attachments: Vec<Value>) -> iced::Task<Message> {
    let SendPayload { session_id, config, display, refs } = payload;
    flow::finish_send(
        app,
        &flow::PanelStore::new(session_id),
        flow::SendReady {
            config,
            display,
            refs,
            images: Vec::new(),
            attachments,
            origin: crate::canvas_chat::SendOrigin::Panel,
        },
    )
}

/// 会话消息附件缩略图的按需载入：显示中会话的图片附件缺句柄且未在途/未失败时发起读盘
/// （本地读盘 / 空间端点；缓存与在途集合与笔记图片共用，键 = 仓库相对路径）。
pub(crate) fn ensure_chat_images(app: &mut App) -> iced::Task<Message> {
    let Some(active) = app.chat.active.clone() else {
        return iced::Task::none();
    };
    // 只读借用收集路径（避免整份消息数组深拷贝）
    let mut srcs = Vec::new();
    if let Some(messages) = app
        .chat
        .sessions
        .iter()
        .find(|s| s["id"] == json!(active))
        .and_then(|s| s.get("messages").and_then(Value::as_array))
    {
        for m in messages {
            for a in m.get("attachments").and_then(Value::as_array).into_iter().flatten() {
                if a.get("kind").and_then(Value::as_str) == Some("image") {
                    if let Some(rel) = a.get("file").and_then(Value::as_str) {
                        srcs.push(rel.to_string());
                    }
                }
            }
        }
    }
    if srcs.is_empty() {
        return iced::Task::none();
    }
    let gen = app.epoch();
    let root = app.vault.root().ok();
    let mut tasks = Vec::new();
    for src in srcs {
        if app.note_images.contains_key(&src)
            || !app.can_load_image(&src)
            || !app.note_images_inflight.insert(src.clone())
        {
            continue;
        }
        let task = match (&root, matches!(app.repo_kind, RepoKind::Space(_))) {
            (None, false) => {
                app.note_images_inflight.remove(&src);
                continue;
            }
            (_, true) => crate::space_actions::space_load_image(app, gen, src.clone()),
            (Some(root), false) => {
                let root = root.clone();
                let path = src.clone();
                iced::Task::perform(
                    async move { crate::image_cache::read_vault(&root, &path) },
                    move |r| Message::ImageLoaded(gen, src.clone(), r),
                )
            }
        };
        tasks.push(task);
    }
    iced::Task::batch(tasks)
}

// ===== 输入面与 # 引用 =====

/// # 引用候选：仓库文件 / 目录或画布内已有卡。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MentionTarget {
    Vault { rel: String, is_dir: bool },
    Card { node_id: String },
}

/// # 引用候选浮层状态。
pub struct MentionPicker {
    /// 触发 `#` 的字节位置。
    pub at: usize,
    /// 触发位到光标之间的查询串。
    pub query: String,
    /// 键盘选中行。
    pub selected: usize,
    /// 过滤后的候选（画布卡排在前，其后为仓库文件与目录）。
    pub candidates: Vec<MentionTarget>,
}

/// 候选条数上限（超出只显示前 N 条，继续键入收窄）。
const MENTION_CANDIDATE_CAP: usize = 50;

/// 自绘输入面事件落地：草稿突变、选区、焦点、发送与浮层转交。
fn on_input(app: &mut App, event: chat_input::InputEvent) -> iced::Task<Message> {
    match event {
        chat_input::InputEvent::Focus => {
            app.chat.input.focused = true;
            // 同批全局按压消息据此判定「按压在输入面内」
            app.chat.press_inside = true;
            // 面板输入取得焦点 = 画布卡输入面让出
            crate::canvas_chat::clear_card_focus(app);
        }
        chat_input::InputEvent::Blur => app.chat.input.focused = false,
        chat_input::InputEvent::Edited { text, caret, anchor } => {
            app.chat.input.apply_edited(text, caret, anchor);
            return sync_mention_picker(app);
        }
        chat_input::InputEvent::Select { caret, anchor } => {
            app.chat.input.caret = caret;
            app.chat.input.anchor = anchor;
            return sync_mention_picker(app);
        }
        chat_input::InputEvent::Preedit(preedit) => {
            app.chat.input.preedit = text_preedit::normalize(preedit);
        }
        chat_input::InputEvent::CutFailed => {
            app.notify(crate::NoticeLevel::Warning, i18n::t("剪贴板被占用，未剪切（文本已保留）"));
        }
        chat_input::InputEvent::Send => return chat_entry(app, PendingChatAction::Send),
        chat_input::InputEvent::Undo => {
            app.chat.input.undo_step();
            return sync_mention_picker(app);
        }
        chat_input::InputEvent::Redo => {
            app.chat.input.redo_step();
            return sync_mention_picker(app);
        }
        chat_input::InputEvent::PickerNav(delta) => {
            if let Some(p) = &mut app.chat.mention_picker {
                let len = p.candidates.len();
                if len > 0 {
                    let next = p.selected as i32 + delta;
                    p.selected = next.rem_euclid(len as i32) as usize;
                }
            }
            return panel_mention_follow(app);
        }
        chat_input::InputEvent::PickerCommit => {
            // 斜杠命令优先：同一按键在两种浮层里含义不同（后者只建引用，前者要执行动作）
            if crate::chat_composer::slash_command(&app.chat.input).is_some() {
                return slash_compact(app);
            }
            let selected = app.chat.mention_picker.as_ref().map_or(0, |p| p.selected);
            commit_mention(app, selected);
        }
        chat_input::InputEvent::PickerClose => {
            // Esc 放弃命令输入：摘掉触发段，不留半截 `/查询` 在草稿里
            if crate::chat_composer::slash_command(&app.chat.input).is_some() {
                take_slash_command(&mut app.chat.input);
                return iced::Task::none();
            }
            app.chat.mention_picker = None;
        }
    }
    iced::Task::none()
}

/// 候选浮层状态机：光标前的 # 触发段激活 = 开启（或刷新查询）；退出触发段 = 关闭。
/// 返回跟滚任务（候选重算后把选中行带回可视区）。
fn sync_mention_picker(app: &mut App) -> iced::Task<Message> {
    let Some(sync) = flow::MentionSync::of(&app.chat.input, app.chat.mention_picker.as_ref())
    else {
        app.chat.mention_picker = None;
        return iced::Task::none();
    };
    if sync.unchanged() {
        return panel_mention_follow(app);
    }
    // 绑定画布卡会话时候选与卡内一致（画布卡在前），其余只列仓库文件与目录
    let query = sync.query().to_string();
    let candidates = match app.chat.active.as_deref().and_then(crate::canvas_chat::node_of_session) {
        Some(node) => crate::canvas_chat::card_candidates(app, node, &query),
        None => mention_candidates(app, &query),
    };
    sync.apply(&mut app.chat.mention_picker, candidates);
    panel_mention_follow(app)
}

/// 面板候选浮层的跟滚任务（未开启候选时无事可做）。
fn panel_mention_follow(app: &App) -> iced::Task<Message> {
    let Some(picker) = &app.chat.mention_picker else {
        return iced::Task::none();
    };
    crate::chat_composer::mention_follow(
        &crate::chat_composer::ComposerScope::Panel,
        picker,
        1.0,
    )
}

/// 引用候选：打开中的文件（笔记 / 表格 / 画布）置顶，其余按文件树缓存序（md / atb / atlx
/// 文件与目录；隐藏与排除目录不在缓存内自然缺席）。查询按子串过滤（不区分大小写），
/// 置顶项同样受过滤，已置顶的路径不再在文件树里重复出现。
pub(crate) fn mention_candidates(app: &App, query: &str) -> Vec<MentionTarget> {
    let needle = query.to_lowercase();
    let mut out = Vec::new();
    seed_open_candidates(&crate::space_actions::open_file_paths(app), &needle, &mut out);
    collect_candidates(app, "", &needle, &mut out);
    out
}

/// 打开中的文件前置：命中查询者按打开顺序入列，已在列里的路径不再重复。
fn seed_open_candidates(open: &[String], needle: &str, out: &mut Vec<MentionTarget>) {
    for rel in open {
        if (needle.is_empty() || rel.to_lowercase().contains(needle)) && !listed(out, rel) {
            out.push(MentionTarget::Vault { rel: rel.clone(), is_dir: false });
        }
    }
}

fn collect_candidates(app: &App, dir: &str, needle: &str, out: &mut Vec<MentionTarget>) {
    if out.len() >= MENTION_CANDIDATE_CAP {
        return;
    }
    let mut children = app.children.get(dir).cloned().unwrap_or_default();
    atelyx_core::vault::sort_children(&mut children, &app.file_sort);
    for child in children {
        let hit = needle.is_empty() || child.rel.to_lowercase().contains(needle);
        if hit && !listed(out, &child.rel) {
            out.push(MentionTarget::Vault { rel: child.rel.clone(), is_dir: child.is_dir });
            if out.len() >= MENTION_CANDIDATE_CAP {
                return;
            }
        }
        if child.is_dir {
            collect_candidates(app, &child.rel, needle, out);
        }
    }
}

/// 路径是否已在候选里（置顶项与文件树项去重）。
fn listed(out: &[MentionTarget], rel: &str) -> bool {
    out.iter().any(|t| matches!(t, MentionTarget::Vault { rel: r, .. } if r == rel))
}

/// 候选落地：触发段替换为标签文本（尾随空格），路径登记进本草稿引用（同路径只记一条）。
fn commit_mention(app: &mut App, index: usize) {
    let Some(picker) = app.chat.mention_picker.as_ref() else {
        return;
    };
    let Some(target) = picker.candidates.get(index).cloned() else {
        return;
    };
    let MentionTarget::Vault { rel, is_dir } = target else {
        // 画布卡目标：登记卡引用并建数据流边（面板绑定卡会话候选）
        if let MentionTarget::Card { node_id } = target {
            crate::canvas_chat::append_card_ref_to_panel(app, &node_id);
        }
        return;
    };
    let at = picker.at;
    let inserted = flow::commit_vault_ref(
        &mut app.chat.input,
        &mut app.chat.mention_refs,
        rel,
        is_dir,
        Some(at),
    );
    app.chat.mention_picker = None;
    let _ = inserted;
}

/// 工具栏「添加上下文」：光标处插入 `#` 并唤起候选浮层（与键入同状态）。
fn trigger_mention(app: &mut App) -> iced::Task<Message> {
    let draft = &mut app.chat.input;
    draft.focused = true;
    let (a, b) = draft.selection();
    let mut text = String::with_capacity(draft.text.len() - (b - a) + 1);
    text.push_str(&draft.text[..a]);
    text.push('#');
    text.push_str(&draft.text[b..]);
    let caret_after = a + 1;
    draft.apply_edited(text, caret_after, caret_after);
    sync_mention_picker(app)
}

/// 工具栏「上传附件」：系统文件选择器（图片过滤），选中文件进待发送托盘。
fn upload_attachment() -> iced::Task<Message> {
    iced::Task::future(async move {
        let files = rfd::AsyncFileDialog::new()
            .add_filter("图片", &["png", "jpg", "jpeg", "webp", "gif"])
            .pick_files()
            .await;
        Message::Chat(ChatMsg::AttachmentsPicked(
            files
                .map(|fs| fs.into_iter().map(|f| f.path().to_path_buf()).collect())
                .unwrap_or_default(),
        ))
    })
}

/// 附件拖入 / 选择器回执：按扩展名过滤图片入托盘，其余提示不支持。
fn add_attachments(app: &mut App, paths: Vec<std::path::PathBuf>) {
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        let Some(ext) = atelyx_core::vault::image_ext_of(&name) else {
            app.notify(
                crate::NoticeLevel::Warning,
                i18n::fmt("暂不支持发送该类型文件：{name}（仅图片）", &[("name", &name.to_string())]),
            );
            continue;
        };
        match std::fs::read(&path) {
            Ok(bytes) => app.chat.pending_images.push(pending_image(
                name,
                bytes,
                image_mime(ext),
            )),
            Err(e) => app.notify(
                crate::NoticeLevel::Warning,
                format!("图片读取失败：{}（{e}）", path.display()),
            ),
        }
    }
}

/// 扩展名 → MIME（托盘四类图片）。
pub(crate) fn image_mime(ext: &str) -> String {
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/gif",
    }
    .to_string()
}

/// 待发送图片附件（托盘运行时项；发送时字节落仓库临时区，消息只持久化路径引用）。
/// `thumb` 由入托盘时一次性生成，托盘按它出缩略图（每帧重建句柄会反复重上传）。
#[derive(Debug, Clone)]
pub struct PendingImage {
    pub file_name: String,
    pub bytes: Vec<u8>,
    pub mime: String,
    pub thumb: iced::widget::image::Handle,
}

/// 待发图片入托盘：缩略图句柄与字节同源生成。
pub(crate) fn pending_image(file_name: String, bytes: Vec<u8>, mime: String) -> PendingImage {
    let thumb = iced::widget::image::Handle::from_bytes(bytes.clone());
    PendingImage { file_name, bytes, mime, thumb }
}

/// 发送前置检查（会话真源已装载）。
fn check_ready(app: &App) -> Result<(), String> {
    if app.chat.session_key.is_none() {
        // 仓库可能已打开而会话源未装载（装载失败态）：给对应的重试入口，不说「请先打开」
        return Err(match app.repo_kind {
            RepoKind::Local if app.vault_root.is_some() => {
                "会话未装载：请重新打开仓库或重启应用".to_string()
            }
            RepoKind::Space(_) => i18n::t("会话未装载：请重新进入协作空间或重启应用").to_string(),
            _ => i18n::t("会话未装载：请先打开仓库或进入协作空间").to_string(),
        });
    }
    if matches!(app.repo_kind, RepoKind::Local) && app.vault_root.is_none() {
        return Err("仓库未打开".to_string());
    }
    Ok(())
}

fn start_run(
    config: RunConfig,
    session_id: String,
    compaction: Option<Value>,
    history: Vec<Value>,
    app: &App,
) -> iced::Task<Message> {
    let ctx = tool_ctx(app, &config.agent);
    let store = Arc::clone(store());
    let hub = Arc::clone(hub());
    let events = run_event_channel().0.clone();
    iced::Task::future(async move {
        if let Err(e) = hub
            .start(
                agent::RunPersist::Store(store),
                events,
                session_id.clone(),
                compaction,
                config,
                history,
                ctx,
            )
            .await
        {
            let _ = run_event_channel().0.send(RunEvent::Failed {
                session_id,
                message_id: String::new(),
                error: e,
            });
        }
        Message::Noop
    })
}


// ===== 面板 / 画布卡共用骨架 =====

pub(crate) mod flow;

/// 回滚（面板）：绑定画布卡会话时转交卡侧。
fn rollback(app: &mut App, message_id: &str) -> iced::Task<Message> {
    let Some(session_id) = app.chat.active.clone() else {
        return iced::Task::none();
    };
    if let Some(node) = crate::canvas_chat::node_of_session(&session_id).map(str::to_string) {
        crate::canvas_chat::rollback_card(app, &node, message_id);
        return iced::Task::none();
    }
    flow::rollback(app, &flow::PanelStore::new(session_id), message_id)
}

/// 手动压缩：全部消息折进检查点（≥2 条），摘要写本侧压缩注解（非破坏）。
/// 面板绑定画布卡会话时交卡侧（消息真源在卡节点，与回滚 / 重生成同口径）。
fn compact(app: &mut App, session_id: &str) -> iced::Task<Message> {
    if let Some(node) = crate::canvas_chat::node_of_session(session_id).map(str::to_string) {
        return crate::canvas_chat::compact_card(app, &node);
    }
    flow::compact(app, &flow::PanelStore::new(session_id.to_string()))
}

/// 输入区斜杠命令「会话压缩」：先摘掉触发段（`/` + 查询）再走压缩；
/// 命令不可用时的原因由压缩闸门写进顶部错误行。
fn slash_compact(app: &mut App) -> iced::Task<Message> {
    take_slash_command(&mut app.chat.input);
    let Some(session_id) = app.chat.active.clone() else {
        app.chat.error = Some("当前没有会话可压缩".to_string());
        return iced::Task::none();
    };
    compact(app, &session_id)
}

/// 从面板草稿里摘掉斜杠命令触发段：行首 `/` 到光标、选区覆盖部分与光标后的命令词尾。
/// 触发段不存在时不动；光标停在查询中间或选区只盖住半截时也不留残段。
fn take_slash_command(draft: &mut chat_input::Draft) {
    let Some(at) = draft.active_slash_at() else {
        return;
    };
    let mut text = draft.text.clone();
    let caret = draft.caret.min(text.len());
    let (_, sel_end) = draft.selection();
    let line_end = text[at..].find('\n').map_or(text.len(), |i| at + i);
    let mut end = caret.max(sel_end).min(line_end);
    // 词尾：摘到本行下一个空白为止，半截命令不留在草稿里
    while end < line_end {
        let Some(c) = text[end..line_end].chars().next() else {
            break;
        };
        if c.is_whitespace() {
            break;
        }
        end += c.len_utf8();
    }
    text.replace_range(at..end, "");
    let caret = at.min(text.len());
    draft.apply_edited(text, caret, caret);
}

/// 压缩任务：按既有检查点重建转写并请求摘要，回执 ChatMsg::AidDone(Compact, ...)。
/// 压缩中标志由调用方自持（面板 = ChatState.compacting，卡 = 卡运行态）。
pub(crate) fn compact_task(
    session_key: String,
    config: RunConfig,
    messages: &[Value],
    compaction: Option<Value>,
) -> iced::Task<Message> {
    let transcript = chat_send::compact_transcript(messages, compaction.as_ref());
    iced::Task::future(async move {
        let Some(client) = agent::aid_client(&config.base_url) else {
            return Message::Chat(ChatMsg::AidDone(AidKind::Compact, session_key, None));
        };
        let summary = agent::compact_summary(
            &client,
            &config.base_url,
            &config.api_key,
            &config.model,
            &transcript,
        )
        .await;
        Message::Chat(ChatMsg::AidDone(AidKind::Compact, session_key, summary))
    })
}

fn transcript_excerpt(messages: &[Value]) -> String {
    messages
        .iter()
        .filter_map(|m| {
            let role = m.get("role").and_then(Value::as_str)?;
            let content = m.get("content").and_then(Value::as_str)?;
            if content.is_empty() {
                return None;
            }
            Some(format!("{role}: {content}"))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
        .chars()
        .take(2000)
        .collect()
}

// ===== run 事件应用 =====

/// 重试等待态与请求等待态同 run 事件同步：等待态由 `Retrying` / `Requesting` 注入，
/// 一有输出或收场即清（等待行只在「请求已发出、还没有任何输出」之间存在）。
fn track_retry(app: &mut App, event: &RunEvent) {
    let message_id = match event {
        RunEvent::Started { message_id, .. }
        | RunEvent::Requesting { message_id, .. }
        | RunEvent::TextDelta { message_id, .. }
        | RunEvent::ReasoningDelta { message_id, .. }
        | RunEvent::ToolStart { message_id, .. }
        | RunEvent::ToolEnd { message_id, .. }
        | RunEvent::Finished { message_id, .. }
        | RunEvent::Failed { message_id, .. }
        | RunEvent::Retrying { message_id, .. }
        | RunEvent::Steered { message_id, .. }
        | RunEvent::Snapshot { message_id, .. }
        | RunEvent::MessageRemoved { message_id, .. } => message_id,
    };
    match event {
        RunEvent::Retrying { attempt, max_attempts, delay_ms, ready, reason, .. } => {
            // 同类等待连续到来时沿用起点，摘要里的「已等」才是累计值
            let started = app
                .chat
                .retrying
                .get(message_id)
                .filter(|prev| prev.ready == *ready)
                .map(|prev| prev.started)
                .unwrap_or_else(std::time::Instant::now);
            app.chat.retrying.insert(
                message_id.clone(),
                crate::chat_stream::RetryNotice {
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                    delay: std::time::Duration::from_millis(*delay_ms),
                    ready: *ready,
                    reason: reason.clone(),
                    started,
                },
            );
            // 退避等待期间显示重试行，重新发出请求后再切回等待行
            app.chat.waiting.remove(message_id);
        }
        RunEvent::Requesting { .. } => {
            app.chat.retrying.remove(message_id);
            app.chat.waiting.insert(message_id.clone(), std::time::Instant::now());
        }
        RunEvent::Started { .. }
        | RunEvent::TextDelta { .. }
        | RunEvent::ReasoningDelta { .. }
        | RunEvent::ToolStart { .. }
        | RunEvent::ToolEnd { .. }
        | RunEvent::Finished { .. }
        | RunEvent::Failed { .. } => {
            app.chat.retrying.remove(message_id);
            app.chat.waiting.remove(message_id);
        }
        // 直写快照不表示重试结束（本轮起点提交也会发快照）；插话也不结束等待中的重试
        RunEvent::Snapshot { .. } | RunEvent::MessageRemoved { .. } | RunEvent::Steered { .. } => {}
    }
}

fn on_run_event(app: &mut App, event: RunEvent) -> iced::Task<Message> {
    let session_id = event_session(&event).to_string();
    track_retry(app, &event);
    // 画布卡会话：消息真源在节点 data.messages，由画布侧应用快照
    if crate::canvas_chat::node_of_session(&session_id).is_some() {
        return crate::canvas_chat::on_run_event(app, event);
    }
    // 贴底跟随只对当前显示的会话生效（并行 run 不打扰别的会话视图）
    let follow =
        app.chat.follow_bottom && app.chat.active.as_deref() == Some(session_id.as_str());
    let tail = |follow: bool| {
        if follow {
            scroll_flow_bottom()
        } else {
            iced::Task::none()
        }
    };
    let forced = !matches!(
        event,
        RunEvent::TextDelta { .. } | RunEvent::ReasoningDelta { .. } | RunEvent::ToolStart { .. }
    );
    let due = app
        .chat
        .last_refresh
        .map(|t| t.elapsed() >= std::time::Duration::from_millis(150))
        .unwrap_or(true);
    // 插件会话事件转发：终态强制，流式拍与面板刷新同步节流。
    // 须先于事件应用：Finished 臂可能因命名任务提前 return，后置会吞掉终态转发。
    forward_plugin_event(app, &event, forced || due);
    match &event {
        RunEvent::Started { .. } => {
            app.chat.streaming.insert(session_id.clone());
            app.chat.error = None;
            app.chat.refresh_session(&session_id);
            tail(follow)
        }
        RunEvent::TextDelta { .. } | RunEvent::ReasoningDelta { .. } | RunEvent::ToolStart { .. } => {
            if due {
                app.chat.last_refresh = Some(std::time::Instant::now());
                app.chat.refresh_session(&session_id);
            }
            tail(follow)
        }
        RunEvent::ToolEnd { .. } => {
            app.chat.refresh_session(&session_id);
            tail(follow)
        }
        RunEvent::Finished { .. } => {
            app.chat.streaming.remove(&session_id);
            app.chat.last_refresh = None;
            app.chat.refresh_session(&session_id);
            // 会话可能在 run 途中被删除：终态事件不再代表内容变更
            if store().session_meta(&session_id).is_some() {
                app.plugins.on_chat_changed(&session_id, ChatChangeKind::Messages);
            }
            // 话题自动命名：新会话无标题且命名模式开启时触发（独立轻量调用，不算 run）
            if let Some(task) = maybe_auto_name(app, &session_id) {
                return task.chain(tail(follow));
            }
            tail(follow)
        }
        RunEvent::Failed { error, .. } => {
            app.chat.streaming.remove(&session_id);
            if !error.is_empty() {
                app.chat.error = Some(error.clone());
            }
            app.chat.refresh_session(&session_id);
            if store().session_meta(&session_id).is_some() {
                app.plugins.on_chat_changed(&session_id, ChatChangeKind::Messages);
            }
            tail(follow)
        }
        // 重试等待态已由 track_retry 落状态：只需贴底跟随，让等待行可见
        RunEvent::Retrying { .. } | RunEvent::Requesting { .. } => tail(follow),
        // 插话已进步骤：立即投影（不必等下一次流式节流拍）
        RunEvent::Steered { .. } => {
            app.chat.refresh_session(&session_id);
            tail(follow)
        }
        // 直写快照（画布卡会话）：面板投影不消费，由画布侧应用
        RunEvent::Snapshot { .. } | RunEvent::MessageRemoved { .. } => iced::Task::none(),
    }
}

fn event_session(event: &RunEvent) -> &str {
    match event {
        RunEvent::Started { session_id, .. }
        | RunEvent::Requesting { session_id, .. }
        | RunEvent::TextDelta { session_id, .. }
        | RunEvent::ReasoningDelta { session_id, .. }
        | RunEvent::ToolStart { session_id, .. }
        | RunEvent::ToolEnd { session_id, .. }
        | RunEvent::Finished { session_id, .. }
        | RunEvent::Failed { session_id, .. }
        | RunEvent::Retrying { session_id, .. }
        | RunEvent::Steered { session_id, .. }
        | RunEvent::Snapshot { session_id, .. }
        | RunEvent::MessageRemoved { session_id, .. } => session_id,
    }
}

/// 新会话终局后自动命名（AI 设置三选；写前二次校验标题仍为空）。
fn maybe_auto_name(app: &mut App, session_id: &str) -> Option<iced::Task<Message>> {
    use crate::settings_view::ai::NamingMode;
    if app.chat.renaming.contains(session_id)
        || crate::settings_view::ai::naming_mode(app) == NamingMode::Off
    {
        return None;
    }
    let session = app.chat.sessions.iter().find(|s| s["id"] == json!(session_id))?;
    // 自动命名只补空标题；已有标题走面板的「重新生成标题」
    if session.get("title").and_then(Value::as_str).is_some() {
        return None;
    }
    let messages = session.get("messages").and_then(Value::as_array)?.clone();
    if !messages.iter().any(|m| m["role"] == json!("user"))
        || !messages.iter().any(|m| m["role"] == json!("assistant"))
    {
        return None;
    }
    spawn_title_task(app, session_id, &messages)
}

/// 界面节拍（100ms 一拍）：命名转圈、重试行倒计时与等待行 loader 靠它推进重绘。
pub fn on_ui_tick(app: &mut App) {
    if !app.chat.renaming.is_empty()
        || !app.chat.waiting.is_empty()
        || !app.chat.retrying.is_empty()
    {
        app.chat.spin_tick = app.chat.spin_tick.wrapping_add(1);
    }
}

/// 手动重新生成当前会话标题（无视命名模式开关；命名路由与自动命名一致）。
fn regenerate_title(app: &mut App) -> iced::Task<Message> {
    let Some(session_id) = app.chat.active.clone() else {
        return iced::Task::none();
    };
    if app.chat.streaming.contains(&session_id) || app.chat.renaming.contains(&session_id) {
        return iced::Task::none();
    }
    let Some(session) = app.chat.sessions.iter().find(|s| s["id"] == json!(session_id)) else {
        return iced::Task::none();
    };
    let Some(messages) = session.get("messages").and_then(Value::as_array).cloned() else {
        return iced::Task::none();
    };
    if !messages.iter().any(|m| m["role"] == json!("user"))
        || !messages.iter().any(|m| m["role"] == json!("assistant"))
    {
        return iced::Task::none();
    }
    // 命名不可用（无模型 / 命名模型未配置）静默：标题保持原名，面板不弹提示
    spawn_title_task(app, &session_id, &messages).unwrap_or_else(iced::Task::none)
}

/// 发布命名任务：命名路由 = 设置指定模型 > 面板当前模型；发起即登记 renaming（回执按会话摘除）。
fn spawn_title_task(
    app: &mut App,
    session_id: &str,
    messages: &[Value],
) -> Option<iced::Task<Message>> {
    use crate::settings_view::ai::NamingMode;
    let session = app.chat.sessions.iter().find(|s| s["id"] == json!(session_id))?;
    let agent_ref = session.get("agentId").and_then(Value::as_str).map(str::to_string);
    // 命名路由：设置指定模型优先（不依赖面板选择）；跟随所选 = 面板当前生效模型
    let (base_url, api_key, model) = match crate::settings_view::ai::naming_mode(app) {
        NamingMode::Custom => {
            let pick = app.repo_config.auto_naming_model.clone()?;
            let provider = app
                .repo_config
                .providers
                .as_ref()?
                .iter()
                .find(|p| p.id == pick.provider_id)?;
            let api_key = match &provider.api_key {
                Some(k) if !k.is_empty() => k.clone(),
                _ => key_scope(app)
                    .and_then(|scope| {
                        crate::credentials::load_provider_key(&scope, &provider.id).ok().flatten()
                    })
                    .filter(|k| !k.is_empty())?,
            };
            (provider.base_url.clone(), api_key, pick.model)
        }
        _ => {
            let default = resolve_run_config(app, agent_ref.as_deref(), None, false, None).ok()?;
            (default.base_url.clone(), default.api_key.clone(), default.model.clone())
        }
    };
    let excerpt = transcript_excerpt(messages);
    app.chat.renaming.insert(session_id.to_string());
    let sid = session_id.to_string();
    Some(iced::Task::future(async move {
        let Some(client) = agent::aid_client(&base_url) else {
            return Message::Chat(ChatMsg::AidDone(AidKind::AutoRename, sid, None));
        };
        let title = agent::auto_title(&client, &base_url, &api_key, &model, &excerpt).await;
        Message::Chat(ChatMsg::AidDone(AidKind::AutoRename, sid, title))
    }))
}

// ===== 插件 AI 契约编排（ai.chat.* 宿主侧） =====

/// 插件发送请求的编排包：空间模式下提示词与图片存在性需先向服务端确认，
/// 回执 [`ChatMsg::PluginSendReady`] 后带着就绪结果回到 [`plugin_chat_send_now`]。
#[derive(Debug, Clone)]
pub struct PluginSendPlan {
    request_id: u64,
    plugin_id: String,
    params: ChatSendParams,
    /// 插件指定的模型（供应商 id + 模型 id）；None = 面板当前选择。
    pick: Option<(String, String)>,
    /// 本次发送新建的会话 id（后续步骤失败时据此回收，避免留空会话）。
    created_session: Option<String>,
}

/// 空间前置结果：Agent 提示词正文（无提示词 = None）与已确认存在的图片附件元数据。
#[derive(Debug, Clone)]
pub struct PluginSendPrepared {
    space_prompt: Option<String>,
    attachments: Vec<Value>,
}

/// 插件发起 / 续聊一轮对话：校验（Agent / 模型 / 图片）→ 空间前置 → 会话就位
/// → user 消息落真源 → 起 run（回执经宿主请求通道异步送达插件；事件由
/// [`forward_plugin_event`] 流达）。
fn plugin_chat_send(
    app: &mut App,
    request_id: u64,
    plugin_id: &str,
    params: ChatSendParams,
) -> iced::Task<Message> {
    let deny = |app: &App, reason: String| {
        app.plugins.resolve_shell_call(request_id, Err(reason));
    };
    let params = ChatSendParams { text: params.text.trim().to_string(), ..params };
    if params.text.is_empty() && params.images.is_empty() {
        deny(app, "消息内容为空".to_string());
        return iced::Task::none();
    }
    let explicit_agent = params
        .agent_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    if let Some(agent_id) = &explicit_agent {
        if !app.agents.iter().any(|a| a.id == *agent_id) {
            // 名册随容器装载（空间模式经网络）：空清单 = 尚未就绪，不当作「不存在」
            let reason = if app.agents.is_empty() {
                "Agent 名册尚未读取完成，请稍后重试".to_string()
            } else {
                i18n::fmt("Agent 不存在：{agent_id}", &[("agent_id", &agent_id.to_string())])
            };
            deny(app, reason);
            return iced::Task::none();
        }
    }
    let pick = match plugin_model_pick(app, &params) {
        Ok(pick) => pick,
        Err(e) => {
            deny(app, e);
            return iced::Task::none();
        }
    };
    if let Err(e) = check_ready(app) {
        deny(app, e);
        return iced::Task::none();
    }
    // 续聊未指定 Agent：沿用会话已记录的选择（与面板续聊同一口径）
    let session_agent = match &params.session_id {
        Some(id) => match store().session_meta(id) {
            Some(meta) => meta.get("agentId").and_then(Value::as_str).map(str::to_string),
            None => {
                deny(app, i18n::fmt("会话 {id} 不存在", &[("id", &id.to_string())]));
                return iced::Task::none();
            }
        },
        None => None,
    };
    let params = ChatSendParams { agent_id: explicit_agent.or(session_agent), ..params };
    let entries = match plugin_image_entries(&params.images) {
        Ok(entries) => entries,
        Err(e) => {
            deny(app, e);
            return iced::Task::none();
        }
    };
    let prompt_file = params.agent_id.as_ref().and_then(|id| {
        app.agents
            .iter()
            .find(|a| &a.id == id)
            .and_then(|a| a.system_prompt_file.clone())
    });
    let plan = PluginSendPlan {
        request_id,
        plugin_id: plugin_id.to_string(),
        params,
        pick,
        created_session: None,
    };
    if !matches!(app.repo_kind, RepoKind::Space(_)) {
        return match local_image_attachments(app, entries) {
            Ok(attachments) => plugin_chat_send_now(app, plan, None, attachments),
            Err(e) => {
                deny(app, e);
                iced::Task::none()
            }
        };
    }
    let Some(session) = crate::space_actions::session_of(app) else {
        deny(app, "协作空间未连接".to_string());
        return iced::Task::none();
    };
    let client = session.client.clone();
    let space_id = session.space_id.clone();
    let gen = app.epoch();
    let message_plan = plan.clone();
    iced::Task::perform(
        async move {
            let space_prompt = match prompt_file {
                Some(file) => client
                    .get_file_text(&space_id, &file)
                    .await
                    .map(Some)
                    .map_err(|e| i18n::fmt("Agent 提示词读取失败（{file}）：{e}", &[("file", &file.to_string()), ("e", &e.to_string())])),
                None => Ok(None),
            }?;
            let attachments = space_image_attachments(&client, &space_id, entries).await?;
            Ok(PluginSendPrepared { space_prompt, attachments })
        },
        move |result| {
            Message::Chat(ChatMsg::PluginSendReady {
                gen,
                plan: Box::new(message_plan.clone()),
                result,
            })
        },
    )
}

/// 插件指定的模型解析为（供应商 id, 模型 id）：未配置 / 多供应商歧义 = 可读拒绝；
/// 未指定 = None（沿用面板当前选择）。
fn plugin_model_pick(
    app: &App,
    params: &ChatSendParams,
) -> Result<Option<(String, String)>, String> {
    let Some(model) = params.model.as_deref().filter(|m| !m.is_empty()) else {
        // providerId 只用于给 model 消歧，单独给没有意义
        return if params.provider_id.as_deref().is_some_and(|p| !p.is_empty()) {
            Err("指定 providerId 时必须同时指定 model".to_string())
        } else {
            Ok(None)
        };
    };
    let providers = app.repo_config.providers.as_deref().unwrap_or_default();
    if let Some(provider_id) = params.provider_id.as_deref().filter(|p| !p.is_empty()) {
        let Some(provider) = providers.iter().find(|p| p.id == provider_id) else {
            return Err(i18n::fmt("供应商不存在：{provider_id}", &[("provider_id", provider_id)]));
        };
        if !provider.models.iter().any(|m| m.id == model) {
            return Err(i18n::fmt("供应商 {provider_id} 未配置模型 {model}", &[("provider_id", provider_id), ("model", model)]));
        }
        return Ok(Some((provider_id.to_string(), model.to_string())));
    }
    let mut hits = providers.iter().filter(|p| p.models.iter().any(|m| m.id == model));
    let Some(provider) = hits.next() else {
        return Err(i18n::fmt("模型 {model} 未在供应商配置中", &[("model", model)]));
    };
    if hits.next().is_some() {
        return Err(i18n::fmt("模型 {model} 在多个供应商中配置，请指定 providerId", &[("model", model)]));
    }
    Ok(Some((provider.id.clone(), model.to_string())))
}

/// 插件图片路径的语法与扩展名校验（只拦越界、允许隐藏段；存在性由落仓形态各自确认）。
fn plugin_image_entries(paths: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut entries = Vec::new();
    for (index, raw) in paths.iter().enumerate() {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(i18n::fmt("第 {p0} 张图片路径为空", &[("p0", &(index + 1).to_string())]));
        }
        let rel = atelyx_core::vault::validate_plugin_path(raw)
            .map_err(|e| format!("第 {} 张图片路径不合法：{e}", index + 1))?;
        let name = rel.rsplit('/').next().unwrap_or(&rel);
        let ext = atelyx_core::vault::image_ext_of(name)
            .ok_or_else(|| i18n::fmt("非图片文件：{raw}（仅 png/jpg/jpeg/webp/gif）", &[("raw", raw)]))?;
        entries.push((rel, image_mime(ext)));
    }
    Ok(entries)
}

/// 本地仓库图片存在性确认（仓库内相对路径，越界即拒绝）。
fn local_image_attachments(
    app: &App,
    entries: Vec<(String, String)>,
) -> Result<Vec<Value>, String> {
    let root = app.vault_root.as_ref().ok_or_else(|| "仓库未打开".to_string())?;
    let mut out = Vec::new();
    for (rel, mime) in entries {
        let exists = atelyx_core::vault::file_exists(root, &rel)
            .map_err(|e| i18n::fmt("图片路径不合法（{rel}）：{e}", &[("rel", &rel.to_string()), ("e", &e.to_string())]))?;
        if !exists {
            return Err(i18n::fmt("图片不存在：{rel}", &[("rel", &rel.to_string())]));
        }
        out.push(json!({ "kind": "image", "mime": mime, "file": rel }));
    }
    Ok(out)
}

/// 协作空间图片存在性确认（服务端文件树即真源）。
async fn space_image_attachments(
    client: &Arc<atelyx_core::space_client::SpaceClient>,
    space_id: &str,
    entries: Vec<(String, String)>,
) -> Result<Vec<Value>, String> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let tree = client.tree(space_id).await.map_err(|e| i18n::fmt("图片校验失败：{e}", &[("e", &e.to_string())]))?;
    let mut out = Vec::new();
    for (rel, mime) in entries {
        if !crate::space_actions::tree_has_file(&tree, &rel) {
            return Err(i18n::fmt("图片不存在：{rel}", &[("rel", &rel.to_string())]));
        }
        out.push(json!({ "kind": "image", "mime": mime, "file": rel }));
    }
    Ok(out)
}

/// 解析本次发送的会话：续聊要求会话存在，新建则先落会话元数据（回执与事件同人工发送口径）。
fn resolve_plugin_session(
    app: &mut App,
    plan: &PluginSendPlan,
    deny: &impl Fn(&App, String),
) -> Option<(String, bool)> {
    match plan.params.session_id.clone() {
        Some(id) => {
            if store().session_meta(&id).is_none() {
                deny(app, i18n::fmt("会话 {id} 不存在", &[("id", &id.to_string())]));
                return None;
            }
            Some((id, false))
        }
        None => {
            let id = uuid_v4();
            if store()
                .commit(CommitBatch {
                    created: vec![SessionDef {
                        id: id.clone(),
                        file: atelyx_core::ai::session::chat_message_file(&id),
                        title: None,
                        agent_id: plan.params.agent_id.clone(),
                        compaction: None,
                        created_at: now_ms(),
                        updated_at: now_ms(),
                        messages: Vec::new(),
                    }],
                    ..Default::default()
                })
                .is_err()
            {
                deny(app, "会话创建失败".to_string());
                return None;
            }
            app.chat.refresh_session(&id);
            app.plugins.on_chat_changed(&id, ChatChangeKind::Created);
            Some((id, true))
        }
    }
}

/// 本次发送新建的会话在后续步骤失败时回收（不留无消息的空会话）。
fn recycle_created_session(app: &mut App, plan: &PluginSendPlan) {
    let Some(session_id) = &plan.created_session else { return };
    if let Err(e) = delete_session_now(app, session_id) {
        app.notify(crate::NoticeLevel::Warning, i18n::fmt("空会话回收失败：{e}", &[("e", &e.to_string())]));
    }
}

/// 插件图片是否落在自己的临时区（`temp/` 段且不在宿主托管的附件目录）：这类引用随插件目录被清理
/// 即失效，需要先归档进会话附件目录。仓库内普通图片路径（用户有意引用）保持原样。
fn needs_archive(attachments: &[Value]) -> bool {
    attachments.iter().any(|a| {
        a.get("file")
            .and_then(Value::as_str)
            .is_some_and(is_plugin_temp)
    })
}

/// 路径是否落在插件临时区（`.atelyx/temp/` 下、且不在会话 / 表格附件目录）：只有这一段的引用会随
/// 插件自行清理失效。表格附件目录由表格删除链回收，归宿主管理，不随插件搬走（否则仓库内留两份）。
fn is_plugin_temp(file: &str) -> bool {
    use atelyx_core::vault::{CHAT_TEMP_DIR, TABLE_TEMP_DIR, TEMP_DIR};
    // 会话与表格附件目录归宿主托管（生命周期各自随会话 / 表格），不算插件临时区
    if file.starts_with(CHAT_TEMP_DIR) || file.starts_with(TABLE_TEMP_DIR) {
        return false;
    }
    file.starts_with(TEMP_DIR)
}

/// 把插件临时区的图片复制进会话附件目录，返回替换路径后的 attachments。
/// 单张失败即整批失败（不产生半引用消息）；旧临时文件由插件自行清理。
async fn archive_plugin_images(
    backend: ImageBackend,
    session_id: &str,
    attachments: Vec<Value>,
) -> Result<Vec<Value>, String> {
    let mut out = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let Some(file) = attachment.get("file").and_then(Value::as_str) else {
            out.push(attachment);
            continue;
        };
        if !is_plugin_temp(file) {
            out.push(attachment);
            continue;
        }
        let rel = atelyx_core::vault::chat_image_rel_path(session_id, file)?;
        match &backend {
            ImageBackend::Local { root, queue } => {
                let source = atelyx_core::vault::safe_join(root, file, false)
                    .map_err(|e| i18n::fmt("图片路径不合法（{file}）：{e}", &[("file", file), ("e", &e.to_string())]))?;
                let bytes = std::fs::read(&source)
                    .map_err(|e| i18n::fmt("图片读取失败（{file}）：{e}", &[("file", file), ("e", &e.to_string())]))?;
                let target = atelyx_core::vault::safe_join(root, &rel, true)
                    .map_err(|e| i18n::fmt("图片落盘失败（{rel}）：{e}", &[("rel", &rel.to_string()), ("e", &e.to_string())]))?;
                queue
                    .write_bytes(target, bytes)
                    .await
                    .map_err(|e| i18n::fmt("图片归档失败（{rel}）：{e}", &[("rel", &rel.to_string()), ("e", &e.to_string())]))?;
            }
            ImageBackend::Space { client, space_id } => {
                let bytes = client
                    .get_file_bytes(space_id, file)
                    .await
                    .map_err(|e| i18n::fmt("图片读取失败（{file}）：{e}", &[("file", file), ("e", &e.to_string())]))?;
                client
                    .put_file_bytes(space_id, &rel, &bytes)
                    .await
                    .map_err(|e| i18n::fmt("图片归档失败（{rel}）：{e}", &[("rel", &rel.to_string()), ("e", &e.to_string())]))?;
            }
        }
        let mut next = attachment.clone();
        if let Some(obj) = next.as_object_mut() {
            obj.insert("file".to_string(), json!(rel));
        }
        out.push(next);
    }
    Ok(out)
}

/// 插件发送第二段（配置与前置已就绪）：会话就位 → user 消息落真源 → 起 run。
fn plugin_chat_send_now(
    app: &mut App,
    plan: PluginSendPlan,
    space_prompt: Option<String>,
    attachments: Vec<Value>,
) -> iced::Task<Message> {
    let request_id = plan.request_id;
    let deny = |app: &App, reason: String| {
        app.plugins.resolve_shell_call(request_id, Err(reason));
    };
    let config = match resolve_run_config(
        app,
        plan.params.agent_id.as_deref(),
        space_prompt.clone(),
        true,
        plan.pick.as_ref().map(|(provider, model)| (provider.as_str(), model.as_str())),
    ) {
        Ok(config) => config,
        Err(e) => {
            deny(app, e);
            return iced::Task::none();
        }
    };
    let mut plan = plan;
    let session_id = match resolve_plugin_session(app, &plan, &deny) {
        Some((id, created)) => {
            // 本次新建的会话记在计划里：后续步骤失败时据此回收，不留空会话
            plan.created_session = created.then(|| id.clone());
            // 回执重入同一函数：会话已在手，必须写回计划，否则会再建一个会话
            plan.params.session_id = Some(id.clone());
            id
        }
        None => return iced::Task::none(),
    };
    // 会话可用性先于任何副作用（归档会往会话目录写文件）：拒绝时不留孤儿附件
    if app.chat.compacting.as_deref() == Some(session_id.as_str()) {
        recycle_created_session(app, &plan);
        deny(app, "该会话正在压缩，暂不能发送".to_string());
        return iced::Task::none();
    }
    if hub().is_running(&session_id) {
        recycle_created_session(app, &plan);
        deny(app, "该会话已有回复进行中，无法发送".to_string());
        return iced::Task::none();
    }
    // 插件暂存的图片先进会话附件目录：消息只引用会话目录，插件自己的临时区随之不再被引用
    // （插件可自由清理该目录；会话删除时宿主整体清理会话目录）
    if needs_archive(&attachments) {
        let gen = app.epoch();
        let archive_plan = plan;
        let entries = attachments;
        let backend = match image_backend(app) {
            Ok(backend) => backend,
            Err(e) => {
                recycle_created_session(app, &archive_plan);
                deny(app, e);
                return iced::Task::none();
            }
        };
        let session_for_task = session_id.clone();
        return iced::Task::perform(
            async move { archive_plugin_images(backend, &session_for_task, entries).await },
            move |result| {
                Message::Chat(ChatMsg::PluginImagesArchived {
                    gen,
                    plan: Box::new(archive_plan.clone()),
                    space_prompt: space_prompt.clone(),
                    result,
                })
            },
        );
    }
    // 历史快照先于追加（user 消息由 run 入参携带）
    let mut history = store().session_messages(&session_id).unwrap_or_default();
    let user_message = json!({
        "id": uuid_v4(),
        "role": "user",
        "content": plan.params.text.clone(),
        "displayContent": plan.params.text.clone(),
        "attachments": attachments,
        "createdAt": now_ms(),
    });
    if let Err(e) = store().commit(CommitBatch {
        appends: vec![AppendBatch {
            session_id: session_id.clone(),
            messages: vec![user_message.clone()],
        }],
        ..Default::default()
    }) {
        deny(app, i18n::fmt("消息写入失败：{e}", &[("e", &e.to_string())]));
        return iced::Task::none();
    }
    app.chat
        .plugin_sessions
        .insert(session_id.clone(), plan.plugin_id.clone());
    app.chat.refresh_session(&session_id);
    app.plugins.on_chat_changed(&session_id, ChatChangeKind::Messages);
    let compaction = app
        .chat
        .session_mut(&session_id)
        .and_then(|s| s.get("compaction").cloned())
        .filter(|c| !c.is_null());
    history.push(user_message);
    let ctx = tool_ctx(app, &config.agent);
    let store = Arc::clone(store());
    let hub = Arc::clone(hub());
    let events = run_event_channel().0.clone();
    let runtime = app.plugins.clone();
    iced::Task::future(async move {
        let result = match hub
            .start(
                agent::RunPersist::Store(store),
                events,
                session_id.clone(),
                compaction,
                config,
                history,
                ctx,
            )
            .await
        {
            Ok(message_id) => Ok(json!({ "sessionId": session_id, "messageId": message_id })),
            Err(e) => Err(e),
        };
        runtime.resolve_shell_call(request_id, result);
        Message::Noop
    })
}

/// 插件读会话历史：清单模式只填 `sessions`；单会话模式先按 `query` 过滤、再按末尾 `offset` 跳过后取
/// `limit` 条（缺省全量）。
fn plugin_history(
    session_id: &Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
    query: Option<&str>,
) -> Result<Value, String> {
    let store = store();
    match session_id {
        Some(id) => {
            let meta = store
                .session_meta(id)
                .ok_or_else(|| i18n::fmt("会话 {id} 不存在", &[("id", &id.to_string())]))?;
            let messages = store.session_messages(id).unwrap_or_default();
            let result = single_session_history(id, &meta, &messages, limit, offset, query);
            serde_json::to_value(result).map_err(|e| i18n::fmt("会话出线序列化失败：{e}", &[("e", &e.to_string())]))
        }
        None => {
            let mut sessions: Vec<ChatSessionSummary> = store
                .snapshot()
                .sessions
                .iter()
                .map(|s| ChatSessionSummary {
                    id: s.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
                    title: s.get("title").and_then(Value::as_str).map(str::to_string),
                    updated_at: s.get("updatedAt").and_then(Value::as_i64).unwrap_or(0),
                    message_count: s
                        .get("messages")
                        .and_then(Value::as_array)
                        .map(|ms| ms.len())
                        .unwrap_or(0) as u64,
                })
                .collect();
            sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
            serde_json::to_value(ChatHistoryResult { sessions, session: None })
                .map_err(|e| i18n::fmt("会话清单序列化失败：{e}", &[("e", &e.to_string())]))
        }
    }
}

/// 单会话模式的回执装配：先按 `query` 过滤，再从末尾跳过 `offset` 条、取 `limit` 条（缺省全量）。
/// 两种模式共用 [`ChatHistoryResult`] 外层，单会话只填 `session`。
fn single_session_history(
    id: &str,
    meta: &Value,
    messages: &[Value],
    limit: Option<u32>,
    offset: Option<u32>,
    query: Option<&str>,
) -> ChatHistoryResult {
    // 只收引用再切窗口：分页调用只付窗口大小的拷贝代价，不复制整段历史
    let needle = query.map(str::trim).filter(|q| !q.is_empty()).map(str::to_lowercase);
    let selected: Vec<&Value> = messages
        .iter()
        .filter(|m| needle.as_deref().is_none_or(|needle| message_matches_query(m, needle)))
        .collect();
    let end = selected.len().saturating_sub(offset.unwrap_or(0) as usize);
    let start = match limit {
        Some(limit) => end.saturating_sub(limit as usize),
        None => 0,
    };
    ChatHistoryResult {
        sessions: Vec::new(),
        session: Some(ChatSessionWire {
            id: id.to_string(),
            title: meta.get("title").and_then(Value::as_str).map(str::to_string),
            created_at: meta.get("createdAt").and_then(Value::as_i64).unwrap_or(0),
            updated_at: meta.get("updatedAt").and_then(Value::as_i64).unwrap_or(0),
            messages: selected[start..end].iter().map(|m| (*m).clone()).collect(),
        }),
    }
}

/// 一条消息是否命中关键词：在正文与展示文本里不区分大小写查找。
fn message_matches_query(message: &Value, needle: &str) -> bool {
    ["content", "displayContent"]
        .iter()
        .any(|key| message.get(key).and_then(Value::as_str).is_some_and(|text| text.to_lowercase().contains(needle)))
}

/// 立即删除一个会话：落盘删除、会话清单剔除、附件临时目录清理（本地仓库自管区）。
/// 手工删除（二段确认后）与插件 `ai.chat.delete` 共用同一条链；落盘失败即中止，不把投影删成孤影。
fn delete_session_now(app: &mut App, id: &str) -> Result<(), String> {
    store().commit(CommitBatch {
        deletes: vec![DeleteEntry { session_id: id.to_string(), remove_files: true }],
        ..Default::default()
    })?;
    // 删除即终结在途 run，并摘掉会话归属：迟到的终态事件不再向插件上报已删会话的内容
    hub().stop(id);
    app.chat.plugin_sessions.remove(id);
    app.plugins.on_chat_changed(id, ChatChangeKind::Deleted);
    app.chat.sessions.retain(|s| s["id"] != json!(id));
    if app.chat.active.as_deref() == Some(id) {
        app.chat.active = latest_session_id(&app.chat.sessions);
        // 删掉的是显示中会话：选区随正文离场作废（防复制已删内容）
        app.chat.selection = None;
    }
    if matches!(app.repo_kind, RepoKind::Local) {
        if let Some(root) = app.vault_root.clone() {
            if let Ok(dir) = atelyx_core::vault::chat_attachment_dir(&root, id) {
                if let Err(e) = std::fs::remove_dir_all(&dir) {
                    app.notify(crate::NoticeLevel::Warning, i18n::fmt("会话附件临时目录清理失败：{e}", &[("e", &e.to_string())]));
                }
            }
        }
    }
    Ok(())
}

/// 插件重命名会话：写元数据标题并同步投影（时间戳与全仓库同一口径：毫秒）。
fn plugin_rename(app: &mut App, session_id: &str, title: &str) -> Result<Value, String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("标题不能为空".to_string());
    }
    if store().session_meta(session_id).is_none() {
        return Err(i18n::fmt("会话 {session_id} 不存在", &[("session_id", session_id)]));
    }
    let now = now_ms();
    store().commit(CommitBatch {
        metas: vec![MetaPatch {
            id: session_id.to_string(),
            title: Some(title.to_string()),
            agent_id: None,
            compaction: None,
            updated_at: Some(now),
        }],
        ..Default::default()
    })?;
    if let Some(session) = app.chat.sessions.iter_mut().find(|s| s["id"] == json!(session_id)) {
        session["title"] = json!(title);
        session["updatedAt"] = json!(now);
    }
    app.plugins.on_chat_changed(session_id, ChatChangeKind::Meta);
    Ok(json!({}))
}

/// 插件删除会话：走与手工删除同一条链；落盘失败以可读原因回给插件，不静默当成功。
fn plugin_delete(app: &mut App, session_id: &str) -> Result<Value, String> {
    if store().session_meta(session_id).is_none() {
        return Err(i18n::fmt("会话 {session_id} 不存在", &[("session_id", session_id)]));
    }
    delete_session_now(app, session_id)?;
    Ok(json!({}))
}

/// 插件压缩会话的前置校验：只放行「确实能起压缩」的请求（会话存在、无进行中的 run / 压缩、
/// 且消息数够）。真正压缩复用面板的 [`compact`] 编排；回执 = 已受理，结果经 `ai.chat.history` 复核。
fn plugin_compact_check(app: &App, session_id: &str) -> Result<(), String> {
    if store().session_meta(session_id).is_none() {
        return Err(i18n::fmt("会话 {session_id} 不存在", &[("session_id", session_id)]));
    }
    if app.chat.compacting.is_some() {
        return Err("已有压缩在进行，暂不能开始新的压缩".to_string());
    }
    if app.chat.streaming.contains(session_id) {
        return Err("该会话已有回复进行中，无法压缩".to_string());
    }
    if store().session_messages(session_id).unwrap_or_default().len() < 2 {
        return Err("消息少于 2 条，无需压缩".to_string());
    }
    Ok(())
}

/// 向发起会话的插件下发一条对话事件（无映射或运行时不可用静默跳过）。
fn notify_plugin_chat(app: &App, session_id: &str, message_id: String, event: ChatEvent) {
    let Some(plugin_id) = app.chat.plugin_sessions.get(session_id) else {
        return;
    };
    app.plugins.notify_chat_event(
        plugin_id,
        &ChatEventParams {
            session_id: session_id.to_string(),
            message_id,
            event,
        },
    );
}

/// run 事件 → 插件事件载荷映射：终态直映；流式拍由调用方取消息体与序号（无消息体则不发）。
fn plugin_chat_event_of(event: &RunEvent, message: Option<Value>, rev: u64) -> Option<ChatEvent> {
    match event {
        RunEvent::Finished { reason, .. } => Some(ChatEvent::Finished { reason: reason.clone() }),
        RunEvent::Failed { error, .. } => Some(ChatEvent::Failed { error: error.clone() }),
        _ => message.map(|message| ChatEvent::Message { rev, message }),
    }
}

/// run 事件转发给插件会话：终态（Finished / Failed）强制；流式拍按 `due` 节流发消息快照。
fn forward_plugin_event(app: &mut App, event: &RunEvent, due: bool) {
    // 重试等待与请求等待都是界面态：不向插件伪造消息拍
    if matches!(event, RunEvent::Retrying { .. } | RunEvent::Requesting { .. }) {
        return;
    }
    let Some(plugin_id) = app.chat.plugin_sessions.get(event_session(event)).cloned() else {
        return;
    };
    let session_id = event_session(event).to_string();
    let message_id = match event {
        RunEvent::Started { message_id, .. }
        | RunEvent::Requesting { message_id, .. }
        | RunEvent::TextDelta { message_id, .. }
        | RunEvent::ReasoningDelta { message_id, .. }
        | RunEvent::ToolStart { message_id, .. }
        | RunEvent::ToolEnd { message_id, .. }
        | RunEvent::Finished { message_id, .. }
        | RunEvent::Failed { message_id, .. }
        | RunEvent::Retrying { message_id, .. }
        | RunEvent::Steered { message_id, .. }
        | RunEvent::Snapshot { message_id, .. }
        | RunEvent::MessageRemoved { message_id, .. } => message_id.clone(),
    };
    let chat_event = match event {
        RunEvent::Finished { .. } | RunEvent::Failed { .. } => {
            plugin_chat_event_of(event, None, 0).expect("终态事件恒有载荷")
        }
        _ => {
            if !due {
                return;
            }
            let Some(message) = store()
                .session_messages(&session_id)
                .and_then(|ms| {
                    ms.into_iter()
                        .find(|m| m.get("id").and_then(Value::as_str) == Some(message_id.as_str()))
                })
            else {
                return;
            };
            app.chat.plugin_event_seq += 1;
            plugin_chat_event_of(event, Some(message), app.chat.plugin_event_seq)
                .expect("流式事件带消息体时恒有载荷")
        }
    };
    app.plugins.notify_chat_event(
        &plugin_id,
        &ChatEventParams { session_id, message_id, event: chat_event },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_images_in_temp_need_archiving() {
        // 插件自管的临时区图片随目录清理即失效，发送前归档进会话附件目录
        assert!(needs_archive(&[json!({ "kind": "image", "file": ".atelyx/temp/quick-chat/a.png" })]));
        // 已落会话目录 / 表格附件目录 / 仓库内普通图片：不搬（宿主托管，用户有意引用）
        assert!(!needs_archive(&[json!({ "kind": "image", "file": ".atelyx/temp/chats/s1/a.png" })]));
        assert!(!needs_archive(&[json!({ "kind": "image", "file": ".atelyx/temp/tables/t1/a.png" })]));
        assert!(!needs_archive(&[json!({ "kind": "image", "file": "图片/a.png" })]));
        // 仓库里用户自建的 temp 目录不算插件临时区
        assert!(!needs_archive(&[json!({ "kind": "image", "file": "temp/a.png" })]));
        assert!(!needs_archive(&[]));
    }

    fn event_of(event: RunEvent, message: Option<Value>) -> Option<ChatEvent> {
        plugin_chat_event_of(&event, message, 7)
    }

    #[test]
    fn terminal_run_events_map_straight_to_plugin_payloads() {
        assert_eq!(
            event_of(
                RunEvent::Finished {
                    session_id: "s".into(),
                    message_id: "m".into(),
                    reason: "interrupted".into(),
                },
                None,
            ),
            Some(ChatEvent::Finished { reason: "interrupted".into() })
        );
        assert_eq!(
            event_of(
                RunEvent::Failed {
                    session_id: "s".into(),
                    message_id: "m".into(),
                    error: "超时".into(),
                },
                None,
            ),
            Some(ChatEvent::Failed { error: "超时".into() })
        );
    }

    #[test]
    fn streaming_run_events_need_a_snapshot_body() {
        let delta = RunEvent::TextDelta {
            session_id: "s".into(),
            message_id: "m".into(),
            text: "你".into(),
        };
        // 无消息体（会话已删等）= 不发，插件靠后拍自愈
        assert_eq!(event_of(delta.clone(), None), None);
        let Some(ChatEvent::Message { rev, message }) = event_of(
            delta,
            Some(json!({ "id": "m", "role": "assistant", "content": "你" })),
        ) else {
            panic!("带消息体的流式事件应映射为快照");
        };
        assert_eq!(rev, 7);
        assert_eq!(message["content"], json!("你"));
    }

    #[test]
    fn plugin_image_entries_normalizes_paths_and_mimes() {
        let entries = plugin_image_entries(&[
            "shots/a.PNG".to_string(),
            "shots\\sub\\b.jpg".to_string(),
            "  c.webp  ".to_string(),
            "shots/./d.gif".to_string(),
        ])
        .unwrap();
        assert_eq!(
            entries,
            vec![
                ("shots/a.PNG".to_string(), "image/png".to_string()),
                ("shots/sub/b.jpg".to_string(), "image/jpeg".to_string()),
                ("c.webp".to_string(), "image/webp".to_string()),
                ("shots/d.gif".to_string(), "image/gif".to_string()),
            ]
        );
    }

    #[test]
    fn single_session_history_uses_the_shared_envelope() {
        let meta = json!({ "title": "对话", "createdAt": 1, "updatedAt": 2 });
        let messages = vec![
            json!({ "id": "m1", "content": "甲" }),
            json!({ "id": "m2", "content": "乙" }),
            json!({ "id": "m3", "content": "甲" }),
        ];
        // 过滤后剩 m1/m3；从末尾跳过 1 条再取 1 条 → m1
        let result = single_session_history("s", &meta, &messages, Some(1), Some(1), Some("甲"));
        assert!(result.sessions.is_empty(), "单会话模式不填清单");
        let wire = result.session.as_ref().expect("单会话模式填 session");
        assert_eq!(wire.id, "s");
        assert_eq!(wire.title.as_deref(), Some("对话"));
        assert_eq!((wire.created_at, wire.updated_at), (1, 2));
        assert_eq!(wire.messages, vec![json!({ "id": "m1", "content": "甲" })]);

        // 回执要按协议类型原样可解，插件才不会读到两个空槽
        let value = serde_json::to_value(result).expect("可序列化");
        assert!(value.get("sessions").is_none(), "空清单不落字段");
        let decoded: ChatHistoryResult = serde_json::from_value(value).expect("按协议类型可解");
        assert_eq!(decoded.session.map(|s| s.id), Some("s".to_string()));
    }

    #[test]
    fn plugin_image_entries_rejects_unsafe_or_non_image_paths() {
        for bad in [
            "",
            "  ",
            "/abs.png",
            "../escape.png",
            "shots/../../x.png",
            "notes/a.md",
        ] {
            assert!(plugin_image_entries(&[bad.to_string()]).is_err(), "应拒绝：{bad:?}");
        }
        // 插件自管附件可落在隐藏目录
        assert!(plugin_image_entries(&[".atelyx/temp/chats/a.png".to_string()]).is_ok());
    }

    /// 重生成只按 displayContent 重拼引用路径块：正文里被删掉的引用标签作废，
    /// content 里不夹带引用与原文之外的任何注入内容。
    #[test]
    fn regenerate_rebuilds_content_from_display_only() {
        let mut message = json!({
            "id": "m1",
            "role": "user",
            "displayContent": "看这个",
            "content": "[引用文件：\n- a.md\n]\n\n看这个\n\n<context>\n用户当前打开的文件：\n- 正在查看：`a.md`\n</context>",
            "refs": [{ "path": "a.md", "label": "a", "refKind": "note" }],
        });
        rebuild_user_injection(&mut message);
        assert_eq!(message["content"], json!("看这个"));
    }

    /// 没有 displayContent 的老消息无从重拼，content 原样保留。
    #[test]
    fn regenerate_keeps_messages_without_display_content() {
        let mut message = json!({ "id": "m1", "role": "user", "content": "旧正文" });
        rebuild_user_injection(&mut message);
        assert_eq!(message["content"], json!("旧正文"));
    }

    /// 斜杠命令落地 / Esc：摘掉整段命令词（行首到词尾，含选区与光标后残段），
    /// 其余正文与行结构保留；触发段已不是命令形态（后面有空白）时是空操作。
    #[test]
    fn take_slash_command_strips_whole_command_token() {
        let mut draft = crate::chat_input::Draft::with_text("正文\n/压");
        take_slash_command(&mut draft);
        assert_eq!(draft.text, "正文\n");
        assert_eq!(draft.caret, 7, "光标落在摘除处");

        // 光标停在查询中间：整段命令词摘掉，不留半截
        let mut draft = crate::chat_input::Draft::default();
        draft.text = "/compact".into();
        draft.caret = 3;
        draft.anchor = 3;
        take_slash_command(&mut draft);
        assert_eq!(draft.text, "");
        assert_eq!(draft.caret, 0);

        // 选区从查询中间延伸到词尾：一并摘掉，保留行内后随文本
        let mut draft = crate::chat_input::Draft::default();
        draft.text = "/compact 后续".into();
        draft.caret = 3;
        draft.anchor = 8;
        take_slash_command(&mut draft);
        assert_eq!(draft.text, " 后续");
        assert_eq!(draft.caret, 0);

        // 命令段之后的换行与下一行不受影响（光标停在命令行末尾）
        let mut draft = crate::chat_input::Draft::default();
        draft.text = "正文\n/压\n后续".into();
        draft.caret = 11;
        draft.anchor = 11;
        take_slash_command(&mut draft);
        assert_eq!(draft.text, "正文\n\n后续");
        assert_eq!(draft.caret, 7);

        let mut draft = crate::chat_input::Draft::with_text("/压缩 后续");
        take_slash_command(&mut draft);
        assert_eq!(draft.text, "/压缩 后续", "非触发段不动");
    }

    /// 候选浮层状态机：触发段出现即开、查询变化即换候选、候选空即收起。
    #[test]
    fn mention_sync_follows_trigger_and_query() {
        let mut draft = crate::chat_input::Draft::default();
        draft.text = "看 #".into();
        draft.caret = draft.text.len();
        let sync = flow::MentionSync::of(&draft, None).expect("行尾触发段");
        assert_eq!(sync.query(), "");
        let mut picker = None;
        sync.apply(&mut picker, vec![MentionTarget::Vault { rel: "a.md".into(), is_dir: false }]);
        let picker = picker.expect("有候选即开");
        assert_eq!(picker.at, 4);

        // 查询变化：就地换候选（选中回到首行）；候选空即收起
        draft.text = "看 #笔".into();
        draft.caret = draft.text.len();
        let sync = flow::MentionSync::of(&draft, Some(&picker)).expect("触发段");
        assert_eq!(sync.query(), "笔");
        assert!(!sync.unchanged(), "查询变化 = 需重算");
        let mut picker = Some(picker);
        sync.apply(&mut picker, Vec::new());
        assert!(picker.is_none(), "候选空即收起");

        // 光标前的 # 前是正文：不成触发段
        let mut draft = crate::chat_input::Draft::default();
        draft.text = "C#".into();
        draft.caret = 2;
        assert!(flow::MentionSync::of(&draft, None).is_none());
    }

    /// 文件引用落地：标签按路径生成、触发段整段替换、同路径只登记一条；不可引用扩展名不动草稿。
    #[test]
    fn commit_vault_ref_inserts_tag_once() {
        let mut draft = crate::chat_input::Draft::default();
        draft.text = "看 #笔".into();
        draft.caret = draft.text.len();
        let mut refs = Vec::new();
        assert!(flow::commit_vault_ref(
            &mut draft,
            &mut refs,
            "笔记/方案.md".into(),
            false,
            Some(4),
        ));
        assert_eq!(draft.text, "看 #笔记：方案.md ");
        assert_eq!(draft.caret, draft.text.len());
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].path, "笔记/方案.md");
        assert_eq!(refs[0].kind, atelyx_core::ai::refs::RefKind::Note);

        // 同一路径再插一次：草稿再插标签，引用条目仍只一条
        draft.text.push('#');
        draft.caret = draft.text.len();
        let at = draft.caret - 1;
        assert!(flow::commit_vault_ref(
            &mut draft,
            &mut refs,
            "笔记/方案.md".into(),
            false,
            Some(at),
        ));
        assert_eq!(refs.len(), 1);

        // 不可引用扩展名：返回 false 且草稿原样
        let mut draft = crate::chat_input::Draft::default();
        draft.text = "#".into();
        draft.caret = 1;
        let mut refs = Vec::new();
        assert!(!flow::commit_vault_ref(&mut draft, &mut refs, "图.png".into(), false, Some(0)));
        assert_eq!(draft.text, "#");
        assert!(refs.is_empty());
    }

    /// 打开中的文件排在候选最前，其余按文件树序追加；同一路径只出现一次，查询同样过滤置顶项。
    #[test]
    fn open_files_lead_mention_candidates() {
        let open = vec!["笔记/甲.md".to_string(), "数据.atb".to_string()];
        let mut out = Vec::new();
        seed_open_candidates(&open, "", &mut out);
        assert_eq!(
            out,
            vec![
                MentionTarget::Vault { rel: "笔记/甲.md".into(), is_dir: false },
                MentionTarget::Vault { rel: "数据.atb".into(), is_dir: false },
            ]
        );

        // 已在列里的路径不重复（文件树递归会再次扫到同一文件）
        seed_open_candidates(&open, "", &mut out);
        assert_eq!(out.len(), 2, "已完成列出的路径不再入列");

        // 查询只放过命中的置顶项
        let mut filtered = Vec::new();
        seed_open_candidates(&open, "数据", &mut filtered);
        assert_eq!(
            filtered,
            vec![MentionTarget::Vault { rel: "数据.atb".into(), is_dir: false }]
        );
    }

    /// 后台刷新（另一会话）的保留集必须认得在显会话带引用正文的缓存键，
    /// 否则胶囊文档被当陈旧键清掉、选区也被误判作废。
    #[test]
    fn collect_doc_keys_covers_mention_cache_keys() {
        let display = "#笔记：a 看这个";
        let refs = json!([{ "path": "a.md", "label": "a", "refKind": "note" }]);
        let message = json!({
            "id": "m1",
            "role": "user",
            "displayContent": display,
            "content": display,
            "refs": refs,
        });
        let mut keys = HashSet::new();
        collect_doc_keys(&[message], &mut keys);
        let sig = mention_sig(&json!({ "refs": refs }));
        assert!(
            keys.contains(&doc_key(display, &sig)),
            "带引用的显示正文须按 mention 键计入保留集"
        );
    }
}
