//! 笔记编辑面与选区。
use iced::{Task};
use iced::widget::text_editor;
use atelyx_core::vault;
use crate::layout_view::{RenameState, RenameTarget};
use crate::markdown_edit::HitTarget;
use crate::properties_view::PropsMsg;
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::canvas_actions;
use crate::layout_view;
use crate::markdown_edit;
use crate::markdown_select;
use crate::markdown_view;
use crate::space_actions;
use crate::table_actions;
use crate::table_view;
use crate::text_preedit;
use crate::ui;
use crate::{App, Message, NoteMode, RepoKind, WikiPicker, backspace_at, clear_save_failure, delete_at, line_end_of, line_start_of, next_boundary, prev_boundary, wiki_splice};

impl App {
    /// 笔记编辑面与只读面：视图模式、选区、双链候选、任务与代码块、属性页入口、保存失败徽标。
    pub(crate) fn handle_note(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::NoteMode(mode) => {
                // 只读身份只允许留在只读档：编辑档会启用撤销栈与写盘链，入口层面直接拦下
                if mode != NoteMode::Read && self.note_readonly() {
                    self.notify(NoticeLevel::Warning, i18n::t("当前身份为只读，无法编辑"));
                    return Task::none();
                }
                match mode {
                    NoteMode::Read => self.enter_read_mode(),
                    NoteMode::Edit => {
                        self.note_edit_caret_pending = false;
                        self.enter_edit_mode();
                    }
                    NoteMode::Source => {
                        self.note_mode = NoteMode::Source;
                        self.reset_note_metrics();
                        self.preview_doc = None;
                        self.edit_doc = None;
                        self.edit_meta.clear();
                        self.edit.focused = false;
                        self.note_edit_caret_pending = false;
                        // 属性面板随源码档卸载，槽位编辑态不得留存（否则回编辑档后键盘无归属）
                        self.clear_props_edit();
                        self.source_editor = text_editor::Content::with_text(&self.note_text);
                    }
                }
                // 换档即换光标来源（正文编辑面 / 纯文本面 / 无光标）：选区立即随档上行
                space_actions::collab_after_caret(self);
                Task::none()
            }
            Message::NoteEnterEdit => {
                if self.note_readonly() {
                    return Task::none();
                }
                self.enter_edit_mode();
                // 光标落点交给编辑面在释放事件消化（同批按压由 PressRelay 上报，不误判外点退出）
                self.note_edit_caret_pending = true;
                Task::none()
            }
            Message::NotePressInside => {
                self.note_press_inside = true;
                Task::none()
            }
            Message::NoteSelectStart(offset) => {
                self.note_selection = Some(markdown_select::NoteSelection {
                    anchor: offset,
                    head: offset,
                    dragging: true,
                });
                Task::none()
            }
            Message::NoteSelectTo(offset) => {
                if let Some(sel) = self.note_selection.as_mut() {
                    if sel.dragging {
                        sel.head = offset;
                    }
                }
                Task::none()
            }
            Message::NoteScrolled(viewport) => {
                self.note_scroll_y = viewport.absolute_offset().y;
                self.note_viewport_h = viewport.bounds().height;
                self.note_scroll_ready = true;
                Task::none()
            }
            Message::Editor(event) => self.on_editor(event),
            Message::BacklinksLoaded(gen, rel, Ok(rows)) => {
                // 身份守卫：慢扫描回执晚于切文件时丢弃，防串台显示他篇反链
                if gen == self.epoch() && self.ui.last_note_file.as_deref() == Some(rel.as_str()) {
                    self.backlinks = rows;
                    self.backlinks_error = None;
                }
                Task::none()
            }
            // 索引读不出来 ≠ 没有反链：保留上次结果、在面板上留不可用状态，提示按同一错误节流
            Message::BacklinksLoaded(gen, rel, Err(e)) => {
                if gen == self.epoch() && self.ui.last_note_file.as_deref() == Some(rel.as_str()) {
                    self.backlinks_error = Some(e.clone());
                    self.notify_throttled(
                        &format!("backlinks:{rel}:{e}"),
                        NoticeLevel::Warning,
                        i18n::fmt("反链索引不可用：{e}", &[("e", &e.to_string())]),
                    );
                }
                Task::none()
            }
            Message::NoteFilesLoaded(_, Err(_)) => Task::none(),
            Message::TagVocabLoaded(gen, Ok(rows)) => {
                if gen == self.epoch() {
                    self.tag_vocab = rows;
                    self.tag_vocab_error = None;
                }
                Task::none()
            }
            Message::TagVocabLoaded(gen, Err(e)) => {
                if gen == self.epoch() {
                    self.tag_vocab_error = Some(e.clone());
                    self.notify_throttled(
                        &format!("tags:{e}"),
                        NoticeLevel::Warning,
                        i18n::fmt("标签索引不可用：{e}", &[("e", &e.to_string())]),
                    );
                }
                Task::none()
            }
            Message::NoteFilesLoaded(gen, Ok(files)) => {
                if gen == self.epoch() {
                    self.note_files = files;
                }
                Task::none()
            }
            Message::NavKey(horizontal, positive) => {
                // 属性输入：↑↓ 走候选高亮（左右仍是输入框光标），不落到分割把手
                if self.props.editing.is_some() {
                    if horizontal {
                        return Task::none();
                    }
                    return self.on_props(PropsMsg::SuggestMove(if positive { 1 } else { -1 }));
                }
                if self.wiki_picker.is_some() {
                    let n = self.wiki_candidates().len();
                    if n > 0 {
                        if let Some(p) = self.wiki_picker.as_mut() {
                            p.active = if positive { (p.active + 1) % n } else { (p.active + n - 1) % n };
                            // 高亮即接管 Enter：此后 Enter 选中候选而非换行
                            p.armed = true;
                        }
                    }
                    Task::none()
                } else if horizontal
                    && self.table.as_ref().is_some_and(|t| t.view.focused && t.view.editing.is_none())
                {
                    let dir = if positive { table_view::NavDir::Right } else { table_view::NavDir::Left };
                    table_actions::on_msg(self, table_view::TableMsg::NavKey(dir))
                } else if !horizontal
                    && self.table.as_ref().is_some_and(|t| t.view.focused && t.view.editing.is_none())
                {
                    let dir = if positive { table_view::NavDir::Down } else { table_view::NavDir::Up };
                    table_actions::on_msg(self, table_view::TableMsg::NavKey(dir))
                } else {
                    self.handle(Message::DividerAdjust(horizontal, positive))
                }
            }
            Message::EnterKey => {
                // 画布前台（无可编辑输入面）时 Enter = 建平级卡并连线（思维导图键盘流）
                if self.wiki_picker.is_none()
                    && self.props.editing.is_none()
                    && self.rename.is_none()
                    && canvas_actions::key_ready(self)
                    && !self.canvas_keys_yield()
                {
                    return self.handle(Message::Canvas(crate::canvas_view::CanvasMsg::Key(
                        crate::canvas_view::CanvasKey::AddSibling,
                    )));
                }
                // 双链候选：仅按过 ↑↓ 时 Enter 选中（未按过则照常换行，避免把正在敲的 `[[名` 吃掉）。
                // 编辑面持键盘时 Enter 被部件捕获（走 Editor Newline），这里是源码档 / 无编辑面时的兜底
                if self.wiki_picker.as_ref().is_some_and(|p| p.armed) {
                    let active = self.wiki_picker.as_ref().map(|p| p.active).unwrap_or(0);
                    let picked = self.wiki_candidates().get(active).copied().unwrap_or(0);
                    self.wiki_pick(picked);
                    Task::none()
                } else if self
                    .table
                    .as_ref()
                    .is_some_and(|t| t.view.focused && t.view.editing.is_some())
                {
                    // 编辑态 Enter 由编辑器 key_binding 转发为 CommitEnter，此处兜底不重放
                    Task::none()
                } else if self
                    .table
                    .as_ref()
                    .is_some_and(|t| t.view.focused && t.view.editing.is_none())
                {
                    // 选中态 Enter = 下移一行
                    table_actions::on_msg(self, table_view::TableMsg::NavKey(table_view::NavDir::Down))
                } else {
                    Task::none()
                }
            }
            Message::WikiPick(i) => {
                self.wiki_pick(i);
                Task::none()
            }
            Message::OpenLink(href, form) => self.open_link(&href, form),
            Message::PromptToggle(rel) => {
                self.dismiss_popup();
                self.toggle_prompt_note(&rel)
            }
            Message::PromptNotesLoaded(gen, result) => {
                if gen == self.epoch() {
                    match result {
                        Ok(notes) => self.prompt_notes = notes,
                        Err(e) => self.notify(NoticeLevel::Error, i18n::fmt("保存提示词笔记失败：{e}", &[("e", &e.to_string())])),
                    }
                }
                Task::none()
            }
            Message::ToggleTask(item_from) => {
                if self.note_readonly() {
                    // 只读档任务框仍是可点样式：点了要有反馈，不能静默无反应
                    self.notify(NoticeLevel::Warning, i18n::t("只读身份，任务改动不会写入空间"));
                    return Task::none();
                }
                if let Some((next, at)) = markdown_edit::toggle_task(self.edit_body(), item_from) {
                    self.edit.snapshot(&self.note_text);
                    self.set_edit_body(next);
                    self.edit.caret = at;
                    self.edit.anchor = at;
                    self.after_edit();
                    // 只读档勾选要重建只读渲染，否则方框视觉不变（正文其实已改）
                    if self.note_mode == NoteMode::Read {
                        self.refresh_preview();
                    }
                }
                Task::none()
            }
            Message::ToggleCodeBlock(from) => {
                // 正文与解析产物都没变（不动选区），但块高会变：块高缓存必须作废，
                // 否则收起后仍按展开高度截块，下沿的后续块要等下次滚动才出现
                if !self.note_code_expanded.remove(&from) {
                    self.note_code_expanded.insert(from);
                }
                self.note_block_metrics.borrow_mut().reset();
                Task::none()
            }
            Message::CopyCode(code) => {
                self.notify(NoticeLevel::Success, i18n::t("已复制代码"));
                iced::clipboard::write(code)
            }
            Message::CopyText(value) => {
                self.notify(NoticeLevel::Success, i18n::t("已复制"));
                iced::clipboard::write(value)
            }
            Message::NoteTitleRenameStart(window) => {
                // 目标按处理时刻的打开笔记取（按压可能已先提交一次树内改名并改写了路径）
                let Some(rel) = self.ui.last_note_file.clone() else { return Task::none() };
                self.rename = Some(RenameState {
                    target: RenameTarget::File(rel.clone()),
                    value: layout_view::file_label(&rel),
                    window,
                    from_title: true,
                });
                // 进入即全选：输入即整体替换
                let id = iced::widget::Id::new(ui::controls::INLINE_RENAME_INPUT);
                iced::widget::operation::focus(id.clone())
                    .chain(iced::widget::operation::select_all(id))
            }
            Message::SaveErrorDismiss => {
                self.save_error = None;
                self.save_error_discard_armed = None;
                Task::none()
            }
            Message::DiscardLocalEdits => self.discard_local_edits(),
            _ => Task::none(),
        }
    }


    /// 保存失败后的逃生口：放弃未落盘的本地改动，按最新正文重载当前笔记（空间模式连同
    /// 协作文档与合流基线一起重建）。首击只进入确认；有在途保存时不执行——回执会把被放弃的
    /// 草稿写回编辑面。
    fn discard_local_edits(&mut self) -> Task<Message> {
        let Some(error) = self.save_error.clone() else { return Task::none() };
        if self.save_error_discard_armed.as_deref() != Some(error.as_str()) {
            self.save_error_discard_armed = Some(error);
            return Task::none();
        }
        self.save_error_discard_armed = None;
        let Some(rel) = self.ui.last_note_file.clone() else { return Task::none() };
        if !self.dirty {
            return Task::none();
        }
        let key = (self.epoch(), rel.clone());
        if self.note_save_inflight.contains(&key) || self.space_note_save_inflight.contains(&key) {
            self.notify(NoticeLevel::Info, i18n::t("正在保存，请稍后再放弃"));
            return Task::none();
        }
        // 失败记账与待续 Flush 作废：重载落地前不得把即将放弃的草稿再提交一次
        clear_save_failure(&mut self.save_retry, &rel);
        self.note_save_flush_queued.retain(|entry| entry != &key);
        self.space_note_save_flush_queued.retain(|entry| entry != &key);
        self.notify(NoticeLevel::Info, i18n::t("已放弃本地改动，正在载入最新内容"));
        // 重开同一文件 = 以最新正文重建；脏态、错误位与挂起动作的收尾见载入回执
        self.begin_note_load(&rel)
    }


    /// 双链候选的过滤序号（.md 笔记按文件名子串过滤、树序，上限 50）。
    /// 当前笔记自身不入候选（`[[` 不该链到自己）；查询词为空时列全部，否则按文件名子串。
    pub(crate) fn wiki_candidates(&self) -> Vec<usize> {
        let Some(p) = &self.wiki_picker else { return Vec::new() };
        let q = p.query.trim().to_lowercase();
        let current = self.ui.last_note_file.as_deref();
        self.note_files
            .iter()
            .enumerate()
            .filter(|(_, (rel, name))| {
                rel.ends_with(".md")
                    && Some(rel.as_str()) != current
                    && (q.is_empty() || name.to_lowercase().contains(&q))
            })
            .map(|(i, _)| i)
            .take(50)
            .collect()
    }


    /// 输入 / 删除后的双链候选状态推进：光标处于未闭合 `[[` / `【【` 片段时开启或更新。
    fn sync_wiki_picker(&mut self) {
        // 先算清决策（片段位置与查询词），再落到状态（避免借用交叠）
        enum Sync {
            Close,
            Open(usize, String),
        }
        let decision = {
                let body = self.edit_body();
                let caret = self.edit.caret.min(body.len());
                let ascii = body[..caret].rfind("[[").map(|i| (i, 2usize));
                let wide = body[..caret].rfind("【【").map(|i| (i, "【【".len()));
                let found = match (ascii, wide) {
                    (Some(a), Some(b)) if a.0 >= b.0 => Some(a),
                    (Some(_), Some(b)) => Some(b),
                    (a, b) => a.or(b),
                };
                match found {
                    None => Sync::Close,
                    Some((from, tlen)) => {
                        let q_start = from + tlen;
                        if caret < q_start {
                            Sync::Close
                        } else {
                            let query = &body[q_start..caret];
                            if query.contains(['[', ']', '【', '】', '\n']) {
                                Sync::Close
                            } else {
                                Sync::Open(from, query.to_string())
                            }
                        }
                    }
                }
            };
        match decision {
            Sync::Close => self.close_wiki_picker(false),
            Sync::Open(from, query) => match &mut self.wiki_picker {
                Some(p) if p.from == from => {
                    if p.query != query {
                        p.query = query;
                        p.active = 0;
                    }
                }
                _ => {
                    if self.wiki_dismissed_from != Some(from) {
                        self.wiki_dismissed_from = None;
                        // 归属 = 进入编辑面时按过的那个窗口（此后打字期间指针不会换窗口）
                        if let Some(window) = self.last_cursor_window {
                            self.wiki_picker = Some(WikiPicker {
                                from,
                                query,
                                active: 0,
                                armed: false,
                                window,
                            });
                        }
                    }
                }
            },
        }
    }


    /// 选中双链候选：把触发符之后到光标（或已闭合的 `]]` 为止）替换为 `[标题](路径)`。
    /// 光标之后的正文原样保留——`[[` 只是片段起点，不是整段替换。
    fn wiki_pick(&mut self, candidate_index: usize) {
        let Some(picker) = self.wiki_picker.clone() else { return };
        let candidates = self.wiki_candidates();
        let Some(file_index) = candidates.get(candidate_index).copied() else { return };
        let Some((file, name)) = self.note_files.get(file_index).cloned() else { return };
        let body = self.edit_body().to_string();
        let caret = self.edit.caret.min(body.len());
        if caret < picker.from {
            self.wiki_picker = None;
            return;
        }
        let (next, caret_after) = wiki_splice(&body, picker.from, caret, &name, &file);
        self.edit.snapshot(&self.note_text);
        self.set_edit_body(next);
        self.edit.caret = caret_after;
        self.edit.anchor = self.edit.caret;
        self.wiki_picker = None;
        self.wiki_dismissed_from = None;
        self.after_edit();
    }

    // ===== 历史侧车 =====


    /// 进入预览编辑档：不揭示任何块、不持光标，首帧全篇按块渲染。
    fn enter_edit_mode(&mut self) {
        self.note_mode = NoteMode::Edit;
        self.reset_note_metrics();
        self.preview_doc = None;
        // 阅读态期间正文可能已被远端合流改短：光标 / 锚点收进正文（长度 + 字符边界）
        // 再交给编辑面
        let body = self.edit_body().to_string();
        self.edit.clamp_caret(&body);
        self.edit.active = None;
        self.edit.preedit = None;
        self.edit.focused = false;
        self.refresh_edit();
    }


    /// 提示词标记注册/注销（读改写原子落盘，回执重读对齐）。
    fn toggle_prompt_note(&mut self, rel: &str) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::space_toggle_prompt_note(self, rel);
        }
        let Some(root) = self.vault.root().ok() else { return Task::none() };
        let rel = rel.to_string();
        let gen = self.epoch();
        let writes = self.vault.writes.clone();
        Task::perform(
            async move {
                // 读改写在写盘队列执行序内完成：连续切换不会互相覆盖（后提交者胜）
                writes
                    .bulk(move || {
                        let mut notes = vault::read_prompt_notes_file(&root)?;
                        if let Some(i) = notes.iter().position(|n| n == &rel) {
                            notes.remove(i);
                        } else {
                            notes.push(rel.clone());
                        }
                        vault::write_prompt_notes_file(&root, &notes)?;
                        vault::read_prompt_notes_file(&root)
                    })
                    .await
            },
            move |result| Message::PromptNotesLoaded(gen, result),
        )
    }


    /// 光标所在块序号（严格落在块区间内；空行 / 文外返回 None）。
    pub(crate) fn block_at(&self, offset: usize) -> Option<usize> {
        self.edit_meta.iter().position(|m| offset >= m.from && offset <= m.to)
    }


    /// 光标最近块（块间空行与文外兜底用）。
    fn nearest_block(&self, offset: usize) -> Option<usize> {
        if self.edit_meta.is_empty() {
            return None;
        }
        if let Some(i) = self.block_at(offset) {
            return Some(i);
        }
        if let Some(first) = self.edit_meta.first() {
            if offset < first.from {
                return Some(0);
            }
        }
        self.edit_meta.iter().rposition(|m| m.from <= offset).or(Some(0))
    }

    /// 命中目标 → 正文偏移（编辑面坐标相对正文）。行内换算多由编辑面就地完成，
    /// 这里只处理源码排版换算、行边界吸附与文首 / 文末。
    fn resolve_hit(&self, target: HitTarget) -> usize {
        let len = self.edit_body().len();
        match target {
            HitTarget::Offset(offset) => offset.min(len),
            HitTarget::RowEdge { from, to, upper } => if upper { from } else { to }.min(len),
            HitTarget::SourceText { from, to, source, point, width } => markdown_edit::offset_in_block(
                self.edit_body(),
                from,
                to,
                &source,
                width,
                point,
                &self.edit_opts,
            ),
            HitTarget::CodeBody { content, size, point, width } => {
                let code = &self.edit_body()[content.0.min(len)..content.1.min(len)];
                let code = code.trim_end_matches('\n');
                content.0 + markdown_edit::code_offset(code, size, width, point)
            }
            HitTarget::GapLine { offset } => offset.min(len),
            HitTarget::Start => self.edit_meta.first().map_or(0, |m| m.from),
            HitTarget::End => len,
        }
    }


    /// 活动块 = 光标所在块。光标落在空白区（文首 / 块间 / 文末的空白行与文末虚拟行）
    /// 时不揭示任何块，键盘与光标由编辑面托管；其余文外位置回到最近块保住键盘宿主。
    fn sync_active(&mut self) {
        let len = self.edit_body().len();
        let caret = self.edit.caret.min(len);
        self.close_wiki_picker_if_outside();
        if let Some(i) = self.block_at(caret) {
            self.edit.active = Some(i);
            return;
        }
        // 文末虚拟行：末块之后还有尾部字节时，caret == len 也由编辑面托管；
        // caret == 0 落在文首 Gap 行（能走到这里说明首块前有空白行，端点上无相邻块）
        let on_blank_line = caret == 0
            || caret < len
            || self.edit_meta.last().is_some_and(|last| len > last.to);
        self.edit.active = if on_blank_line { None } else { self.nearest_block(caret) };
    }


    /// 一次编辑落地后的收尾。
    fn after_edit(&mut self) {
        self.refresh_edit();
        self.sync_active();
        self.note_content_changed();
        self.sync_wiki_picker();
        // 空间模式：差分合入协作文档并上行 Update 帧（不置脏、不排保存）
        space_actions::collab_after_edit(self);
    }


    /// 光标是否在列表块内。
    fn is_in_list(&self) -> bool {
        self.edit
            .active
            .is_some_and(|i| self.edit_meta.get(i).is_some_and(|m| m.list))
    }


    /// 删除选区（有则删）。
    pub(crate) fn delete_selection(&mut self) -> bool {
        let body = self.edit_body().to_string();
        // 选区端点可能越界或不在字符边界上（远端合流 / 编辑面命中都只保证近似），
        // 切片前统一收进正文
        let (a, b) = self.edit.selection_within(&body);
        if b <= a {
            return false;
        }
        self.edit.snapshot(&self.note_text);
        let mut next = String::with_capacity(body.len());
        next.push_str(&body[..a]);
        next.push_str(&body[b..]);
        self.set_edit_body(next);
        self.edit.caret = a;
        self.edit.anchor = a;
        self.after_edit();
        true
    }


    /// 插入文本（替换选区）。行尾风格归一到 `\n`：正文只认 LF 换行，粘贴带来的 CRLF
    /// 会让段内换行在排版里被拆成两根（多出一根源码里没有的空行）。
    pub(crate) fn edit_insert(&mut self, text: String) {
        let text = markdown_edit::normalize_newlines(text);
        if text.is_empty() {
            return;
        }
        let body = self.edit_body().to_string();
        self.edit.snapshot(&self.note_text);
        let (a, b) = self.edit.selection_within(&body);
        let mut next = String::with_capacity(body.len() + text.len());
        next.push_str(&body[..a]);
        next.push_str(&text);
        next.push_str(&body[b..]);
        self.set_edit_body(next);
        self.edit.caret = a + text.len();
        self.edit.anchor = self.edit.caret;
        self.after_edit();
    }


    /// 退格：先删选区；否则空列表项整段标记；再否则删前一个字符。
    fn edit_backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        let body = self.edit_body().to_string();
        if self.is_in_list() {
            if let Some((next, caret)) =
                markdown_edit::list_backspace_edit(&body, self.edit.caret)
            {
                self.edit.snapshot(&self.note_text);
                self.set_edit_body(next);
                self.edit.caret = caret;
                self.edit.anchor = caret;
                self.after_edit();
                return;
            }
        }
        let Some((next, caret)) = backspace_at(&body, self.edit.caret) else {
            return;
        };
        self.edit.snapshot(&self.note_text);
        self.set_edit_body(next);
        self.edit.caret = caret;
        self.edit.anchor = caret;
        self.after_edit();
    }


    /// 删除：先删选区；否则删后一个字符。
    fn edit_delete(&mut self) {
        if self.delete_selection() {
            return;
        }
        let body = self.edit_body().to_string();
        let Some(next) = delete_at(&body, self.edit.caret) else {
            return;
        };
        self.edit.snapshot(&self.note_text);
        // 起点可能刚被收过：删除后把光标 / 锚点落回同一处，下一拍的取块与切片才对得上
        self.edit.caret = markdown_edit::floor_char_boundary(&body, self.edit.caret);
        self.edit.anchor = self.edit.caret;
        self.set_edit_body(next);
        self.after_edit();
    }


    /// 回车：列表块内延续项标记，否则插入换行。
    fn edit_newline(&mut self) {
        // 有选区先删选区，再照常换行（只删不换会让 Enter 看起来没生效）
        self.delete_selection();
        let body = self.edit_body().to_string();
        if self.is_in_list() {
            if let Some((next, caret)) =
                markdown_edit::list_enter_edit(&body, self.edit.caret)
            {
                self.edit.snapshot(&self.note_text);
                self.set_edit_body(next);
                self.edit.caret = caret;
                self.edit.anchor = caret;
                self.after_edit();
                return;
            }
        }
        self.edit_insert("\n".to_string());
    }


    /// Tab 缩进 / Shift+Tab 反缩进。
    fn edit_indent(&mut self, outdent: bool) {
        let body = self.edit_body().to_string();
        let (from, to) = self.edit.selection_within(&body);
        let edit = if outdent {
            match markdown_edit::outdent_edit(&body, from, to) {
                Some(edit) => edit,
                None => return,
            }
        } else {
            markdown_edit::indent_edit(&body, from, to)
        };
        self.edit.snapshot(&self.note_text);
        self.set_edit_body(edit.text);
        self.edit.anchor = edit.from;
        self.edit.caret = edit.to;
        self.after_edit();
    }


    /// 光标移出可视区时把它滚回视口（窗口化编辑面只构建可见行，光标不能停在未构建区）。
    fn ensure_caret_visible(&mut self) -> Task<Message> {
        let Some(y) = self.caret_scroll_target() else { return Task::none() };
        // 程序化滚动不保证回调 on_scroll（视口就绪只来自用户滚动事件）：就地推进偏移，
        // 否则本帧的行窗口仍按旧偏移截取，光标会落在未构建区（空白/错位）
        self.note_scroll_y = y;
        iced::widget::operation::scroll_to(
            layout_view::note_scroll_id(),
            iced::widget::scrollable::AbsoluteOffset { x: None, y: Some(y) },
        )
    }


    /// 光标落在视口外时的目标滚动偏移（None = 无需滚动或视口条件不足）。
    fn caret_scroll_target(&self) -> Option<f32> {
        if self.note_mode != NoteMode::Edit
            || !self.note_scroll_ready
            || self.note_viewport_h <= 0.0
        {
            return None;
        }
        let doc = self.edit_doc.as_ref()?;
        let metrics = self.note_row_metrics.borrow();
        if metrics.rows == 0
            || metrics.heights.len() != metrics.rows
            || metrics.heights.iter().any(|height| *height <= 0.0)
        {
            return None;
        }
        let body = self.edit_body();
        let caret = self.edit.caret.min(body.len());
        let rows = markdown_view::edit_rows_window(
            body,
            &doc.blocks,
            &self.theme,
            &self.note_images,
            Some(0..0),
        );
        let index = rows.iter().position(|row| caret >= row.from && caret <= row.to)?;
        if index >= metrics.heights.len() {
            return None;
        }
        let top: f32 = metrics.heights[..index].iter().sum();
        let height = metrics.heights[index];
        let margin = 24.0;
        let view_bottom = self.note_scroll_y + self.note_viewport_h;
        let target = if top < self.note_scroll_y + margin {
            Some((top - margin).max(0.0))
        } else if top + height > view_bottom - margin {
            Some((top + height - self.note_viewport_h + margin).max(0.0))
        } else {
            None
        };
        target
    }


    /// 光标移动（上下越界时跨块）。
    fn edit_move(&mut self, motion: markdown_edit::Motion, extend: bool) {
        use markdown_edit::Motion;
        let body = self.edit_body();
        let len = body.len();
        let caret = self.edit.caret.min(len);
        let target = match motion {
            Motion::Left => prev_boundary(body, caret),
            Motion::Right => next_boundary(body, caret),
            Motion::Home => line_start_of(body, caret),
            Motion::End => line_end_of(body, caret),
            Motion::DocStart => 0,
            Motion::DocEnd => len,
            Motion::Up => {
                self.edit_move_line(false, extend);
                return;
            }
            Motion::Down => {
                self.edit_move_line(true, extend);
                return;
            }
            Motion::PageUp | Motion::PageDown => {
                let line_px = markdown_view::base_size() * markdown_view::LINE_HEIGHT;
                let page = if self.note_viewport_h > 0.0 {
                    (self.note_viewport_h / line_px).floor().max(1.0) as usize
                } else {
                    10
                };
                let forward = motion == Motion::PageDown;
                for _ in 0..page {
                    self.edit_move_line(forward, extend);
                }
                return;
            }
        };
        if !extend {
            self.edit.anchor = target;
        }
        self.edit.caret = target;
        self.sync_active();
    }


    /// 上下移动逐行走：上一行 / 下一行行首（空行与文末虚拟行同样是行；越界不动）。
    /// 行内同列的上下移动由行自己的源码面承接，走到行的边界才落到相邻行。
    fn edit_move_line(&mut self, forward: bool, extend: bool) {
        let body = self.edit_body();
        let len = body.len();
        let caret = self.edit.caret.min(len);
        let line_start = line_start_of(body, caret);
        let target = if forward {
            match body[line_start..].find('\n') {
                Some(i) => line_start + i + 1,
                None => return,
            }
        } else if line_start == 0 {
            return;
        } else {
            line_start_of(body, line_start - 1)
        };
        let target = target.min(len);
        if !extend {
            self.edit.anchor = target;
        }
        self.edit.caret = target;
        self.sync_active();
    }


    fn edit_undo(&mut self) {
        if let Some((text, caret, anchor)) = self.edit.undo(&self.note_text) {
            // 撤销栈存全文（含 frontmatter）：直接回填，正文坐标不变。
            // 属性槽编辑态随内容失效（槽序号可能越界），一律取消
            self.clear_props_edit();
            self.note_text = text;
            self.reset_note_metrics();
            self.dirty = true;
            let body_len = self.edit_body().len();
            self.edit.caret = caret.min(body_len);
            self.edit.anchor = anchor.min(body_len);
            self.refresh_props();
            self.after_edit();
        }
    }


    fn edit_redo(&mut self) {
        if let Some((text, caret, anchor)) = self.edit.redo(&self.note_text) {
            self.clear_props_edit();
            self.note_text = text;
            self.reset_note_metrics();
            self.dirty = true;
            self.note_content_changed();
            let body_len = self.edit_body().len();
            self.edit.caret = caret.min(body_len);
            self.edit.anchor = anchor.min(body_len);
            self.refresh_props();
            self.after_edit();
        }
    }


    /// 编辑面事件处理。
    fn on_editor(&mut self, event: markdown_edit::EditorEvent) -> Task<Message> {
        use markdown_edit::EditorEvent as E;
        // 只读身份不得改动正文：入口已禁进编辑档，此处守住部件误发的路径
        if self.note_readonly() {
            return Task::none();
        }
        // 进编辑档待落光标在首个编辑面事件消化（部件侧据此定位光标，见 EditSurface 释放路径）
        self.note_edit_caret_pending = false;
        match event {
            E::Hit { target, extend } => {
                let offset = self.resolve_hit(target);
                if !extend {
                    self.edit.anchor = offset;
                }
                self.edit.caret = offset.min(self.edit_body().len());
                self.edit.focused = true;
                self.sync_active();
                space_actions::collab_after_caret(self);
                Task::none()
            }
            E::Blur => {
                // 失焦即收起光标与揭示（与只读档同观感），选区保留但不再有光标
                self.edit.focused = false;
                self.edit.preedit = None;
                self.edit.active = None;
                Task::none()
            }
            E::SetCaret { offset, extend } => {
                let offset = offset.min(self.edit_body().len());
                if !extend {
                    self.edit.anchor = offset;
                }
                self.edit.caret = offset;
                self.sync_active();
                space_actions::collab_after_caret(self);
                self.ensure_caret_visible()
            }
            E::Insert(text) => {
                self.edit_insert(text);
                Task::none()
            }
            E::Backspace => {
                self.edit_backspace();
                Task::none()
            }
            E::Delete => {
                self.edit_delete();
                Task::none()
            }
            E::DeleteSelection => {
                // 剪切只删选区：选区在此期间被撤销 / 清空时不得转而删掉光标后的字符
                self.delete_selection();
                Task::none()
            }
            E::Newline => {
                // 编辑面捕获 Enter 并上报 Newline，全局 EnterKey 订阅在这条路径上不会触发——
                // 候选选中必须在此处理，否则 Enter 只换行不选中。
                // 未按过 ↑↓ 时候选只是提示，换行照常（不能吃掉正在敲的 `[[名`）
                if self.wiki_picker.as_ref().is_some_and(|p| p.armed) {
                    let active = self.wiki_picker.as_ref().map(|p| p.active).unwrap_or(0);
                    let picked = self.wiki_candidates().get(active).copied().unwrap_or(0);
                    self.wiki_pick(picked);
                    return Task::none();
                }
                self.edit_newline();
                Task::none()
            }
            E::Indent => {
                self.edit_indent(false);
                Task::none()
            }
            E::Outdent => {
                self.edit_indent(true);
                Task::none()
            }
            E::Move { motion, extend } => {
                self.edit_move(motion, extend);
                space_actions::collab_after_caret(self);
                self.ensure_caret_visible()
            }
            E::Undo => {
                self.edit_undo();
                Task::none()
            }
            E::Redo => {
                self.edit_redo();
                Task::none()
            }
            E::SelectAll => {
                self.edit.anchor = 0;
                self.edit.caret = self.edit_body().len();
                self.edit.active = self.nearest_block(self.edit.caret);
                space_actions::collab_after_caret(self);
                Task::none()
            }
            E::Preedit(preedit) => {
                self.edit.preedit = text_preedit::normalize(preedit);
                Task::none()
            }
        }
    }


}
