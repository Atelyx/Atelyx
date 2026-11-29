//! AI 编辑出口：工具线程投递编辑请求，壳 update 内串行执行（与用户输入同一条线程），
//! 写入复用保存链并记历史；失败以可读原因回执模型，不静默。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use iced::Subscription;
use tokio::sync::{broadcast, oneshot};

use atelyx_core::ai::edit_host::{AiEditHost, CanvasOp, EditActor, EditFuture, FsOp, NoteOp, TableOp};
use atelyx_core::history::{HistoryEditor, HistoryKind, RecordOpts};
use atelyx_core::space_client::HistoryRecordReq;

use crate::space_actions;
use crate::ui::notify::Level as NoticeLevel;
use crate::{App, Message, RepoKind};
use crate::ui::i18n;

/// 请求回执超时：壳在跑但长时间未处理时给模型可读失败（不无限等待）。
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);
/// 唤醒通道容量（同一时刻在途请求数远小于此）。
const WAKE_CAP: usize = 64;

/// 一次编辑的操作体（笔记 / 表格 / 画布 / 文件系统操作共用一条请求通道）。
pub enum EditOp {
    Note(NoteOp),
    Table(Vec<TableOp>),
    Canvas(Vec<CanvasOp>),
    /// 改名 / 移动 / 删除：壳先 flush 再动磁盘，动盘成功后按 `FollowUp` 收尾打开中的面。
    Fs(FsOp),
}

/// 一次待执行的编辑请求：请求体与回执句柄只在总线持有，Message 只带 id。
pub struct EditRequest {
    /// 发起请求时的仓库世代：切仓 / 进空间后旧请求作废（不得写到新容器同名路径）。
    pub gen: u64,
    pub path: String,
    pub op: EditOp,
    /// 空间笔记：工具线程先取回的服务端正文（None = 本地或取不到）。
    pub server_text: Option<String>,
    pub actor: EditActor,
    reply: Reply,
}

/// 工具回执句柄：每次请求恰好一个结论；未显式回填即 Drop 时落可读失败，工具线程不会无限等待。
pub struct Reply(Option<oneshot::Sender<Result<String, String>>>);

impl Reply {
    fn new(tx: oneshot::Sender<Result<String, String>>) -> Self {
        Self(Some(tx))
    }

    /// 成功回执（模型可读的结果文本）。
    pub(crate) fn ok(mut self, text: String) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(Ok(text));
        }
    }

    /// 失败回执（可读原因）；是否另发界面提示由调用方决定（见 `doc_save::fail`）。
    pub(crate) fn err(mut self, reason: String) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(Err(reason));
        }
    }

    /// 交出原始句柄：文件系统操作把回执登记进自己的在途表，后续回填由它接管。
    pub(crate) fn into_sender(mut self) -> oneshot::Sender<Result<String, String>> {
        self.0.take().expect("回执句柄只能交出一次")
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(Err("AI 编辑请求已被丢弃（界面未回执）".to_string()));
        }
    }
}

struct Bus {
    pending: Mutex<VecDeque<(u64, EditRequest)>>,
    wake: broadcast::Sender<u64>,
    next_id: Mutex<u64>,
}

static BUS: OnceLock<Arc<Bus>> = OnceLock::new();

fn bus() -> &'static Arc<Bus> {
    BUS.get_or_init(|| {
        let (wake, _) = broadcast::channel(WAKE_CAP);
        Arc::new(Bus {
            pending: Mutex::new(VecDeque::new()),
            wake,
            next_id: Mutex::new(1),
        })
    })
}

/// 订阅：壳 update 收到 `Message::AiEdit(id)` 后执行对应请求。
pub fn subscription() -> Subscription<Message> {
    Subscription::run_with((), |_| wake_stream())
}

fn wake_stream() -> impl iced::futures::Stream<Item = Message> + use<> {
    iced::stream::channel(16, async move |mut output| {
        let mut wake = bus().wake.subscribe();
        loop {
            match wake.recv().await {
                Ok(id) => {
                    if iced::futures::SinkExt::send(&mut output, Message::AiEdit(id)).await.is_err() {
                        return;
                    }
                }
                // 落后丢帧不致命：请求仍在 pending 里，由后续帧或回执超时收场
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    })
}

/// 取出一个待执行请求（update 内按 id 调用；找不到 = 已作废）。
pub fn take(id: u64) -> Option<EditRequest> {
    let mut pending = bus().pending.lock().unwrap_or_else(|e| e.into_inner());
    let pos = pending.iter().position(|(rid, _)| *rid == id)?;
    pending.remove(pos).map(|(_, req)| req)
}

/// 工具线程侧的宿主出口：投递请求并等待壳回执。
pub struct ShellEditHost {
    /// 空间后端（None = 本地仓库）：笔记写入前先取服务端正文作为 AI 操作目标。
    space: Option<(Arc<atelyx_core::space_client::SpaceClient>, String)>,
    /// 构造时的仓库世代（请求执行前比对，切容器即作废）。
    gen: u64,
}

impl ShellEditHost {
    pub fn new(app: &App) -> Self {
        let space = match &app.repo_kind {
            RepoKind::Space(session) => Some((session.client.clone(), session.space_id.clone())),
            RepoKind::Local => None,
        };
        Self { space, gen: app.epoch() }
    }

    fn submit(
        &self,
        path: String,
        op: EditOp,
        server_text: Option<String>,
        actor: &EditActor,
    ) -> EditFuture<'_> {
        let actor = actor.clone();
        let gen = self.gen;
        Box::pin(async move {
            let id = {
                let mut next = bus().next_id.lock().unwrap_or_else(|e| e.into_inner());
                let id = *next;
                *next += 1;
                id
            };
            let (reply, rx) = oneshot::channel();
            {
                let mut pending = bus().pending.lock().unwrap_or_else(|e| e.into_inner());
                pending.push_back((
                    id,
                    EditRequest { gen, path, op, server_text, actor, reply: Reply::new(reply) },
                ));
            }
            if bus().wake.send(id).is_err() {
                let _ = take(id);
                return Err("AI 编辑不可用：界面通道未就绪".to_string());
            }
            match tokio::time::timeout(REPLY_TIMEOUT, rx).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err("AI 编辑请求已被丢弃（界面未回执）".to_string()),
                Err(_) => {
                    // 超时请求从总线摘除：迟到唤醒不得再执行一个模型已收到超时的编辑
                    let _ = take(id);
                    Err("AI 编辑超时：界面长时间未处理".to_string())
                }
            }
        })
    }
}

impl AiEditHost for ShellEditHost {
    fn apply_note(&self, path: &str, op: NoteOp, actor: &EditActor) -> EditFuture<'_> {
        // 空间笔记：先取服务端正文（网络在工具线程内完成，壳 update 不做网络等待）
        let space = self.space.clone();
        let path = path.to_string();
        let actor = actor.clone();
        Box::pin(async move {
            let server_text = match &space {
                Some((client, space_id)) => match client.get_file_text(space_id, &path).await {
                    Ok(text) => Some(text),
                    Err(atelyx_core::space_client::SpaceError::NotFound) => Some(String::new()),
                    Err(e) => return Err(i18n::fmt("读取服务端文件失败：{e}", &[("e", &e.to_string())])),
                },
                None => None,
            };
            ShellEditHost { space: None, gen: self.gen }
                .submit(path, EditOp::Note(op), server_text, &actor)
                .await
        })
    }

    fn apply_table(&self, path: &str, ops: Vec<TableOp>, actor: &EditActor) -> EditFuture<'_> {
        let path = path.to_string();
        let actor = actor.clone();
        Box::pin(async move {
            ShellEditHost { space: None, gen: self.gen }
                .submit(path, EditOp::Table(ops), None, &actor)
                .await
        })
    }

    fn apply_canvas(&self, path: &str, ops: Vec<CanvasOp>, actor: &EditActor) -> EditFuture<'_> {
        let path = path.to_string();
        let actor = actor.clone();
        Box::pin(async move {
            ShellEditHost { space: None, gen: self.gen }
                .submit(path, EditOp::Canvas(ops), None, &actor)
                .await
        })
    }

    fn apply_fs(&self, op: FsOp, actor: &EditActor) -> EditFuture<'_> {
        // 请求体仍按操作类型带路径（总线按路径做在途去重与日志）；动盘与收尾在壳 update 内完成
        let path = match &op {
            FsOp::Move { from, .. } => from.clone(),
            FsOp::Delete { path, .. } => path.clone(),
        };
        let actor = actor.clone();
        Box::pin(async move {
            ShellEditHost { space: None, gen: self.gen }
                .submit(path, EditOp::Fs(op), None, &actor)
                .await
        })
    }
}

/// 执行一次待处理编辑（update 内调用）：打开且脏走三方合流，冲突拒绝写入。
pub fn apply(app: &mut App, id: u64) -> iced::Task<Message> {
    let Some(req) = take(id) else { return iced::Task::none() };
    let EditRequest { gen, path, op, server_text, actor, reply } = req;
    if gen != app.epoch() {
        reply.err("仓库已切换，AI 编辑已取消".to_string());
        return iced::Task::none();
    }
    match op {
        EditOp::Note(op) => apply_note(app, path, op, server_text, actor, reply),
        EditOp::Table(ops) => {
            crate::doc_save::apply(&crate::doc_save::TABLE, app, path, ops, actor, reply)
        }
        EditOp::Canvas(ops) => {
            crate::doc_save::apply(&crate::doc_save::CANVAS, app, path, ops, actor, reply)
        }
        EditOp::Fs(op) => crate::ai_fs_edit::apply(app, op, reply.into_sender()),
    }
}

fn apply_note(
    app: &mut App,
    path: String,
    op: NoteOp,
    server_text: Option<String>,
    actor: EditActor,
    reply: Reply,
) -> iced::Task<Message> {
    let open = app.ui.last_note_file.as_deref() == Some(path.as_str());
    match &app.repo_kind {
        RepoKind::Local => apply_local_note(app, path, op, open, actor, reply),
        RepoKind::Space(_) => apply_space_note(app, path, op, server_text, open, actor, reply),
    }
}

/// 本地笔记：基线 = 打开且脏时的上次落盘正文，否则磁盘事实。
fn apply_local_note(
    app: &mut App,
    path: String,
    op: NoteOp,
    open: bool,
    actor: EditActor,
    reply: Reply,
) -> iced::Task<Message> {
    let Ok(root) = app.vault.root() else {
        reply.err("仓库未打开".to_string());
        return iced::Task::none();
    };
    // 整写 / 追加允许新建（父目录不存在时一并创建）；精确替换要求文件已在
    let create_parents = matches!(op, NoteOp::Write(_) | NoteOp::Append(_));
    let disk = match read_note_text(&root, &path, create_parents) {
        Ok(text) => text,
        Err(e) => {
            reply.err(e);
            return iced::Task::none();
        }
    };
    let base = match atelyx_core::ai::note_edit::local_base(open, app.dirty, &disk, &app.note_base, &path) {
        Ok(base) => base,
        Err(e) => {
            reply.err(e);
            return iced::Task::none();
        }
    };
    let (ai_text, replaced) = match atelyx_core::ai::edit_host::apply_note_op(&base, &op) {
        Ok(value) => value,
        Err(e) => {
            reply.err(e);
            return iced::Task::none();
        }
    };
    let merged = if open && app.dirty {
        match atelyx_core::ai::edit_host::merge_note_edit(&base, &app.note_text, &ai_text) {
            Ok(text) => text,
            Err(e) => {
                reply.err(format!("{e}：{path}"));
                return iced::Task::none();
            }
        }
    } else {
        ai_text
    };
    if open && merged != app.note_text {
        space_actions::apply_remote_text(app, merged.clone());
    }
    if open {
        // 脏标记与基线都只在落盘回执里结算（见 on_done）：提前清脏会让写盘失败后界面显示「已保存」。
        // 写入在途期间按「当前正文 vs 上次落盘基线」置脏，脏拦截（切文件 / 关窗）才会等这次写入。
        app.dirty = app.note_text != app.note_base;
        app.save_error = None;
    }
    let editor = editor_of(&actor);
    let author = actor.author.clone();
    let queue = app.vault.writes.clone();
    let rel = path.clone();
    let content = merged.clone();
    let ok_text = success_text(&op, &path, replaced);
    let gen = app.epoch();
    let root_for_task = root.clone();
    let rel_msg = rel.clone();
    let content_msg = content.clone();
    iced::Task::perform(
        async move {
            // 读-改-写在写盘队列内完成：与人工保存同一条串行链，避免在途保存覆盖本次结果
            let outcome = queue
                .bulk(move || {
                    let current = read_note_text(&root_for_task, &rel, create_parents)?;
                    if current != disk {
                        return Err("文件已被外部修改，本次 AI 修改未落盘，请重试".to_string());
                    }
                    atelyx_core::vault::write_note(&root_for_task, &rel, &content)?;
                    // 历史尽力而为：失败不阻塞正文（与人工保存同口径）
                    let _ = atelyx_core::history::record_version(
                        &root_for_task,
                        HistoryKind::Note,
                        &rel,
                        &RecordOpts::agent_edit(content, author, editor),
                    );
                    Ok(())
                })
                .await;
            match &outcome {
                Ok(()) => reply.ok(ok_text),
                Err(e) => reply.err(atelyx_core::ai::doc_edit::write_failed(e)),
            }
            Message::AiEditDone(gen, rel_msg, content_msg, outcome.err())
        },
        |msg| msg,
    )
}

/// 读笔记正文：不存在 = 空（新建），不可读 = 错误（不得当空内容覆盖）。
fn read_note_text(root: &std::path::Path, rel: &str, create_parents: bool) -> Result<String, String> {
    let file = atelyx_core::vault::safe_join(root, rel, create_parents)?;
    if !file.exists() {
        return Ok(String::new());
    }
    std::fs::read_to_string(&file).map_err(|e| i18n::fmt("文件不可读：{rel}（{e}）", &[("rel", &rel.to_string()), ("e", &e.to_string())]))
}
/// 空间笔记：AI 结果整文上行，冲突按现有保存链口径（本地保留未写、工具报错）。
fn apply_space_note(
    app: &mut App,
    path: String,
    op: NoteOp,
    server_text: Option<String>,
    open: bool,
    actor: EditActor,
    reply: Reply,
) -> iced::Task<Message> {
    let RepoKind::Space(session) = &app.repo_kind else {
        reply.err("仓库类型不匹配".to_string());
        return iced::Task::none();
    };
    if !session.role.can_write() {
        reply.err("只读身份，无法编辑".to_string());
        return iced::Task::none();
    }
    // 同一文件在途的人工保存会整文上行：先等它收尾，避免两笔整文写交错（别的文件在途无关）
    if app.space_note_saving(&path) {
        reply.err("正在保存该笔记，请稍后重试".to_string());
        return iced::Task::none();
    }
    let client = session.client.clone();
    let space_id = session.space_id.clone();
    let base = app.space_note_flushed.clone().unwrap_or_default();
    let source = atelyx_core::ai::note_edit::space_source(server_text.as_deref(), Some(&base));
    let (ai_text, replaced) = match atelyx_core::ai::edit_host::apply_note_op(&source, &op) {
        Ok(value) => value,
        Err(e) => {
            reply.err(e);
            return iced::Task::none();
        }
    };
    // 打开且本端有未落盘内容：AI 结果以最新服务端文本为源，要求两侧共同祖先成立
    let diverged = match atelyx_core::ai::note_edit::space_diverged_conflict(
        open,
        &app.note_text,
        &base,
        &source,
        &path,
    ) {
        Ok(diverged) => diverged,
        Err(e) => {
            reply.err(e);
            return iced::Task::none();
        }
    };
    let merged = if diverged {
        match atelyx_core::ai::edit_host::merge_note_edit(&base, &app.note_text, &ai_text) {
            Ok(text) => text,
            Err(e) => {
                reply.err(format!("{e}：{path}"));
                return iced::Task::none();
            }
        }
    } else {
        ai_text
    };
    if open {
        if merged != app.note_text {
            space_actions::apply_remote_text(app, merged.clone());
        }
        // 写入在途期间按「当前正文 vs 上次落盘基线」置脏，失败由回执恢复
        let flushed = app.space_note_flushed.clone().unwrap_or_default();
        app.dirty = app.note_text != flushed;
        app.save_error = None;
    }
    // 该文件没有活动协作文档：用一次性影子文档把本次改动编成增量，条件 PUT 落地后随帧上行
    let shadow_update = if app.note_collab_file.as_deref() == Some(path.as_str()) {
        None
    } else {
        shadow_note_update(&path, &source, &merged)
    };
    let cmds = app.space_cmds.clone();
    let summary = atelyx_core::history::version_summary(HistoryKind::Note, &source, &merged);
    let source_for_task = source.clone();
    let editor = editor_of(&actor);
    let author = actor.author.clone();
    let rel = path.clone();
    let content = merged.clone();
    let ok_text = success_text(&op, &path, replaced);
    begin_presence_for(app, "note", &path, &actor, &ok_text);
    let gen = app.epoch();
    iced::Task::perform(
        async move {
            let outcome = async {
                // PUT 前回读：工具线程取服务端正文到落盘之间若有他人写入，整文覆盖会回退他人内容；
                // 祖先不符即拒绝（不静默覆盖），与人工保存链的「回读合流」同一防线
                let fetched = client.get_file_text_versioned(&space_id, &rel).await;
                let (current, version) = match fetched {
                    Ok(pair) => pair,
                    // 目标尚不存在：条件写按「仍不存在」校验，他人抢先建出即冲突
                    Err(atelyx_core::space_client::SpaceError::NotFound) => {
                        (String::new(), Some(String::new()))
                    }
                    Err(e) => return Err(e.to_string()),
                };
                if current != source_for_task {
                    return Err("文档有并发改动，AI 修改未落盘，请刷新后重试".to_string());
                }
                client
                    .put_file_text_if(&space_id, &rel, &content, version.as_deref())
                    .await
                    .map_err(|e| e.to_string())?;
                // 落盘成功才上行增量：PUT 被拒时对端不得先看到服务端没有的正文
                if let (Some(cmds), Some(frame)) = (&cmds, &shadow_update) {
                    let _ = cmds.send(atelyx_core::collab::SpaceCmd::NoteSync {
                        file: rel.clone(),
                        payload: frame.clone(),
                    });
                }
                // 历史尽力而为：失败不阻塞正文
                let _ = client
                    .history_record(
                        &space_id,
                        &HistoryRecordReq::agent_edit("note", rel.clone(), content.clone(), &author, Some(summary), editor),
                    )
                    .await;
                Ok::<(), String>(())
            }
            .await;
            match &outcome {
                Ok(()) => reply.ok(ok_text),
                Err(e) => reply.err(atelyx_core::ai::doc_edit::write_failed(e)),
            }
            Message::AiEditDone(gen, rel, content, outcome.err())
        },
        |msg| msg,
    )
}

/// 未打开笔记的增量：以服务端正文建一次性影子文档，把 AI 结果编成一条 CRDT 增量帧。
/// 对端文档同基线时增量直接合入（未保存草稿按 CRDT 保留）；异基线的副本仍靠重载或保存合流对齐。
fn shadow_note_update(file: &str, source: &str, merged: &str) -> Option<Vec<u8>> {
    if source == merged {
        return None;
    }
    let mut shadow = atelyx_core::note_collab::NoteCollab::new(space_actions::collab_author());
    // 只取增量：对方的基线提案序号不会更低，通告换不到采纳，同基线副本也不需要重建
    shadow.open(file, source);
    let update = shadow.local_edit(merged)?;
    let tag = shadow.tag()?;
    Some(atelyx_core::space_frame::encode_note_sync(tag, &update))
}

/// AI 开始编辑：空间模式下上报在场状态（编辑中 + 操作者 + Agent），本地无协作通道。
/// `view` = 文档类型（note / table / canvas），工具条胶囊按它过滤。
pub(crate) fn begin_presence_for(
    app: &mut App,
    view: &str,
    path: &str,
    actor: &EditActor,
    summary: &str,
) {
    if !matches!(app.repo_kind, RepoKind::Space(_)) {
        return;
    }
    let identity = crate::space_actions::local_identity(app);
    let presence = app
        .ai_presence
        .get_or_insert_with(crate::ai_presence::AiPresence::new);
    if let Some(payload) = presence.begin(
        std::time::Instant::now(),
        view,
        path,
        actor,
        summary,
        &identity,
    ) {
        crate::space_actions::send_ai_presence(app, payload);
    }
}

/// AI 编辑结束：上报 idle + lastEdit（失败同样收场，不留下「编辑中」幽灵条目）。
pub(crate) fn end_presence(app: &mut App) {
    if !matches!(app.repo_kind, RepoKind::Space(_)) {
        return;
    }
    let identity = crate::space_actions::local_identity(app);
    let Some(presence) = app.ai_presence.as_mut() else {
        return;
    };
    if let Some(payload) = presence.idle(std::time::Instant::now(), &identity) {
        crate::space_actions::send_ai_presence(app, payload);
    }
}

/// AI 版本的历史来源标记（agent 名进展示，id 供归因）。
pub(crate) fn editor_of(actor: &EditActor) -> Option<HistoryEditor> {
    Some(HistoryEditor {
        agent_id: actor.agent.agent_id.clone(),
        agent_name: actor.agent.agent_name.clone(),
    })
}

/// 工具回执文本：按操作类型给模型可读结果。
fn success_text(op: &NoteOp, path: &str, replaced: usize) -> String {
    match op {
        NoteOp::Write(_) => i18n::fmt("已写入 {path}", &[("path", &path.to_string())]),
        NoteOp::Append(_) => i18n::fmt("已追加到 {path}", &[("path", &path.to_string())]),
        NoteOp::Replace { .. } => i18n::fmt("已编辑 {path}（替换 {replaced} 处）", &[("path", &path.to_string()), ("replaced", &replaced.to_string())]),
    }
}

/// 编辑落盘回执：成功推进空间落盘基线并刷新历史列表；失败恢复脏标记（防抖保存兜底）。
pub fn on_done(
    app: &mut App,
    gen: u64,
    path: String,
    content: String,
    err: Option<String>,
) -> iced::Task<Message> {
    if gen != app.epoch() {
        return iced::Task::none();
    }
    end_presence(app);
    // 只有「当前打开的笔记」才回填编辑面状态：写别的文件失败不得污染本篇的脏标记与错误条
    let is_open_note = app.ui.last_note_file.as_deref() == Some(path.as_str());
    let settle = atelyx_core::ai::note_edit::settle_note_done(
        is_open_note,
        &content,
        &app.note_text,
        err.as_deref(),
    );
    if let Some(base) = settle.note_base {
        app.note_base = base;
    }
    if let Some(dirty) = settle.dirty {
        app.dirty = dirty;
    }
    if let Some(error) = settle.save_error {
        app.save_error = error;
        app.save_error_discard_armed = None;
    }
    match err {
        None => {
            if matches!(app.repo_kind, RepoKind::Space(_)) && is_open_note {
                app.space_note_flushed = Some(content);
                // 落盘成功才上行 CRDT 增量：PUT 被拒时对端不得先看到服务端没有的正文
                space_actions::collab_after_edit(app);
            }
            // AI 落盘属宿主发起的写入：与人工保存同口径通知插件
            app.plugins
                .on_file_changed(&path, atelyx_core::plugin_runtime::FileChangeKind::Updated, None);
            app.reload_history()
        }
        Some(e) => {
            app.notify(NoticeLevel::Error, i18n::fmt("AI 修改未落盘：{e}", &[("e", &e.to_string())]));
            iced::Task::none()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 未打开笔记的 AI 编辑编成增量：同基线的打开副本直接合入，未保存草稿按 CRDT 保留。
    #[test]
    fn shadow_update_merges_into_opened_copy() {
        let base = "第一行\n第二行\n";
        let merged = "第一行\n第二行改\n";
        let frame = shadow_note_update("f.md", base, merged).expect("改动应产增量");
        let mut peer = atelyx_core::note_collab::NoteCollab::new("peer".to_owned());
        peer.open("f.md", base);
        peer.local_edit("第一行改\n第二行\n").expect("草稿产增量");
        let out = peer.apply_remote("ai", "f.md", &frame);
        assert!(out.doc_changed);
        assert_eq!(out.text.as_deref(), Some("第一行改\n第二行改\n"));
        // 操作没带来变化时不出帧（避免无内容的上行）
        assert!(shadow_note_update("f.md", base, base).is_none());
    }

    /// 未回填即丢弃：工具线程收到可读失败，不会挂到超时。
    #[tokio::test]
    async fn dropped_reply_reports_failure() {
        let (tx, rx) = oneshot::channel();
        drop(Reply::new(tx));
        assert!(matches!(rx.await, Ok(Err(_))), "丢弃必须落 Err");
    }

    /// 显式回填后 Drop 不得改写结论（成功回执不被覆盖为失败）。
    #[tokio::test]
    async fn replied_guard_keeps_single_outcome() {
        let (tx, rx) = oneshot::channel();
        Reply::new(tx).ok("已写入".to_string());
        assert_eq!(rx.await.expect("应收到回执").expect("应为成功"), "已写入");
    }
}
