//! 界面心跳 tick。
use std::time::Instant;
use iced::{Task};
use crate::chat_actions;
use crate::space_actions;
use crate::table_actions;
use crate::update;
use crate::{App, Message};

impl App {
    /// 界面心跳：通知过期、悬停提示显现/收起与提醒条过期，一次拍里多段独立收口。
    pub(crate) fn handle_ui_tick(&mut self) -> Task<Message> {
        chat_actions::on_ui_tick(self);
        self.notifications.retain(|n| !n.expired());
        // 拖拽悬停折叠目录到点自动展开（展开后该行不再是候选，避免反复触发）
        let spring = self.spring_open_dir();
        // 表格图片长按检查（拖拽排序激活）
        table_actions::check_long_press(self);
        // 系统文件拖入悬停：落点按拍重算（拖拽期间无指针消息）
        table_actions::refresh_os_hover(self);
        // 远端光标过期剔除节流（1s）：对端崩溃/断网无离场帧，靠通道超时惰性剔除
        if self.note_collab_channel.is_some()
            && self
                .space_cursor_prune_at
                .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(1))
        {
            self.space_cursor_prune_at = Some(Instant::now());
            space_actions::refresh_remote_cursors(self);
        }
        // 在场保活重发（通道内 15s 限频，连接期间搭载）：空闲端身份帧
        // 否则被对端 30s 超时剔除——后加入者与对端互见都依赖周期重发
        if self.space_connected {
            space_actions::note_presence_keepalive(self);
        }
        // 限频压下的选区变化（拖选连续位移）由本拍补发最新一份：断线期产出即丢弃，
        // 重连时的强制重发以最新状态兜底
        space_actions::note_presence_flush(self);
        // AI 在场：限频补发 + 空闲保活（编辑态长于保活间隔需续期）
        let ai_payload = self.ai_presence.as_mut().and_then(|presence| {
            let now = Instant::now();
            presence.flush(now).or_else(|| presence.keepalive(now))
        });
        if let Some(payload) = ai_payload {
            space_actions::send_ai_presence(self, payload);
        }
        // AI 在场：远端条目超时剔除 + 胶囊脉冲相位
        if !self.remote_ai.is_empty() {
            self.ai_pulse = !self.ai_pulse;
            let now = Instant::now();
            self.remote_ai = self
                .ai_presence
                .as_mut()
                .map(|presence| presence.remotes(now))
                .unwrap_or_default();
        }
        // 表格在场：远端超时剔除、限频补发、空闲保活
        space_actions::table_collab_tick(self);
        // 画布在场：同上（选中 / 对话卡锁 / 流式）
        space_actions::canvas_collab_tick(self);
        // 重名提醒条 3s 过期
        if self
            .rename_notice
            .as_ref()
            .is_some_and(|n| n.at.elapsed().as_millis() >= 3000)
        {
            self.rename_notice = None;
        }
        // 悬停提示收起判定：光标离开触发钮邻域 = 进入收起延迟
        // （与显现同源的距离判定；批量事件中 exit 会被捕获状态吞掉，事件驱动不可靠）
        let tip = self
            .tooltip
            .as_ref()
            .map(|(w, _, at, shown, _, anchor)| (*w, *anchor, *shown, at.elapsed().as_millis() >= 400));
        if let Some((window, anchor, _shown, mature)) = tip {
            let away = self
                .cursors
                .get(&window)
                .is_some_and(|p| p.distance(anchor) > 60.0);
            if let Some((_, _, _, shown, closed_at, _)) = &mut self.tooltip {
                if !*shown && mature {
                    *shown = true;
                }
                if *shown && away && closed_at.is_none() {
                    *closed_at = Some(Instant::now());
                }
                if let Some(t) = closed_at {
                    if t.elapsed().as_millis() >= 120 {
                        self.tooltip = None;
                    }
                }
            }
        }
        // 下载进度刷新搭载同一心跳：Downloading 时派发 ProgressTick 读暂存刷入
        if matches!(self.update, update::UpdateState::Downloading { .. }) {
            return spring.chain(Task::done(Message::Update(update::UpdateMsg::ProgressTick)));
        }
        spring
    }


    /// 拖拽悬停折叠目录到点自动展开：让「移进折叠目录的下一层」不必先松手再展开。
    /// 展开后该行不再是候选（`spring` 清空），落点保持为该目录。
    fn spring_open_dir(&mut self) -> Task<Message> {
        const SPRING: std::time::Duration = std::time::Duration::from_millis(600);
        let Some(d) = self.file_drag.as_mut() else { return Task::none() };
        let Some((dir, at)) = d.spring.clone() else { return Task::none() };
        if at.elapsed() < SPRING {
            return Task::none();
        }
        d.spring = None;
        self.expand_dir(&dir)
    }


}
