//! 保存链路与失败结算。
use std::time::Instant;
use iced::Task;
use atelyx_core::plugin_runtime::FileChangeKind;
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::canvas_actions;
use crate::canvas_view;
use crate::space_actions;
use crate::table_actions;
use crate::table_view;
use crate::{App, FailedSave, Message, SaveReason, SaveSlot, autosave_tick_decision, clear_save_failure, history_author, note_submit_deferred, save_failure};

impl App {
    /// 保存回执结清本笔后的统一收尾（本地与协作空间两条保存链共用，放行与补排的顺序只有这一处）：
    /// 在途期间排队的 Flush 先放行——内容已落稳就执行挂起动作，仍有新输入就立刻补一笔；
    /// 没有排队项但有未落盘输入、防抖计时器又已丢（在途期间到命被顺延）时补排一次。
    pub(crate) fn settle_receipt_tail(
        &mut self,
        task: Task<Message>,
        queued_flush: bool,
        resubmit_flush: fn(&mut App) -> Task<Message>,
    ) -> Task<Message> {
        if queued_flush {
            return if self.dirty {
                task.chain(resubmit_flush(self))
            } else {
                task.chain(self.after_any_flush())
            };
        }
        if !self.dirty {
            return task;
        }
        // 正文仍有未落盘输入：保留的失败重试序列优先于防抖期限（失败后必须还有下一次期限）
        self.arm_retry_or_debounce();
        task.chain(self.chain_autosave_timer(Task::none()))
    }


    /// 笔记保存链：编辑置脏、手动与防抖保存、落盘回执结算（与写盘队列一一对应）。
    pub(crate) fn handle_save(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Edited(action) => {
                // 动作须全部执行（widget 只发布不应用）；置脏只看内容是否实际变化
                let may_edit = action.is_edit();
                self.source_editor.perform(action);
                if may_edit {
                    let after = self.source_editor.text();
                    if after != self.note_text {
                        self.note_text = after;
                        // 源码档输入不经编辑面快照：重做栈里的旧全文已对不上本屏正文，直接作废
                        self.edit.invalidate_redo();
                        self.dirty = true;
                        self.note_content_changed();
                        self.refresh_edit();
                        // Source 档同样接入协作：差分合入协作文档并上行（否则本端按键对端不可见，
                        // 且远端合入后本端继续输入会以旧全文覆盖 note_text 回退远端内容）
                        space_actions::collab_after_edit(self);
                        return Task::none();
                    }
                }
                // 未改动内容的动作（点选 / 拖选 / 方向键）：选区与光标照样上行
                space_actions::collab_after_caret(self);
                Task::none()
            }
            Message::Save => {
                // Ctrl+S：单元格编辑先提交，笔记 / 表格 / 画布各自手动保存（无打开内容 = 提示）
                self.save_error_discard_armed = None;
                table_actions::commit_edit(self);
                let mut task = Task::none();
                if self.ui.last_note_file.is_some() {
                    task = task.chain(self.submit_save(SaveReason::Manual));
                }
                if self.table.is_some() {
                    task = task
                        .chain(table_actions::submit_table_save(self, table_view::SaveReason::Manual));
                }
                if self.canvas.is_some() {
                    task = task.chain(canvas_actions::submit_canvas_save(
                        self,
                        canvas_view::SaveReason::Manual,
                    ));
                }
                if self.ui.last_note_file.is_none() && self.table.is_none() && self.canvas.is_none() {
                    self.notify(NoticeLevel::Warning, i18n::t("没有打开的文件"));
                }
                task
            }
            Message::AutosaveTick => {
                self.autosave_timer = false;
                // 期限已到才触发；未到 = 输入推迟了期限，chain_autosave_timer 会按剩余时长续排
                let now = Instant::now();
                let due = self.next_save_deadline().is_some_and(|at| at <= now);
                if due {
                    let mut task = Task::none();
                    // 两槽各按自己是否到期出手：防抖先到只落盘，重试先到重排重试；
                    // 到期的那一槽必须先无条件清掉，否则定时器链按 0 延迟续排，每拍空转
                    let debounce_due = self.autosave_deadline.is_some_and(|at| at <= now);
                    if debounce_due {
                        self.autosave_deadline = None;
                    }
                    // 重试那一拍：本拍提交仍被判顺延时按退避重排，否则清掉（回执或内容变更会重排）
                    let retry_due = self.autosave_retry_deadline.is_some_and(|at| at <= now);
                    if retry_due {
                        self.autosave_retry_deadline = None;
                    }
                    let note_failure = self
                        .ui
                        .last_note_file
                        .as_deref()
                        .and_then(|rel| save_failure(&self.save_retry, rel));
                    let attempt = note_failure.map(|f| f.attempt).unwrap_or(1);
                    let note_dirty = self.dirty;
                    // 重试拍只对「本面确实失败过且可重试」生效：重试槽是三条链共用的单一最早期限，
                    // 表格 / 画布排下的那一拍不得把从未失败（或已换成冲突 / 只读这类不可重试错误）
                    // 的笔记提前落盘。`save_error` 在内容再次变更时清掉——新输入只走防抖尾沿。
                    let note_retry = retry_due
                        && self.save_error.is_some()
                        && note_failure.is_some_and(|f| f.retryable);
                    // 单槽契约：重试拍重试所有「本面失败过且可重试」的脏面，三面同构；重试槽只留
                    // 最早一条，先到期的那拍把其余面一并重试，不会有链因槽被占而失去重试。
                    let note_due = note_dirty && (debounce_due || note_retry);
                    let mut submitted_deferred = false;
                    if note_due {
                        if let Some(rel) = self.ui.last_note_file.clone() {
                            let gen = self.epoch();
                            task = task.chain(self.submit_save(SaveReason::AutoSave));
                            // 提交后键仍在在途表 = 本笔被判顺延（本笔没登记上）
                            submitted_deferred =
                                note_submit_deferred(&self.note_save_inflight, gen, &rel);
                        }
                    }
                    // 顺延的那笔不会有回执：重试期限按退避重排到未来（正文停手后仍会重试）；
                    // 其余情形本拍已清空，由回执或下一拍内容变更重排
                    let (_, deferred_at) = autosave_tick_decision(
                        note_due,
                        submitted_deferred,
                        attempt,
                        Instant::now(),
                    );
                    if let Some(at) = deferred_at {
                        self.schedule_retry_deadline(at);
                    }
                    // 表格 / 画布的失败重试排在同一重试槽上：重试拍只补它们自己失败过的那笔。
                    // 内容防抖还没到就不能写——尾沿未到即落盘会把持续编辑切成一拍一写
                    let table_retry =
                        retry_due && self.table.as_ref().is_some_and(|t| t.save_error.is_some());
                    if self.table.as_ref().is_some_and(|t| t.dirty)
                        && (debounce_due || table_retry)
                    {
                        if debounce_due {
                            // 内容结算点即广播：本地编辑已稳定，插件据此重读
                            self.plugins
                                .on_table_changed(self.table.as_ref().map(|t| t.file.as_str()));
                        }
                        task = task.chain(table_actions::submit_table_save(
                            self,
                            table_view::SaveReason::AutoSave,
                        ));
                    }
                    // 拖拽中的几何是中间态：与 schedule_canvas_save 同一口径，等松手再落盘
                    let canvas_retry = retry_due
                        && self
                            .canvas
                            .as_ref()
                            .is_some_and(|c| c.save_error.is_some() && c.view.drag.is_none());
                    if self.canvas.as_ref().is_some_and(|c| c.dirty)
                        && (debounce_due || canvas_retry)
                    {
                        task = task.chain(canvas_actions::submit_canvas_save(
                            self,
                            canvas_view::SaveReason::AutoSave,
                        ));
                    }
                    return task;
                }
                Task::none()
            }
            Message::Saved(gen, rel, frozen, reason, Ok(disk)) => {
                if gen != self.epoch() {
                    return Task::none();
                }
                self.plugins.on_file_changed(&rel, FileChangeKind::Updated, None);
                // 回执只结算它所属的文件：切文件后旧回执不得改新文件的基线与脏态
                let mine = self.ui.last_note_file.as_deref() == Some(rel.as_str());
                // 本笔结清在途标记；在途期间排队的 Flush / 到期的自动保存在结果处理完后补发
                let key = (gen, rel.clone());
                let was_inflight = self.note_save_inflight.contains(&key);
                self.note_save_inflight.retain(|entry| entry != &key);
                let queued_flush = self.note_save_flush_queued.contains(&key);
                self.note_save_flush_queued.retain(|entry| entry != &key);
                // 本笔落盘正文就是某次回滚的目标：历史记一条 Restore，而不是普通 edit
                // （只按 rel 判会把回滚前发出、此刻才回执的普通保存也标成 Restore）
                let restoring = self
                    .pending_restore_note
                    .as_ref()
                    .is_some_and(|(pending_rel, pending_text)| {
                        pending_rel == &rel && pending_text == &disk
                    });
                if restoring {
                    self.pending_restore_note = None;
                }
                let mut task = Task::none();
                if mine {
                    self.save_error = None;
                    clear_save_failure(&mut self.save_retry, &rel);
                    if self.note_text == frozen {
                        // 编辑面与冻结内容一致：落盘合流结果就是新基线
                        self.note_base = disk.clone();
                        if self.note_text != disk {
                            // 外部改动已并入落盘结果且本端无在途输入：采纳磁盘事实
                            space_actions::apply_remote_text(self, disk.clone());
                            self.notify(NoticeLevel::Info, i18n::t("已合并外部修改"));
                        }
                        self.dirty = false;
                        self.settle_history_restore(true);
                    } else if was_inflight {
                        // 保存期间又有输入：编辑面没有采纳合流结果，基线退回本笔冻结内容
                        // （它是当前输入与磁盘真源的共同祖先），下一笔以它为祖先再合流，
                        // 外部改动不会被「current == base 直写」覆盖掉。
                        // 非本笔（重开后迟到的回执）不动新载入的基线。
                        self.note_base = frozen.clone();
                    }
                    let clean = !self.dirty;
                    task = match reason {
                        // 保存发起时冻结的内容与当前一致才算落盘；期间又有输入则再收一轮
                        SaveReason::Flush if clean => self.after_any_flush(),
                        SaveReason::Flush => self.submit_save(SaveReason::Flush),
                        SaveReason::Manual if clean => {
                            self.notify(NoticeLevel::Success, i18n::t("已保存"));
                            Task::none()
                        }
                        SaveReason::Manual => {
                            self.notify(NoticeLevel::Info, i18n::t("保存完成，期间有新修改"));
                            Task::none()
                        }
                        SaveReason::AutoSave => Task::none(),
                    };
                }
                // 落盘即记历史版本（内容 no-op 由记录侧跳过），按回执所属文件记账。
                // 回滚落盘记 Restore：同一笔若再记 edit，Restore 会因内容相同被跳过而丢标签
                let history = if restoring {
                    self.record_note_restore_version(&rel, disk.clone())
                } else {
                    self.record_note_history(&rel, disk)
                };
                let task = task.chain(history);
                if !mine {
                    return task;
                }
                self.settle_receipt_tail(task, queued_flush, |app| {
                    app.submit_save(SaveReason::Flush)
                })
            }
            Message::Saved(gen, rel, _, reason, Err(e)) => {
                // 世代守卫与成功回执同口径：切仓库后旧仓库的保存失败不得动新仓库的挂起动作
                if gen != self.epoch() {
                    return Task::none();
                }
                // 统一处置：结清在途键、按语义处置待续 Flush、记账、收口挂起动作并提示
                let flush = matches!(reason, SaveReason::Flush);
                let mine = self.ui.last_note_file.as_deref() == Some(rel.as_str());
                // 旧文件的失败仍须可见，但提示要指名文件——不得用当前文件的标题
                let hint = if mine {
                    "保存失败".to_string()
                } else {
                    format!("「{}」保存失败", rel.rsplit('/').next().unwrap_or(&rel))
                };
                self.settle_slot_save_failure(
                    SaveSlot::NoteLocal,
                    gen,
                    &rel,
                    flush,
                    &e,
                    false,
                    &hint,
                    mine,
                );
                if !mine {
                    self.settle_history_restore(false);
                    return Task::none();
                }
                self.settle_history_restore(false);
                // 回滚没写进磁盘：Restore 版本作废（不得留一条从未落盘的回滚记录）
                self.pending_restore_note = None;
                self.save_error = Some(e);
                self.save_error_discard_armed = None;
                Task::none()
            }
            _ => Task::none(),
        }
    }


    /// 在途表挂在 App 上的三条链（笔记本地 / 空间笔记 / 空间文档）走这里：
    /// 取出该链的在途表与待续队列交给统一处置，处置完放回同一个槽位。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn settle_slot_save_failure(
        &mut self,
        slot: SaveSlot,
        gen: u64,
        file: &str,
        flush: bool,
        message: &str,
        reset_backoff: bool,
        hint: &str,
        own: bool,
    ) -> FailedSave {
        let (keys, queued) = slot.take(self);
        let (plan, keys, queued) = self.settle_failure_owned(
            keys,
            queued,
            gen,
            file,
            flush,
            message,
            reset_backoff,
            hint,
            own,
        );
        slot.put(self, keys, queued);
        plan
    }


    /// 记录一次保存为历史版本（edit；60s 窗口内同作者连续编辑合并为一版）。
    /// 按回执所属文件记账：保存期间切文件后，旧文件内容不得记到新文件头上。
    /// 写失败只警告（历史尽力而为，不阻塞正文保存链）。
    fn record_note_history(&self, rel: &str, content: String) -> Task<Message> {
        let gen = self.epoch();
        let state = self.vault.clone();
        let author = history_author(self);
        let rel = rel.to_string();
        Task::perform(
            async move {
                let outcome = tokio::task::spawn_blocking(move || {
                    let (root, _, _) = state.session_snapshot()?;
                    atelyx_core::history::record_version(
                        &root,
                        atelyx_core::history::HistoryKind::Note,
                        &rel,
                        &atelyx_core::history::RecordOpts::edit(content, author),
                    )
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r);
                Message::HistoryRecorded(gen, outcome.err())
            },
            |msg| msg,
        )
    }


    /// 回滚正文落盘后补记 Restore 版本（按回执文件与真实落盘内容，内容 no-op 由记录侧跳过）。
    fn record_note_restore_version(&self, rel: &str, content: String) -> Task<Message> {
        let gen = self.epoch();
        let state = self.vault.clone();
        let author = history_author(self);
        let rel = rel.to_string();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let (root, _, _) = state.session_snapshot()?;
                    atelyx_core::history::record_version(
                        &root,
                        atelyx_core::history::HistoryKind::Note,
                        &rel,
                        &atelyx_core::history::RecordOpts::restore(content, author),
                    )
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
            },
            move |r: Result<(), String>| Message::HistoryRecorded(gen, r.err()),
        )
    }


    /// 消费回滚落盘回执（一次性）：成功出「已回滚」，失败仅清标志（失败详情由保存链提示）。
    pub(crate) fn settle_history_restore(&mut self, ok: bool) {
        if !self.history_restore_pending {
            return;
        }
        self.history_restore_pending = false;
        if ok {
            self.notify(NoticeLevel::Success, i18n::t("已回滚"));
        }
    }


}
