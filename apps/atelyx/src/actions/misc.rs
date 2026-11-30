//! 杂项消息。
use iced::Task;
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::{App, Message};

impl App {
    /// 壳级杂项：无操作回执与未实现提示。
    pub(crate) fn handle_misc(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Noop => Task::none(),
            Message::NotImplemented(what) => {
                self.dismiss_popup();
                self.notify(NoticeLevel::Info, i18n::fmt("「{what}」尚未实现", &[("what", what)]));
                Task::none()
            }
            Message::NoteNotice(text) => {
                self.notify(NoticeLevel::Warning, text);
                Task::none()
            }
            _ => Task::none(),
        }
    }


}
