//! 弹层与浮层消息。
use iced::{Task};
use crate::layout_view::{PopupState};
use crate::properties_view::PropsMsg;
use crate::canvas_actions;
use crate::layout_view;
use crate::space_actions;
use crate::table_actions;
use crate::table_view;
use crate::{App, Message};

impl App {
    /// 弹层与取消：打开弹层、Esc 先收弹层再取消行内重命名。
    pub(crate) fn handle_popup(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Escape(window) => {
                // 录制态：Esc 仅取消录制，不触发其余 Esc 语义
                if self.shortcut_recording.take().is_some() {
                    return Task::none();
                }
                // Esc 作用域 = 事件来源窗口：先取消文件拖拽，再关双链候选，再关该窗口弹层，
                // 再退出接管（接管面内的弹层先于接管退出），再取消属性面板编辑态与行内重命名
                if self.file_drag.take().is_some() {
                    self.file_drag_target = None;
                    self.file_press = None;
                    table_actions::clear_image_drop(self);
                    return Task::none();
                }
                if self.wiki_picker.is_some() {
                    self.close_wiki_picker(true);
                    return Task::none();
                }
                if self.popup.as_ref().is_some_and(|(w, _)| *w == window) {
                    self.dismiss_popup();
                } else if self.image_preview.as_ref().is_some_and(|p| p.window == window) {
                    // 图片预览 Esc = 关闭
                    self.image_preview = None;
                    return Task::none();
                } else if self.main_id == Some(window) && self.props.editing.is_some() {
                    return self.on_props(PropsMsg::CancelSlot);
                } else if self.calendar.edit.take().is_some() {
                    // 日历日程标题编辑 Esc = 取消（草稿丢弃）
                } else if self.rename.as_ref().is_some_and(|r| r.window == window) {
                    // 行内重命名 Esc = 取消
                    self.rename = None;
                } else if layout_view::window_shows_table(self, window)
                    && self.table.as_ref().is_some_and(|t| t.view.lightbox.is_some())
                {
                    // 灯箱 Esc = 关闭预览
                    if let Some(s) = &mut self.table {
                        s.view.lightbox = None;
                    }
                    return Task::none();
                } else if layout_view::window_shows_table(self, window)
                    && self.table.as_ref().is_some_and(|t| t.view.focused && t.view.editing.is_some())
                {
                    // 编辑态 Esc = 取消并清选中
                    return table_actions::on_msg(self, table_view::TableMsg::CancelEdit);
                } else if layout_view::window_shows_table(self, window)
                    && self
                        .table
                        .as_ref()
                        .is_some_and(|t| t.view.focused && t.view.selection.is_some())
                {
                    // 选中态 Esc = 清选中
                    if let Some(s) = &mut self.table {
                        s.view.selection = None;
                    }
                    space_actions::table_collab_sync(self);
                } else if layout_view::window_shows_canvas(self, window)
                    && self.canvas.as_ref().is_some_and(|s| s.view.editing.is_some())
                {
                    // 文本卡编辑 Esc = 退出编辑（正文已逐次写回）
                    return canvas_actions::on_msg(self, crate::canvas_view::CanvasMsg::EditText(None));
                } else if layout_view::window_shows_canvas(self, window) {
                    // 画布 Esc = 清选中（拖拽会话随松手自然收口）
                    if let Some(s) = &mut self.canvas {
                        s.view.selection.clear();
                        s.view.selected_edge = None;
                        s.view.guides.clear();
                        s.redraw();
                    }
                    space_actions::canvas_collab_sync(self);
                }
                Task::none()
            }
            Message::PopupOpen(window, open) => {
                // 拖拽会话中不接受弹层（行右键等路径；释放结算后才恢复）
                if self.file_drag.is_some() {
                    return Task::none();
                }
                // 成员 / 邀请码弹层：打开即重置交互态并拉取数据（重开 = 强制刷新）
                let fetch = match &open.state {
                    PopupState::SpaceMembers => {
                        self.space_member_confirm = None;
                        Some(space_actions::fetch_members(self))
                    }
                    PopupState::SpaceInvite => {
                        self.space_invite_confirm = None;
                        self.space_invite_copied = false;
                        Some(space_actions::fetch_invites(self))
                    }
                    _ => None,
                };
                self.popup = Some((window, open));
                self.popup_pane = 0;
                // 表格弹层内联输入以空草稿回退显示当前值
                self.table_popup_draft.clear();
                self.font_picker_query.clear();
                fetch.unwrap_or_else(Task::none)
            }
            _ => Task::none(),
        }
    }


}
