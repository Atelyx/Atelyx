//! 宿主 UI 消息。
use std::time::Instant;
use iced::{Task};
use crate::ui;
use crate::update;
use crate::{App, Message};

impl App {
    /// ui 层消息：悬停提示 / 弹层关闭与面板导航 / 通知关闭。
    pub(crate) fn handle_ui(&mut self, msg: ui::UiMsg<Message>) -> Task<Message> {
        self.on_ui(msg)
    }


    /// ui 层消息转译：提示显隐 / 弹层关闭与面板导航 / 通知关闭。
    fn on_ui(&mut self, msg: ui::UiMsg<Message>) -> Task<Message> {
        match msg {
            ui::UiMsg::HoverTip { window, label, box_px } => {
                let anchor = self.cursor_for(window);
                self.tooltip = Some((window, label, Instant::now(), false, None, anchor));
                self.tooltip_half = Some(box_px / 2.0);
                Task::none()
            }
            ui::UiMsg::HoverTipEnd { window, label } => {
                // 事件 exit 仍生效（未被捕获吞掉时立即进入收起延迟）
                if self
                    .tooltip
                    .as_ref()
                    .is_some_and(|(w, l, _, _, closed, _)| *w == window && l == &label && closed.is_none())
                {
                    if let Some((_, _, _, _, closed_at, _)) = &mut self.tooltip {
                        *closed_at = Some(Instant::now());
                    }
                }
                Task::none()
            }
            ui::UiMsg::PopupPane(pane) => {
                self.popup_pane = pane;
                Task::none()
            }
            ui::UiMsg::InputEdit { edit, arm } => {
                self.arm_commit = Some(*arm);
                self.update(*edit)
            }
            ui::UiMsg::InputSubmit { commit } => {
                self.arm_commit = None;
                self.update(*commit)
            }
            ui::UiMsg::CommitPendingInput => match self.arm_commit.take() {
                Some(m) => {
                    self.arm_commit = None;
                    self.update(m)
                }
                None => Task::none(),
            },
            ui::UiMsg::PopupClose { window } => {
                if self.popup.as_ref().is_some_and(|(w, _)| *w == window) {
                    self.popup = None;
                    self.popup_pane = 0;
                    self.delete_confirm = None;
                    self.remove_vault_confirm = None;
                    self.table_popup_draft.clear();
                    // 弹层收起即取消快捷键录制（与 dismiss_popup 同口径）
                    self.shortcut_recording = None;
                }
                Task::none()
            }
            ui::UiMsg::NotifyDismiss(id) => {
                // 更新通知的 × 等同「跳过」：本次运行不再自动提示该版本
                if self.update_notice_id == Some(id) {
                    let skipped = match &self.update {
                        update::UpdateState::Available { version, .. } => Some(version.clone()),
                        _ => None,
                    };
                    if let Some(version) = skipped {
                        self.update_skipped = Some(version);
                        self.update = update::UpdateState::Idle;
                    }
                    self.update_notice_id = None;
                }
                self.notifications.retain(|n| n.id != id);
                Task::none()
            }
        }
    }


}
