//! 插件宿主与插件窗口。
use iced::{Task, window};
use atelyx_core::plugin_runtime::{PluginEvent, PluginStatus, SurfaceKind};
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::main_window;
use crate::plugin_actions;
use crate::settings_view;
use crate::tray;
use crate::{App, Message, PendingAfterFlush};

impl App {
    /// 插件运行时：事件通道、插件窗口开合与属性、整面帧节拍与图片、托盘条目。
    pub(crate) fn handle_plugins(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Tray(event) => match event {
                tray::TrayEvent::PluginClick { plugin_id, item_id } => {
                    self.plugins.notify_tray_click(&plugin_id, &item_id);
                    Task::none()
                }
                tray::TrayEvent::ShowMain => match self.main_id {
                    Some(id) => main_window::show(id),
                    None => Task::none(),
                },
                tray::TrayEvent::OpenSettings => match self.main_id {
                    Some(id) => main_window::show(id).chain(self.update(Message::SettingsOpen)),
                    None => self.update(Message::SettingsOpen),
                },
                // 退出走独立收尾路径：关窗请求的语义是隐藏到托盘
                tray::TrayEvent::Quit => match self.main_id {
                    Some(id) => self.gate(PendingAfterFlush::CloseMain(id)),
                    None => iced::exit(),
                },
                tray::TrayEvent::Unavailable(reason) => {
                    self.notify(NoticeLevel::Warning, i18n::fmt("系统托盘：{reason}", &[("reason", &reason.to_string())]));
                    Task::none()
                }
            },
            Message::PluginEvent(event) => {
                // 插件（重启 / 重新启用后）就绪：已挂的面重新通知，插件据此重建界面；
                // 停用 / 失败 / 熔断：该插件的窗口随会话收尾关闭（重启退避中不动作）
                let mut task = Task::none();
                if let PluginEvent::StatusChanged { id, status } = event.as_ref() {
                    if *status == PluginStatus::Running {
                        for (plugin_id, surface_id) in self.plugin_surfaces.iter() {
                            if plugin_id == id {
                                self.plugins
                                    .notify_surface_attached(plugin_id, surface_id, SurfaceKind::Panel);
                            }
                        }
                        // 插件窗口 / 接管面 / 打开中的文档实例随重启重新就绪
                        plugin_actions::resync_surfaces_on_running(self, id);
                    } else if matches!(
                        status,
                        PluginStatus::Stopped | PluginStatus::Failed(_) | PluginStatus::CircuitBroken
                    ) {
                        let to_close: Vec<window::Id> = self
                            .plugin_windows
                            .iter()
                            .filter(|(_, w)| w.plugin_id == *id)
                            .map(|(os, _)| *os)
                            .collect();
                        for os in to_close {
                            task = task.chain(window::close(os));
                        }
                    }
                }
                if let PluginEvent::DefaultLayoutDeclared { id, .. } = event.as_ref() {
                    task = task.chain(plugin_actions::apply_declared_default_layout(self, id));
                }
                let redraw_only = matches!(event.as_ref(), PluginEvent::RedrawRequested { .. });
                settings_view::plugins::on_event(self, *event);
                // 重绘请求不起注册表；其余事件连注册表一起重建
                task.chain(if redraw_only {
                    plugin_actions::refresh_frames(self)
                } else {
                    plugin_actions::refresh_projection(self)
                })
            }
            Message::PluginWindowOpen { request_id, plugin_id, params } => {
                plugin_actions::on_window_open(self, request_id, plugin_id, params)
            }
            Message::PluginWindowClose { request_id, plugin_id, window_key } => {
                plugin_actions::on_window_close(self, request_id, plugin_id, window_key)
            }
            Message::PluginWindowUpdate { request_id, plugin_id, params } => {
                plugin_actions::on_window_update(self, request_id, plugin_id, params)
            }
            Message::PluginWindowShow { request_id, plugin_id, window_key } => {
                plugin_actions::on_window_show(self, request_id, plugin_id, window_key)
            }
            Message::PluginWindowMinimize { request_id, plugin_id, window_key } => {
                plugin_actions::on_window_minimize(self, request_id, plugin_id, window_key)
            }
            Message::PluginWindowToggleMaximize { request_id, plugin_id, window_key } => {
                plugin_actions::on_window_toggle_maximize(self, request_id, plugin_id, window_key)
            }
            Message::PluginWindowBeginDrag { request_id, plugin_id, surface_id } => {
                plugin_actions::on_window_begin_drag(self, request_id, plugin_id, surface_id)
            }
            Message::PluginFrameFocus { window, plugin_id, surface_id, focused } => {
                plugin_actions::on_frame_focus(self, window, plugin_id, surface_id, focused);
                Task::none()
            }
            Message::PluginFrameTick => {
                // 帧拍只推通知、不等插件回执；写出插件 stdin 交给线程池——管道写满时阻塞的是任务线程，
                // 不能是 UI 线程。上一拍还在写就不再起新任务：否则慢插件会让帧排成一队、顺序也不保证
                if self.plugin_frame_pumping {
                    return Task::none();
                }
                self.plugin_frame_pumping = true;
                let plugins = self.plugins.clone();
                Task::perform(
                    async move { plugins.pump_frame_ticks(std::time::Instant::now()) },
                    |_| Message::PluginFramePumped,
                )
            }
            Message::PluginFramePumped => {
                self.plugin_frame_pumping = false;
                Task::none()
            }
            Message::PluginFrameImages => plugin_actions::refresh_frames(self),
            _ => Task::none(),
        }
    }


}
