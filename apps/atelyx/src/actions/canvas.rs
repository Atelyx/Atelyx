//! 画布消息。
use iced::Task;
use crate::canvas_actions;
use crate::canvas_view;
use crate::space_actions;
use crate::{App, Message};

impl App {
    /// 画布视图：面板消息。
    pub(crate) fn handle_canvas(&mut self, msg: canvas_view::CanvasMsg) -> Task<Message> {
        // 数据版本变化 = 画布编辑：与表格同口径推迟自动保存期限（拖拽中不排，松手收口）
        let task = canvas_actions::on_msg(self, msg);
        self.schedule_canvas_save();
        // 在场状态可能随本条消息变化（选中 / 对话卡锁 / 流式 / 开关卡）：幂等收口
        space_actions::canvas_collab_sync(self);
        task
    }


}
