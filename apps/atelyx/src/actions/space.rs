//! 协作空间消息。
use iced::{Task};
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::space_actions;
use crate::{App, Message, PendingAfterFlush, SpaceMsg};

impl App {
    /// 协作空间：面板消息、空间菜单与登录层、最近空间列表维护。
    pub(crate) fn handle_space(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Space(msg) => match msg {
                // 空间切换走脏拦截（登录恢复在途可能有未落盘输入）；启动自动进入直通
                SpaceMsg::SelectSpace { server_url, space_id, name, from_boot } => {
                    if from_boot {
                        space_actions::handle(
                            self,
                            SpaceMsg::SelectSpace { server_url, space_id, name, from_boot: true },
                        )
                    } else {
                        self.gate(PendingAfterFlush::SelectSpace {
                            server_url,
                            space_id,
                            name,
                        })
                    }
                }
                other => space_actions::handle(self, other),
            },
            Message::SpaceMenuOpen => {
                let Some(window) = self.main_id else { return Task::none() };
                let cursor = self.cursor_for(window);
                space_actions::open_space_menu(self, window, cursor)
            }
            Message::SpaceLoginToggle(register) => {
                self.space_form.register = register;
                if let Some(window) = self.popup.as_ref().map(|(w, _)| *w) {
                    space_actions::open_login_popup(self, window)
                } else {
                    Task::none()
                }
            }
            Message::RemoveSpaceAsk { server_url, space_id } => {
                self.dismiss_popup();
                // 只影响本机最近记录：服务端账号空间始终随列表展示，移除无效时明示
                let in_recents = self
                    .global
                    .recent_spaces
                    .iter()
                    .any(|s| s.server_url == server_url && s.space_id == space_id);
                self.global.remove_space(&server_url, &space_id);
                if !in_recents {
                    self.notify(NoticeLevel::Info, i18n::t("该空间来自服务器账号，列表展示不受影响"));
                }
                self.save_global()
            }
            _ => Task::none(),
        }
    }


}
