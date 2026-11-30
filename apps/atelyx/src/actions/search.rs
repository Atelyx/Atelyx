//! 搜索框消息。
use iced::Task;
use crate::layout_view;
use crate::{App, Message};

impl App {
    /// 文件面板搜索框：查询词输入与清空回焦。
    pub(crate) fn handle_search(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::SearchInput(s) => {
                self.search_query = s;
                Task::none()
            }
            Message::SearchClear => {
                self.search_query.clear();
                // 点击清空钮会把输入焦点移走：清空后回焦，可直接继续输入
                iced::widget::operation::focus(iced::widget::Id::new(
                    layout_view::SEARCH_INPUT_ID,
                ))
            }
            _ => Task::none(),
        }
    }


}
