//! 面板 / 标签 / 场景布局。
use std::time::Instant;
use iced::{Task};
use atelyx_core::{layout, vault};
use atelyx_core::layout::LayoutOp;
use crate::layout_view::{RenameTarget, UiMetrics, enumerate_dividers, panel_tab_ids_in};
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::calendar_actions;
use crate::layout_view;
use crate::plugin_actions;
use crate::recent_view;
use crate::repohistory_view;
use crate::space_actions;
use crate::ui;
use crate::{App, Message, NoteMode, PendingAfterFlush, PressSource, TabPress, clamp_split_pair, rename_focus_task, ui_state_path};

impl App {
    /// 布局层：面板标签与撕裂窗口、布局/场景增删改、分割把手、落盘回执与落点拖放。
    pub(crate) fn handle_layout(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::PanelTab(panel_id, tab_id) => {
                // 拖拽会话结束的按钮释放不触发激活
                if self.drag.is_some() {
                    return Task::none();
                }
                self.apply(LayoutOp::SetActive { panel_id, tab_id })
            }
            Message::PanelAddView { panel_id, view } => {
                self.apply(LayoutOp::AddView { panel_id, view })
            }
            Message::SetTabView { panel_id, tab_id, view } => {
                self.apply(LayoutOp::SetTabView { panel_id, tab_id, view })
            }
            Message::DetachedSetTabView { window_id, tab_id, view } => {
                self.apply(LayoutOp::DetachedSetTabView { window_id, tab_id, view })
            }
            // × = 关文件留标签：摘下对应视图的文件回到未打开态（tab 不动）
            Message::PanelTabFileClose(kind) | Message::DetachedTabFileClose(kind) => {
                self.gate(PendingAfterFlush::CloseFileTab(kind))
            }
            Message::DocInstanceActivate(id) => self.gate(PendingAfterFlush::ActivateInstance(id)),
            Message::DocInstanceClose(id) => self.gate(PendingAfterFlush::CloseFileInstance(id)),
            Message::SlotFileSet { panel_id, tab_id, path } => {
                self.gate(PendingAfterFlush::SlotFileSet { panel_id, tab_id, path })
            }
            Message::PrimaryPanelSet(panel_id) => self.gate(PendingAfterFlush::SetPrimaryPanel(panel_id)),
            Message::PrimaryPanelClear(panel_id) => self.gate(PendingAfterFlush::ClearPrimaryPanel(panel_id)),
            Message::PanelTabPress { panel_id, tab_id } => {
                self.tab_press = Some(TabPress {
                    window: self.main_id.unwrap_or(iced::window::Id::unique()),
                    source: PressSource::Panel { panel_id, tab_id },
                });
                Task::none()
            }
            Message::DocTabPress { panel_id, instance_id } => {
                self.tab_press = Some(TabPress {
                    window: self.main_id.unwrap_or(iced::window::Id::unique()),
                    source: PressSource::Primary { panel_id, instance_id },
                });
                Task::none()
            }
            Message::DetachedTabPress { window_id, tab_id } => {
                self.tab_press = Some(TabPress {
                    window: self
                        .detached_os
                        .iter()
                        .find(|(_, mid)| **mid == window_id)
                        .map(|(os, _)| *os)
                        .unwrap_or(iced::window::Id::unique()),
                    source: PressSource::Detached { window_id, tab_id },
                });
                Task::none()
            }
            Message::LayoutTabPress { layout_id, name } => {
                // 双击改名：同 tab 两次按下间隔在判定窗口内（标题栏空白双击同口径）；
                // 这次按压随后会作为全局 Press 到达，由 begin_layout_rename 置行内按压吞掉
                if self.drag.is_none() {
                    let now = Instant::now();
                    let double = self
                        .layout_tab_last_press
                        .take_if(|(id, t)| {
                            id == &layout_id
                                && now.duration_since(*t).as_millis() < ui::timing::DOUBLE_CLICK_MS
                        })
                        .is_some();
                    if double {
                        self.layout_tab_last_press = None;
                        return self.begin_layout_rename(layout_id, true);
                    }
                    self.layout_tab_last_press = Some((layout_id.clone(), now));
                }
                // 该 tab 改名在途：按压（含输入框上的拖选）不得转成拖标签手势
                if self
                    .rename
                    .as_ref()
                    .is_some_and(|r| r.target == RenameTarget::Layout(layout_id.clone()))
                {
                    return Task::none();
                }
                self.tab_press = Some(TabPress {
                    window: self.main_id.unwrap_or(iced::window::Id::unique()),
                    source: PressSource::Layout { layout_id, name },
                });
                Task::none()
            }
            Message::PanelTabClose(panel_id, tab_id) => {
                self.apply(LayoutOp::CloseTab { panel_id, tab_id })
            }
            // 整块锁定：面板全部标签统一值，切换基准 = 是否已全部锁定
            Message::PanelTabLock(panel_id) => {
                let tab_ids = self
                    .active_tree()
                    .map(|tree| panel_tab_ids_in(&tree, &panel_id))
                    .unwrap_or_default();
                let locked = self.active_tree().is_some_and(|tree| {
                    panel_tab_ids_in(&tree, &panel_id).iter().all(|id| {
                        layout::find_tab_in_tree(&tree, id).is_some_and(|(_, t)| t.locked)
                    })
                });
                let mut task = Task::none();
                for id in tab_ids {
                    task = task.chain(self.apply(LayoutOp::SetLocked {
                        panel_id: panel_id.clone(),
                        tab_id: id,
                        locked: !locked,
                    }));
                }
                task
            }
            Message::PanelSplit(panel_id, direction) => self.apply(LayoutOp::SplitPanel {
                panel_id,
                direction,
                position: Some("after".into()),
            }),
            Message::PanelClose(panel_id) => self.apply(LayoutOp::ClosePanel { panel_id }),
            Message::DetachedTab(window_id, tab_id) => {
                if self.drag.is_some() {
                    return Task::none();
                }
                self.apply(LayoutOp::DetachedSetActive { window_id, tab_id })
            }
            Message::DetachedTabClose(window_id, tab_id) => {
                self.apply(LayoutOp::DetachedCloseTab { window_id, tab_id })
            }
            Message::DetachedTabLock(window_id) => {
                let locked = self
                    .ui
                    .detached_windows
                    .iter()
                    .find(|w| w.id == window_id)
                    .map(|w| w.tabs.iter().all(|t| t.locked))
                    .unwrap_or(false);
                let tab_ids = self
                    .ui
                    .detached_windows
                    .iter()
                    .find(|w| w.id == window_id)
                    .map(|w| w.tabs.iter().map(|t| t.id.clone()).collect::<Vec<_>>())
                    .unwrap_or_default();
                let mut task = Task::none();
                for id in tab_ids {
                    task = task.chain(self.apply(LayoutOp::DetachedSetLocked {
                        window_id: window_id.clone(),
                        tab_id: id,
                        locked: !locked,
                    }));
                }
                task
            }
            Message::DetachedDockBack(window_id) => {
                let Some(tab_id) = self
                    .ui
                    .detached_windows
                    .iter()
                    .find(|w| w.id == window_id)
                    .and_then(|w| w.active_tab_id.clone())
                else {
                    return Task::none();
                };
                let Some(tree) = self.active_tree() else { return Task::none() };
                let mut panels = Vec::new();
                layout::collect_panels(&tree, &mut panels);
                let Some(panel_id) = panels.first().map(|p| p.node_id().to_string()) else {
                    self.notify(NoticeLevel::Warning, i18n::t("当前布局无面板，先分割出面板"));
                    return Task::none();
                };
                self.apply(LayoutOp::DockIntoPanel { panel_id, tab_id, index: None })
            }
            Message::DetachedPin(window_id) => {
                let pinned = self
                    .ui
                    .detached_windows
                    .iter()
                    .find(|w| w.id == window_id)
                    .is_some_and(|w| w.pinned);
                self.apply(LayoutOp::SetDetachedWindowPinned { window_id, pinned: !pinned })
            }
            Message::LayoutActivate(id) => {
                // 布局 tab 拖拽会话中的按钮释放不触发激活（拖拽结束时按钮仍在光标下）
                if self.drag.is_some() {
                    return Task::none();
                }
                self.apply(LayoutOp::ActivateLayout { id })
            }
            Message::LayoutNew => {
                let task = self.apply(LayoutOp::AddLayout);
                // 新建即命名：生成「布局 N」后直接进入编辑，名字全选可整体替换
                let Some(id) = self.ui.active_layout_id.clone() else { return task };
                if id == layout::HOME_LAYOUT_ID {
                    return task;
                }
                let Some(name) = self
                    .active_scene()
                    .and_then(|s| s.layouts.iter().find(|l| l.id == id))
                    .map(|l| l.name.clone())
                else {
                    return task;
                };
                self.rename = Some(self.rename_state(RenameTarget::Layout(id), name));
                task.chain(rename_focus_task())
            }
            Message::LayoutRenameStart(id) => self.begin_layout_rename(id, false),
            Message::LayoutRenameInput(value) => {
                if let Some(r) = &mut self.rename {
                    r.value = value;
                }
                Task::none()
            }
            Message::LayoutRenameCommit => {
                let Some(r) = self.rename.take() else { return Task::none() };
                // 去重提醒条的渲染位置跟随改名发起处：标题发起 = 标题下方，否则文件树
                self.rename_origin_at_title = r.from_title;
                match r.target {
                    RenameTarget::Layout(id) => {
                        // 目标在编辑期间被删 = 静默退出（不能误报成空名）
                        let Some(current_name) = self
                            .active_scene()
                            .and_then(|s| s.layouts.iter().find(|l| l.id == id))
                            .map(|l| l.name.clone())
                        else {
                            return Task::none();
                        };
                        let Some(final_name) = self
                            .active_scene()
                            .and_then(|s| layout::renamed_layout_name(s, &id, &r.value))
                        else {
                            self.notify(NoticeLevel::Warning, i18n::t("布局名称不能为空"));
                            return Task::none();
                        };
                        // 名称未变 = 只退出编辑，不写盘
                        if current_name == final_name {
                            return Task::none();
                        }
                        if final_name != r.value.trim() {
                            self.notify(
                                NoticeLevel::Warning,
                                i18n::fmt("已有同名布局，已重命名为「{final_name}」", &[("final_name", &final_name.to_string())]),
                            );
                        }
                        self.apply(LayoutOp::RenameLayout { id, name: final_name })
                    }
                    RenameTarget::Scene(id) => self.apply(LayoutOp::RenameScene { id, name: r.value }),
                    RenameTarget::File(_) | RenameTarget::Folder(_) | RenameTarget::Draft { .. } => {
                        // 改名/移动一律过 gate：除「目标 = 打开中笔记」外，链接到该笔记的打开中笔记
                        // 也会被引用同步代写，挂起输入先落盘（gate 无脏时零成本直通）
                        self.gate(PendingAfterFlush::RenameFile(r))
                    }
                }
            }
            Message::LayoutDelete(id) => self.apply(LayoutOp::DeleteLayout { id }),
            Message::TabStripScrolled(strip, x) => {
                match strip {
                    Some(panel_id) => { self.panel_tab_scroll_x.insert(panel_id, x); }
                    None => self.titlebar_tab_scroll_x = x,
                }
                Task::none()
            }
            Message::LayoutDropped(from_index, insert_index) => {
                // 合成序（主页 0 + 场景内布局 1..）→ MoveLayout（先移除后插入）：
                // 插入位在原位之后时，移除使后续左移一位
                let to = if insert_index <= from_index { insert_index } else { insert_index - 1 };
                if to == 0 || to == from_index {
                    return Task::none();
                }
                self.apply(LayoutOp::MoveLayout { from_index, to_index: to })
            }
            Message::SceneActivate(id) => self.apply(LayoutOp::ActivateScene { id }),
            Message::SceneNew => self.apply(LayoutOp::AddScene),
            Message::SceneRenameStart(id) => {
                let name = self
                    .ui
                    .scenes
                    .iter()
                    .find(|s| s.id == id)
                    .map(|s| s.name.clone())
                    .unwrap_or_default();
                self.rename = Some(self.rename_state(RenameTarget::Scene(id), name));
                rename_focus_task()
            }
            Message::SceneRenameInput(value) => {
                if let Some(r) = &mut self.rename {
                    r.value = value;
                }
                Task::none()
            }
            Message::SceneDelete(id) => {
                // 弹层内已就地确认；apply 统一收弹层
                self.apply(LayoutOp::DeleteScene { id })
            }
            Message::PersistTick => {
                // 主页面板懒加载搭载：历史面板缓存失效时聚合，最近打开条目按节流校验存在性
                let lazy = repohistory_view::tick(self)
                    .chain(recent_view::tick(self))
                    .chain(calendar_actions::tick(self))
                    .chain(space_actions::members_tick(self))
                    // 面挂载变化与界面图片按需载入的兜底：这两件事都不发事件
                    .chain(plugin_actions::refresh_frames(self));
                if !self.persist_dirty {
                    return lazy;
                }
                self.persist_dirty = false;
                let Some(path) = ui_state_path() else { return lazy };
                match serde_json::to_string(&self.ui) {
                    Ok(json) => Task::perform(
                        async move { vault::atomic_write(&path, &json) },
                        Message::PersistDone,
                    )
                    .chain(lazy),
                    Err(e) => {
                        self.notify(NoticeLevel::Error, i18n::fmt("布局序列化失败：{e}", &[("e", &e.to_string())]));
                        lazy
                    }
                }
            }
            Message::PersistDone(Ok(())) => Task::none(),
            Message::PersistDone(Err(e)) => {
                // 写盘失败回到脏态，下个周期重试
                self.persist_dirty = true;
                self.notify(NoticeLevel::Error, i18n::fmt("布局落盘失败：{e}", &[("e", &e.to_string())]));
                Task::none()
            }
            Message::SceneDeleteAsk(id) => {
                // 进入场景删除确认 pane（弹层内二段确认）
                self.popup_pane = 1;
                if let Some((_, open)) = &mut self.popup {
                    if let layout_view::PopupState::SceneSelector { confirm } = &mut open.state {
                        *confirm = Some(id);
                    }
                }
                Task::none()
            }
            Message::DividerAdjust(horizontal, positive) => {
                // 键盘调整上次拖动过的把手（±2%，双侧钳 12%）；
                // 门控：编辑面聚焦 / 对话输入聚焦 / 源码档 / 行内重命名在途时方向键属文本操作，不调把手
                if self.edit.focused
                    || self.chat.input.focused
                    || self.note_mode == NoteMode::Source
                    || self.rename.is_some()
                    || self.popup.is_some()
                {
                    return Task::none();
                }
                let Some((split_id, gap, h)) = self.last_divider.clone() else {
                    return Task::none();
                };
                if h != horizontal {
                    return Task::none();
                }
                let Some(info) = enumerate_dividers(&layout::active_layout(&self.ui).tree, self.content_area())
                    .into_iter()
                    .find(|d| d.split_id == split_id && d.gap == gap)
                else {
                    return Task::none();
                };
                let sum: f64 = info.sizes.iter().sum();
                let step = sum * 0.02 * if positive { 1.0 } else { -1.0 };
                let mut sizes = info.sizes.clone();
                let s0 = sizes[gap] + step;
                let s1 = sizes[gap + 1] - step;
                let min = sum * UiMetrics::MIN_SPLIT_FRAC;
                let (s0, s1) = clamp_split_pair(s0, s1, min);
                sizes[gap] = s0;
                sizes[gap + 1] = s1;
                self.apply(LayoutOp::SetLayoutSizes { split_id, sizes })
            }
            _ => Task::none(),
        }
    }


    /// 进入布局改名会话：`from_press` = 由同一按压触发（tab 双击），
    /// 该按压随后的全局 Press 须按行内按压吞掉，否则会话刚建立就被失焦提交。
    fn begin_layout_rename(&mut self, id: String, from_press: bool) -> Task<Message> {
        if id == layout::HOME_LAYOUT_ID {
            return Task::none();
        }
        self.dismiss_popup();
        // 同一布局已在改名 = 双击落在输入框里，保留草稿不重置
        if self.rename.as_ref().is_some_and(|r| r.target == RenameTarget::Layout(id.clone())) {
            return Task::none();
        }
        // 另起改名：弹层内按压不触发失焦提交，先结算在途草稿，避免静默丢弃
        let commit = if self.rename.is_some() {
            self.update(Message::LayoutRenameCommit)
        } else {
            Task::none()
        };
        let Some(name) = self
            .active_scene()
            .and_then(|s| s.layouts.iter().find(|l| l.id == id))
            .map(|l| l.name.clone())
        else {
            return commit;
        };
        if from_press {
            self.rename_press_inside = true;
        }
        self.rename = Some(self.rename_state(RenameTarget::Layout(id), name));
        // 焦点先于结算任务：结算可能含等待落盘的 gate，不应延后输入聚焦
        rename_focus_task().chain(commit)
    }


}
