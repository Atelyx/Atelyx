//! 日历面板消息。
use iced::Task;
use crate::calendar_actions;
use crate::{App, Message};

impl App {
    /// 日历视图：面板消息。
    pub(crate) fn handle_calendar(&mut self, m: calendar_actions::CalendarMsg) -> Task<Message> {
        calendar_actions::on_msg(self, m)
    }


}
