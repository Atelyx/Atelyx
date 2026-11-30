//! 历史记录与恢复。
use iced::Task;
use crate::layout_view::PopupState;
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::calendar_actions;
use crate::canvas_actions;
use crate::history_browser;
use crate::recent_view;
use crate::repohistory_view;
use crate::{App, Message, history_author};

impl App {
    /// 历史与回滚：版本列表落地、弹层、回滚写盘回执、仓库历史与最近打开列表维护。
    pub(crate) fn handle_history(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::HistoryLoaded(gen, kind, rel, mut versions) => {
                // 身份守卫：版本快照随 kind+文件绑定（弹层显式指定，或当前上下文同源），
                // 串台会让回滚跨文件写盘
                let popup_matches = matches!(
                    &self.popup,
                    Some((_, open)) if matches!(
                        &open.state,
                        PopupState::HistoryBrowser { kind: k, file } if *k == kind && file == &rel
                    )
                );
                let ctx_matches = match kind {
                    atelyx_core::history::HistoryKind::Note => {
                        self.history_kind == atelyx_core::history::HistoryKind::Note
                            && self.ui.last_note_file.as_deref() == Some(rel.as_str())
                    }
                    atelyx_core::history::HistoryKind::Table => {
                        self.history_kind == atelyx_core::history::HistoryKind::Table
                            && self.ui.last_table_file.as_deref() == Some(rel.as_str())
                    }
                    atelyx_core::history::HistoryKind::Canvas => {
                        self.history_kind == atelyx_core::history::HistoryKind::Canvas
                            && self.ui.last_canvas_file.as_deref() == Some(rel.as_str())
                    }
                };
                if gen == self.epoch() && (popup_matches || ctx_matches) {
                    // 无摘要的版本（协作空间早前记录、回滚）在加载时按 kind 补规模描述：
                    // 列表逐帧渲染，摘要回落若留在渲染路径会每帧整解析快照
                    for v in versions.iter_mut() {
                        if v.summary.as_deref().unwrap_or_default().is_empty() {
                            v.summary = Some(history_browser::scope_line(kind, &v.content));
                        }
                    }
                    self.history = versions;
                    self.history_gen = gen;
                    self.history_loading = false;
                    // 保存后刷新列表：展开态的预览可能已随版本变化失效，按当前展开项重算；
                    // 展开项已不在新列表（剪枝）时一并收起，避免留孤儿展开态占预览高度
                    self.history_preview = self
                        .history_expanded
                        .and_then(|seq| history_browser::build_preview(self, seq));
                    if self.history_preview.is_none() {
                        self.history_expanded = None;
                    }
                }
                Task::none()
            }
            Message::History(m) => history_browser::on_msg(self, m),
            Message::CanvasHistoryRestored(gen, rel, result) => {
                if gen != self.epoch() {
                    return Task::none();
                }
                match result {
                    Err(e) => {
                        self.notify(NoticeLevel::Error, i18n::fmt("画布回滚失败：{e}", &[("e", &e.to_string())]));
                        Task::none()
                    }
                    Ok(()) => {
                        self.notify(NoticeLevel::Success, i18n::t("已回滚"));
                        // 打开中的画布随磁盘事实重读会话（回滚直写不经会话链）
                        let mut task = Task::none();
                        if self.ui.last_canvas_file.as_deref() == Some(rel.as_str()) {
                            task = task.chain(canvas_actions::load_canvas(self, &rel));
                        }
                        // 记 restore 版本（尽力而为；回执经 HistoryRecorded 刷新弹层列表）
                        task.chain(self.record_canvas_restore_history(rel))
                    }
                }
            }
            Message::HistoryRecorded(gen, err) => {
                if let Some(e) = err {
                    self.notify(NoticeLevel::Error, i18n::fmt("历史版本记录失败：{e}", &[("e", &e.to_string())]));
                }
                // 侧文件有新版本：面板聚合缓存失效，下个 tick 重取（展示中）；日历活动密度一并失效
                self.repo_history = None;
                calendar_actions::invalidate_activity(self);
                if gen == self.epoch() {
                    self.reload_history()
                } else {
                    Task::none()
                }
            }
            Message::RecentPruned(gone) => {
                if !gone.is_empty() {
                    recent_view::prune(self, &gone);
                }
                Task::none()
            }
            Message::RepoHistoryLoaded(gen, result) => repohistory_view::on_loaded(self, gen, result),
            Message::RepoHistoryRefresh => repohistory_view::refresh(self),
            _ => Task::none(),
        }
    }


    /// 画布回滚落盘后的 restore 版本记录（尽力而为）。
    fn record_canvas_restore_history(&self, rel: String) -> Task<Message> {
        // 快照即回滚写入的原文：从磁盘事实取内容（队列写已完成，读到的是回滚后状态）
        let gen = self.epoch();
        let state = self.vault.clone();
        let author = history_author(self);
        Task::perform(
            async move {
                let r = tokio::task::spawn_blocking(move || {
                    let (root, _, _) = state.session_snapshot()?;
                    let path = atelyx_core::vault::safe_join(&root, &rel, false)?;
                    let content = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                    atelyx_core::history::record_version(
                        &root,
                        atelyx_core::history::HistoryKind::Canvas,
                        &rel,
                        &atelyx_core::history::RecordOpts::restore(content, author),
                    )
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r);
                Message::HistoryRecorded(gen, r.err())
            },
            |m| m,
        )
    }


}
