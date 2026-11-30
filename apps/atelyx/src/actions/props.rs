//! 属性面板消息。
use iced::Task;
use crate::properties_view::PropsMsg;
use crate::{App, Message};

impl App {
    /// 属性面板：frontmatter 类型化编辑。
    pub(crate) fn handle_props(&mut self, m: PropsMsg) -> Task<Message> {
        self.on_props(m)
    }


}
