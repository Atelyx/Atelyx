//! OS 窗口生命周期与几何。
use std::time::Instant;
use iced::{Point, Task, window};
use iced::window::Mode;
use atelyx_core::layout::LayoutOp;
use crate::canvas_actions;
use crate::plugin_actions;
use crate::table_actions;
use crate::ui;
use crate::{App, Message, PendingAfterFlush};

impl App {
    /// OS 窗口生命周期与几何：建窗/关窗请求/尺寸位置回执、标题栏拖动、缩放与全屏、失焦隐藏。
    pub(crate) fn handle_window(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::WindowOpened(id) => {
                if self.main_id.is_none() {
                    self.main_id = Some(id);
                    // 主窗口就绪即调和：启动恢复 restore_on_launch 的撕裂窗口
                    return self.reconcile();
                }
                Task::none()
            }
            Message::WindowCloseRequested(id) => {
                if self.main_id == Some(id) {
                    // 关闭按钮 = 隐藏到托盘：在途改动先落盘（保存失败则留在应用内重试）；
                    // 托盘不可用没有唤回入口，仍按退出处理
                    if self.tray.icon_visible() {
                        return self.gate(PendingAfterFlush::HideMain(id));
                    }
                    return self.gate(PendingAfterFlush::CloseMain(id));
                }
                // 撕裂窗口按条目选项分流：close_hides = 隐藏不销毁，否则销毁条目
                let Some(model_id) = self.detached_os.get(&id).cloned() else {
                    return window::close(id);
                };
                let close_hides = self
                    .ui
                    .detached_windows
                    .iter()
                    .find(|w| w.id == model_id)
                    .is_some_and(|w| w.options.close_hides);
                if close_hides {
                    self.apply(LayoutOp::HideDetachedWindow { window_id: model_id })
                } else {
                    self.apply(LayoutOp::RemoveDetachedWindow { window_id: model_id })
                }
            }
            Message::WindowClosed(id) => {
                plugin_actions::release_plugin_focus(self, id);
                // 图片预览按其来源窗口呈现：窗口没了预览一并撤下
                if self.image_preview.as_ref().is_some_and(|p| p.window == id) {
                    self.image_preview = None;
                }
                // 系统文件拖入的悬停按窗口记账：关窗即摘掉，防心跳为已不存在的窗口常驻
                if self.os_drag == Some(id) {
                    self.os_drag = None;
                    table_actions::clear_image_drop(self);
                }
                // 表格画布尺寸按窗口记账：关窗即摘掉该窗视口与失效的交互原点
                if let Some(table) = self.table.as_mut() {
                    if table.view.canvas_viewport.is_some_and(|(window, _)| window == id) {
                        table.view.canvas_viewport = None;
                    }
                    if table.view.canvas_origin.is_some_and(|(origin, _)| origin == id) {
                        table.view.canvas_origin = None;
                    }
                }
                if self.main_id == Some(id) {
                    // 主窗关闭即退出：显式收尾插件运行时（停全部插件并结束托管进程树）
                    self.plugins.shutdown();
                    iced::exit()
                } else if self.plugin_windows.contains_key(&id) {
                    plugin_actions::on_plugin_window_closed(self, id)
                } else {
                    self.detached_os.remove(&id);
                    self.os_shown.remove(&id);
                    if self.focused_window == Some(id) {
                        self.focused_window = None;
                    }
                    // 光标记录随窗口消失；该窗在途悬停提示立即清除
                    // （cursors 缺失会让收起判定恒 false，提示与心跳订阅悬挂）
                    self.cursors.remove(&id);
                    if self.tooltip.as_ref().is_some_and(|(w, _, _, _, _, _)| *w == id) {
                        self.tooltip = None;
                    }
                    Task::none()
                }
            }
            Message::DetachedFocusLost(os_id) => {
                // 失焦期间系统不再投递鼠标释放：画布拖拽与表格中键平移必须就地收口
                canvas_actions::cancel_drag(self);
                if let Some(s) = self.table.as_mut() {
                    s.view.pan_drag = None;
                }
                plugin_actions::release_plugin_focus(self, os_id);
                // 插件窗口：声明 hide_on_blur 的隐藏（浮窗形态）
                if self.plugin_windows.contains_key(&os_id) {
                    return plugin_actions::on_plugin_window_blur(self, os_id);
                }
                let Some(model_id) = self.detached_os.get(&os_id).cloned() else {
                    return Task::none();
                };
                let hide = self
                    .ui
                    .detached_windows
                    .iter()
                    .find(|w| w.id == model_id)
                    .is_some_and(|w| w.options.hide_on_blur && !w.pinned && !w.hidden);
                if hide {
                    self.apply(LayoutOp::HideDetachedWindow { window_id: model_id })
                } else {
                    Task::none()
                }
            }
            Message::PositionKnown(id, pos) => {
                self.os_positions.insert(id, pos.unwrap_or(Point::ORIGIN));
                Task::none()
            }
            Message::WindowMoved(id, pos) => {
                self.os_positions.insert(id, pos);
                let Some(model_id) = self.detached_os.get(&id) else { return Task::none() };
                if let Some(w) = self.ui.detached_windows.iter_mut().find(|w| w.id == *model_id) {
                    w.bounds.x = pos.x as f64;
                    w.bounds.y = pos.y as f64;
                    self.schedule_persist();
                }
                Task::none()
            }
            Message::ScaleKnown(id, sf) => {
                self.window_scales.insert(id, sf);
                let Some(model_id) = self.detached_os.get(&id) else { return Task::none() };
                if let Some(w) = self.ui.detached_windows.iter_mut().find(|w| w.id == *model_id) {
                    if (w.bounds.scale - sf as f64).abs() > f64::EPSILON {
                        w.bounds.scale = sf as f64;
                        self.schedule_persist();
                    }
                }
                Task::none()
            }
            Message::WindowResized(id, size) => {
                if self.main_id == Some(id) {
                    self.main_size = size;
                } else if let Some(entry) = self.plugin_windows.get_mut(&id) {
                    // 插件窗口：记账里的尺寸随 OS 调整更新（`window.update` 只改一维时取它）
                    entry.size = size;
                } else {
                    // 撕裂窗口尺寸回写模型 bounds（OS 窗口事件 = bounds 唯一写者）
                    self.os_sizes.insert(id, size);
                    if let Some(model_id) = self.detached_os.get(&id) {
                        if let Some(w) =
                            self.ui.detached_windows.iter_mut().find(|w| w.id == *model_id)
                        {
                            w.bounds.width = size.width as f64;
                            w.bounds.height = size.height as f64;
                            self.schedule_persist();
                        }
                    }
                }
                Task::none()
            }
            Message::TitleBarPress(id) => {
                // 双击（判定窗口内同窗口两次空白按下）= 最大化切换；否则进入窗口拖拽
                let now = Instant::now();
                let double = self
                    .last_titlebar_press
                    .take_if(|(w, t)| {
                        *w == id
                            && now.duration_since(*t).as_millis() < ui::timing::DOUBLE_CLICK_MS
                    })
                    .is_some();
                self.last_titlebar_press = Some((id, now));
                if double {
                    window::toggle_maximize(id)
                } else {
                    window::drag(id)
                }
            }
            Message::WindowResizeStart(id, dir) => window::drag_resize(id, dir),
            Message::WindowMinimize(id) => window::minimize(id, true),
            Message::WindowMaximizeToggle(id) => window::toggle_maximize(id),
            Message::FullscreenToggle(id) => {
                window::mode(id).map(move |mode| Message::ApplyFullscreen(id, mode))
            }
            Message::ApplyFullscreen(id, mode) => window::set_mode(
                id,
                if mode == Mode::Fullscreen { Mode::Windowed } else { Mode::Fullscreen },
            ),
            Message::WindowFocused(id) => {
                self.focused_window = Some(id);
                // 外部程序替换图片后用户切回本应用：按指纹重载已换掉的句柄
                // （空间来源不在此列：没有本地文件可查，重取留给刷新钮）
                self.reload_changed_images(false)
            }
            _ => Task::none(),
        }
    }


}
