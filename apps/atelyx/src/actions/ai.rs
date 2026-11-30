//! AI 编辑 / 文档生成回执。
use iced::Task;
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::ai_edit;
use crate::ai_fs_edit;
use crate::canvas_actions;
use crate::doc_save;
use crate::space_actions;
use crate::table_actions;
use crate::{App, Message, RepoKind};

impl App {
    /// AI 编辑收尾：请求执行、笔记/AI 文档/文件系统编辑的落盘与失败回执。
    pub(crate) fn handle_ai(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::AiEdit(id) => ai_edit::apply(self, id),
            Message::AiFsDone(done) => ai_fs_edit::on_done(self, *done),
            Message::AiEditDone(gen, path, content, err) => {
                ai_edit::on_done(self, gen, path, content, err)
            }
            Message::DocSaved(saved) => doc_save::on_saved(self, *saved),
            Message::AiDocDone(gen) => {
                if gen == self.epoch() {
                    ai_edit::end_presence(self);
                }
                Task::none()
            }
            Message::AiDocFailed(gen, reason) => {
                if gen != self.epoch() {
                    return Task::none();
                }
                ai_edit::end_presence(self);
                self.notify(NoticeLevel::Error, i18n::fmt("AI 修改未落盘：{reason}", &[("reason", &reason.to_string())]));
                // 失败时打开面可能与磁盘事实不一致：按容器重取当前表格 / 画布 / 整树
                match self.repo_kind {
                    RepoKind::Space(_) => space_actions::refresh_space_tree(self),
                    RepoKind::Local => {
                        let table = self.table.as_ref().map(|s| s.file.clone());
                        let canvas = self.canvas.as_ref().map(|s| s.file.clone());
                        match (table, canvas) {
                            (Some(f), _) => table_actions::load_table(self, &f),
                            (_, Some(f)) => canvas_actions::load_canvas(self, &f),
                            _ => Task::none(),
                        }
                    }
                }
            }
            _ => Task::none(),
        }
    }


}
