//! 表格消息。
use iced::Task;
use crate::table_actions;
use crate::table_view;
use crate::{App, Message};

impl App {
    /// 表格视图：面板消息与可见图片批次落地。
    pub(crate) fn handle_table(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Table(msg) => {
                // 数据版本变化 = 表格编辑：与笔记同口径推迟自动保存期限
                let version_before = self.table.as_ref().map(|t| t.version);
                let task = table_actions::on_msg(self, msg);
                if self.table.as_ref().is_some_and(|t| t.dirty)
                    && self.table.as_ref().map(|t| t.version) != version_before
                {
                    self.debounce_tail();
                }
                // 滚动/载入后补拉可见区图片句柄（无待加载 = 无任务）
                task.chain(table_actions::ensure_image_loads(self).unwrap_or_default())
            }
            Message::TableImagesLoaded(gen, file, table_id, results) => {
                // 仓库世代 + 路径 + 表 id 三重守卫：加载途中切表 / 改名换入另一份文件，
                // 旧回执不得写入当前会话缓存（改名后由文件操作收尾补拉）
                if gen != self.epoch()
                    || !self
                        .table
                        .as_ref()
                        .is_some_and(|table| table.file == file && table.data.id == table_id)
                {
                    return Task::none();
                }
                Task::batch(results.into_iter().map(|(rel, fp, result)| {
                    self.handle(Message::Table(table_view::TableMsg::ImageLoaded { rel, fp, result }))
                }))
            }
            _ => Task::none(),
        }
    }


}
