//! 对话面板消息与复制。
use iced::Task;
use crate::chat_actions;
use crate::markdown_select;
use crate::markdown_view;
use crate::{App, Message, NoteMode};

impl App {
    /// AI 对话面板：面板消息、正文拖选与选区复制。
    pub(crate) fn handle_chat(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ChatSelectStart { scope, offset } => {
                self.chat.selection = Some(markdown_select::ChatSelection {
                    scope: scope.id,
                    doc_key: scope.doc_key,
                    anchor: offset,
                    head: offset,
                    dragging: true,
                });
                Task::none()
            }
            Message::ChatSelectTo { scope, offset } => {
                if let Some(sel) = self.chat.selection.as_mut() {
                    if sel.dragging && sel.scope == scope {
                        sel.head = offset;
                    }
                }
                Task::none()
            }
            Message::CopyKey { key, mods } => {
                if self.note_mode == NoteMode::Read && self.note_selection.is_some() {
                    self.copy_note_selection()
                } else if let Some(task) = self.chat_copy_task() {
                    task
                } else {
                    self.on_key_command(key, mods)
                }
            }
            Message::CopySelection(target) => {
                self.dismiss_popup();
                match target {
                    markdown_select::SelectionTarget::Note => self.copy_note_selection(),
                    markdown_select::SelectionTarget::Chat => {
                        self.chat_copy_task().unwrap_or(Task::none())
                    }
                }
            }
            Message::Chat(msg) => {
                let task = chat_actions::update(self, msg);
                // 画布卡会话的 run 快照经 Chat 通道进入，落卡后同样要排自动保存
                self.schedule_canvas_save();
                task
            }
            _ => Task::none(),
        }
    }


    /// 只读档选区复制（Ctrl/Cmd+C 未被输入部件捕获时）。
    fn copy_note_selection(&self) -> Task<Message> {
        if self.note_mode != NoteMode::Read {
            return Task::none();
        }
        let Some(selection) = self.note_selection.as_ref() else { return Task::none() };
        let Some(doc) = self.preview_doc.as_ref() else { return Task::none() };
        let text = markdown_view::selected_text(
            doc,
            &self.theme,
            &self.note_images,
            self.global.soft_wrap,
            selection.range(),
        );
        if text.is_empty() {
            return Task::none();
        }
        iced::clipboard::write(text)
    }


    /// 对话正文选区复制：命中非空选区才产出任务，否则交回命令路由（表格复制等）。
    fn chat_copy_task(&self) -> Option<Task<Message>> {
        let selection = self.chat.selection?;
        let (from, to) = selection.range();
        if from >= to {
            return None;
        }
        let doc = self.chat.docs.get(&selection.doc_key)?;
        let text = markdown_view::selected_text(
            doc,
            &self.theme,
            &self.note_images,
            true,
            (from, to),
        );
        (!text.is_empty()).then(|| iced::clipboard::write(text))
    }


}
