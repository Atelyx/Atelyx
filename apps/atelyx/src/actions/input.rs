//! 指针 / 拖拽 / 落盘输入。
use iced::{Point, Task};
use atelyx_core::{layout, vault};
use atelyx_core::layout::{LayoutOp, WindowBounds};
use crate::layout_view::{PopupState, UiMetrics, enumerate_dividers};
use crate::table_view::self as tv;
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::calendar_actions;
use crate::chat_actions;
use crate::layout_view;
use crate::open_route;
use crate::table_actions;
use crate::{App, DividerDrag, DragHover, DragSession, FileDrag, Message, NoteMode, PendingAfterFlush, PressSource, TabPress, clamp_split_pair, file_drop_check};

impl App {
    /// 全局输入：按下 / 光标移动 / 抬起（弹层、拖拽与悬停提示的会话源）与修饰键态。
    pub(crate) fn handle_input(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Press(id) => {
                // 焦点窗口跟踪（接管请求作用域 = 最近按压的窗口）
                self.focused_window = Some(id);
                let cursor = self.cursor_for(id);
                // 格式气泡可越出面板（窗口层覆盖）：命中其矩形即按表格面按压处理，
                // 表格键盘焦点与被压住面板的面板焦点都不外漂
                let table_bar_press = crate::table_view::format_bar_rect(self, id, layout_view::viewport_of(self, id))
                    .is_some_and(|rect| rect.contains(cursor));
                // 笔记面板内按压标志：同批 widget 消息（PressRelay）先行置位，此处一次性消费
                let note_press_inside = std::mem::take(&mut self.note_press_inside);
                // 选区右键菜单内按压（外点已在同批先行关闭弹层）：松手时保留选区
                self.selection_menu_press = self.popup.as_ref().is_some_and(|(w, open)| {
                    *w == id && matches!(open.state, PopupState::SelectionMenu { .. })
                });
                // 对话输入面外点失焦：同批输入部件按压（Focus 事件）先行置位
                let chat_press_inside = std::mem::take(&mut self.chat.press_inside);
                if self.chat.input.focused && !chat_press_inside {
                    self.chat.input.focused = false;
                }
                // 画布卡输入面同理：按压在卡输入面内（Focus 事件同批置位）保持焦点，否则失焦
                if let Some(s) = self.canvas.as_mut() {
                    let focused: Option<String> = s
                        .view
                        .card_chat
                        .iter()
                        .find(|(_, c)| c.draft.focused)
                        .map(|(id, _)| id.clone());
                    if let Some(id) = focused {
                        let inside = s
                            .view
                            .card_chat
                            .get_mut(&id)
                            .map(|c| std::mem::take(&mut c.press_inside))
                            .unwrap_or(false);
                        if !inside {
                            if let Some(c) = s.view.card_chat.get_mut(&id) {
                                c.draft.focused = false;
                            }
                        }
                    }
                }
                // 表格焦点：同批表格面按压（画布或菜单，widget 消息先行）已置 press_seen = 保持聚焦；
                // 否则本次按压在表格面之外 = 失焦（键盘分派随之让位）
                if let Some(s) = &mut self.table {
                    if s.view.press_seen || table_bar_press {
                        s.view.press_seen = false;
                    } else {
                        s.view.focused = false;
                    }
                }
                // 属性输入失焦即提交：同批属性面板按压（PressReporter）先行置位；
                // 面板内按压由控件自身动作先提交（切槽 / 删除等），此处只处理外点。
                // 须先于弹层早退消费：弹层开着时按压仍应结算属性输入
                let props_press_inside = std::mem::take(&mut self.props.press_inside);
                if self.props.editing.is_some() && !props_press_inside {
                    self.finish_props_edit();
                }
                // 弹层打开期间按压交由捕获层处理（外点关闭），不触发拖拽手势
                if self.popup.as_ref().is_some_and(|(w, _)| *w == id) {
                    return Task::none();
                }
                // 图片预览为整窗模态：按压由灯箱画布结算（缩放 / 平移 / 点外关闭），
                // 不触发笔记失焦、重命名提交与拖拽手势
                if self.image_preview.as_ref().is_some_and(|p| p.window == id) {
                    return Task::none();
                }
                // 笔记编辑档外点退出：按压未落在笔记面板内 = 回只读档（面板内含工具条 / 属性 / 反链；
                // 弹层打开期间由上方早退守卫豁免，源码档不参与）
                if self.note_mode == NoteMode::Edit && !note_press_inside {
                    self.enter_read_mode();
                }
                // 拖拽会话中收到新按压 = 释放事件丢失的兜底：按当前悬停落点收尾
                if self.drag.is_some() {
                    if let Some(d) = self.drag.take() {
                        let hover = self.drag_hover.take();
                        return self.resolve_drop(d, hover);
                    }
                    return Task::none();
                }
                if self.divider.is_some() {
                    return Task::none();
                }
                // 行内重命名失焦提交：按压不在输入行内 = 提交（Enter 同路径）；
                // 判定窗口 = 输入框所在窗口（标题就地改名可在撕裂窗口）。同步提交：
                // 同一按压随后可能触发新建/切标签，延迟提交会取到它们改写后的会话
                let rename_window = self.rename.as_ref().map(|r| r.window);
                if rename_window.is_some() {
                    if self.rename_press_inside {
                        self.rename_press_inside = false;
                    } else if rename_window == Some(id) {
                        return self.update(Message::LayoutRenameCommit);
                    }
                }
                // 日历日程标题编辑失焦提交：按压不在输入行内 = 提交（Enter 同路径；编辑会话至多一个）
                if self.calendar.edit.is_some() {
                    if self.calendar.press_inside {
                        self.calendar.press_inside = false;
                    } else {
                        return Task::perform(async {}, |_| {
                            Message::Calendar(calendar_actions::CalendarMsg::EditCommit)
                        });
                    }
                }
                // 表格编辑器失焦提交：按压不在编辑器浮层内 = 提交（同批 widget 消息已先置 editor_inside）
                if self.table.as_ref().is_some_and(|t| t.view.editing.is_some()) {
                    if self.table.as_ref().is_some_and(|t| t.view.editor_inside) {
                        if let Some(s) = &mut self.table {
                            s.view.editor_inside = false;
                        }
                    } else {
                        table_actions::commit_edit(self);
                    }
                }
                // 把手命中优先（主窗口）；否则记录按压起点（移动超阈值 = 拖标签手势）
                // 格式气泡可越出面板压住把手：命中气泡时不抢把手（按压交回气泡按钮）
                if self.main_id == Some(id) {
                    let tree = layout::active_layout(&self.ui).tree;
                    let hit = enumerate_dividers(&tree, self.content_area())
                        .into_iter()
                        .find(|d| !table_bar_press && d.rect.contains(cursor));
                    if let Some(d) = hit {
                        self.last_divider = Some((d.split_id.clone(), d.gap, d.horizontal));
                        self.divider = Some(DividerDrag {
                            split_id: d.split_id,
                            gap: d.gap,
                            horizontal: d.horizontal,
                            drag_start: if d.horizontal { cursor.x } else { cursor.y },
                            split_len: d.split_len,
                            sizes: d.sizes,
                        });
                        return Task::none();
                    }
                    // 面板聚焦：按压落进面板区 = 聚焦该面板（快捷键门控基准）
                    let zones = layout_view::panel_zones(self);
                    if let Some(zone) = zones.iter().find(|z| {
                        z.panel_id.is_some() && !table_bar_press && z.rect.contains(cursor)
                    }) {
                        let pid = zone.panel_id.clone().unwrap();
                        if self.ui.focused_panel_id.as_deref() != Some(pid.as_str()) {
                            self.ui.focused_panel_id = Some(pid);
                            self.schedule_persist();
                        }
                    }
                }
                self.press = Some((id, cursor));
                self.last_cursor_window = Some(id);
                Task::none()
            }
            Message::CursorLeft => {
                // 指针离开窗口：图片格落点提示不能留在屏幕上（回到画布由移动消息重新点亮）
                table_actions::clear_image_drop(self);
                Task::none()
            }
            Message::OsFileHovered { window, path } => {
                // 系统拖拽悬停只有路径：按系统光标点亮当前图片格落点（拖拽期间靠心跳刷新）
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                self.os_drag = name
                    .filter(|n| vault::image_ext_of(n).is_some())
                    .map(|_| window);
                if self.os_drag.is_some() {
                    table_actions::refresh_os_hover(self);
                } else {
                    table_actions::clear_image_drop(self);
                }
                Task::none()
            }
            Message::OsFilesLeft(window) => {
                if self.os_drag == Some(window) {
                    self.os_drag = None;
                    table_actions::clear_image_drop(self);
                }
                Task::none()
            }
            Message::OsFileDropped { window, path } => {
                self.os_drag = None;
                // 落在图片格 → 入库；其余走既有的对话面板附件路由
                if let Some(task) = table_actions::import_os_drop(self, window, &path) {
                    table_actions::clear_image_drop(self);
                    return task;
                }
                table_actions::clear_image_drop(self);
                chat_actions::update(self, chat_actions::ChatMsg::FileDropped { window, path })
            }
            Message::CursorMoved(id, pos) => {
                self.cursors.insert(id, pos);
                self.last_cursor_window = Some(id);
                // 文件树拖拽图片：图片格落点跟随光标（非拖拽 / 画布外即清空）
                table_actions::on_cursor_moved(self, id, pos);
                if self.divider.is_some() {
                    if self.main_id != Some(id) {
                        return Task::none();
                    }
                    let Some(d) = &mut self.divider else { return Task::none() };
                    let axis = if d.horizontal { pos.x } else { pos.y };
                    let sum: f64 = d.sizes.iter().sum();
                    let dfrac = ((axis - d.drag_start) as f64 / d.split_len as f64) * sum;
                    let s0 = d.sizes[d.gap] + dfrac;
                    let s1 = d.sizes[d.gap + 1] - dfrac;
                    // 双侧钳制 12%
                    let min = sum * UiMetrics::MIN_SPLIT_FRAC;
                    let (s0, s1) = clamp_split_pair(s0, s1, min);
                    let split_id = d.split_id.clone();
                    let mut sizes = d.sizes.clone();
                    sizes[d.gap] = s0;
                    sizes[d.gap + 1] = s1;
                    return self.apply(LayoutOp::SetLayoutSizes { split_id, sizes });
                }
                // 拖拽候选转正：标签按钮自证命中的候选 + 移动超阈值
                // （候选在转正前保留，小于阈值的移动不消费）
                if let Some(fp) = self.file_press.take() {
                    let moved = self.press.as_ref().is_some_and(|(w, p)| {
                        *w == fp.window && ((pos.x - p.x).abs() > 5.0 || (pos.y - p.y).abs() > 5.0)
                    });
                    // 按住候选期间弹层/重命名被打开 = 释放左键之外的交互，放弃起拖
                    if moved && self.popup.is_none() && self.rename.is_none() {
                        let label = fp.rel.rsplit('/').next().unwrap_or(&fp.rel).to_string();
                        let current = self
                            .os_positions
                            .get(&id)
                            .map(|w| Point::new(w.x + pos.x, w.y + pos.y))
                            .unwrap_or(Point::new(0.0, 0.0));
                        self.file_drag = Some(FileDrag {
                            from: fp.rel,
                            is_dir: fp.is_dir,
                            label,
                            current,
                            cursor_window: id,
                            reject: None,
                            spring: None,
                            hover: None,
                        });
                        self.file_drag_target = None;
                        return Task::none();
                    }
                    self.file_press = Some(fp);
                }
                let moved = self
                    .tab_press
                    .as_ref()
                    .zip(self.press.as_ref())
                    .is_some_and(|(tp, (w, p))| {
                        *w == tp.window && ((pos.x - p.x).abs() > 5.0 || (pos.y - p.y).abs() > 5.0)
                    });
                if moved {
                    if let Some(tp) = self.tab_press.take() {
                        return self.start_drag_from_press(tp);
                    }
                }
                if self.file_drag.is_some() {
                    if let Some(d) = self.file_drag.as_mut() {
                        d.cursor_window = id;
                        if let Some(wpos) = self.os_positions.get(&id) {
                            d.current = Point::new(wpos.x + pos.x, wpos.y + pos.y);
                        }
                    }
                    return Task::none();
                }
                if self.drag.is_some() {
                    if let Some(wpos) = self.os_positions.get(&id) {
                        let global = Point::new(wpos.x + pos.x, wpos.y + pos.y);
                        let is_layout_drag = self
                            .drag
                            .as_ref()
                            .is_some_and(|d| d.from_panel.is_none() && d.from_detached.is_none());
                        if let Some(d) = self.drag.as_mut() {
                            d.current = global;
                            d.cursor_window = id;
                        }
                        // 布局 tab 拖拽只在标题栏条带内落位（插入位标由视图按同一算法渲染），
                        // 面板 / 撕裂窗口的落点指示不参与
                        if is_layout_drag {
                            self.drag_hover = None;
                        } else {
                            let zones = layout_view::panel_zones(self);
                            self.drag_hover = zones
                                .iter()
                                .find(|z| z.rect.contains(global))
                                .map(|zone| DragHover {
                                    // 撕裂窗口无面板树：整体 = 加标签 / 头部 = 排序两态（无边缘分割）
                                    kind: match layout_view::drop_zone_at(zone, global) {
                                        layout_view::DropZone::Tab => layout_view::DropZone::Tab,
                                        _ if zone.detached_id.is_some() => layout_view::DropZone::Center,
                                        kind => kind,
                                    },
                                    zone: zone.clone(),
                                });
                        }
                    }
                    return Task::none();
                }
                // 无拖拽候选的普通按压：超阈值仅清除按压基准（无手势）
                if let Some((press_win, press_pos)) = self.press {
                    if press_win == id
                        && ((pos.x - press_pos.x).abs() > 5.0 || (pos.y - press_pos.y).abs() > 5.0)
                    {
                        self.press = None;
                    }
                }
                Task::none()
            }
            Message::Release => {
                // 日历热力图拖拽：松手按位移方向翻月。
                calendar_actions::finish_heat_drag(self);
                // 选区：拖选在途 → 松手收口并保留；按压落在选区菜单内 → 保留（复制在释放时
                // 才回发）；其余 = 按压在正文外 → 清空。
                let keep = std::mem::take(&mut self.selection_menu_press);
                if let Some(sel) = self.note_selection.as_mut() {
                    if sel.dragging {
                        sel.dragging = false;
                    } else if !keep {
                        self.note_selection = None;
                    }
                }
                if let Some(sel) = self.chat.selection.as_mut() {
                    if sel.dragging {
                        sel.dragging = false;
                    } else if !keep {
                        self.chat.selection = None;
                    }
                }
                self.press = None;
                self.tab_press = None;
                self.file_press = None;
                // 表格手势悬挂清理：松手在画布外时画布收不到 Release（按压会话作废，
                // 防下一次无关移动触发幽灵灯箱/翻页/框选；画布内松手已在同批先行消费）
                if let Some(s) = self.table.as_mut() {
                    s.view.press = None;
                    s.view.pan_drag = None;
                    s.view.swipe = None;
                    s.view.img_drag = None;
                    s.view.reorder = None;
                    s.view.col_drag = None;
                    s.view.row_drag = None;
                    // 灯箱拖动同理：松手落在预览层外时拖动会话不得悬挂
                    if let Some(lb) = s.view.lightbox.as_mut() {
                        lb.view.drag = None;
                    }
                }
                // 文件图片预览的拖动同样按整窗结算：松手在窗口外时不得残留拖动态
                if let Some(p) = self.image_preview.as_mut() {
                    p.view.drag = None;
                }
                let image_drop = self.table.as_mut().and_then(|s| s.view.image_drop.take());
                if let Some(d) = self.file_drag.take() {
                    return self.resolve_file_drop(d, image_drop);
                }
                if self.divider.take().is_some() {
                    return Task::none();
                }
                let Some(d) = self.drag.take() else {
                    self.drag_hover = None;
                    return Task::none();
                };
                let hover = self.drag_hover.take();
                self.resolve_drop(d, hover)
            }
            Message::ModsChanged(m) => {
                self.mods = m;
                Task::none()
            }
            _ => Task::none(),
        }
    }


    /// 拖拽候选转正：候选由标签按钮按下时自证命中，此处只补齐标签信息并校验锁定
    /// （锁定禁拖；布局 tab 主页固定不可拖在候选入口已挡）。
    fn start_drag_from_press(&mut self, tp: TabPress) -> Task<Message> {
        let wpos = self.os_positions.get(&tp.window).copied();
        let press_global = match (&self.press, wpos) {
            (Some((w, p)), Some(wpos)) if *w == tp.window => {
                Point::new(wpos.x + p.x, wpos.y + p.y)
            }
            _ => return Task::none(),
        };
        let drag = match tp.source {
            PressSource::Panel { panel_id, tab_id } => {
                if self.tab_locked(&tab_id, Some(&panel_id), None) {
                    return Task::none();
                }
                let Some((view, label)) = self
                    .active_tree()
                    .and_then(|tree| layout::find_tab_in_tree(&tree, &tab_id))
                    .map(|(_, t)| (t.view.clone(), layout_view::tab_label(self, &t)))
                else {
                    return Task::none();
                };
                DragSession {
                    tab_id,
                    view,
                    label,
                    from_panel: Some(panel_id),
                    from_detached: None,
                    layout_from: 0,
                    from_docs: false,
                    current: press_global,
                    cursor_window: tp.window,
                }
            }
            PressSource::Primary { panel_id, instance_id } => {
                let Some(item) = self.open_files.get(&instance_id) else {
                    return Task::none();
                };
                let view = open_route::view_of_kind(&item.kind).to_string();
                let label = atelyx_core::vault::file_label(&item.path).to_string();
                DragSession {
                    tab_id: instance_id,
                    view,
                    label,
                    from_panel: Some(panel_id),
                    from_detached: None,
                    layout_from: 0,
                    from_docs: true,
                    current: press_global,
                    cursor_window: tp.window,
                }
            }
            PressSource::Detached { window_id, tab_id } => {
                let locked = self
                    .ui
                    .detached_windows
                    .iter()
                    .find(|w| w.id == window_id)
                    .and_then(|w| w.tabs.iter().find(|t| t.id == tab_id))
                    .is_some_and(|t| t.locked);
                if locked {
                    return Task::none();
                }
                let Some((view, label)) = self
                    .ui
                    .detached_windows
                    .iter()
                    .find(|w| w.id == window_id)
                    .and_then(|w| w.tabs.iter().find(|t| t.id == tab_id))
                    .map(|t| (t.view.clone(), layout_view::tab_label(self, t)))
                else {
                    return Task::none();
                };
                DragSession {
                    tab_id,
                    view,
                    label,
                    from_panel: None,
                    from_detached: Some(window_id),
                    layout_from: 0,
                    from_docs: false,
                    current: press_global,
                    cursor_window: tp.window,
                }
            }
            PressSource::Layout { layout_id, name } => {
                // 合成序（主页 = 0 不参与拖拽；入口已挡）；tabs 已含主页占 0 位
                let (_, tabs) = layout_view::titlebar_tab_strip(self);
                let from_index = tabs
                    .iter()
                    .position(|(id, _, _)| id == &layout_id)
                    .unwrap_or(0);
                if from_index == 0 {
                    return Task::none();
                }
                DragSession {
                    tab_id: layout_id,
                    view: String::new(),
                    label: name,
                    from_panel: None,
                    from_detached: None,
                    layout_from: from_index,
                    from_docs: false,
                    current: press_global,
                    cursor_window: tp.window,
                }
            }
        };
        self.drag = Some(drag);
        self.drag_hover = None;
        Task::none()
    }


    /// 主面板投影标签拖动 = 重排集合：标签条第 n 位 = 插到集合第 n 项之前（集合顺序即标签顺序）。
    pub(crate) fn reorder_projection(&mut self, id: &str, strip_index: usize) -> Task<Message> {
        let Some(from) = self.open_files.items().iter().position(|d| d.id == id) else {
            return Task::none();
        };
        // 落回自己原位两侧都不动（集合顺序即呈现顺序）
        if strip_index == from || strip_index == from + 1 {
            return Task::none();
        }
        self.open_files.reorder(id, strip_index);
        Task::none()
    }


    /// 标签是否锁定（主窗口树面板 / 撕裂窗口两处查找）。
    fn tab_locked(&self, tab_id: &str, panel_id: Option<&str>, detached_id: Option<&str>) -> bool {
        if let Some(pid) = panel_id {
            return self
                .active_tree()
                .and_then(|tree| layout::find_tab_in_tree(&tree, tab_id))
                .is_some_and(|(src, t)| src == pid && t.locked);
        }
        if let Some(mid) = detached_id {
            return self
                .ui
                .detached_windows
                .iter()
                .find(|w| w.id == mid)
                .and_then(|w| w.tabs.iter().find(|t| t.id == tab_id))
                .is_some_and(|t| t.locked);
        }
        false
    }


    /// 释放落点解析：布局 tab = 排序；同容器标签条 = 重排序、跨容器 = 移动/停靠、
    /// 四边缘 = 分割落点、桌面 = 撕出新窗口。
    fn resolve_drop(&mut self, d: DragSession, hover: Option<DragHover>) -> Task<Message> {
        // 布局 tab 拖拽（无来源面板）：落回标题栏 tab 条 = 排序，其余取消
        // （titlebar_tab_insert 返回主窗口本地坐标下的插入位，光标须换算回本地）
        if d.from_panel.is_none() && d.from_detached.is_none() {
            if let Some(main_id) = self.main_id {
                if let Some(wpos) = self.os_positions.get(&main_id) {
                    let local = Point::new(d.current.x - wpos.x, d.current.y - wpos.y);
                    if let Some(insert) = layout_view::titlebar_tab_insert(self, local) {
                        return Task::done(Message::LayoutDropped(d.layout_from, insert));
                    }
                }
            }
            return Task::none();
        }
        let Some(h) = hover else {
            // 内置文档只在主窗口承载：拖出窗口不放行（撕出新窗口只接工具视图）。
            // 主要面板投影标签都是文档视图，由这一条覆盖。
            if layout::is_builtin_doc_view(&d.view) {
                self.notify(NoticeLevel::Info, i18n::t("文档只能留在主窗口内"));
                return Task::none();
            }
            let bounds = WindowBounds {
                x: d.current.x as f64,
                y: d.current.y as f64,
                width: 420.0,
                height: 560.0,
                scale: 0.0,
            };
            return match (&d.from_panel, &d.from_detached) {
                (Some(panel_id), _) => self.apply(LayoutOp::TearOff {
                    panel_id: panel_id.clone(),
                    tab_id: d.tab_id,
                    bounds,
                }),
                (None, Some(window_id)) => self.apply(LayoutOp::TearOffFromDetached {
                    window_id: window_id.clone(),
                    tab_id: d.tab_id,
                    bounds,
                }),
                _ => Task::none(),
            };
        };
        let scroll_x = h
            .zone
            .panel_id
            .as_deref()
            .and_then(|pid| self.panel_tab_scroll_x.get(pid).copied())
            .unwrap_or(0.0);
        let index = (h.kind == layout_view::DropZone::Tab)
            .then(|| layout_view::tab_index_at(&h.zone, d.current.x, scroll_x));
        // 内置文档只在主窗口承载（撕裂窗口按活动会话渲染，标签会显示成别的文件）
        if h.zone.detached_id.is_some() && layout::is_builtin_doc_view(&d.view) {
            self.notify(NoticeLevel::Info, i18n::t("文档只能留在主窗口内"));
            return Task::none();
        }
        // 主面板投影标签：拖动只重排集合（不换布局、不产生副本），丢到别处说明原因
        if d.from_docs {
            let primary = layout::primary_panel_of_active(&self.ui).map(str::to_string);
            if h.kind == layout_view::DropZone::Tab
                && h.zone.panel_id.as_deref() == primary.as_deref()
            {
                if let Some(to_index) = index {
                    return self.reorder_projection(&d.tab_id, to_index);
                }
            }
            self.notify(NoticeLevel::Info, i18n::t("主面板标签是打开文件集合的投影，只在标签条内调整顺序"));
            return Task::none();
        }
        // 四边缘 = 分割落点（仅主窗口面板；撕裂窗口整体 = 加标签）
        if h.zone.panel_id.is_some()
            && matches!(
                h.kind,
                layout_view::DropZone::Left
                    | layout_view::DropZone::Right
                    | layout_view::DropZone::Top
                    | layout_view::DropZone::Bottom
            )
        {
            let direction = if matches!(h.kind, layout_view::DropZone::Left | layout_view::DropZone::Right) {
                "horizontal"
            } else {
                "vertical"
            }
            .to_string();
            let position = matches!(h.kind, layout_view::DropZone::Right | layout_view::DropZone::Bottom)
                .then(|| "after".to_string())
                .or_else(|| Some("before".to_string()));
            let target = h.zone.panel_id.clone().unwrap();
            // 分割出新面板 → 标签移入（返回值携带新面板 id；调和任务串接）
            let (task, result) = self.apply_op(LayoutOp::SplitPanel {
                panel_id: target,
                direction,
                position,
            });
            if let Some(new_panel) = result.split_panel_id {
                return task.chain(self.move_tab_into(d, new_panel, None));
            }
            return task;
        }
        // 同主窗口面板：标签条 = 重排序，面板体 = 取消
        if h.zone.panel_id.is_some() && h.zone.panel_id == d.from_panel {
            if let (Some(panel_id), Some(to_index)) = (d.from_panel, index) {
                return self.apply(LayoutOp::MoveTabWithin {
                    panel_id,
                    tab_id: d.tab_id,
                    to_index,
                });
            }
            return Task::none();
        }
        // 同撕裂窗口：标签条 = 组内排序，面板体 = 取消
        if h.zone.detached_id.is_some() && h.zone.detached_id == d.from_detached {
            if let (Some(window_id), Some(to_index)) = (d.from_detached, index) {
                return self.apply(LayoutOp::DetachedMoveTab {
                    window_id,
                    tab_id: d.tab_id,
                    to_index,
                });
            }
            return Task::none();
        }
        // 跨容器
        if let Some(to_panel) = h.zone.panel_id {
            return self.move_tab_into(d, to_panel, index);
        }
        if let Some(window_id) = h.zone.detached_id {
            return self.apply(LayoutOp::DockIntoDetached {
                window_id,
                tab_id: d.tab_id,
                index,
            });
        }
        Task::none()
    }


    /// 把拖拽标签移入目标面板（来源主面板 / 撕裂窗口两路）。
    fn move_tab_into(
        &mut self,
        d: DragSession,
        to_panel: String,
        index: Option<usize>,
    ) -> Task<Message> {
        // 主要面板装的是集合投影：标签拖不进去，说清原因而不是静默忽略
        if layout::primary_panel_of_active(&self.ui) == Some(to_panel.as_str()) {
            self.notify(
                NoticeLevel::Info,
                "主面板只接文档，请先取消主面板再移入",
            );
            return Task::none();
        }
        if let Some(from_panel_id) = d.from_panel {
            return self.apply(LayoutOp::MoveTabBetween {
                from_panel_id,
                to_panel_id: to_panel,
                tab_id: d.tab_id,
                index,
            });
        }
        if d.from_detached.is_some() {
            // 来源撕裂窗口条目由 op 内部拖空自动移除（reconcile 随即回收 OS 窗口）
            return self.apply(LayoutOp::DockIntoPanel {
                panel_id: to_panel,
                tab_id: d.tab_id,
                index,
            });
        }
        Task::none()
    }


    /// 拖拽释放落点 → 移动（挂起输入先落盘：引用同步会代写打开中的笔记，防回写覆盖）。
    /// 图片文件落在图片格 = 读源字节入库（不走目录移动）。
    fn resolve_file_drop(
        &mut self,
        d: FileDrag,
        image_drop: Option<tv::ImageDropTarget>,
    ) -> Task<Message> {
        if let Some(target) = image_drop {
            let valid = target.window == d.cursor_window
                && self.table.as_ref().is_some_and(|s| {
                    s.cell_index(&target.row_id, &target.field_id).is_some_and(|(_, c)| {
                        s.data.fields[c].field_type == "image"
                    })
                });
            if valid {
                // 上一轮目录悬停不能留给下一次拖拽（图像入库不走目录移动）
                self.file_drag_target = None;
                return table_actions::import_dragged_image(self, &target, &d.from);
            }
        }
        let Some(target_dir) = self.file_drag_target.take() else { return Task::none() };
        // 释放前按同一判据复核：视图重建滞后可能让落点停在不可放的位置
        if file_drop_check(&d.from, d.is_dir, &target_dir, true).is_err() {
            return Task::none();
        }
        self.gate(PendingAfterFlush::MoveEntry {
            from: d.from,
            is_dir: d.is_dir,
            to_dir: target_dir,
        })
    }


}
