//! 多维表格视图：canvas 自绘主体（网格 / 文本 / 样式 / 图片 / 选中框 / 把手 / 虚拟窗口）、
//! 顶部工具条、编辑器浮层、格式气泡与灯箱。模型真源 = core `TableFile`；
//! 模型变换走 `table_ops` 纯函数，消息处理与保存链在 `table_actions`。

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use iced::widget::canvas::{self, Canvas, LineCap, LineDash, LineJoin, Path, Stroke};
use iced::widget::text_editor;
use iced::widget::{button, column, container, opaque, row, space};
use iced::{alignment, Color, Element, Length, Point, Rectangle, Size, Vector};

use crate::table_text::{measure_live_lines, TextLine, WrapCache, LINE_FACTOR};
use crate::ui::color_picker::parse_hex;
use crate::ui::controls;
use crate::ui::i18n;
use crate::ui::icon::polylines;
use crate::ui::palette as pal;
use crate::ui::popup;
use crate::ui::text;
use crate::ui::text::{ellipsize_estimated, estimate_char_width, estimate_width, greedy_wrap};
use crate::Message;

use atelyx_core::table_ops::{self, CellStyle, OptState, TableSelection};
use atelyx_core::vault::{TableField, TableFile, TableRow};

pub use atelyx_core::table_ops::TableSnapshot;

const GUTTER_W: f32 = 40.0;
const ADD_COL_W: f32 = 48.0;
const HEADER_H: f32 = 32.0;
const STATUS_H: f32 = 32.0;
const NEW_ROW_H: f32 = 32.0;
const TOOLBAR_H: f32 = 30.0;
/// 工具条视图下拉的触发器宽（固定宽防切视图时工具条跳动）。
const VIEW_TRIGGER_W: f32 = 120.0;
pub const MIN_ZOOM: f32 = 0.5;
pub const MAX_ZOOM: f32 = 2.0;

const CELL_PAD_X: f32 = 6.0;
const CELL_PAD_Y: f32 = 5.0;
fn cell_font() -> f32 {
    pal::fs_ui()
}
fn num_font() -> f32 {
    pal::fs_caption()
}
/// 单元格正文字体（样式族 + 粗斜体）：画布绘制、断行测量与编辑浮层同口径。
fn cell_text_font(st: &CellStyle) -> iced::Font {
    iced::Font {
        weight: if st.b { iced::font::Weight::Bold } else { iced::font::Weight::Normal },
        style: if st.i { iced::font::Style::Italic } else { iced::font::Style::Normal },
        ..style_font(st)
    }
}

/// 正文可用宽 = 格宽去掉左右内衬（行高、绘制与浮层的换行同式）。
fn wrap_width(cell_w: f32, zoom: f32) -> f32 {
    (cell_w - 2.0 * CELL_PAD_X * zoom).max(8.0)
}

const COL_HANDLE_W: f32 = 8.0;
/// 字段拖拽排序把手宽度（px，表头左缘；与行号列 grip 同形）。
const FIELD_GRIP_W: f32 = 16.0;
const ROW_HANDLE_H: f32 = 6.0;
/// 按压转框选 / 行拖拽排序的位移阈值（px）。
pub const DRAG_THRESHOLD: f32 = 5.0;
/// 撤销栈深度（快照式）。
pub const UNDO_DEPTH: usize = 50;
const FIELD_BTN_W: f32 = 18.0;
/// 行拖拽把手（grip）中线命中半径（px，随缩放）。
const GRIP_HIT_R: f32 = 9.0;
/// 滚轮一格的滚动距离（px；winit Lines 档换算）。
const WHEEL_LINE_PX: f32 = 40.0;
/// 格式气泡与选区的间距（px）。
const BAR_GAP: f32 = 4.0;
/// 格式气泡估宽余量（px）：估宽按平均字宽，长字体族名可能低估，余量保证钳位后行内仍不折字。
const BAR_W_MARGIN: f32 = 16.0;
/// 格式气泡几何：估宽估高算式与气泡构造共用同一口径，改尺寸须同步两处。
const BAR_PAD_X: f32 = 6.0;
const BAR_PAD_Y: f32 = 4.0;
const BAR_BTN_PAD_X: f32 = 6.0;
const BAR_BTN_PAD_Y: f32 = 3.0;
const BAR_ERASER_PAD_X: f32 = 5.0;
const BAR_SWATCH: f32 = 10.0;
const BAR_SWATCH_GAP: f32 = 3.0;
const BAR_ERASER_ICON: f32 = 13.0;
const BAR_DIVIDER_W: f32 = 1.0;
const BAR_ITEM_GAP: f32 = 4.0;
// SRT 字幕弹窗（导出 / 导入共用同一张卡）
const SRT_CARD_W: f32 = 460.0;
/// 字段标签列宽（px）：两行选择器左缘对齐。
const SRT_LABEL_W: f32 = 56.0;
/// 起始时间默认值（导出弹窗初值，同作输入框占位）。
const SRT_OFFSET_DEFAULT: &str = "00:00:00,000";
// 图片单元格
const IMAGE_CAROUSEL_H: f32 = 96.0;
const IMAGE_QUEUE_H: f32 = 36.0;
const IMAGE_THUMB: f32 = 28.0;
const IMAGE_GAP: f32 = 4.0;
const IMAGE_GRID_WIDE_MIN: f32 = 200.0;
const IMAGE_GRID_SINGLE_MAX: f32 = 160.0;
/// 队列条两端「还有图」叠层的背景不透明度 / 覆盖宽度占边界缩略图的比例。
const IMAGE_FADE_ALPHA: f32 = 0.72;
const IMAGE_FADE_FRAC: f32 = 0.55;
/// 长按进入拖动排序的等待时长（毫秒）。
pub const IMAGE_LONG_PRESS_MS: u128 = 400;
/// 长按激活前允许的位移（px；超过 = 取消按压）。
pub const IMAGE_PRESS_CANCEL: f32 = 6.0;
/// 滑动翻页阈值（px）。
pub const IMAGE_SWIPE_THRESHOLD: f32 = 48.0;
/// 两端阻尼回弹系数。
pub const IMAGE_EDGE_DAMPING: f32 = 0.35;
/// 单个图片文件导入上限（与服务端单文件写限额一致）。
pub const IMAGE_MAX_BYTES: usize = 50 * 1024 * 1024;
/// 加载失败后的重试间隔（固定间隔；仍在可见区时也按此间隔重试）。
pub const IMAGE_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
/// 灯箱原图读取的尝试次数上限（含首次）：用尽即停，只继续显示缩略图。
pub const LIGHTBOX_MAX_ATTEMPTS: u32 = 3;

/// 编辑器浮层的 widget id（挂焦点用）。
pub const CELL_EDITOR_ID: &str = "table-cell-editor";

/// 横向滚动条厚度（px；贴表格区底缘）。
pub const HSCROLLBAR_H: f32 = 8.0;
/// 竖向滚动条宽度（px；贴表格区右缘）。
pub const VSCROLLBAR_W: f32 = 8.0;

/// 远端选区描边宽度（px，随缩放）。
const REMOTE_BORDER_W: f32 = 1.5;

// ===== 会话状态 =====

/// 打开的表格会话（数据 + 保存基线 + 视图态）。
pub struct TableSession {
    /// 相对仓库根路径。
    pub file: String,
    pub data: TableFile,
    /// 落盘基线（上次保存成功时的字段/行快照；补丁 diff 源）。
    pub saved: TableFile,
    pub dirty: bool,
    pub save_error: Option<String>,
    /// 数据变更代：任何 data 变更自增（布局缓存失效判据）。
    pub version: u64,
    /// 保存在途守卫（按世代 + 文件分键）：同键在途时不并发提交，Flush 记账排队。
    pub save_inflight: SaveInflight,
    /// 上一笔失败记账时的数据版本：版本变了 = 退避回到首档（提示闸门只认错误摘要，不随内容重开）。
    save_retry_version: u64,
    /// 布局缓存缺失期间的兜底布局（按数据版本 + 缩放 + 列数复用）：
    /// 同帧内 `geo()` 与 `layout_positions()` 共用一份，不逐次重跑逐列自动计算。
    fallback_layout: RefCell<Option<std::sync::Arc<LayoutCache>>>,
    pub view: TableViewState,
}

impl TableSession {
    pub fn new(file: String, data: TableFile) -> Self {
        let mut s = Self {
            file,
            data,
            saved: TableFile {
                schema: String::new(),
                id: String::new(),
                title: String::new(),
                fields: vec![],
                rows: vec![],
                created_at: 0,
                updated_at: 0,
            },
            dirty: false,
            save_error: None,
            version: 1,
            save_inflight: SaveInflight::default(),
            save_retry_version: 0,
            fallback_layout: RefCell::new(None),
            view: TableViewState { zoom: 1.0, ..Default::default() },
        };
        s.saved = s.data.clone();
        s.rebuild_layout();
        s
    }

    /// 数据已变更：置脏 + 排自动保存 + 重建布局缓存；新变更作废重做栈。
    pub fn touch(&mut self) {
        self.touch_data_only();
        self.rebuild_layout();
    }

    /// 只登记数据变更（置脏 / 版本 / 作废重做），不重建布局。
    /// 调用方须在同一次变更里就地增量更新布局（失败回退 rebuild_layout），松手后再整表重建。
    pub fn touch_data_only(&mut self) {
        self.dirty = true;
        self.save_error = None;
        self.version += 1;
        self.view.redo.clear();
    }

    /// 内容在上一笔失败后变过：下一次失败的退避回到首档（提示闸门不随之重开）。
    pub fn failure_backoff_reset(&mut self) -> bool {
        let changed = self.save_retry_version != self.version;
        self.save_retry_version = self.version;
        changed
    }

    /// 落盘成功：失败序列结束，之后再次失败按首档退避。
    pub fn clear_save_failure(&mut self) {
        self.save_retry_version = self.version;
    }

    /// 兜底布局是否已对不上当前数据 / 缩放 / 列数。
    fn fallback_stale(&self) -> bool {
        self.fallback_layout.borrow().as_ref().is_none_or(|cache| {
            cache.version != self.version
                || cache.zoom != self.view.zoom
                || cache.calc.len() != self.data.fields.len()
        })
    }

    /// 布局重建（数据版本或 zoom 变化时调用；zoom 变更后由调用方补调）。
    pub fn rebuild_layout(&mut self) {
        self.view.layout_epoch = self.view.layout_epoch.wrapping_add(1);
        // 正式缓存建起来了，兜底值随之作废（它只是缓存缺失窗口内的替身）
        self.fallback_layout.get_mut().take();
        // 行段缓存随布局滚动：收口时丢掉本轮没再用到的旧键
        let wrap = self.view.layout.take().map(|cache| cache.wrap).unwrap_or_default();
        self.view.layout = Some(self.build_layout(wrap, true));
        self.refresh_ai_state();
    }

    /// 按当前数据与缩放构建一份布局缓存。`measure = false` 时不实测行段（断行按字符估算），
    /// 供读路径在会话缓存被临时取走时兜底：实测要拿全局字体系统的写锁，绘制通道内不可重入。
    fn build_layout(&self, mut wrap: WrapCache, measure: bool) -> LayoutCache {
        let zoom = self.view.zoom;
        let data = &self.data;
        let col_w: Vec<f32> = data
            .fields
            .iter()
            .map(|f| f.width.unwrap_or_else(|| table_ops::field_default_width(&f.name)) as f32 * zoom)
            .collect();
        // 内容坐标原点 = 行号列右缘（content_x/cell_rect 的 gutter 偏移已承担这层平移）
        let mut col_x = Vec::with_capacity(col_w.len() + 1);
        let mut x = 0.0f32;
        for w in &col_w {
            col_x.push(x);
            x += w;
        }
        col_x.push(x);
        let total_w = x + ADD_COL_W * zoom;

        // 不实测的一轮（读路径兜底）不开 pass：否则收口会把上一轮实测的行段全丢掉
        if measure {
            wrap.begin_pass();
        }
        // 列宽拖拽在途：该列换行宽每帧都变，实测会把每次指针移动变成整表重排。
        // 这列本轮不实测（定高与绘制同走字符估算），松手后的重建回到实测口径
        let dragging = self.view.col_drag.as_ref().map(|d| d.field_id.clone());
        let mut row_h = Vec::with_capacity(data.rows.len());
        let mut row_y = Vec::with_capacity(data.rows.len() + 1);
        let mut y = 0.0f32;
        for row in &data.rows {
            row_y.push(y);
            // 显式行高的行同样实测：绘制这些格的正文要有行段可取
            let mut content = 0.0f32;
            for (i, f) in data.fields.iter().enumerate() {
                let slot = if measure && dragging.as_deref() != Some(f.id.as_str()) {
                    Some(&mut wrap)
                } else {
                    None
                };
                content = content.max(cell_content_height(slot, f, row, row.values.get(&f.id), col_w[i], zoom));
            }
            let h = match row.height {
                // 磁盘存量可能小于下限（写入侧钳制不覆盖旧数据）：读取侧同样钳到把手命中区下限
                Some(h) => manual_row_height(h, zoom),
                None => auto_row_height(content, zoom),
            };
            row_h.push(h);
            y += h;
        }
        row_y.push(y);
        if measure {
            wrap.end_pass();
        }
        // 状态栏列计算随数据版本重建：绘制只查结果，不在每次重绘扫全表
        let calc = data
            .fields
            .iter()
            .map(|field| table_ops::compute_column_calc(field, &data.rows))
            .collect();
        LayoutCache {
            version: self.version,
            zoom,
            col_w,
            col_x,
            total_w,
            row_h,
            row_y,
            content_h: y + NEW_ROW_H * zoom,
            wrap,
            calc,
        }
    }

    /// 重建 AI 字段的引用解析与过期标记：绘制只读，不在每帧解析模板。
    fn refresh_ai_state(&mut self) {
        let fields = &self.data.fields;
        let mut refs = HashMap::new();
        let mut stale = HashMap::new();
        for field in fields.iter().filter(|f| atelyx_core::table_ai::is_ai(f)) {
            let prompt = field
                .ai
                .as_ref()
                .map(|config| config.prompt.clone())
                .unwrap_or_default();
            // 解析失败（同名字段歧义等）也要保留字段条目：有值的格仍按过期标记提示，错误不静默吞掉
            let parsed = atelyx_core::table_ai::parse_refs(&prompt, fields).unwrap_or_default();
            refs.insert(field.id.clone(), parsed);
            let rows = self
                .data
                .rows
                .iter()
                .filter(|row| atelyx_core::table_ai::stale(field, fields, row))
                .map(|row| row.id.clone())
                .collect();
            stale.insert(field.id.clone(), rows);
        }
        self.view.ai.refs = refs;
        self.view.ai.stale = stale;
        let row_ids: HashSet<&str> = self.data.rows.iter().map(|row| row.id.as_str()).collect();
        let field_ids: HashSet<&str> = self
            .data
            .fields
            .iter()
            .map(|field| field.id.as_str())
            .collect();
        self.view.ai.fresh_rows.retain(|id| row_ids.contains(id.as_str()));
        self.view
            .ai
            .auto_due
            .retain(|(field, row)| field_ids.contains(field.as_str()) && row_ids.contains(row.as_str()));
    }

    /// 列宽拖拽起点的行高快照：先量一遍被拖列之外的内容高度（拖拽期间只重算被拖列）。
    pub fn col_drag_snapshot(&mut self, field_id: &str) -> Option<ColDragSnapshot> {
        let zoom = self.view.zoom;
        let layout_epoch = self.view.layout_epoch;
        let mut cache = self.view.layout.take()?;
        let data = &self.data;
        let mut other_max = Vec::with_capacity(data.rows.len());
        for row in &data.rows {
            if row.height.is_some() {
                other_max.push(0.0);
                continue;
            }
            let mut content = 0.0f32;
            for (i, field) in data.fields.iter().enumerate() {
                if field.id == field_id {
                    continue;
                }
                content = content.max(cell_content_height(
                    Some(&mut cache.wrap),
                    field,
                    row,
                    row.values.get(&field.id),
                    cache.col_w[i],
                    zoom,
                ));
            }
            other_max.push(content);
        }
        self.view.layout = Some(cache);
        Some(ColDragSnapshot { other_max, version: self.version, zoom, layout_epoch })
    }

    /// 拖拽中的列宽已写入数据后，就地更新布局（只重算被拖列，不整表重排）。
    /// 调用方须先确认快照与当前版本 / 缩放一致；成功后就位刷新快照版本。
    pub fn apply_col_drag_layout(&mut self) -> bool {
        let Some(drag) = self.view.col_drag.as_mut() else { return false };
        let Some(mut snapshot) = drag.snapshot.take() else { return false };
        let field_id = drag.field_id.clone();
        let Some(ci) = self.data.fields.iter().position(|field| field.id == field_id) else {
            self.restore_col_drag_snapshot(snapshot);
            return false;
        };
        let zoom = self.view.zoom;
        let new_w = self.data.fields[ci]
            .width
            .unwrap_or_else(|| table_ops::field_default_width(&self.data.fields[ci].name)) as f32
            * zoom;
        let Some(mut cache) = self.view.layout.take() else {
            self.restore_col_drag_snapshot(snapshot);
            return false;
        };
        if cache.col_w.len() != self.data.fields.len()
            || cache.col_x.len() != self.data.fields.len() + 1
            || cache.row_h.len() != self.data.rows.len()
            || cache.row_y.len() != self.data.rows.len() + 1
            || snapshot.other_max.len() != self.data.rows.len()
        {
            self.view.layout = Some(cache);
            self.restore_col_drag_snapshot(snapshot);
            return false;
        }
        cache.col_w[ci] = new_w;
        let mut x = 0.0f32;
        for i in 0..cache.col_w.len() {
            cache.col_x[i] = x;
            x += cache.col_w[i];
        }
        cache.col_x[cache.col_w.len()] = x;
        cache.total_w = x + ADD_COL_W * zoom;
        let field = &self.data.fields[ci];
        let mut y = 0.0f32;
        for (r, row) in self.data.rows.iter().enumerate() {
            let h = match row.height {
                Some(h) => manual_row_height(h, zoom),
                None => {
                    let content = cell_content_height(
                        None,
                        field,
                        row,
                        row.values.get(&field.id),
                        new_w,
                        zoom,
                    );
                    auto_row_height(content.max(snapshot.other_max[r]), zoom)
                }
            };
            cache.row_h[r] = h;
            cache.row_y[r] = y;
            y += h;
        }
        cache.row_y[self.data.rows.len()] = y;
        cache.content_h = y + NEW_ROW_H * zoom;
        cache.version = self.version;
        cache.zoom = zoom;
        self.view.layout = Some(cache);
        snapshot.version = self.version;
        self.restore_col_drag_snapshot(snapshot);
        true
    }

    fn restore_col_drag_snapshot(&mut self, snapshot: ColDragSnapshot) {
        if let Some(drag) = self.view.col_drag.as_mut() {
            drag.snapshot = Some(snapshot);
        }
    }

    /// 拖拽中的行高已写入数据后，就地更新该行高度与后续行位置（不整表重排）。
    pub fn apply_row_drag_layout(&mut self, row_id: &str) -> bool {
        let Some(ri) = self.data.rows.iter().position(|row| row.id == row_id) else {
            return false;
        };
        let Some(height) = self.data.rows[ri].height else { return false };
        let zoom = self.view.zoom;
        let Some(cache) = self.view.layout.as_mut() else { return false };
        if cache.row_h.len() != self.data.rows.len() || cache.row_y.len() != self.data.rows.len() + 1 {
            return false;
        }
        let next_h = manual_row_height(height, zoom);
        cache.row_h[ri] = next_h;
        // 从该行末尾按行高前缀和重算后续位置：逐次 += delta 会在长拖拽中累积浮点漂移
        let mut y = cache.row_y[ri] + next_h;
        for r in (ri + 1)..cache.row_h.len() {
            cache.row_y[r] = y;
            y += cache.row_h[r];
        }
        cache.row_y[cache.row_h.len()] = y;
        cache.content_h = y + NEW_ROW_H * zoom;
        cache.version = self.version;
        cache.zoom = zoom;
        true
    }

    /// 在途草稿的即时行高：只重排被编辑行（手动行高的行保持原高；草稿实测不写换行缓存）。
    pub fn reflow_edit_row(&mut self, row_id: &str, field_id: &str, draft: &str) {
        let Some(ri) = self.data.rows.iter().position(|r| r.id == row_id) else { return };
        if self.data.rows[ri].height.is_some() {
            return;
        }
        let zoom = self.view.zoom;
        let version = self.version;
        let Some(cache) = self.view.layout.as_mut() else { return };
        // 数据已重建布局（提交 / 撤销重做）：重建结果即真源，草稿口径不再叠加
        if cache.version != version || cache.zoom != zoom {
            return;
        }
        let row = &self.data.rows[ri];
        let mut content = 0.0f32;
        for (i, field) in self.data.fields.iter().enumerate() {
            let col_w = cache.col_w[i];
            let h = if field.id == field_id {
                live_content_height(field, row, draft, col_w, zoom)
            } else {
                cell_content_height(Some(&mut cache.wrap), field, row, row.values.get(&field.id), col_w, zoom)
            };
            content = content.max(h);
        }
        let h = auto_row_height(content, zoom);
        let delta = h - cache.row_h[ri];
        if delta.abs() < 0.01 {
            return;
        }
        cache.row_h[ri] = h;
        cache.content_h += delta;
        for y in &mut cache.row_y[ri + 1..] {
            *y += delta;
        }
        // 行高缩回后内容可能短于当前滚动位：滚到底的视口不悬在内容之外
        let size = self.view.canvas_size;
        if size.height > 0.0 {
            let max_y = geo(self, size).max_scroll_y();
            if self.view.scroll_y > max_y {
                self.view.scroll_y = max_y;
            }
        }
    }
}

/// 导出 SRT 弹窗的会话态：文案列 / 时长列 / 起始偏移 + 最近一次预览结论。
/// 预览随三输入重算并缓存（大表格下避免每帧重排）；表格关掉随会话丢弃。
pub struct SrtExportDialog {
    pub text_field: Option<String>,
    pub duration_field: Option<String>,
    pub offset_text: String,
    preview: Result<atelyx_core::table_srt::SrtPreview, String>,
}

impl SrtExportDialog {
    pub fn new(table: &TableFile) -> Self {
        let mut dialog = Self {
            text_field: atelyx_core::table_srt::pick_default_text_field(table),
            duration_field: atelyx_core::table_srt::pick_default_duration_field(table),
            offset_text: SRT_OFFSET_DEFAULT.to_string(),
            preview: Err(String::new()),
        };
        dialog.refresh(table);
        dialog
    }

    /// 按当前三输入重算预览。
    pub fn refresh(&mut self, table: &TableFile) {
        self.preview = match (&self.text_field, &self.duration_field) {
            (Some(text), Some(duration)) => {
                atelyx_core::table_srt::preview_srt(table, text, duration, &self.offset_text)
            }
            _ => Err(i18n::t("缺少文案列或时长列").to_string()),
        };
    }

    /// 预览结论（Err = 起始时间格式不对或缺列）。
    pub fn preview(&self) -> &Result<atelyx_core::table_srt::SrtPreview, String> {
        &self.preview
    }
}

/// 导入 SRT 弹窗的会话态：解析结果 + 目标列 + 是否先清空现有行。
/// 目标列为空时导入按列名新建（表格本来没有字幕列也能直接接收）。
pub struct SrtImportDialog {
    pub file_name: String,
    pub parsed: atelyx_core::table_srt::ParsedSrt,
    pub text_field: Option<String>,
    pub duration_field: Option<String>,
    pub clear_rows: bool,
}

impl SrtImportDialog {
    pub fn new(file_name: String, parsed: atelyx_core::table_srt::ParsedSrt, table: &TableFile) -> Self {
        Self {
            file_name,
            parsed,
            text_field: atelyx_core::table_srt::pick_default_text_field(table),
            duration_field: atelyx_core::table_srt::pick_default_duration_field(table),
            clear_rows: false,
        }
    }

    /// 解析结果首末时间（弹窗摘要用）。
    pub fn span_ms(&self) -> (u64, u64) {
        let first = self.parsed.cues.first().map(|c| c.start_ms).unwrap_or(0);
        let end = self.parsed.cues.last().map(|c| c.end_ms).unwrap_or(0);
        (first, end)
    }
}

#[derive(Default)]
pub struct TableViewState {
    /// 面板内展示的视图：`None` = 内置网格；`Some` = 插件表格视图的壳侧 kind。
    pub active_view: Option<String>,
    pub scroll_x: f32,
    pub scroll_y: f32,
    pub zoom: f32,
    pub selection: Option<TableSelection>,
    /// 编辑器浮层态（None = 无）。
    pub editing: Option<CellEdit>,
    /// 样式工具条可见（单击已选中格弹出；换选 / 进编辑 / 撤销重做即隐藏）。
    pub bar_shown: bool,
    /// 横向滚动条拖拽（grab = 按压点相对滑块左缘的偏移）。
    pub hscroll_drag: Option<HScrollDrag>,
    /// 竖向滚动条拖拽（grab = 按压点相对滑块上缘的偏移）。
    pub vscroll_drag: Option<VScrollDrag>,
    /// 中键平移会话（last = 上次指针位置，按两次位置的差滚动）。
    pub pan_drag: Option<PanDrag>,
    /// 单元格按压会话（框选候选 / 图片手势）。
    pub press: Option<PressState>,
    pub col_drag: Option<ColDrag>,
    pub row_drag: Option<RowDrag>,
    pub reorder: Option<RowReorder>,
    pub field_reorder: Option<FieldReorder>,
    pub img_drag: Option<ImageDrag>,
    pub swipe: Option<SwipeState>,
    /// 拖拽图片悬停中的图片单元格（文件树 / 系统文件拖入；松开即导入）。
    pub image_drop: Option<ImageDropTarget>,
    /// 光标位置（画布局部；hover 表达用）。
    pub hover: Point,
    pub undo: Vec<TableSnapshot>,
    pub redo: Vec<TableSnapshot>,
    /// 编辑会话（起稿快照 + 单元格）：提交有变化才入撤销栈，取消/无改动直接丢弃。
    pub edit_session: Option<EditSession>,
    /// 轮播当前页（行 id → 字段 id → 页）。
    pub carousel: HashMap<String, HashMap<String, usize>>,
    pub images: HashMap<String, CachedImage>,
    /// 在途缩略图（引用 → 发起时的会话身份）：回执被世代 / 文件守卫丢弃时按它自愈。
    pub image_inflight: HashMap<String, ImageInflight>,
    /// 加载失败时间（固定间隔重试；仍在可见区内也按间隔重试）。
    pub image_failed: HashMap<String, Instant>,
    /// 缩略图纹理常驻登记（绘制时登记，见 [`ThumbPins`]）。
    pub pins: RefCell<ThumbPins>,
    pub lightbox: Option<Lightbox>,
    /// 上次按压（双击判定）。
    pub last_press: Option<(Instant, Point)>,
    /// 最近一次交互窗口或视口上报的画布尺寸（命中几何用）。
    pub canvas_size: Size,
    /// 最近一次重绘上报 / 指针事件播种的画布尺寸与来源窗口。
    /// 前提：表格视图全局唯一（布局层的 view_occupied 保证同一视图不会同时占两个标签）。
    pub canvas_viewport: Option<(iced::window::Id, Size)>,
    /// 画布在窗口中的原点与来源窗口（重绘上报 / Press / Move 播种）：格式气泡据此把选区偏移
    /// 换算成窗口锚点；系统文件拖入的落点换算也以此为基准。
    /// 窗口不符（切窗 / 撕裂）或画布从未上报 = 锚点不成立，气泡不弹。
    pub canvas_origin: Option<(iced::window::Id, Point)>,
    /// 布局重建计数：字号 / 字体 / 缩放等不改变数据版本的重建也据此让拖拽快照失效。
    pub layout_epoch: u64,
    pub layout: Option<LayoutCache>,
    /// 编辑器浮层按压标志（全局 Press 的「点在编辑器内」判定；由编辑器的鼠标动作消息置位）。
    pub editor_inside: bool,
    /// 表格视图持有键盘焦点（画布按压置位、外点清除；键盘分派门控）。
    pub focused: bool,
    /// AI 字段的配置草稿 / 生成队列 / 过期标记（随会话生命周期重建）。
    pub ai: crate::table_ai::TableAiState,
    /// 本批按压来自表格面（画布或其菜单，不失焦；供全局 Press 区分；同事件批内 widget 消息先于 subscription 消息）。
    pub press_seen: bool,
    /// 导出 SRT 弹窗（None = 未打开；会话级，关表格即丢）。
    pub srt_export: Option<SrtExportDialog>,
    /// 导入 SRT 弹窗。
    pub srt_import: Option<SrtImportDialog>,
}

impl TableViewState {
    /// 轮播当前页（行 / 字段 id 查表；无记录 = 首页）。
    pub fn carousel_index(&self, row_id: &str, field_id: &str) -> Option<usize> {
        self.carousel.get(row_id)?.get(field_id).copied()
    }

    pub fn set_carousel_index(&mut self, row_id: &str, field_id: &str, index: usize) {
        self.carousel.entry(row_id.to_string()).or_default().insert(field_id.to_string(), index);
    }

    /// 记录画布真实尺寸与原点（重绘上报 / 指针事件）：表格视图全局唯一，最近一次即当前视口。
    pub fn record_viewport(&mut self, window: iced::window::Id, size: Size, origin: Point) {
        self.canvas_viewport = Some((window, size));
        self.canvas_origin = Some((window, origin));
        self.canvas_size = size;
    }

    /// 图片加载用的可见画布尺寸：当前视口；还没有任何上报时用交互尺寸。
    pub fn viewport_size(&self) -> Size {
        self.canvas_viewport.map(|(_, size)| size).unwrap_or(self.canvas_size)
    }

    /// 有拖拽 / 按压会话在途（任一键）：多键并按时不叠加新手势（互清的代价是残留会话）。
    pub fn gesture_active(&self) -> bool {
        self.pan_drag.is_some() || self.left_gesture_active()
    }

    /// 左键会话在途（按压 / 框选 / 滚动条 / 列宽行高 / 重排 / 图片手势）。
    pub fn left_gesture_active(&self) -> bool {
        self.hscroll_drag.is_some()
            || self.vscroll_drag.is_some()
            || self.press.is_some()
            || self.col_drag.is_some()
            || self.row_drag.is_some()
            || self.reorder.is_some()
            || self.field_reorder.is_some()
            || self.img_drag.is_some()
            || self.swipe.is_some()
    }
}

#[derive(Clone)]
pub struct CellEdit {
    pub row_id: String,
    pub field_id: String,
    pub content: text_editor::Content,
    /// 编辑器收到过内容编辑（区分「未输入」（提交 = 保留原值）与「输入后删空」（提交 = 清值））。
    pub touched: bool,
}

/// 编辑会话（起稿快照 + 单元格）：提交有变化才把快照入撤销栈；取消 / 无改动直接丢弃。
#[derive(Clone)]
pub struct EditSession {
    pub row_id: String,
    pub field_id: String,
    pub snapshot: TableSnapshot,
}

/// 横向滚动条拖拽会话。
#[derive(Clone, Copy)]
pub struct HScrollDrag {
    pub grab: f32,
}

/// 竖向滚动条拖拽会话。
#[derive(Clone, Copy)]
pub struct VScrollDrag {
    pub grab: f32,
}

/// 中键平移会话。
#[derive(Clone, Copy)]
pub struct PanDrag {
    pub last: Point,
}

/// 单元格按压会话。
pub struct PressState {
    pub start: Point,
    /// 位移超阈值（已进入框选 / 图片手势）。
    pub active: bool,
    /// 锚点 (row, col)。
    pub anchor: (usize, usize),
    /// image 字段不参与框选。
    pub no_range: bool,
    /// 图片子元素按压（长按 / 滑动 / 队列跳转）。
    pub img: Option<ImagePress>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ImagePressKind {
    /// 轮播主图区（横向滑动翻页；未拖动松手 = 开灯箱）。
    Main,
    /// 缩略图 / 九宫格方块（长按拖拽排序；未长按松手 = 跳转 / 开灯箱）。
    Thumb(usize),
}

pub struct ImagePress {
    pub row_id: String,
    pub field_id: String,
    pub kind: ImagePressKind,
    pub at: Instant,
    pub start: Point,
}

pub struct ColDrag {
    pub field_id: String,
    pub start_x: f32,
    pub start_w: f64,
    /// 首次实际变化才入撤销栈（整段拖拽 = 一步）。
    pub pushed: bool,
    /// 被拖列之外各行内容高度的快照：拖拽期间只重算被拖列，行高由快照取上限。
    pub snapshot: Option<ColDragSnapshot>,
}

/// 列宽拖拽的行高快照（首次实际变化时建立，松手整表重建后丢弃）。
pub struct ColDragSnapshot {
    /// 除被拖列外每行内容高度的最大值（不含上下内衬；手动行高的行记为 0）。
    pub other_max: Vec<f32>,
    /// 快照对应的数据版本、缩放与布局重建计数：远端补丁 / 缩放 / 字号字体变化即失效。
    pub version: u64,
    pub zoom: f32,
    pub layout_epoch: u64,
}

pub struct RowDrag {
    pub row_id: String,
    pub start_y: f32,
    pub start_h: Option<f64>,
    pub pushed: bool,
}

pub struct RowReorder {
    pub row_id: String,
    pub from: usize,
    pub insert_at: usize,
    pub active: bool,
    pub start: Point,
}

/// 字段拖拽排序会话（表头 grip 起手；位移超阈值才进入排序）。
pub struct FieldReorder {
    pub field_id: String,
    pub from: usize,
    pub insert_at: usize,
    pub active: bool,
    pub start: Point,
}

pub struct ImageDrag {
    pub row_id: String,
    pub field_id: String,
    /// 被拖图的仓库相对路径（影子绘制）。
    pub rel: String,
    pub from: usize,
    pub pos: Point,
}

/// 图片单元格落点（文件树拖拽 / 系统文件拖入共用；`window` = 画布所在窗口）。
#[derive(Clone, PartialEq)]
pub struct ImageDropTarget {
    pub window: iced::window::Id,
    pub row_id: String,
    pub field_id: String,
}

pub struct SwipeState {
    pub row_id: String,
    pub field_id: String,
    pub index: usize,
    pub count: usize,
    pub start_x: f32,
    pub dx: f32,
}

#[derive(Clone)]
pub struct CachedImage {
    pub fp: (u128, u64),
    /// 单元格缩略图句柄（长边不超过 `THUMB_MAX_EDGE`，绘制即用它）。
    pub thumb: iced::widget::image::Handle,
    /// 原图像素尺寸（contain 缩放与灯箱几何用；与渲染层解码原图所得一致）。
    pub size: (f32, f32),
    /// 缩略图是否已绘制过（纹理已上传）。常驻登记以此为前提：登记只取分配、不触发上传。
    pub drawn: Cell<bool>,
}

impl CachedImage {
    /// 由载入结果构建（缩略图尚未绘制）。
    pub fn new(fp: (u128, u64), loaded: LoadedImage) -> Self {
        let thumb = loaded.thumb;
        Self {
            fp,
            thumb: iced::widget::image::Handle::from_rgba(thumb.width, thumb.height, thumb.rgba),
            size: loaded.size,
            drawn: Cell::new(false),
        }
    }
}

/// 图片加载结果：单元格缩略图（原图字节只在灯箱打开时另行读取，不随会话常驻）。
#[derive(Clone)]
pub struct LoadedImage {
    pub size: (f32, f32),
    pub thumb: atelyx_core::image_thumb::Thumb,
}

impl std::fmt::Debug for LoadedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedImage")
            .field("size", &self.size)
            .field("thumb", &self.thumb)
            .finish_non_exhaustive()
    }
}

/// 常驻缩略图的显存预算（解码后字节数）。
pub const THUMB_PIN_BUDGET: usize = 192 * 1024 * 1024;

/// 单元格缩略图纹理的常驻登记。
///
/// 渲染层的图片缓存在有新图上传时回收当帧未绘制的纹理；持有 [`Allocation`] 即被保留。
/// 分配只有渲染器能给，所以登记发生在绘制时（见 `pin_visible_thumbs`），按字节预算淘汰
/// 最久未登记的条目。
///
/// [`Allocation`]: iced::advanced::image::Allocation
#[derive(Default)]
pub struct ThumbPins {
    budget: PinBudget,
    allocations: HashMap<String, iced::advanced::image::Allocation>,
}

impl ThumbPins {
    pub fn contains(&self, rel: &str) -> bool {
        self.allocations.contains_key(rel)
    }

    /// 取消登记（同一路径换了一份图：旧分配对应旧句柄，留着只会白占纹理）。
    pub fn unpin(&mut self, rel: &str) {
        if self.allocations.remove(rel).is_some() {
            self.budget.forget(rel);
        }
    }

    /// 登记一张缩略图的分配；超预算的条目在此释放。
    pub fn pin(
        &mut self,
        rel: String,
        allocation: iced::advanced::image::Allocation,
        visible: &HashSet<String>,
    ) {
        if self.allocations.contains_key(&rel) {
            return;
        }
        let size = allocation.size();
        let bytes = size.width as usize * size.height as usize * 4;
        for evicted in self.budget.insert(&rel, bytes, visible) {
            self.allocations.remove(&evicted);
        }
        self.allocations.insert(rel, allocation);
    }
}

/// 常驻预算记账：按登记顺序淘汰，可见区内的条目不淘汰。
#[derive(Debug)]
pub struct PinBudget {
    limit: usize,
    total: usize,
    order: VecDeque<(String, usize)>,
}

impl Default for PinBudget {
    fn default() -> Self {
        Self { limit: THUMB_PIN_BUDGET, total: 0, order: VecDeque::new() }
    }
}

impl PinBudget {
    /// 取消记账（条目已被调用方释放）。
    pub fn forget(&mut self, rel: &str) {
        if let Some(index) = self.order.iter().position(|(key, _)| key == rel) {
            if let Some((_, size)) = self.order.remove(index) {
                self.total = self.total.saturating_sub(size);
            }
        }
    }

    /// 记入一条并返回因超预算被淘汰的键；可见区放不下时宁可超预算（不重传正在看的图）。
    pub fn insert(&mut self, rel: &str, bytes: usize, visible: &HashSet<String>) -> Vec<String> {
        self.order.push_back((rel.to_string(), bytes));
        self.total += bytes;
        let mut evicted = Vec::new();
        while self.total > self.limit {
            let Some(index) = self
                .order
                .iter()
                .position(|(key, _)| key.as_str() != rel && !visible.contains(key))
            else {
                break;
            };
            let Some((key, size)) = self.order.remove(index) else {
                break;
            };
            self.total = self.total.saturating_sub(size);
            evicted.push(key);
        }
        evicted
    }
}

/// 一条在途的图片载入：发起时的会话身份决定回执还能不能落地。
///
/// 载入回执在 `lib.rs` 侧按「世代 + 文件 + 表 id」三重守卫丢弃（切表 / 改名换入另一份文件），
/// 丢弃时不会回头清在途标记；标记若永不清理，改名后的这些图就再也不发加载请求。
#[derive(Clone)]
pub struct ImageInflight {
    pub file: String,
    pub table_id: String,
}

#[derive(Clone)]
pub struct Lightbox {
    pub row_id: String,
    pub field_id: String,
    pub index: usize,
    /// 缩放 / 平移 / 拖动（与文件图片预览共用同一套手势）。
    pub view: crate::lightbox::ViewState,
    /// 按需读取的原图句柄（打开 / 翻页时读取；关闭灯箱即释放）。
    pub original: Option<iced::widget::image::Handle>,
    /// 原图对应的仓库相对路径：数据变化后旧图不得盖在新缩略图上。
    pub original_rel: Option<String>,
    /// 原图读取失败原因（有缩略图时仍可继续看缩略图）。
    pub original_error: Option<String>,
    /// 当前图原图读取失败次数：用尽即停，不再无限退避重试。
    pub original_attempts: u32,
}

impl Lightbox {
    pub fn new(row_id: String, field_id: String, index: usize) -> Self {
        Self {
            row_id,
            field_id,
            index,
            view: crate::lightbox::ViewState::default(),
            original: None,
            original_rel: None,
            original_error: None,
            original_attempts: 0,
        }
    }

    /// 回到适应窗口（双击复位 / 翻页）。
    pub fn reset_view(&mut self) {
        self.view.reset();
    }

    /// 换图 / 重开时清空重试记账（新图重新获得完整的重试次数）。
    pub fn reset_original_attempts(&mut self) {
        self.original_attempts = 0;
    }

    /// 原图读取失败后的下次重试间隔：`None` = 次数用尽，不再自动重试。
    /// 退避与上限同笔记图片重试（1s / 2s，共三次尝试）：缩略图仍在，放弃只影响清晰度。
    pub fn original_retry_delay(&self) -> Option<std::time::Duration> {
        if self.original_attempts >= LIGHTBOX_MAX_ATTEMPTS {
            return None;
        }
        let shift = self.original_attempts.saturating_sub(1).min(LIGHTBOX_MAX_ATTEMPTS - 1);
        Some(std::time::Duration::from_millis(1000u64 << shift))
    }
}

/// 行高 / 列位布局缓存（version 或 zoom 变更即重建）。
pub struct LayoutCache {
    pub version: u64,
    pub zoom: f32,
    pub col_w: Vec<f32>,
    pub col_x: Vec<f32>,
    pub total_w: f32,
    pub row_h: Vec<f32>,
    pub row_y: Vec<f32>,
    pub content_h: f32,
    /// 本轮布局的断行结果（行高与绘制共用）。
    pub wrap: WrapCache,
    /// 状态栏各列自动计算的结果（随数据版本重建）。
    pub calc: Vec<Option<String>>,
}

// ===== 消息 =====

/// 表格视图消息（部件上报 + 菜单/命令 + 保存链回执）。
#[derive(Debug, Clone)]
pub enum TableMsg {
    /// 画布内左键按下（画布局部坐标；origin = 画布在窗口中的原点，供弹层锚定单元格）。
    Press { window: iced::window::Id, pos: Point, size: Size, origin: Point },
    /// 中键按下 = 平移起手（不改变选区；光标移出画布仍跟手）。
    PanPress { pos: Point },
    /// 中键抬起 = 平移收口（与左键松手分开，互不误清对方会话）。
    PanRelease(Point),
    /// 画布内右键按下（上下文菜单）。
    Context { window: iced::window::Id, pos: Point, size: Size },
    /// 画布内鼠标移动（携带画布尺寸与画布原点：首帧悬停即播种 canvas_size / canvas_origin）。
    Move { window: iced::window::Id, pos: Point, size: Size, origin: Point },
    /// 重绘时上报的画布真实尺寸与原点（打开 / 切标签 / 面板与窗口改尺寸；指针事件另会播种同尺寸）。
    Viewport { window: iced::window::Id, size: Size, origin: Point },
    Release(Point),
    /// 滚轮（ctrl = 缩放，修饰态由 App.mods 维护）。
    Wheel { delta_y: f32, delta_x: f32 },
    /// 编辑器动作（Enter/Esc/撤销经 key_binding 转义为 Custom 分支）。
    Edited(text_editor::Action),
    /// 菜单条目来源的表格动作：先关弹层再执行（绕过全局键盘守卫——菜单本身即弹层）。
    Menu(Box<TableMsg>),
    /// 打开样式工具气泡（右键菜单「格式」；作用于当前选区）。
    ShowStyleBar,
    /// Enter 提交并下移一行。
    CommitEnter,
    /// 取消编辑（Esc；无改动的会话回退撤销栈顶）。
    CancelEdit,
    /// 选区态打印字符（覆盖原值进入编辑）。
    CharKey(char),
    /// 选区态导航键。
    NavKey(NavDir),
    Copy,
    Cut,
    Paste,
    ClearSelection,
    SelectAll,
    /// 延迟弹样式工具条（仍选中该格且未在编辑才弹）。
    ShowBar { row_id: String, field_id: String },
    Undo,
    Redo,
    // 行列命令
    DuplicateRow(String),
    /// 在指定行的上 / 下插入空行（side = -1 上插 / 1 下插）。
    InsertRow { row_id: String, side: i32 },
    MoveRow { row_id: String, delta: i32 },
    DeleteRows(Vec<String>),
    AddField { name: String, ftype: String },
    InsertField { index: Option<usize>, name: String },
    DeleteField(String),
    RenameField { field_id: String, name: String },
    RetypeField { field_id: String, ftype: String },
    /// 追加一个单选选项（弹层内逐项维护，保持弹层打开）。
    OptionsAdd { field_id: String, name: String },
    /// 删除指定下标的单选选项。
    OptionsRemove { field_id: String, index: usize },
    ColumnAutoWidth(Option<String>),
    RowHeightAuto(Option<String>),
    SetCalc { field_id: String, calc: Option<String> },
    // 样式
    StyleToggle(StyleKey),
    SetFont(Option<String>),
    SetSize(Option<f64>),
    SetColor { bg: bool, color: Option<String> },
    ClearFormat,
    // 单选
    SelectOption { row_id: String, field_id: String, value: Option<String> },
    // 图片
    ImageImportPick { row_id: String, field_id: String },
    ImagesPicked { row_id: String, field_id: String, files: Vec<(String, Vec<u8>)> },
    ImageLoaded { rel: String, fp: (u128, u64), result: Result<LoadedImage, String> },
    /// 灯箱原图按需读取回执（rel 对应当前灯箱图才落地）。
    LightboxImageLoaded { rel: String, result: Result<Vec<u8>, String> },
    /// 图片加载失败后的定时重试（一次性延时任务投递，不依赖 UI 心跳）。
    RetryImages,
    /// 灯箱原图读取失败后的定时重试。
    LightboxRetry,
    /// 保存失败 / 期间又有编辑的到期重试（gen 守卫：切仓库后旧任务作废）。
    RetrySave(u64, String),
    ImagesWritten { row_id: String, field_id: String, rels: Vec<String>, failed: usize },
    /// 拖入图片读取失败（附原因）。
    ImageDropFailed(String),
    LightboxClose,
    LightboxNav(i32),
    /// 复制到系统剪贴板的结果。
    Copied(Result<(), String>),
    /// 剪切写入的回读结论：回读一致且选区仍是发起时那一处才删除原内容。
    CutVerified { landed: bool, selection: TableSelection },
    /// 灯箱滚轮缩放（pos = 灯箱局部坐标，view = 灯箱尺寸）。
    LightboxZoom { pos: Point, view: Size, delta_y: f32 },
    /// 灯箱图片按压（双击复位 / 放大后开始拖动）。
    LightboxPress(Point),
    /// 灯箱拖动平移（Some = 拖动中的光标点，None = 松开）。
    LightboxPan { pos: Option<Point>, view: Size },
    /// 打开灯箱右键菜单（复制 / 下载图片）。
    OpenLightboxMenu(iced::window::Id),
    /// 打开工具条视图切换下拉。
    OpenViewMenu(iced::window::Id),
    Downloaded(Result<std::path::PathBuf, String>),
    // 导出
    ExportXlsxPick,
    ExportPathPicked(Option<std::path::PathBuf>),
    /// 导出 xlsx 完成（Ok = 无法嵌入的图片数）。
    Exported(Result<usize, String>),
    /// 打开导出 SRT 字幕弹窗（列选择 + 起始偏移）。
    SrtDialogOpen,
    SrtDialogClose,
    SrtPickTextField(String),
    SrtPickDurationField(String),
    /// 起始时间输入（原文，导出时解析；预览随之重算）。
    SrtOffsetInput(String),
    /// 弹窗确认导出 → 系统保存对话框。
    SrtExportPick,
    SrtPathPicked(Option<std::path::PathBuf>),
    /// 导出 SRT 完成（Ok = 条数与跳过行数）。
    SrtExported(Result<atelyx_core::table_srt::SrtExport, String>),
    /// 导入 SRT：选文件 → 读盘解析 → 弹窗确认。
    SrtImportPick,
    SrtImportPathPicked(Option<std::path::PathBuf>),
    /// 读取 + 解析完成（Ok = 文件名与解析结果）。
    SrtImportRead(Result<(String, atelyx_core::table_srt::ParsedSrt), String>),
    SrtImportClose,
    SrtImportPickTextField(String),
    SrtImportPickDurationField(String),
    SrtImportToggleClear(bool),
    /// 弹窗确认导入（追加；勾选时先清空现有行）。
    SrtImportConfirm,
    /// 打开 ··· 菜单（历史 / 导出 / 字幕）。
    OpenMoreMenu(iced::window::Id),
    /// 打开格式气泡的下拉（字体 / 字号 / 字色 / 底色）。
    OpenFontMenu(iced::window::Id),
    OpenSizeMenu(iced::window::Id),
    OpenColorMenu { window: iced::window::Id, bg: bool },
    /// 无操作（吞键位）。
    Noop,
    /// 表格弹层内联输入草稿（改名 / 插列 / 添加字段共用）。
    PopupDraft(String),
    // 载入与保存
    Loaded(u64, String, Result<TableFile, String>),
    TableSaved(u64, String, SaveReason, Result<(), String>, TableFile),
    PasteText(String),
    // 插件表格视图
    /// 切换面板内展示的视图（`None` = 内置表格网格；`Some` = 插件表格视图的壳侧 kind）。
    SetView(Option<String>),
    /// 插件写：逐格写（经同一出口：同撤销栈、同置脏与保存链；结果按 `request_id` 回填）。
    PluginSetCell { request_id: u64, row_id: String, field_id: String, value: serde_json::Value },
    /// 插件写：新增行（结果回带新行 id）。
    PluginAddRow { request_id: u64 },
    /// 插件写：删除行。
    PluginRemoveRow { request_id: u64, row_id: String },
    /// 插件写：选中行（与网格联动）。
    PluginSelectRow { request_id: u64, row_id: String },
    /// 插件向图片字段单元格写入图片引用（整格替换；`images` 为仓库相对路径）。
    PluginSetCellImage {
        request_id: u64,
        row_id: String,
        field_id: String,
        images: Vec<String>,
        display: Option<String>,
    },
    // AI 字段
    /// 按列内筛选口径生成（全部 / 空值 / 待更新 / 失败）。
    AiStart { field_id: String, filter: atelyx_core::table_ai::AiRowFilter },
    /// 指定行生成（右键更新选中行）。
    AiStartRows { field_id: String, rows: Vec<String> },
    AiStop,
    AiOpenConfig { window: iced::window::Id, field_id: String },
    AiCreateField { window: iced::window::Id, name: String },
    AiCellDone {
        batch: u64,
        field_id: String,
        row_id: String,
        input: String,
        result: Result<String, String>,
    },
    AiSystemReady { gen: u64, path: String, result: Result<String, String> },
    AiDraftSystemMode(crate::table_ai::AiSystemMode),
    AiDraftSystemEdited(text_editor::Action),
    /// AI 字段模板输入面事件（自绘输入面回发）。
    AiDraftInput(crate::chat_input::InputEvent),
    AiDraftNote(String),
    AiDraftAutoNew(bool),
    AiDraftAutoSource(bool),
    AiDraftInsert(String),
    AiDraftToggleFields,
    /// 选择该字段的生成模型（None = 跟随仓库默认模型）。
    AiDraftModelPick { provider_id: Option<String>, model: Option<String> },
    AiDraftToggleModels,
    AiSaveConfig,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NavDir {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StyleKey {
    Bold,
    Italic,
    Underline,
    Strike,
}

/// 表格保存动机（与笔记 SaveReason 同构）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SaveReason {
    Manual,
    AutoSave,
    Flush,
}

// ===== 几何 =====

/// 文档保存在途守卫：同一 `(世代, 文件)` 不并发提交。
///
/// 表格与画布共用：后一笔只能拿到上一笔落盘前的旧基线，慢盘 / 慢网络下并发提交会把
/// 彼此的补丁按旧基线重算，堆叠出互相覆盖的写。在途时的 `Flush` 记入待续队列由回执补发，
/// 其余保存顺延（调用方据动机决定是否提示）。
#[derive(Default)]
pub struct SaveInflight {
    /// 在途项（世代 + 相对路径）。按文件分键：切文件不互相阻塞。
    keys: Vec<(u64, String)>,
    /// 在途期间又收到 Flush 的键：回执后补一笔收尾。
    flush_queued: Vec<(u64, String)>,
}

/// 一次提交的准入结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveAdmission {
    /// 可以提交（已登记在途）。
    Start,
    /// 同键在途且本次是 Flush：已记入待续队列，回执后补发。
    Queued,
    /// 同键在途且本次不是 Flush：顺延，不发任务。
    Deferred,
}

impl SaveInflight {
    /// 拆成两张键表（统一失败处置借出整份守卫，App 与会话的借用才能分开）。
    pub fn into_parts(self) -> (Vec<(u64, String)>, Vec<(u64, String)>) {
        (self.keys, self.flush_queued)
    }

    /// 没有任何在途项与待续 Flush：会话此刻可整体搬走，回执到达后不会落空。
    pub fn is_idle(&self) -> bool {
        self.keys.is_empty() && self.flush_queued.is_empty()
    }

    /// 由两张键表还原（与 into_parts 成对使用）。
    pub fn from_parts(keys: Vec<(u64, String)>, flush_queued: Vec<(u64, String)>) -> Self {
        Self { keys, flush_queued }
    }

    /// 准入判定：可提交即登记在途；在途时 Flush 记队列，其余顺延。
    ///
    /// 只认「当前世代 + 当前文件」的键：切仓库、改名（会话 file 变了）之后旧键的回执已被
    /// 文件身份守卫丢弃，留着会把这个文件后续每笔提交都永久顺延。
    pub fn begin(&mut self, gen: u64, file: &str, flush: bool) -> SaveAdmission {
        self.keys.retain(|(inflight_gen, inflight_file)| {
            *inflight_gen == gen && inflight_file == file
        });
        self.flush_queued.retain(|(queued_gen, queued_file)| {
            *queued_gen == gen && queued_file == file
        });
        let key = (gen, file.to_string());
        if self.keys.contains(&key) {
            if flush {
                if !self.flush_queued.contains(&key) {
                    self.flush_queued.push(key);
                }
                return SaveAdmission::Queued;
            }
            return SaveAdmission::Deferred;
        }
        self.keys.push(key);
        SaveAdmission::Start
    }

    /// 回执结清：只摘在途键，返回「在途期间是否排队过 Flush」。
    ///
    /// 队列不在这里删——回执可能是失败，失败侧要靠「还在队列里」判断该不该补发。
    /// 五条链的待续 Flush 只有一套结清协议：成功回执调 consume_flush 消费，
    /// 失败回执整份交给 `apply_failed_save`（按本笔是否 Flush、可否重试决定丢弃或留下）。
    /// 守卫自己删队列会让失败侧以为从没排过队，挂起的关闭 / 切换从此空等。
    pub fn finish(&mut self, gen: u64, file: &str) -> bool {
        let key = (gen, file.to_string());
        self.keys.retain(|entry| entry != &key);
        self.flush_queued.contains(&key)
    }

    /// 成功回执消费待续项：落盘已成功，补发与放行交给收尾逻辑，队列里不再留这一笔。
    pub fn consume_flush(&mut self, gen: u64, file: &str) {
        let key = (gen, file.to_string());
        self.flush_queued.retain(|entry| entry != &key);
    }
}

/// 表格几何：全部尺寸已乘 zoom，坐标为画布局部。
pub struct Geo<'a> {
    pub session: &'a TableSession,
    pub cache: LayoutRef<'a>,
    pub width: f32,
    pub height: f32,
    pub z: f32,
}

/// 滚动条占位与滚动上限：滚动条占布局空间（内容边界从条带内缘算起，不浮在内容上），
/// 仅该方向内容溢出收口后的视口时才占位。
///
/// 两轴溢出互为对方的占位条件（竖条占位挤横向视口、横条占位挤纵向视口）：
/// 从「两轴都不占位」起按固定顺序迭代至不动点——占位只能新增不会撤销，
/// 每个标志至多翻转一次，三轮内必收敛。
pub struct ScrollExtent {
    /// 竖向滚动条可见（行区内容含新行条带超出收口后的行区高）。
    pub v_visible: bool,
    /// 横向滚动条可见（列区内容超出收口后的列区宽）。
    pub h_visible: bool,
    /// 横向滚动上限（内容右缘滚到列区右缘）。
    pub max_x: f32,
    /// 纵向滚动上限（内容含新行条带的下缘滚到行区底缘）。
    pub max_y: f32,
}

impl<'a> Geo<'a> {
    pub fn header_h(&self) -> f32 {
        HEADER_H * self.z
    }
    pub fn status_h(&self) -> f32 {
        STATUS_H * self.z
    }
    pub fn gutter_w(&self) -> f32 {
        GUTTER_W * self.z
    }
    pub fn add_col_w(&self) -> f32 {
        ADD_COL_W * self.z
    }
    pub fn rows_bottom(&self) -> f32 {
        self.height - self.status_h()
    }
    /// 当前可见行范围（首/末行索引；绘制与图片播种共用，保证两口径一致）。
    /// 行区没有露出（面板过矮）时返回空区间，避免调用方遍历全表。
    pub fn visible_rows(&self, total_rows: usize) -> (usize, usize) {
        if total_rows == 0 || self.rows_viewport_bottom() <= self.header_h() {
            return (1, 0);
        }
        let first = self.row_at(self.content_y(self.header_h())).unwrap_or(0);
        let last = self
            .row_at(self.content_y(self.rows_viewport_bottom() - 1.0))
            .unwrap_or(total_rows.saturating_sub(1));
        (first, last)
    }
    pub fn content_y(&self, local_y: f32) -> f32 {
        local_y - self.header_h() + self.session.view.scroll_y
    }
    pub fn content_x(&self, local_x: f32) -> f32 {
        local_x - self.gutter_w() + self.session.view.scroll_x
    }
    pub fn cols_w(&self) -> f32 {
        // col_x 末项即各列宽累计和（无列时为 0），避免每次重绘线性求和
        self.cache.col_x.last().copied().unwrap_or(0.0)
    }
    /// 当前可见列范围（含左右被面板边缘截断的列）；无列区（面板过窄）返回 None。
    /// 绘制、图片加载与纹理常驻共用，避免横向滚动后仍处理不可见列。
    pub fn visible_cols(&self, total_fields: usize) -> Option<(usize, usize)> {
        if total_fields == 0 {
            return None;
        }
        let cols_w = self.cols_w();
        let left = self.content_x(self.gutter_w()).max(0.0);
        let right = self.content_x(self.cols_viewport_right() - 1.0);
        if right < 0.0 || left >= cols_w {
            return None;
        }
        let first = self.col_at(left).unwrap_or(0);
        let last = if right >= cols_w {
            total_fields - 1
        } else {
            self.col_at(right)?
        };
        (first <= last).then_some((first, last.min(total_fields - 1)))
    }
    pub fn total_w(&self) -> f32 {
        self.cache.total_w
    }
    /// 滚动条占位与滚动上限（见 [`ScrollExtent`]）。
    pub fn scroll_extent(&self) -> ScrollExtent {
        let mut v = false;
        let mut h = false;
        for _ in 0..3 {
            let nv = self.cache.content_h + self.header_h()
                > self.rows_bottom() - if h { HSCROLLBAR_H } else { 0.0 };
            let nh =
                self.total_w() + self.gutter_w() > self.width - if nv { VSCROLLBAR_W } else { 0.0 };
            if nv == v && nh == h {
                break;
            }
            v = nv;
            h = nh;
        }
        ScrollExtent {
            v_visible: v,
            h_visible: h,
            max_x: (self.total_w() + self.gutter_w()
                - (self.width - if v { VSCROLLBAR_W } else { 0.0 }))
            .max(0.0),
            max_y: (self.cache.content_h + self.header_h()
                - (self.rows_bottom() - if h { HSCROLLBAR_H } else { 0.0 }))
            .max(0.0),
        }
    }
    /// 行区视口底缘（横向滚动条占位时上收其厚度；网格内容边界）。
    pub fn rows_viewport_bottom(&self) -> f32 {
        self.rows_bottom() - if self.scroll_extent().h_visible { HSCROLLBAR_H } else { 0.0 }
    }
    /// 列区视口右缘（竖向滚动条占位时左收其厚度；网格内容边界）。
    pub fn cols_viewport_right(&self) -> f32 {
        self.width - if self.scroll_extent().v_visible { VSCROLLBAR_W } else { 0.0 }
    }
    pub fn max_scroll_x(&self) -> f32 {
        self.scroll_extent().max_x
    }
    pub fn max_scroll_y(&self) -> f32 {
        self.scroll_extent().max_y
    }
    /// 横向滚动条滑块几何（无横向可滚 = None）：track = 行号列右侧全宽（含两轨交角），
    /// 滑块行程收在列区视口右缘内（竖条占位时不入其条带），滑块宽按视口/内容占比。
    pub fn hscrollbar(&self) -> Option<Rectangle> {
        let ext = self.scroll_extent();
        if !ext.h_visible {
            return None;
        }
        let track_x = self.gutter_w();
        let travel_w = (self.cols_viewport_right() - track_x).max(0.0);
        let thumb_w = (travel_w * travel_w / (travel_w + ext.max_x)).clamp(24.0, travel_w.max(24.0));
        let t = (self.session.view.scroll_x / ext.max_x).clamp(0.0, 1.0);
        Some(rect(
            track_x + t * (travel_w - thumb_w),
            self.rows_bottom() - HSCROLLBAR_H,
            thumb_w,
            HSCROLLBAR_H,
        ))
    }
    /// 竖向滚动条滑块几何（无竖向可滚 = None）：track = 表格区右缘（横向条占位时上收），
    /// 滑块高按占比。
    pub fn vscrollbar(&self) -> Option<Rectangle> {
        let ext = self.scroll_extent();
        if !ext.v_visible {
            return None;
        }
        let track_y = self.header_h();
        let track_h = (self.rows_viewport_bottom() - track_y).max(0.0);
        let thumb_h = (track_h * track_h / (track_h + ext.max_y)).clamp(24.0, track_h.max(24.0));
        let t = (self.session.view.scroll_y / ext.max_y).clamp(0.0, 1.0);
        Some(rect(
            self.width - VSCROLLBAR_W,
            track_y + t * (track_h - thumb_h),
            VSCROLLBAR_W,
            thumb_h,
        ))
    }
    /// 内容坐标 → 列下标（col_x 为累计起点，二分定位；内容右界外 = None）。
    pub fn col_at(&self, content_x: f32) -> Option<usize> {
        let n = self.cache.col_w.len();
        if content_x < 0.0 || n == 0 {
            return None;
        }
        let index = self.cache.col_x.partition_point(|&x| x <= content_x).checked_sub(1)?;
        (index < n).then_some(index)
    }
    /// 内容坐标 → 行下标（row_y 为累计起点，二分定位；内容下界外 = None）。
    pub fn row_at(&self, content_y: f32) -> Option<usize> {
        let n = self.cache.row_h.len();
        if content_y < 0.0 || n == 0 {
            return None;
        }
        let index = self.cache.row_y.partition_point(|&y| y <= content_y).checked_sub(1)?;
        (index < n).then_some(index)
    }
    /// 只取位置口径（不携带视口宽高；伪尺寸取几何的替代入口）。
    pub fn positions(&self) -> LayoutPositions<'_> {
        // 复用本几何已备好的缓存：兜底布局只在 geo() 里建一次，逐格取矩形不重复重建
        LayoutPositions { session: self.session, cache: LayoutRef::Borrowed(&self.cache) }
    }
}

/// 布局缓存借用：会话有缓存时直接借，没有时自持一份按最小信息重建的兜底值。
///
/// 布局重建期间缓存会被 `take()` 走（variant 不能原地改），读路径此刻拿不到它；
/// 这里兜底重建而不是 panic——panic 会让 `take()` 的缓存永久丢失，此后每帧都炸。
pub enum LayoutRef<'a> {
    /// 会话自己的缓存。
    Borrowed(&'a LayoutCache),
    /// 会话没有缓存时的兜底布局（与会话里缓存的那份共享，按版本复用）。
    Owned(std::sync::Arc<LayoutCache>),
}

impl<'a> LayoutRef<'a> {
    /// 会话有缓存 = 直接借；没有 = 取会话自持的兜底布局（必要时先重建）。
    /// 兜底布局按数据版本 / 缩放 / 列数复用，同一帧内的多次访问只建一份。
    fn of(session: &'a TableSession, measure: bool) -> Self {
        if let Some(cache) = session.view.layout.as_ref() {
            return Self::Borrowed(cache);
        }
        if session.fallback_stale() {
            let built = std::sync::Arc::new(session.build_layout(WrapCache::default(), measure));
            *session.fallback_layout.borrow_mut() = Some(built);
        }
        match session.fallback_layout.borrow().clone() {
            Some(cache) => Self::Owned(cache),
            // 上面刚补齐；显式分支而不是 expect：读路径不该再有 panic 点
            None => Self::Owned(std::sync::Arc::new(
                session.build_layout(WrapCache::default(), measure),
            )),
        }
    }
}

impl std::ops::Deref for LayoutRef<'_> {
    type Target = LayoutCache;

    fn deref(&self) -> &LayoutCache {
        match self {
            Self::Borrowed(cache) => cache,
            Self::Owned(cache) => cache,
        }
    }
}

/// 只依赖行高列宽与滚动量的位置换算：不持有视口宽高，`max_scroll` / `rows_bottom`
/// 这类依赖视口尺寸的派生量在类型上不可达。
pub struct LayoutPositions<'a> {
    session: &'a TableSession,
    cache: LayoutRef<'a>,
}

impl LayoutPositions<'_> {
    pub fn header_h(&self) -> f32 {
        HEADER_H * self.session.view.zoom
    }
    pub fn status_h(&self) -> f32 {
        STATUS_H * self.session.view.zoom
    }
    pub fn gutter_w(&self) -> f32 {
        GUTTER_W * self.session.view.zoom
    }
    /// 单元格矩形（画布局部坐标）：与 [`cell_rect`] 同一算式，只取行高列宽与滚动量。
    pub fn cell_rect(&self, r: usize, c: usize) -> Rectangle {
        let x = self.cache.col_x[c] - self.session.view.scroll_x + self.gutter_w();
        let y = self.cache.row_y[r] - self.session.view.scroll_y + self.header_h();
        Rectangle::new(Point::new(x, y), Size::new(self.cache.col_w[c], self.cache.row_h[r]))
    }
    /// 行下缘 y（画布局部坐标）：气泡锚点用，算子与 [`cell_rect`] 的高度同源。
    pub fn row_bottom(&self, r: usize) -> f32 {
        self.cache.row_y[r] + self.cache.row_h[r] - self.session.view.scroll_y + self.header_h()
    }
}

/// 命中区域。
pub enum Hit {
    None,
    Corner,
    Header(usize),
    HeaderMenu(usize),
    HeaderResize(usize),
    /// 表头左缘的字段拖拽排序把手。
    HeaderGrip(usize),
    AddFieldCol,
    Gutter(usize),
    /// 行号格底部行高把手。
    GutterHandle(usize),
    /// 行号格拖拽钮。
    GutterGrip(usize),
    Cell(usize, usize),
    Status(usize),
    NewRow,
    /// 底缘横向滚动条。
    HScrollbar,
    /// 右缘竖向滚动条。
    VScrollbar,
}

/// 画布局部坐标 → 命中区域。
pub fn hit_at(g: &Geo, pos: Point) -> Hit {
    let header_h = g.header_h();
    let status_top = g.rows_bottom();
    if pos.y < header_h {
        if pos.x < g.gutter_w() {
            return Hit::Corner;
        }
        let cx = g.content_x(pos.x);
        if cx >= g.cols_w() {
            return Hit::AddFieldCol;
        }
        if let Some(c) = g.col_at(cx) {
            let right = g.cache.col_x[c] + g.cache.col_w[c];
            let left = g.cache.col_x[c];
            let local_x = pos.x - g.gutter_w() + g.session.view.scroll_x;
            // 拖宽把手（右缘 8px）先于 ⋮ 菜单（其左侧 10px）判定：两者区间相邻不重叠
            if local_x > right - COL_HANDLE_W * g.z {
                return Hit::HeaderResize(c);
            }
            if local_x > right - FIELD_BTN_W * g.z {
                return Hit::HeaderMenu(c);
            }
            if local_x < left + FIELD_GRIP_W * g.z {
                return Hit::HeaderGrip(c);
            }
            return Hit::Header(c);
        }
        return Hit::None;
    }
    if pos.y >= status_top {
        if pos.x >= g.gutter_w() {
            let cx = g.content_x(pos.x);
            if let Some(c) = g.col_at(cx) {
                return Hit::Status(c);
            }
        }
        return Hit::None;
    }
    // 横向滚动条条带（压在表格区底缘；有横向可滚才命中）
    if pos.y >= status_top - HSCROLLBAR_H && pos.x >= g.gutter_w() && g.hscrollbar().is_some() {
        return Hit::HScrollbar;
    }
    // 竖向滚动条条带（贴表格区右缘；有竖向可滚才命中）
    if pos.x >= g.width - VSCROLLBAR_W && pos.y >= header_h && g.vscrollbar().is_some() {
        return Hit::VScrollbar;
    }
    let cy = g.content_y(pos.y);
    // 条带 = 内容最后一格；内容下方的空白区同样算新增行（滚到底时条带落在视口内）
    if cy >= g.cache.content_h - NEW_ROW_H * g.z {
        // 行号列区段属覆盖层，新行条带从其右缘起（命中与绘制同口径）
        if pos.x < g.gutter_w() {
            return Hit::None;
        }
        return Hit::NewRow;
    }
    if pos.x < g.gutter_w() {
        let Some(r) = g.row_at(cy) else { return Hit::None };
        let row_top = g.cache.row_y[r] - g.session.view.scroll_y + header_h;
        let row_bottom = row_top + g.cache.row_h[r];
        if pos.y >= row_bottom - ROW_HANDLE_H * g.z {
            return Hit::GutterHandle(r);
        }
        let mid = row_top + g.cache.row_h[r] / 2.0;
        if (pos.y - mid).abs() <= GRIP_HIT_R * g.z {
            return Hit::GutterGrip(r);
        }
        return Hit::Gutter(r);
    }
    let cx = g.content_x(pos.x);
    if cx >= g.cols_w() {
        return Hit::None;
    }
    let Some(r) = g.row_at(cy) else { return Hit::None };
    let Some(c) = g.col_at(cx) else { return Hit::None };
    Hit::Cell(r, c)
}

/// 单元格矩形（画布局部坐标）。
pub fn cell_rect(g: &Geo, r: usize, c: usize) -> Rectangle {
    g.positions().cell_rect(r, c)
}

/// 画布局部坐标落在图片字段单元格 → (行 id, 字段 id)；非图片格与表头 / 状态栏不接收。
pub fn image_cell_at(session: &TableSession, size: Size, pos: Point) -> Option<(String, String)> {
    let g = geo(session, size);
    let Hit::Cell(r, c) = hit_at(&g, pos) else { return None };
    let field = session.data.fields.get(c)?;
    if field.field_type != "image" {
        return None;
    }
    Some((session.data.rows.get(r)?.id.clone(), field.id.clone()))
}

/// 自动行高：内容高 + 上下内衬，不低于 32 逻辑像素（随缩放）。
fn auto_row_height(content: f32, zoom: f32) -> f32 {
    (content + 2.0 * CELL_PAD_Y * zoom).max(32.0 * zoom)
}

/// 手动行高：磁盘存量可能小于下限，读取侧同样钳到把手命中区，再随缩放。
fn manual_row_height(height: f64, zoom: f32) -> f32 {
    (height as f32).max(table_ops::MIN_ROW_HEIGHT as f32) * zoom
}

/// 单元格内容自然高度（不含上下内衬；image 区自带高度）。字号、字体与换行宽口径与绘制一致：
/// 基准字号 × zoom 再叠加单元格样式字号，行数取编辑浮层同一套实测行段。
/// `wrap` 为 None = 本轮不做实测（该列正在被拖宽），行数改用字符估算。
fn cell_content_height(
    wrap: Option<&mut WrapCache>,
    field: &TableField,
    row: &TableRow,
    v: Option<&serde_json::Value>,
    col_w: f32,
    zoom: f32,
) -> f32 {
    // 图片字段恒按图片区计高：缺键与空图片值同口径，行高不取决于「曾否存过图」
    if field.field_type == "image" {
        let empty = serde_json::json!({ "images": [] });
        return image_area_height(v.unwrap_or(&empty), col_w, zoom);
    }
    let Some(v) = v else { return 0.0 };
    let st = table_ops::style_of(row, &field.id);
    let size = style_size(&st, base_font_size(field) * zoom, zoom).max(1.0);
    let text = match v.as_str() {
        Some(s) => s.to_string(),
        _ if v.is_number() => v.to_string(),
        _ => String::new(),
    };
    if text.is_empty() {
        return 0.0;
    }
    let wrap_w = wrap_width(col_w, zoom);
    // 行段照常实测：AI 格多出的行绘制时要截断，折行点得与编辑浮层同口径
    let lines = match wrap {
        Some(wrap) => wrap.lines(&text, size, cell_text_font(&st), wrap_w).len(),
        None => estimate_lines(&text, size, wrap_w).len(),
    };
    // AI 单元格不撑高行：恒按一行参与行高，超出部分绘制时截断（原文进编辑态看）
    if field.field_type == "ai" {
        return size * LINE_FACTOR;
    }
    lines as f32 * size * LINE_FACTOR
}

/// 在途草稿的内容高度（不含上下内衬）：口径同 [`cell_content_height`]，行数按草稿实测且不入缓存。
fn live_content_height(field: &TableField, row: &TableRow, draft: &str, col_w: f32, zoom: f32) -> f32 {
    if draft.is_empty() {
        return 0.0;
    }
    let st = table_ops::style_of(row, &field.id);
    let size = style_size(&st, base_font_size(field) * zoom, zoom).max(1.0);
    // AI 单元格的草稿同样不撑高行：原文在编辑浮层里看
    if field.field_type == "ai" {
        return size * LINE_FACTOR;
    }
    let lines = measure_live_lines(draft, size, cell_text_font(&st), wrap_width(col_w, zoom));
    lines as f32 * size * LINE_FACTOR
}

/// 图片单元格高度（轮播 = 主图区 + 多图队列条；九宫格 = 方块行高累计 + 内衬；
/// 空值（含缺键）= 整格添加热区的一档高度）。
fn image_area_height(v: &serde_json::Value, col_w: f32, zoom: f32) -> f32 {
    let images = table_ops::image_entries(v);
    if images.is_empty() {
        return 22.0 * zoom;
    }
    if table_ops::image_display(v) == Some("grid") {
        let cols = grid_cols(col_w, zoom, images.len());
        let tile_w = grid_tile_w(col_w, zoom, cols);
        let rows = images.len().div_ceil(cols);
        let tile_h = tile_w.min(IMAGE_GRID_SINGLE_MAX * zoom);
        rows as f32 * tile_h + (rows.saturating_sub(1)) as f32 * IMAGE_GAP * zoom + 8.0 * zoom
    } else {
        IMAGE_CAROUSEL_H * zoom + if images.len() > 1 { IMAGE_QUEUE_H * zoom } else { 0.0 }
    }
}

fn grid_cols(col_w: f32, zoom: f32, count: usize) -> usize {
    if count <= 2 {
        count
    } else if col_w >= IMAGE_GRID_WIDE_MIN * zoom {
        3
    } else {
        2
    }
}

fn grid_tile_w(col_w: f32, zoom: f32, cols: usize) -> f32 {
    let inner = col_w - 2.0 * CELL_PAD_X * zoom - 2.0 * zoom;
    ((inner - (cols.saturating_sub(1)) as f32 * IMAGE_GAP * zoom) / cols as f32).max(24.0 * zoom)
}

// ===== 文本估算（估宽口径见 ui::text；单行截断与缺行段时的兜底）=====

/// 按字符单位贪心断行的行段：本轮布局没覆盖该口径时的兜底，正文照样画得出，
/// 折行点与编辑浮层可能有字符级差异。
fn estimate_lines(text: &str, size: f32, max_w: f32) -> Vec<TextLine> {
    text.split('\n')
        .flat_map(|line| {
            let cells: Vec<(char, f32)> =
                line.chars().map(|ch| (ch, estimate_char_width(ch, size))).collect();
            greedy_wrap(&cells, max_w)
                .into_iter()
                .map(|(text, width)| TextLine { text, width })
        })
        .collect()
}

/// 字段基准字号：数字 / 时长列小一档。
fn base_font_size(field: &TableField) -> f32 {
    match field.field_type.as_str() {
        "number" | "duration" => num_font(),
        _ => cell_font(),
    }
}

/// 样式字体映射：默认随界面字体族，`serif` / `mono` 走系统通用族，其余值按族名解析。
pub fn style_font(st: &CellStyle) -> iced::Font {
    let base = crate::ui::regular();
    let family = match st.font.as_deref() {
        Some("serif") => iced::font::Family::Serif,
        Some("mono") => iced::font::Family::Monospace,
        Some(value) => named_family(value),
        None => base.family,
    };
    iced::Font { family, ..base }
}

/// 单元格字体值 → 字体族：旧中文预设键（hei/song/kai/fang）先换成对应系统字体名，
/// 再与族名一起按已安装清单解析；解析不到（含旧 `default` / `sans`）回落界面字体族。
fn named_family(value: &str) -> iced::font::Family {
    let name = match value {
        "hei" => "Microsoft YaHei",
        "song" => "SimSun",
        "kai" => "KaiTi",
        "fang" => "FangSong",
        other => other,
    };
    crate::ui::font::lookup(name).map_or_else(crate::ui::family, iced::font::Family::Name)
}

fn style_color(st: &CellStyle) -> Color {
    st.color.as_deref().and_then(parse_hex).unwrap_or(pal::text_primary())
}

/// 显示字号：基准字号随 zoom，样式字号（数据值）同样乘 zoom 保持同步缩放。
fn style_size(st: &CellStyle, base: f32, zoom: f32) -> f32 {
    st.size.map_or(base, |s| s as f32 * zoom)
}

// ===== 图片单元格布局 =====

/// 图片单元格子元素布局（绘制与命中共用；坐标相对画布）。
pub struct ImageLayout {
    pub main: Option<Rectangle>,
    /// 队列缩略图（真实图片下标、附件相对路径、绘制区）；窗口随当前页滚动，
    /// 故下标不等于切片位置，命中/重排必须用携带的真实下标。
    pub thumbs: Vec<(usize, String, Rectangle)>,
    /// 九宫格图块（真实图片下标、附件相对路径、绘制区）。
    pub tiles: Vec<(usize, String, Rectangle)>,
    pub mode_btn: Option<Rectangle>,
    pub add_btn: Option<Rectangle>,
    pub remove_btn: Option<Rectangle>,
    /// 空值的整格添加热区。
    pub empty_add: Option<Rectangle>,
    /// 队列条两端「窗口外还有图」的叠层覆盖区：左端 / 右端各自贴边时为空。
    pub fade_left: Option<Rectangle>,
    pub fade_right: Option<Rectangle>,
}

/// `current` = 轮播当前页（队列条据此居中滚动，当前页贴两端时窗口贴边）。
pub fn image_layout_of(cell: Rectangle, v: &serde_json::Value, zoom: f32, current: usize) -> ImageLayout {
    let images = table_ops::image_entries(v);
    let pad_x = CELL_PAD_X * zoom;
    let pad_y = CELL_PAD_Y * zoom;
    let inner = Rectangle::new(
        Point::new(cell.x + pad_x, cell.y + pad_y),
        Size::new((cell.width - 2.0 * pad_x).max(0.0), (cell.height - 2.0 * pad_y).max(0.0)),
    );
    if images.is_empty() {
        return ImageLayout {
            main: None,
            thumbs: vec![],
            tiles: vec![],
            mode_btn: None,
            add_btn: None,
            remove_btn: None,
            empty_add: Some(inner),
            fade_left: None,
            fade_right: None,
        };
    }
    let btn = 22.0 * zoom;
    let multi = images.len() > 1;
    let current = current.min(images.len() - 1);
    if table_ops::image_display(v) == Some("grid") {
        let cols = grid_cols(cell.width, zoom, images.len());
        let tile_w = grid_tile_w(cell.width, zoom, cols);
        let tile_h = tile_w.min(IMAGE_GRID_SINGLE_MAX * zoom);
        let mut tiles = Vec::new();
        for (i, img) in images.iter().enumerate() {
            let r = i / cols;
            let c = i % cols;
            tiles.push((
                i,
                img.to_string(),
                Rectangle::new(
                    Point::new(
                        inner.x + c as f32 * (tile_w + IMAGE_GAP * zoom),
                        inner.y + r as f32 * (tile_h + IMAGE_GAP * zoom),
                    ),
                    Size::new(tile_w, tile_h),
                ),
            ));
        }
        ImageLayout {
            main: None,
            thumbs: vec![],
            tiles,
            mode_btn: multi.then(|| Rectangle::new(inner.position(), Size::new(btn, btn))),
            add_btn: Some(Rectangle::new(
                Point::new(inner.x + btn + IMAGE_GAP * zoom, inner.y),
                Size::new(btn, btn),
            )),
            remove_btn: None,
            empty_add: None,
            fade_left: None,
            fade_right: None,
        }
    } else {
        let queue_h = if multi { IMAGE_QUEUE_H * zoom } else { 0.0 };
        let main = Rectangle::new(inner.position(), Size::new(inner.width, (inner.height - queue_h).max(0.0)));
        // 队列条仅多图时存在（单图 = 主图区铺满，无缩略图行）；
        // 数量超出格宽时截断（canvas 无逐格裁剪，画出去会盖到邻格，命中也落邻格）；
        // 窗口以当前页居中（前后半窗），当前页贴两端时窗口贴边——当前页两侧都有缩略图，
        // 多图不会被「恰好排满一窗」遮住；窗口按当前页现算，图片增删后无需钳制
        let mut thumbs = Vec::new();
        let mut fade_left = None;
        let mut fade_right = None;
        if multi {
            let thumb_step = (IMAGE_THUMB + IMAGE_GAP) * zoom;
            let capacity = (((inner.width - 4.0 * zoom) / thumb_step).floor() as usize).max(1);
            let start = current
                .saturating_sub(capacity / 2)
                .min(images.len().saturating_sub(capacity));
            for (i, img) in images.iter().enumerate().skip(start).take(capacity) {
                let j = i - start;
                thumbs.push((
                    i,
                    img.to_string(),
                    Rectangle::new(
                        Point::new(
                            inner.x + 2.0 * zoom + j as f32 * (IMAGE_THUMB + IMAGE_GAP) * zoom,
                            inner.y + main.height + 4.0 * zoom,
                        ),
                        Size::new(IMAGE_THUMB * zoom, IMAGE_THUMB * zoom),
                    ),
                ));
            }
            // 窗口外还有图的一侧在边界缩略图上叠半透明遮罩（绘制带省略号），
            // 贴边一侧没有更多图，不出遮罩
            let fade_w = |r: &Rectangle| (r.width * IMAGE_FADE_FRAC).max(6.0 * zoom).min(r.width);
            if let (Some((first_idx, _, first)), Some((_, _, last))) = (thumbs.first(), thumbs.last()) {
                if *first_idx > 0 {
                    fade_left = Some(rect(first.x, first.y, fade_w(first), first.height));
                }
                if *first_idx + thumbs.len() < images.len() {
                    fade_right = Some(rect(last.x + last.width - fade_w(last), last.y, fade_w(last), last.height));
                }
            }
        }
        ImageLayout {
            main: Some(main),
            thumbs,
            tiles: vec![],
            mode_btn: multi.then(|| Rectangle::new(inner.position(), Size::new(btn, btn))),
            add_btn: Some(Rectangle::new(
                Point::new(inner.x + btn + IMAGE_GAP * zoom, inner.y),
                Size::new(btn, btn),
            )),
            remove_btn: Some(Rectangle::new(
                Point::new(inner.x + inner.width - btn, inner.y),
                Size::new(btn, btn),
            )),
            empty_add: None,
            fade_left,
            fade_right,
        }
    }
}

/// 灯箱当前图的仓库相对路径（与绘制同口径：越界索引钳到末页；图已删 = None）。
pub fn lightbox_rel(session: &TableSession, lb: &Lightbox) -> Option<String> {
    let entries = session
        .data
        .rows
        .iter()
        .find(|row| row.id == lb.row_id)?
        .values
        .get(&lb.field_id)
        .map(table_ops::image_entries)?;
    let index = lb.index.min(entries.len().checked_sub(1)?);
    entries.get(index).map(|rel| (*rel).to_string())
}

/// 当前真正会画出来的图片引用（去重）：轮播当前页 + 可见队列缩略图、九宫格全部图块，
/// 以及打开中的灯箱当前页。加载与纹理常驻都以此为准，不预载画不到的图。
pub fn visible_image_rels(session: &TableSession, size: Size) -> Vec<String> {
    if session.view.layout.is_none()
        || !session.data.fields.iter().any(|field| field.field_type == "image")
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if size.width >= 1.0 && size.height >= 1.0 {
        let g = geo(session, size);
        let data = &session.data;
        let view = &session.view;
        // 面板太矮时 visible_rows 会回落成全表：先确认行区真的露出了一部分
        let rows_fit = g.rows_viewport_bottom() > g.header_h();
        let (first, last) = g.visible_rows(data.rows.len());
        if rows_fit {
            if let Some((c0, c1)) = g.visible_cols(data.fields.len()) {
                for r in first..=last {
                    let Some(row) = data.rows.get(r) else { continue };
                    for c in c0..=c1 {
                        let Some(field) = data.fields.get(c) else { continue };
                        if field.field_type != "image" {
                            continue;
                        }
                        let Some(value) = row.values.get(&field.id) else { continue };
                        let images = table_ops::image_entries(value);
                        if images.is_empty() {
                            continue;
                        }
                        let current = view
                            .carousel_index(&row.id, &field.id)
                            .unwrap_or(0)
                            .min(images.len() - 1);
                        let layout = image_layout_of(cell_rect(&g, r, c), value, g.z, current);
                        // 轮播主图 = 当前页；九宫格没有主图，图块在 tiles 里
                        if layout.main.is_some() {
                            let rel = images[current].to_string();
                            if seen.insert(rel.clone()) {
                                out.push(rel);
                            }
                        }
                        // 滑动跟手时绘制相邻页，预载跟着带上
                        let swiping = view.swipe.as_ref().is_some_and(|swipe| {
                            swipe.row_id == row.id
                                && swipe.field_id == field.id
                                && swipe.dx != 0.0
                        });
                        if swiping {
                            for offset in [-1i32, 1] {
                                let page = current.checked_add_signed(offset as isize);
                                let Some(page) = page else { continue };
                                let Some(rel) = images.get(page) else { continue };
                                if seen.insert((*rel).to_string()) {
                                    out.push((*rel).to_string());
                                }
                            }
                        }
                        for (_, rel, _) in layout.thumbs.iter().chain(layout.tiles.iter()) {
                            if seen.insert(rel.clone()) {
                                out.push(rel.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(rel) = view_lightbox_rel(session) {
        if seen.insert(rel.clone()) {
            out.push(rel);
        }
    }
    out
}

fn view_lightbox_rel(session: &TableSession) -> Option<String> {
    session.view.lightbox.as_ref().and_then(|lightbox| lightbox_rel(session, lightbox))
}

// ===== 部件 =====

/// 表格自绘部件（State = ()；全部会话态在 App.table.view）。
pub struct TableView<'a> {
    pub session: &'a TableSession,
    pub window: iced::window::Id,
    /// 远端协作者选区（App 侧在场状态解析后的只读快照）。
    pub remote: &'a [crate::table_collab::RemoteSelection],
}

impl canvas::Program<Message> for TableView<'_> {
    type State = ();

    fn update(
        &self,
        _state: &mut Self::State,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> Option<iced::widget::Action<Message>> {
        use iced::mouse::Event as MouseEv;
        use canvas::Event as Ev;
        let window = self.window;
        match event {
            Ev::Mouse(MouseEv::ButtonPressed(iced::mouse::Button::Left)) => {
                cursor.position_in(bounds).map(|p| {
                    iced::widget::Action::publish(Message::Table(TableMsg::Press {
                        window,
                        pos: p,
                        size: bounds.size(),
                        origin: bounds.position(),
                    }))
                    .and_capture()
                })
            }
            // 中键 = 平移起手（单元格 / 表头 / 滚动条上都可起手）
            Ev::Mouse(MouseEv::ButtonPressed(iced::mouse::Button::Middle)) => {
                cursor.position_in(bounds).map(|p| {
                    iced::widget::Action::publish(Message::Table(TableMsg::PanPress { pos: p }))
                        .and_capture()
                })
            }
            Ev::Mouse(MouseEv::ButtonPressed(iced::mouse::Button::Right)) => {
                cursor.position_in(bounds).map(|p| {
                    iced::widget::Action::publish(Message::Table(TableMsg::Context { window, pos: p, size: bounds.size() }))
                        .and_capture()
                })
            }
            Ev::Mouse(MouseEv::CursorMoved { .. }) => {
                // 平移捕获期间光标可越出画布：绝对坐标换算回画布局部
                let pos = if self.session.view.pan_drag.is_some() {
                    cursor.position_from(bounds.position())
                } else {
                    cursor.position_in(bounds)
                };
                pos.map(|p| {
                    iced::widget::Action::publish(Message::Table(TableMsg::Move {
                        window,
                        pos: p,
                        size: bounds.size(),
                        origin: bounds.position(),
                    }))
                })
            }
            // 会话在途时松手可能落在画布外或窗口外：按窗口坐标回算（坐标不可得就沿用
            // 最近悬停点），会话不能滞留。无会话时只认画布内——画布内的同批按压与松手
            // 仍要成对发出，画布外则不截走落在其它面板上的松开。
            Ev::Mouse(MouseEv::ButtonReleased(iced::mouse::Button::Left)) => {
                let p = if self.session.view.left_gesture_active() {
                    release_point(cursor, bounds, self.session.view.hover)
                } else {
                    cursor.position_in(bounds)?
                };
                Some(iced::widget::Action::publish(Message::Table(TableMsg::Release(p))).and_capture())
            }
            Ev::Mouse(MouseEv::ButtonReleased(iced::mouse::Button::Middle)) => {
                let p = if self.session.view.pan_drag.is_some() {
                    release_point(cursor, bounds, self.session.view.hover)
                } else {
                    cursor.position_in(bounds)?
                };
                Some(iced::widget::Action::publish(Message::Table(TableMsg::PanRelease(p))).and_capture())
            }
            Ev::Mouse(MouseEv::WheelScrolled { delta }) => {
                // iced 把全窗口鼠标事件广播给所有 widget：只认光标落在画布内的滚轮（防跨面板串扰）
                cursor.position_in(bounds)?;
                let (dx, dy) = match delta {
                    iced::mouse::ScrollDelta::Lines { x, y } => (x * WHEEL_LINE_PX, y * WHEEL_LINE_PX),
                    iced::mouse::ScrollDelta::Pixels { x, y } => (*x, *y),
                };
                Some(iced::widget::Action::publish(Message::Table(TableMsg::Wheel {
                    delta_y: dy,
                    delta_x: dx,
                })))
            }
            // 画布真实尺寸 / 原点是重绘时才拿得到的事实：变了就上报，打开 / 切标签 / 改面板
            // 尺寸后图片不必等鼠标事件才加载，拖入落点换算也不依赖指针消息；表格视图全局唯一，
            // 同一窗口同一尺寸只上报一次，不会回环
            Ev::Window(iced::window::Event::RedrawRequested(_)) => {
                let size = bounds.size();
                if size.width < 1.0 || size.height < 1.0 {
                    return None;
                }
                let origin = bounds.position();
                let view = &self.session.view;
                let known = view.canvas_viewport == Some((window, size))
                    && view
                        .canvas_origin
                        .is_some_and(|(w, p)| w == window && p == origin);
                (!known).then(|| {
                    iced::widget::Action::publish(Message::Table(TableMsg::Viewport {
                        window,
                        size,
                        origin,
                    }))
                })
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        pin_visible_thumbs(self.session, renderer, bounds.size());
        draw_table(
            self.session,
            &mut frame,
            bounds.size(),
            cursor.position_in(bounds),
            self.remote,
        );
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        bounds: Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> iced::mouse::Interaction {
        // 平移不受画布边界限制：越出画布仍按住中键，光标保持抓取态
        if self.session.view.pan_drag.is_some() {
            return iced::mouse::Interaction::Grabbing;
        }
        let Some(p) = cursor.position_in(bounds) else {
            return iced::mouse::Interaction::default();
        };
        let g = geo(self.session, bounds.size());
        match hit_at(&g, p) {
            Hit::GutterHandle(_) => iced::mouse::Interaction::ResizingRow,
            Hit::HeaderResize(_) => iced::mouse::Interaction::ResizingColumn,
            Hit::GutterGrip(_) | Hit::HeaderGrip(_) => iced::mouse::Interaction::Grab,
            // 状态栏列格可点开计算菜单
            Hit::Status(_) => iced::mouse::Interaction::Pointer,
            _ => iced::mouse::Interaction::default(),
        }
    }
}

/// 松手坐标：窗口绝对坐标换算回画布局部；光标不可得时退回最近悬停点。
fn release_point(cursor: iced::mouse::Cursor, bounds: Rectangle, hover: Point) -> Point {
    cursor.position_from(bounds.position()).unwrap_or(hover)
}

impl<'a> From<TableView<'a>> for Element<'a, Message> {
    fn from(w: TableView<'a>) -> Element<'a, Message> {
        Canvas::new(w).width(Length::Fill).height(Length::Fill).into()
    }
}

/// 表格 chrome 覆盖层：表头 / 状态栏 / 滚动条。canvas 的文字与图片恒渲染在同画布
/// 所有几何之上（iced 层级限制），行内容画在本画布会透底——由本覆盖层作为后续
/// widget 压住。事件全部让位下层画布（命中仍在 body 命中层）。
pub struct TableChrome<'a> {
    pub session: &'a TableSession,
}

impl canvas::Program<Message> for TableChrome<'_> {
    type State = ();

    fn update(
        &self,
        _state: &mut Self::State,
        _event: &canvas::Event,
        _bounds: Rectangle,
        _cursor: iced::mouse::Cursor,
    ) -> Option<iced::widget::Action<Message>> {
        None
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        draw_chrome(self.session, &mut frame, bounds.size(), cursor.position_in(bounds));
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        _bounds: Rectangle,
        _cursor: iced::mouse::Cursor,
    ) -> iced::mouse::Interaction {
        iced::mouse::Interaction::None
    }
}

impl<'a> From<TableChrome<'a>> for Element<'a, Message> {
    fn from(w: TableChrome<'a>) -> Element<'a, Message> {
        Canvas::new(w).width(Length::Fill).height(Length::Fill).into()
    }
}

/// 构建 Geo（布局缓存由 touch/zoom 变更路径保证最新）。
/// 会话没有缓存时（首帧 / 重建中途）按当前数据兜底重建一份，绘制照常出图而不是整帧 panic。
pub fn geo(session: &TableSession, size: Size) -> Geo<'_> {
    Geo {
        session,
        cache: LayoutRef::of(session, false),
        width: size.width,
        height: size.height,
        z: session.view.zoom,
    }
}

/// 位置口径入口：同一份布局缓存与滚动量，不含视口尺寸。
pub fn layout_positions(session: &TableSession) -> LayoutPositions<'_> {
    LayoutPositions { session, cache: LayoutRef::of(session, false) }
}

// ===== 绘制 =====

/// 可见区缩略图纹理的常驻登记（滚动回来时不重传；预算见 [`THUMB_PIN_BUDGET`]）。
///
/// 只登记已经绘制过、纹理已上传的图：登记只取分配，不触发上传。未就绪的留到下一帧。
fn pin_visible_thumbs(session: &TableSession, renderer: &iced::Renderer, size: Size) {
    use iced::advanced::image::Renderer as _;

    if session.view.images.is_empty() || session.view.layout.is_none() {
        return;
    }
    let visible: HashSet<String> = visible_image_rels(session, size).into_iter().collect();
    for rel in &visible {
        if session.view.pins.borrow().contains(rel) {
            continue;
        }
        let Some(cached) = session.view.images.get(rel) else { continue };
        // 已绘制过 = 纹理已上传：此时取分配不会触发上传（也不阻塞在这一帧）
        if !cached.drawn.get() || renderer.measure_image(&cached.thumb).is_none() {
            continue;
        }
        if let Ok(allocation) = renderer.load_image(&cached.thumb) {
            session.view.pins.borrow_mut().pin(rel.clone(), allocation, &visible);
        }
    }
}

fn draw_table(
    session: &TableSession,
    frame: &mut canvas::Frame,
    size: Size,
    hover: Option<Point>,
    remote: &[crate::table_collab::RemoteSelection],
) {
    let g = geo(session, size);
    let view = &session.view;
    let data = &session.data;
    let w = g.width;
    let h = g.height;

    // 背景（表头 / 状态栏带体在行内容之后再铺：滚入内容被不透明压住，不透底）
    frame.fill_rectangle(Point::ORIGIN, Size::new(w, h), pal::bg_primary());

    let region = table_ops::region_of(view.selection.as_ref(), &data.fields, &data.rows);
    let remote_regions = remote_regions_of(data, remote);

    // 行 / 列选中淡底
    match &view.selection {
        Some(TableSelection::Row(id)) => {
            if let Some(r) = data.rows.iter().position(|x| &x.id == id) {
                let y = g.cache.row_y[r] - view.scroll_y + g.header_h();
                if y + g.cache.row_h[r] > g.header_h() && y < g.rows_bottom() {
                    frame.fill_rectangle(Point::new(0.0, y), Size::new(w, g.cache.row_h[r]), pal::accent_soft());
                }
            }
        }
        Some(TableSelection::Column(id)) => {
            if let Some(c) = data.fields.iter().position(|f| &f.id == id) {
                let x = g.cache.col_x[c] - view.scroll_x + g.gutter_w();
                frame.fill_rectangle(
                    Point::new(x, g.header_h()),
                    Size::new(g.cache.col_w[c], g.rows_bottom() - g.header_h()),
                    pal::accent_soft(),
                );
            }
        }
        _ => {}
    }

    // 可见行 / 列范围（横向不可见的列不参与遍历）
    let (first, last) = g.visible_rows(data.rows.len());
    let cols = g.visible_cols(data.fields.len());

    for r in first..=last {
        let Some(row) = data.rows.get(r) else { continue };
        let y = g.cache.row_y[r] - view.scroll_y + g.header_h();
        let rh = g.cache.row_h[r];
        if y + rh < g.header_h() || y > g.rows_bottom() {
            continue;
        }
        // 行边线（行号列区段由 chrome 覆盖层绘制）
        frame.fill_rectangle(Point::new(g.gutter_w(), y + rh - 1.0), Size::new(w - g.gutter_w(), 1.0), pal::border_subtle());

        // 各列
        let Some((c0, c1)) = cols else { continue };
        for c in c0..=c1 {
            let Some(field) = data.fields.get(c) else { continue };
            let x = g.cache.col_x[c] - view.scroll_x + g.gutter_w();
            let cell = rect(x, y, g.cache.col_w[c], rh);
            let st = table_ops::style_of(row, &field.id);
            if let Some(bg) = st.bg.as_deref().and_then(parse_hex) {
                frame.fill_rectangle(cell.position(), cell.size(), bg);
            }
            draw_cell_content(session, &g, frame, r, c, cell, row, field, &st, hover);
            frame.fill_rectangle(Point::new(x + g.cache.col_w[c] - 1.0, y), Size::new(1.0, rh), pal::border_subtle());
        }
    }

    // 图片拖拽跟随影子（行循环之外绘制，避免被后画单元格覆盖）
    if let Some(drag) = &view.img_drag {
        if let Some(cached) = view.images.get(&drag.rel) {
            let size = IMAGE_THUMB * g.z * 1.12;
            let rect = Rectangle::new(
                Point::new(drag.pos.x - size / 2.0, drag.pos.y - size / 2.0),
                Size::new(size, size),
            );
            let mut img = iced::advanced::image::Image::new(cached.thumb.clone());
            img.opacity = 0.92;
            frame.draw_image(rect, img);
        }
    }

    // 「+ 新行」= 内容最后一格（内容高度已含条带；可见性与行同口径按行区裁）
    let strip_h = NEW_ROW_H * g.z;
    let new_row_y = g.cache.content_h - strip_h - view.scroll_y + g.header_h();
    if new_row_y + strip_h > g.header_h() && new_row_y < g.rows_bottom() {
        let nr = rect(g.gutter_w(), new_row_y, (g.total_w() - view.scroll_x - g.gutter_w()).max(0.0), strip_h);
        let hovered = hover.is_some_and(|p| nr.contains(p));
        if hovered {
            frame.fill_rectangle(nr.position(), nr.size(), pal::hover());
        }
        draw_icon(frame, "plus", Point::new(nr.x + 10.0 * g.z, nr.y + (nr.height - 12.0 * g.z) / 2.0), 12.0 * g.z, pal::text_muted());
        fill_text(
            frame,
            "新行",
            Point::new(nr.x + 26.0 * g.z, nr.y + (nr.height - num_font() * g.z * LINE_FACTOR) / 2.0),
            num_font() * g.z,
            ui_font(),
            pal::text_muted(),
        );
    }

    // 表头 / 状态栏 / 滚动条在 chrome 覆盖层绘制（draw_chrome）

    // 远端协作者选区（描边常驻，名签仅悬停显示）：本机选中框最后画，压过远端描边
    draw_remote_outlines(&g, frame, &remote_regions, hover);

    // 选中框描边（2px 强调色贴格内缘，编辑态边框同用此框）
    if let Some(region) = region {
        let x0 = g.cache.col_x[region.col_start] - view.scroll_x + g.gutter_w();
        let x1 = g.cache.col_x[region.col_end] + g.cache.col_w[region.col_end] - view.scroll_x + g.gutter_w();
        let y0 = g.cache.row_y[region.row_start] - view.scroll_y + g.header_h();
        let y1 = g.cache.row_y[region.row_end] + g.cache.row_h[region.row_end] - view.scroll_y + g.header_h();
        let bw = 2.0 * g.z;
        for line in [
            rect(x0, y0, x1 - x0, bw),
            rect(x0, y1 - bw, x1 - x0, bw),
            rect(x0, y0, bw, y1 - y0),
            rect(x1 - bw, y0, bw, y1 - y0),
        ] {
            frame.fill_rectangle(line.position(), line.size(), pal::accent());
        }
    }

    // 拖拽图片落入的目标高亮（文件树 / 系统文件拖入）
    if let Some(target) = &view.image_drop {
        let (row, col) = (
            data.rows.iter().position(|x| x.id == target.row_id),
            data.fields.iter().position(|f| f.id == target.field_id),
        );
        if let (Some(r), Some(c)) = (row, col) {
            let x = g.cache.col_x[c] - view.scroll_x + g.gutter_w();
            let y = g.cache.row_y[r] - view.scroll_y + g.header_h();
            let w = g.cache.col_w[c];
            let h = g.cache.row_h[r];
            let visible = y + h > g.header_h()
                && y < g.rows_bottom()
                && x + w > g.gutter_w()
                && x < g.cols_viewport_right();
            if visible {
                frame.fill_rectangle(Point::new(x, y), Size::new(w, h), pal::accent_soft());
                let bw = 2.0 * g.z;
                for line in [
                    rect(x, y, w, bw),
                    rect(x, y + h - bw, w, bw),
                    rect(x, y, bw, h),
                    rect(x + w - bw, y, bw, h),
                ] {
                    frame.fill_rectangle(line.position(), line.size(), pal::accent());
                }
            }
        }
    }

    // 行拖拽插入线
    if let Some(reo) = &view.reorder {
        if reo.active {
            let y = insert_line_y(&g, reo.insert_at);
            frame.fill_rectangle(Point::new(g.gutter_w(), y - 1.0), Size::new(w - g.gutter_w(), 2.0), pal::accent());
        }
    }
    // 字段拖拽插入线（表头以下的内容区；表头带体由 chrome 覆盖层绘制，线画上去会被盖掉）
    if let Some(reo) = &view.field_reorder {
        if reo.active {
            let x = field_insert_line_x(&g, reo.insert_at);
            let top = g.header_h();
            let bottom = g.rows_viewport_bottom();
            if x >= g.gutter_w() && x <= g.cols_viewport_right() && bottom > top {
                frame.fill_rectangle(Point::new(x - 1.0, top), Size::new(2.0, bottom - top), pal::accent());
            }
        }
    }
}

/// 字段插入线 x（画布局部坐标）：插入位左缘；列尾取最后一列右缘。
fn field_insert_line_x(g: &Geo, at: usize) -> f32 {
    let x = g.cache.col_x.get(at).copied().unwrap_or_else(|| g.cols_w());
    x - g.session.view.scroll_x + g.gutter_w()
}

/// 远端选区 → 行列区域（行 / 字段 id 已失效的条目跳过：对端删行后自然不画）。
fn remote_regions_of<'a>(
    data: &TableFile,
    remote: &'a [crate::table_collab::RemoteSelection],
) -> Vec<(table_ops::Region, Color, &'a str)> {
    remote
        .iter()
        .filter_map(|entry| {
            table_ops::region_of(Some(&entry.selection), &data.fields, &data.rows)
                .map(|region| (region, entry.color, entry.name.as_str()))
        })
        .collect()
}

/// 远端选区描边（画在内容之上、本机选中框之下）：区域裁到可视内容区。
/// 悬停命中某选区时附加该成员名签——表格格面密集，名签常驻会压住单元格内容。
fn draw_remote_outlines(
    g: &Geo,
    frame: &mut canvas::Frame,
    regions: &[(table_ops::Region, Color, &str)],
    hover: Option<Point>,
) {
    if regions.is_empty() {
        return;
    }
    let view = &g.session.view;
    let top = g.header_h();
    // 底界用行区视口（滚动条占位时已上收）：否则选区下边框会被滚动条轨道盖掉
    let bottom = g.rows_viewport_bottom();
    let left = g.gutter_w();
    let right = g.cols_viewport_right().min(g.width);
    let bw = REMOTE_BORDER_W * g.z;
    // 悬停名签避让簿：多人同时选中同区域时逐个下移一档，不互相盖住
    let mut placed: Vec<Rectangle> = Vec::new();
    for (region, color, name) in regions {
        let x0 = g.cache.col_x[region.col_start] - view.scroll_x + left;
        let x1 =
            g.cache.col_x[region.col_end] + g.cache.col_w[region.col_end] - view.scroll_x + left;
        let y0 = g.cache.row_y[region.row_start] - view.scroll_y + top;
        let y1 = g.cache.row_y[region.row_end] + g.cache.row_h[region.row_end] - view.scroll_y + top;
        if x1 <= left || x0 >= right || y1 <= top || y0 >= bottom {
            continue;
        }
        let (bx0, bx1) = (x0.max(left), x1.min(right));
        let (by0, by1) = (y0.max(top), y1.min(bottom));
        for line in [
            rect(bx0, by0, bx1 - bx0, bw),
            rect(bx0, by1 - bw, bx1 - bx0, bw),
            rect(bx0, by0, bw, by1 - by0),
            rect(bx1 - bw, by0, bw, by1 - by0),
        ] {
            frame.fill_rectangle(line.position(), line.size(), *color);
        }
        // 悬停命中：名签跟随鼠标（贴选区角会被表头 / 行高挤到格内压住内容）
        if let Some(at) = hover {
            if at.x >= bx0 && at.x <= bx1 && at.y >= by0 && at.y <= by1 {
                draw_remote_tag(frame, at, name, *color, g.width, g.height, &mut placed);
            }
        }
    }
}

/// 悬停名签：跟随鼠标，右 / 下越界时翻到锚点另一侧（锚点 = 鼠标在画布内的位置）。
fn draw_remote_tag(
    frame: &mut canvas::Frame,
    at: Point,
    name: &str,
    color: Color,
    max_w: f32,
    max_h: f32,
    placed: &mut Vec<Rectangle>,
) {
    if name.is_empty() {
        return;
    }
    let size = pal::fs_micro();
    let label = ellipsize_estimated(name, pal::REMOTE_TAG_MAX_W, size);
    let tag_w = estimate_width(&label, size) + pal::REMOTE_TAG_PAD_X * 2.0;
    let tag_h = size + pal::REMOTE_TAG_PAD_Y * 2.0;
    let mut tag_x = at.x + 12.0;
    if tag_x + tag_w > max_w {
        tag_x = (at.x - 12.0 - tag_w).max(0.0);
    }
    let mut tag_y = at.y + 14.0;
    if tag_y + tag_h > max_h {
        tag_y = (at.y - 14.0 - tag_h).max(0.0);
    }
    for _ in 0..4 {
        let candidate = rect(tag_x, tag_y, tag_w, tag_h);
        if !placed.iter().any(|p| p.intersects(&candidate)) {
            break;
        }
        tag_y += tag_h + pal::REMOTE_TAG_GAP;
    }
    if tag_y + tag_h > max_h {
        return;
    }
    let tag = rect(tag_x, tag_y, tag_w, tag_h);
    frame.fill(
        &Path::rounded_rectangle(tag.position(), tag.size(), pal::REMOTE_TAG_RADIUS.into()),
        color,
    );
    fill_text(
        frame,
        &label,
        Point::new(tag_x + pal::REMOTE_TAG_PAD_X, tag_y + pal::REMOTE_TAG_PAD_Y),
        size,
        crate::ui::bold(),
        pal::text_on(color),
    );
    placed.push(tag);
}

fn insert_line_y(g: &Geo, at: usize) -> f32 {
    let y = g.cache.row_y.get(at).copied().unwrap_or(g.cache.content_h - NEW_ROW_H * g.z);
    y - g.session.view.scroll_y + g.header_h()
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Rectangle {
    Rectangle::new(Point::new(x, y), Size::new(w.max(0.0), h.max(0.0)))
}

fn ui_font() -> iced::Font {
    crate::ui::regular()
}

fn mono_font() -> iced::Font {
    crate::ui::mono()
}

/// 基础文本（左上锚定，Wrapping::None——换行由行段测量负责）。
/// 字距恒用 Advanced：与编辑浮层的排版口径一致，切换编辑时同一行文字才不跳位。
fn fill_text(frame: &mut canvas::Frame, content: &str, pos: Point, size: f32, font: iced::Font, color: Color) {
    if content.is_empty() || size <= 0.0 {
        return;
    }
    frame.fill_text(
        canvas::Text {
            content: content.to_string(),
            position: pos,
            max_width: f32::INFINITY,
            color,
            size: size.into(),
            line_height: iced::advanced::text::LineHeight::Relative(LINE_FACTOR),
            font,
            align_x: iced::advanced::text::Alignment::Left,
            align_y: alignment::Vertical::Top,
            shaping: iced::advanced::text::Shaping::Advanced,
        },
    );
}

/// 图标描边（24 单位视框缩放到 size 见方，2 单位描边随缩放，下限 1px）。
fn draw_icon(frame: &mut canvas::Frame, name: &str, pos: Point, size: f32, color: Color) {
    let Some(subpaths) = polylines(name) else { return };
    let k = size / 24.0;
    let stroke = Stroke {
        style: canvas::Style::Solid(color),
        width: (2.0 * k).max(1.0),
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        line_dash: LineDash { segments: &[], offset: 0 },
    };
    frame.with_save(|f| {
        f.translate(Vector::new(pos.x, pos.y));
        f.scale(k);
        for poly in subpaths {
            if poly.len() < 2 {
                continue;
            }
            let path = Path::new(|p| {
                p.move_to(Point::new(poly[0][0], poly[0][1]));
                for pt in &poly[1..] {
                    p.line_to(Point::new(pt[0], pt[1]));
                }
            });
            f.stroke(&path, stroke);
        }
    });
}

/// chrome 覆盖层内容：行号列 / 表头 / 状态栏带体 + 滚动条 + 图片单元格 hover 圆钮
/// （覆盖在同画布行内容之上，滚动不透底）。
fn draw_chrome(session: &TableSession, frame: &mut canvas::Frame, size: Size, hover: Option<Point>) {
    let g = geo(session, size);
    let view = &session.view;
    // 行号列最先画：部分滚出可视区的行会画过表头/状态栏区带，由其后的不透明底色压回
    draw_gutter(session, &g, frame);
    frame.fill_rectangle(Point::ORIGIN, Size::new(g.width, g.header_h()), pal::bg_secondary());
    draw_header(session, &g, frame);
    frame.fill_rectangle(Point::new(0.0, g.rows_bottom()), Size::new(g.width, g.status_h()), pal::bg_secondary());
    draw_status(session, &g, frame, hover);
    // 横向滚动条（无横向可滚 = 不画）；滑块三态与 ui::scroll 同语言：
    // 悬停轨道即亮（拖动 ACCENT / 悬停 TEXT_SECONDARY / 常态 BORDER_STRONG）
    if let Some(bar) = g.hscrollbar() {
        let track = rect(g.gutter_w(), bar.y, g.width - g.gutter_w(), HSCROLLBAR_H);
        frame.fill_rectangle(track.position(), track.size(), pal::bg_sunken());
        frame.fill_rectangle(Point::new(track.x, track.y), Size::new(track.width, 1.0), pal::border_subtle());
        let thumb = if view.hscroll_drag.is_some() {
            pal::accent()
        } else if hover.is_some_and(|p| track.contains(p)) {
            pal::text_secondary()
        } else {
            pal::border_strong()
        };
        frame.fill_rectangle(bar.position(), bar.size(), thumb);
    }
    // 竖向滚动条（无竖向可滚 = 不画）；轨道高 = 行区视口高（横向条占位时上收），滑块三态同上
    if let Some(bar) = g.vscrollbar() {
        let track = rect(g.width - VSCROLLBAR_W, g.header_h(), VSCROLLBAR_W, g.rows_viewport_bottom() - g.header_h());
        frame.fill_rectangle(track.position(), track.size(), pal::bg_sunken());
        let thumb = if view.vscroll_drag.is_some() {
            pal::accent()
        } else if hover.is_some_and(|p| track.contains(p)) {
            pal::text_secondary()
        } else {
            pal::border_strong()
        };
        frame.fill_rectangle(bar.position(), bar.size(), thumb);
    }
    draw_image_overflow(session, &g, frame);
    draw_image_buttons(session, &g, frame, hover);
}

/// 可见区内的图片单元格遍历（行优先）：回调收到格子矩形、图片值与轮播页，返回 false 即停。
fn for_each_visible_image_cell(
    session: &TableSession,
    g: &Geo,
    mut visit: impl FnMut(Rectangle, &serde_json::Value, usize) -> bool,
) {
    let view = &session.view;
    let data = &session.data;
    let (first, last) = g.visible_rows(data.rows.len());
    let Some((c0, c1)) = g.visible_cols(data.fields.len()) else { return };
    for r in first..=last {
        let Some(row) = data.rows.get(r) else { continue };
        let y = g.cache.row_y[r] - view.scroll_y + g.header_h();
        let rh = g.cache.row_h[r];
        if y + rh < g.header_h() || y > g.rows_bottom() {
            continue;
        }
        for c in c0..=c1 {
            let Some(field) = data.fields.get(c) else { continue };
            if field.field_type != "image" {
                continue;
            }
            let Some(v) = row.values.get(&field.id) else { continue };
            if table_ops::image_entries(v).is_empty() {
                continue;
            }
            let idx = view.carousel_index(&row.id, &field.id).unwrap_or(0);
            let cell = rect(g.cache.col_x[c] - view.scroll_x + g.gutter_w(), y, g.cache.col_w[c], rh);
            if !visit(cell, v, idx) {
                return;
            }
        }
    }
}

/// 图片单元格 hover 圆钮（画在覆盖层：主体画布中图片恒渲染在同画布所有几何之上，
/// 圆钮画在主体画布会被图片压住）。
fn draw_image_buttons(session: &TableSession, g: &Geo, frame: &mut canvas::Frame, hover: Option<Point>) {
    let Some(pos) = hover else { return };
    for_each_visible_image_cell(session, g, |cell, v, idx| {
        if !cell.contains(pos) {
            return true;
        }
        let layout = image_layout_of(cell, v, g.z, idx);
        if let Some(btn) = layout.mode_btn {
            circle_btn(frame, btn, "columns-2");
        }
        if let Some(btn) = layout.add_btn {
            circle_btn(frame, btn, "plus");
        }
        if let Some(btn) = layout.remove_btn {
            circle_btn(frame, btn, "x");
        }
        false
    });
}

/// 队列条两端「窗口外还有图」的叠层：半透明压深 + 省略号（画在覆盖层，
/// 主体画布中图片恒压在同画布几何之上）；贴边一侧没有更多图，由布局给空。
fn draw_image_overflow(session: &TableSession, g: &Geo, frame: &mut canvas::Frame) {
    // 叠层只画完整落在行区视口内的：半露的格会被表头 / 状态栏 / 滚动条盖住，
    // 覆盖层画在它们之上，溢出会压到 chrome 上
    let clip = Rectangle::new(
        Point::new(g.gutter_w(), g.header_h()),
        Size::new(
            (g.cols_viewport_right() - g.gutter_w()).max(0.0),
            (g.rows_viewport_bottom() - g.header_h()).max(0.0),
        ),
    );
    for_each_visible_image_cell(session, g, |cell, v, idx| {
        let layout = image_layout_of(cell, v, g.z, idx);
        for fade in [layout.fade_left, layout.fade_right].into_iter().flatten() {
            let far = Point::new(fade.x + fade.width, fade.y + fade.height);
            if !clip.contains(fade.position()) || !clip.contains(far) {
                continue;
            }
            frame.fill_rectangle(fade.position(), fade.size(), translucent(pal::bg_sunken(), IMAGE_FADE_ALPHA));
            // 省略号随缩略图一起缩放，窄格里不溢出遮罩
            let size = (9.0 * g.z).clamp(6.0, 11.0);
            let w = estimate_width("…", size);
            fill_text(
                frame,
                "…",
                Point::new(fade.center_x() - w / 2.0, fade.y + (fade.height - size * LINE_FACTOR) / 2.0),
                size,
                ui_font(),
                pal::text_primary(),
            );
        }
        true
    });
}

/// 行号列（画在覆盖层：主体画布中文字与图片恒渲染在同画布所有几何之上，
/// 单元格内容压不住主体画布里的行号底色，横向滚动后须由上层覆盖件盖住）。
fn draw_gutter(session: &TableSession, g: &Geo, frame: &mut canvas::Frame) {
    let view = &session.view;
    let data = &session.data;
    let gw = g.gutter_w();
    frame.fill_rectangle(Point::ORIGIN, Size::new(gw, (g.rows_bottom() - g.header_h()).max(0.0)), pal::bg_secondary());
    let (first, last) = g.visible_rows(data.rows.len());
    for r in first..=last {
        let y = g.cache.row_y[r] - view.scroll_y + g.header_h();
        let rh = g.cache.row_h[r];
        if y + rh < g.header_h() || y > g.rows_bottom() {
            continue;
        }
        let selected_row = matches!(&view.selection, Some(TableSelection::Row(id)) if data.rows.get(r).is_some_and(|x| &x.id == id));
        if selected_row {
            frame.fill_rectangle(Point::new(0.0, y), Size::new(gw, rh), pal::bg_tertiary());
            frame.fill_rectangle(Point::new(0.0, y), Size::new(2.0, rh), pal::accent());
        }
        let num = (r + 1).to_string();
        // 行号靠左、拖拽钮靠右，恒显示不重叠
        fill_text(
            frame,
            &num,
            Point::new(6.0 * g.z, y + (rh - num_font() * g.z * LINE_FACTOR) / 2.0),
            num_font() * g.z,
            mono_font(),
            pal::text_muted(),
        );
        draw_icon(frame, "grip-vertical", Point::new(gw - 15.0 * g.z, y + rh / 2.0 - 5.0 * g.z), 10.0 * g.z, if selected_row { pal::text_secondary() } else { pal::border_strong() });
        frame.fill_rectangle(Point::new(0.0, y + rh - 1.0), Size::new(gw, 1.0), pal::border_subtle());
    }
}

/// 列头：角钮 + 各列名 + ⋮ + 拖宽把手 + 添加字段列。
fn draw_header(session: &TableSession, g: &Geo, frame: &mut canvas::Frame) {
    let view = &session.view;
    let h = g.header_h();
    let font_size = num_font() * g.z;
    draw_icon(frame, "expand", Point::new(g.gutter_w() / 2.0 - 5.0 * g.z, (h - 10.0 * g.z) / 2.0), 10.0 * g.z, pal::text_muted());
    if let Some((c0, c1)) = g.visible_cols(session.data.fields.len()) {
        for c in c0..=c1 {
            let Some(field) = session.data.fields.get(c) else { continue };
            let x = g.cache.col_x[c] - view.scroll_x + g.gutter_w();
            let w = g.cache.col_w[c];
            let col_selected = matches!(&view.selection, Some(TableSelection::Column(id)) if &field.id == id);
            if col_selected {
                frame.fill_rectangle(Point::new(x, 0.0), Size::new(w, h), pal::accent_soft());
            }
            let grip_w = FIELD_GRIP_W * g.z;
            // 列左缘滚出行号列右缘后把手不再画：避免压到固定的角钮区
            if x >= g.gutter_w() {
                draw_icon(
                    frame,
                    "grip-horizontal",
                    Point::new(x + 4.0 * g.z, (h - 10.0 * g.z) / 2.0),
                    10.0 * g.z,
                    if col_selected { pal::text_secondary() } else { pal::border_strong() },
                );
            }
            let ai_mark = atelyx_core::table_ai::is_ai(field);
            let mark_w = if ai_mark { 15.0 * g.z } else { 0.0 };
            if ai_mark {
                draw_icon(
                    frame,
                    "bot",
                    Point::new(x + grip_w + CELL_PAD_X * g.z, (h - 12.0 * g.z) / 2.0),
                    12.0 * g.z,
                    pal::text_muted(),
                );
            }
            let name = ellipsize_estimated(
                &field.name,
                w - grip_w - 2.0 * CELL_PAD_X * g.z - FIELD_BTN_W * g.z - mark_w,
                font_size,
            );
            fill_text(
                frame,
                &name,
                Point::new(x + grip_w + CELL_PAD_X * g.z + mark_w, (h - font_size * LINE_FACTOR) / 2.0),
                font_size,
                ui_font(),
                pal::text_secondary(),
            );
            // ⋮ 居于菜单命中区（右缘 18px 内、避开 8px 拖宽把手）
            draw_icon(frame, "ellipsis", Point::new(x + w - FIELD_BTN_W * g.z + (FIELD_BTN_W * g.z - 11.0 * g.z) / 2.0 - 4.0 * g.z, (h - 11.0 * g.z) / 2.0), 11.0 * g.z, pal::text_muted());
            frame.fill_rectangle(Point::new(x + w - 1.0, 0.0), Size::new(1.0, h), pal::border());
            frame.fill_rectangle(Point::new(x + w - COL_HANDLE_W * g.z, h - 3.0 * g.z), Size::new(COL_HANDLE_W * g.z, 3.0 * g.z), pal::accent().scale_alpha(0.5));
            frame.fill_rectangle(Point::new(x, h - 1.0), Size::new(w, 1.0), pal::border());
        }
    }
    draw_add_field_col(g, frame, view, h);
    frame.fill_rectangle(Point::new(0.0, h - 1.0), Size::new(g.width, 1.0), pal::border());
    // 字段拖拽插入线：表头带体内补一段（内容区的线由主体画布绘制，覆盖层会压住表头部分）
    if let Some(reo) = &view.field_reorder {
        if reo.active {
            let x = field_insert_line_x(g, reo.insert_at);
            if x >= g.gutter_w() && x <= g.cols_viewport_right() {
                frame.fill_rectangle(Point::new(x - 1.0, 0.0), Size::new(2.0, h), pal::accent());
            }
        }
    }
}

/// 表头右端的「添加字段」列（贴在最后可见列之后）。
fn draw_add_field_col(g: &Geo, frame: &mut canvas::Frame, view: &TableViewState, h: f32) {
    let add_x = g.gutter_w() + g.cols_w() - view.scroll_x;
    if add_x < g.width {
        frame.fill_rectangle(Point::new(add_x, 0.0), Size::new(g.add_col_w(), h), pal::bg_secondary());
        draw_icon(frame, "plus", Point::new(add_x + (g.add_col_w() - 12.0 * g.z) / 2.0, (h - 12.0 * g.z) / 2.0), 12.0 * g.z, pal::text_muted());
        frame.fill_rectangle(Point::new(add_x - 1.0, 0.0), Size::new(1.0, h), pal::border());
        frame.fill_rectangle(Point::new(add_x + g.add_col_w() - 1.0, 0.0), Size::new(1.0, h), pal::border());
    }
}

/// 状态栏：Σ 角格 + 各列计算值；列格之间以竖线断开，悬停列整格提亮。
fn draw_status(session: &TableSession, g: &Geo, frame: &mut canvas::Frame, hover: Option<Point>) {
    let y = g.rows_bottom();
    let h = g.status_h();
    let hover_col = status_hover_col(g, hover);
    draw_icon(frame, "sigma", Point::new((g.gutter_w() - 13.0 * g.z) / 2.0, y + (h - 13.0 * g.z) / 2.0), 13.0 * g.z, pal::text_muted());
    // 行号列与列区之间同样断开，Σ 角格独立成格
    frame.fill_rectangle(Point::new(g.gutter_w() - 1.0, y), Size::new(1.0, h), pal::border());
    if let Some((c0, c1)) = g.visible_cols(session.data.fields.len()) {
        for c in c0..=c1 {
            let Some(field) = session.data.fields.get(c) else { continue };
            let x = g.cache.col_x[c] - session.view.scroll_x + g.gutter_w();
            let w = g.cache.col_w[c];
            // 滚到行号列下的部分不画：状态栏文字与高亮都不得压到 Σ 角格
            let left = x.max(g.gutter_w());
            let right = (x + w).min(g.width);
            if right <= left {
                continue;
            }
            if hover_col == Some(c) {
                frame.fill_rectangle(Point::new(left, y), Size::new(right - left, h), pal::hover());
            }
            if let Some(calc) = g.cache.calc.get(c).and_then(|value| value.as_deref()) {
                let label = format!("{} {}", table_ops::calc_type_label(field.calc_type.as_deref().unwrap_or("")), calc);
                let size = num_font() * g.z;
                let text = ellipsize_estimated(&label, right - left - 2.0 * CELL_PAD_X * g.z, size);
                fill_text(
                    frame,
                    &text,
                    Point::new(left + CELL_PAD_X * g.z, y + (h - size * LINE_FACTOR) / 2.0),
                    size,
                    mono_font(),
                    pal::text_primary(),
                );
            }
            // 列格右缘竖线（滚出行号列后的那截才画，与表头分隔线同色）
            let bx = x + w - 1.0;
            if bx >= g.gutter_w() && bx <= g.width {
                frame.fill_rectangle(Point::new(bx, y), Size::new(1.0, h), pal::border());
            }
        }
    }
    frame.fill_rectangle(Point::new(0.0, y), Size::new(g.width, 1.0), pal::border());
}

/// 状态栏悬停列：指针落在状态带内的列区（行号列与列右界外不算）。
fn status_hover_col(g: &Geo, hover: Option<Point>) -> Option<usize> {
    let p = hover?;
    if p.y < g.rows_bottom() || p.y >= g.rows_bottom() + g.status_h() {
        return None;
    }
    if p.x < g.gutter_w() || p.x >= g.cols_viewport_right() {
        return None;
    }
    let cx = g.content_x(p.x);
    if cx >= g.cols_w() {
        return None;
    }
    g.col_at(cx)
}

/// 单元格内容（文本 / 数字 / 单选 / 图片）；编辑中的格不再画原值（覆盖阶段草稿为空除外）。
#[allow(clippy::too_many_arguments)]
fn draw_cell_content(
    session: &TableSession,
    g: &Geo,
    frame: &mut canvas::Frame,
    r: usize,
    c: usize,
    cell: Rectangle,
    row: &TableRow,
    field: &TableField,
    st: &CellStyle,
    hover: Option<Point>,
) {
    let view = &session.view;
    let editing_here = view
        .editing
        .as_ref()
        .is_some_and(|e| e.row_id == row.id && e.field_id == field.id);
    if editing_here {
        return;
    }
    let v = row.values.get(&field.id);
    let base = base_font_size(field) * g.z;
    match field.field_type.as_str() {
        "ai" => draw_ai_cell(session, g, frame, cell, row, field, st),
        "image" => draw_image_cell(session, g, frame, r, c, cell, v, hover),
        "singleSelect" => {
            let text = v.and_then(serde_json::Value::as_str).unwrap_or(i18n::t("未选择"));
            let color = if v.is_some() { style_color(st) } else { pal::text_muted() };
            let size = style_size(st, base, g.z);
            // 右缘常显下拉箭头（选择弹层入口示意），文本避让箭头区
            let chevron_x = cell.x + cell.width - (CELL_PAD_X + 12.0) * g.z;
            let text = ellipsize_estimated(text, chevron_x - cell.x - CELL_PAD_X * g.z, size);
            fill_text(
                frame,
                &text,
                Point::new(cell.x + CELL_PAD_X * g.z, cell.y + (cell.height - size * LINE_FACTOR) / 2.0),
                size,
                cell_text_font(st),
                color,
            );
            draw_icon(
                frame,
                "chevron-down",
                Point::new(chevron_x, cell.y + (cell.height - 12.0 * g.z) / 2.0),
                12.0 * g.z,
                color,
            );
        }
        "number" | "duration" => {
            let Some(n) = v.and_then(serde_json::Value::as_f64) else { return };
            let text = if field.field_type == "duration" { i18n::fmt("{n} 秒", &[("n", &n.to_string())]) } else { format!("{n}") };
            let size = style_size(st, base, g.z);
            let text = ellipsize_estimated(&text, cell.width - 2.0 * CELL_PAD_X * g.z, size);
            fill_text(
                frame,
                &text,
                Point::new(cell.x + CELL_PAD_X * g.z, cell.y + (cell.height - size * LINE_FACTOR) / 2.0),
                size,
                cell_text_font(st),
                style_color(st),
            );
        }
        _ => {
            let Some(s) = v.and_then(serde_json::Value::as_str) else { return };
            if s.is_empty() {
                return;
            }
            draw_wrapped_text(g, frame, cell, st, base, s, None);
        }
    }
}

/// 文本按本轮布局的折行段绘制（AI 字段的已生成值同口径）。
/// clip_h = 可画高度（None = 有多少画多少）；超出部分不画，末行补省略号。
fn draw_wrapped_text(
    g: &Geo,
    frame: &mut canvas::Frame,
    cell: Rectangle,
    st: &CellStyle,
    base: f32,
    text: &str,
    clip_h: Option<f32>,
) {
    let size = style_size(st, base, g.z);
    let font = cell_text_font(st);
    let wrap_w = wrap_width(cell.width, g.z);
    // 行段来自本轮布局的实测（与编辑浮层同折行口径）；缺键说明该口径没被覆盖，兜底仍按字符估算断行
    let fallback: Vec<TextLine>;
    let lines: &[TextLine] = match g.cache.wrap.peek(text, size, font, wrap_w) {
        Some(lines) => lines,
        None => {
            fallback = estimate_lines(text, size, wrap_w);
            &fallback
        }
    };
    let lh = size * LINE_FACTOR;
    let max_lines = clip_h.map(|h| clip_lines(h, lh));
    let mut y = cell.y + CELL_PAD_Y * g.z;
    let mut cut: Option<String> = None;
    for (i, line) in lines.iter().enumerate() {
        if max_lines.is_some_and(|max| i >= max) {
            break;
        }
        if max_lines.is_some_and(|max| i + 1 == max && lines.len() > max) {
            cut = Some(ellipsize_estimated(&line.text, wrap_w, size));
        }
        let (label, w) = match cut.as_deref() {
            Some(label) => (label, estimate_width(label, size).min(wrap_w)),
            None => (line.text.as_str(), line.width.min(wrap_w)),
        };
        fill_text(frame, label, Point::new(cell.x + CELL_PAD_X * g.z, y), size, font, style_color(st));
        if st.u {
            frame.fill_rectangle(Point::new(cell.x + CELL_PAD_X * g.z, y + lh - 1.5), Size::new(w, 1.0), style_color(st));
        }
        if st.s {
            frame.fill_rectangle(Point::new(cell.x + CELL_PAD_X * g.z, y + lh / 2.0), Size::new(w, 1.0), style_color(st));
        }
        y += lh;
    }
}

/// 可画整行数：可用高度放得下的行数，至少一行（+0.01 抵浮点误差：恰好一行时不吞行）。
fn clip_lines(avail_h: f32, line_h: f32) -> usize {
    ((avail_h / line_h) + 0.01).floor().max(1.0) as usize
}

/// AI 单元格：生成中 / 未生成 / 无输入 / 失败占位，已生成值按格高折行截断；过期与失败带角标。
fn draw_ai_cell(
    session: &TableSession,
    g: &Geo,
    frame: &mut canvas::Frame,
    cell: Rectangle,
    row: &TableRow,
    field: &TableField,
    st: &CellStyle,
) {
    let view = &session.view;
    let size = style_size(st, base_font_size(field) * g.z, g.z);
    let running = view
        .ai
        .runs
        .contains(&(row.id.clone(), field.id.clone()));
    if running {
        draw_ai_label(frame, cell, g, size, "生成中…", pal::text_muted());
        return;
    }
    let value = row.values.get(&field.id).and_then(|v| v.as_str()).unwrap_or("");
    let meta = row.ai.as_ref().and_then(|map| map.get(&field.id));
    if value.is_empty() {
        match meta {
            Some(meta) if meta.status == "failed" => {
                draw_ai_label(frame, cell, g, size, "生成失败", pal::danger());
            }
            _ => {
                let configured = view
                    .ai
                    .refs
                    .get(&field.id)
                    .is_some_and(|refs| !refs.is_empty());
                let no_input = view.ai.refs.get(&field.id).is_some_and(|refs| {
                    !refs.is_empty() && atelyx_core::table_ai::no_input(&session.data.fields, refs, row)
                });
                let label = if !configured {
                    "待配置"
                } else if no_input {
                    "无输入"
                } else {
                    "未生成"
                };
                draw_ai_label(frame, cell, g, size, label, pal::text_muted());
            }
        }
        return;
    }
    // 内容不撑高格：按格高截断，超出部分末行省略（原文进编辑态看）
    let clip_h = cell.height - 2.0 * CELL_PAD_Y * g.z;
    draw_wrapped_text(g, frame, cell, st, base_font_size(field) * g.z, value, Some(clip_h));
    let icon_color = if meta.is_some_and(|m| m.status == "failed") {
        Some(pal::danger())
    } else if view
        .ai
        .stale
        .get(&field.id)
        .is_some_and(|rows| rows.contains(&row.id))
    {
        Some(pal::warning())
    } else {
        None
    };
    if let Some(color) = icon_color {
        let dot = 4.0 * g.z;
        frame.fill_rectangle(
            Point::new(cell.x + cell.width - dot - 6.0 * g.z, cell.y + 6.0 * g.z),
            Size::new(dot, dot),
            color,
        );
    }
}

fn draw_ai_label(
    frame: &mut canvas::Frame,
    cell: Rectangle,
    g: &Geo,
    size: f32,
    label: &str,
    color: iced::Color,
) {
    fill_text(
        frame,
        label,
        Point::new(cell.x + CELL_PAD_X * g.z, cell.y + CELL_PAD_Y * g.z),
        size,
        ui_font(),
        color,
    );
}


/// 图片单元格（轮播 / 九宫格 + hover 圆钮 + 拖拽影子）。
#[allow(clippy::too_many_arguments)]
fn draw_image_cell(
    session: &TableSession,
    g: &Geo,
    frame: &mut canvas::Frame,
    r: usize,
    c: usize,
    cell: Rectangle,
    v: Option<&serde_json::Value>,
    hover: Option<Point>,
) {
    let empty = serde_json::json!({ "images": [] });
    let v = v.unwrap_or(&empty);
    let view = &session.view;
    let field = &session.data.fields[c];
    let row = &session.data.rows[r];
    let images = table_ops::image_entries(v);
    let idx = view
        .carousel_index(&row.id, &field.id)
        .unwrap_or(0)
        .min(images.len().saturating_sub(1));
    let layout = image_layout_of(cell, v, g.z, idx);
    let hovered = hover.is_some_and(|p| cell.contains(p));

    if let Some(empty_add) = layout.empty_add {
        if hovered {
            frame.fill_rectangle(empty_add.position(), empty_add.size(), pal::hover());
        }
        draw_icon(frame, "image-plus", Point::new(empty_add.x + (empty_add.width - 14.0 * g.z) / 2.0, empty_add.y + (empty_add.height - 14.0 * g.z) / 2.0), 14.0 * g.z, pal::text_muted());
        return;
    }

    if let Some(main) = &layout.main {
        // 轮播：当前页；滑动跟手时补画相邻页（canvas 无逐格裁剪，静止不画邻页防溢出单元格）
        let swipe_dx = view
            .swipe
            .as_ref()
            .filter(|s| s.row_id == row.id && s.field_id == field.id && s.dx != 0.0)
            .map(|s| s.dx)
            .unwrap_or(0.0);
        for offset in [-1i32, 0, 1] {
            if offset != 0 && swipe_dx == 0.0 {
                continue;
            }
            let page = idx as i32 + offset;
            if page < 0 || page as usize >= images.len() {
                continue;
            }
            let x_off = if offset == 0 { swipe_dx } else { swipe_dx + offset as f32 * main.width };
            let rect = Rectangle::new(Point::new(main.x + x_off, main.y), main.size());
            if rect.x + rect.width < cell.x || rect.x > cell.x + cell.width {
                continue;
            }
            draw_thumb_contain(session, frame, images[page as usize], rect);
        }
        // 队列条（窗口随当前页滚动，下标取布局携带的真实图片下标）
        for (img_idx, rel, rect) in &layout.thumbs {
            let current = *img_idx == idx;
            frame.fill_rectangle(rect.position(), rect.size(), pal::bg_sunken());
            draw_thumb_contain(session, frame, rel, shrink(*rect, 2.0 * g.z));
            outline(frame, *rect, 2.0 * g.z, if current { pal::accent() } else { pal::border() });
        }
        // hover 圆钮在 chrome 覆盖层绘制（draw_image_buttons）：同画布几何会被图片压住
    } else {
        for (_, rel, rect) in &layout.tiles {
            frame.fill_rectangle(rect.position(), rect.size(), pal::bg_sunken());
            draw_thumb_contain(session, frame, rel, *rect);
        }
        // 拖拽占位（被拖格描边）
        if let Some(drag) = &view.img_drag {
            if drag.row_id == row.id && drag.field_id == field.id {
                if let Some((_, _, from_rect)) = layout.tiles.get(drag.from) {
                    outline(frame, *from_rect, 1.0, pal::accent());
                }
            }
        }
    }
}

fn shrink(rect: Rectangle, by: f32) -> Rectangle {
    Rectangle::new(
        Point::new(rect.x + by, rect.y + by),
        Size::new((rect.width - 2.0 * by).max(0.0), (rect.height - 2.0 * by).max(0.0)),
    )
}

/// 单元格图片：按相对路径取缩略图并 contain 绘制（未加载 = 不画）。
fn draw_thumb_contain(session: &TableSession, frame: &mut canvas::Frame, rel: &str, rect: Rectangle) {
    let Some(cached) = session.view.images.get(rel) else { return };
    cached.drawn.set(true);
    draw_image_fit(frame, &cached.thumb, cached.size, rect);
}

/// contain 缩放画图（尺寸取原图像素尺寸）。
fn draw_image_fit(
    frame: &mut canvas::Frame,
    handle: &iced::widget::image::Handle,
    size: (f32, f32),
    rect: Rectangle,
) {
    let (w, h) = size;
    let scale = (rect.width / w).min(rect.height / h);
    let dw = (w * scale).min(rect.width);
    let dh = (h * scale).min(rect.height);
    let bounds = Rectangle::new(
        Point::new(rect.x + (rect.width - dw) / 2.0, rect.y + (rect.height - dh) / 2.0),
        Size::new(dw, dh),
    );
    frame.draw_image(bounds, iced::advanced::image::Image::new(handle.clone()));
}

fn outline(frame: &mut canvas::Frame, area: Rectangle, w: f32, color: Color) {
    for line in [
        rect(area.x, area.y, area.width, w),
        rect(area.x, area.y + area.height - w, area.width, w),
        rect(area.x, area.y, w, area.height),
        rect(area.x + area.width - w, area.y, w, area.height),
    ] {
        frame.fill_rectangle(line.position(), line.size(), color);
    }
}

/// 同色派生不透明度（叠图遮罩用；色值仍取自 palette）。
fn translucent(mut color: Color, alpha: f32) -> Color {
    color.a = alpha;
    color
}

fn circle_btn(frame: &mut canvas::Frame, area: Rectangle, icon_name: &str) {
    let path = Path::circle(Point::new(area.center_x(), area.center_y()), area.width / 2.0);
    frame.fill(&path, pal::scrim());
    let icon_size = area.width * 0.55;
    draw_icon(frame, icon_name, Point::new(area.center_x() - icon_size / 2.0, area.center_y() - icon_size / 2.0), icon_size, pal::text_primary());
}

// ===== 视图组装 =====

/// 表格视图（工具条 + 自绘主体 + 浮层）；未打开文件 = 空态。
pub fn table_view<'a>(app: &'a crate::App, window: iced::window::Id) -> Element<'a, Message> {
    let Some(session) = &app.table else {
        return crate::ui::controls::empty_state(
            "table",
            i18n::t("打开表格"),
            i18n::t("在文件面板或搜索面板单击一个 .atb 表格文件"),
            None,
        );
    };

    // 插件表格视图：面板内以插件面替掉网格（未声明模态时保留工具条，「视图」下拉可切回内置网格）
    if let Some(kind) = session.view.active_view.as_deref() {
        let members = collab_members(app, session);
        // 插件声明模态（图片灯箱、确认框）时工具条被遮住并停用，宿主命令不可达
        let chrome: Element<Message> = if crate::plugin_view::surface_modal(app, kind) {
            container(space())
                .width(Length::Fill)
                .height(Length::Fixed(TOOLBAR_H))
                .style(|_t| iced::widget::container::Style {
                    background: Some(iced::Background::Color(pal::scrim_strong())),
                    ..Default::default()
                })
                .into()
        } else {
            toolbar(app, &members, session, window)
        };
        let mut stack = iced::widget::Stack::new()
            .push(column![chrome, crate::plugin_view::surface_view(app, window, kind, "表格视图")]);
        stack = push_srt_overlays(stack, session, window);
        return stack.width(Length::Fill).height(Length::Fill).into();
    }

    let remote = app
        .table_collab
        .as_ref()
        .map(|collab| collab.remote())
        .unwrap_or(&[]);
    let canvas: Element<Message> = TableView { session, window, remote }.into();
    let chrome: Element<Message> = TableChrome { session }.into();
    let mut stack = iced::widget::Stack::new().push(canvas).push(chrome);
    if let Some(overlay) = editor_overlay(session) {
        stack = stack.push(overlay);
    }
    // 在场协作者（名册 presence.file 匹配当前表格的空间成员）
    let collab_members = collab_members(app, session);

    let body = column![
        toolbar(app, &collab_members, session, window),
        stack.width(Length::Fill).height(Length::Fill),
    ]
    .width(Length::Fill)
    .height(Length::Fill);
    // 灯箱覆盖整个表格视图（含工具条）：预览期间表格收不到鼠标事件
    let mut root = iced::widget::Stack::new().push(body);
    if let Some(lb) = &session.view.lightbox {
        root = root.push(lightbox_overlay(session, lb, window));
    }
    root = push_srt_overlays(root, session, window);
    root.width(Length::Fill).height(Length::Fill).into()
}

/// 字幕弹窗压在最上层（导出与导入互斥：同一时刻只会有一个打开）。
fn push_srt_overlays<'a>(
    mut stack: iced::widget::Stack<'a, Message>,
    session: &'a TableSession,
    window: iced::window::Id,
) -> iced::widget::Stack<'a, Message> {
    if let Some(dialog) = &session.view.srt_export {
        stack = stack.push(srt_export_overlay(session, dialog, window));
    }
    if let Some(dialog) = &session.view.srt_import {
        stack = stack.push(srt_import_overlay(session, dialog, window));
    }
    stack
}

/// 在场协作者：名册里打开了当前表格的空间成员（颜色 + 昵称）。
/// 判据用打开文件集合（`openFiles`）：表格常与笔记并排打开，只看主打开文件会漏人。
fn collab_members(app: &crate::App, session: &TableSession) -> Vec<(iced::Color, String)> {
    if !matches!(app.repo_kind, crate::RepoKind::Space(_)) {
        return Vec::new();
    }
    app.space_peers
        .iter()
        .filter(|p| crate::space_actions::peer_has_open_file(p.presence.as_ref(), &session.file))
        .map(|p| (pal::parse_hex_color(&p.color).unwrap_or(pal::text_muted()), p.nickname.clone()))
        .collect()
}

/// 顶部工具条：视图切换 + 未保存标记在左，保存状态 + 协作者胶囊 + 行列统计 + 缩放 + ··· 菜单在右。
fn toolbar<'a>(
    app: &'a crate::App,
    collab_members: &[(iced::Color, String)],
    session: &'a TableSession,
    window: iced::window::Id,
) -> Element<'a, Message> {
    let zoom_label = format!("{}%", (session.view.zoom * 100.0).round() as i32);
    let stats = format!("{} 行 · {} 列", session.data.rows.len(), session.data.fields.len());
    let dirty_pill = if session.dirty {
        crate::ui::controls::status_pill(crate::ui::controls::PillStatus::Pending, i18n::t("未保存"))
    } else {
        space().width(Length::Shrink).into()
    };
    let save_state: Element<Message> = if let Some(err) = &session.save_error {
        text(ellipsize_estimated(err, 220.0, pal::fs_micro()))
            .size(pal::fs_micro())
            .color(pal::danger())
            .into()
    } else {
        space().width(Length::Shrink).into()
    };
    let collab_pills: Element<'static, Message> = crate::layout_view::collab_pill_row(collab_members);
    // AI 协作者胶囊（按当前表格过滤）
    let ai_remotes: Vec<crate::ai_presence::RemoteAi> = app
        .remote_ai
        .iter()
        .filter(|r| r.view == "table" && r.file.as_deref() == Some(session.file.as_str()))
        .cloned()
        .collect();
    let ai_pills: Element<'static, Message> =
        crate::layout_view::ai_pill_row(&ai_remotes, app.ai_pulse, window);
    let ai_progress: Element<'static, Message> = match session.view.ai.batch.as_ref() {
        Some(batch) => {
            let finished = batch.done + batch.failed + batch.skipped;
            row![
                text(format!("AI 生成中 {finished}/{}", batch.total))
                    .size(pal::fs_micro())
                    .color(pal::text_secondary()),
                crate::ui::controls::btn(i18n::t("停止"),
                    &crate::ui::controls::btn_sm(),
                    crate::ui::controls::Variant::Ghost,
                    Some(Message::Table(TableMsg::AiStop)),
                ),
            ]
            .spacing(6)
            .align_y(alignment::Vertical::Center)
            .into()
        }
        None => space().width(Length::Shrink).into(),
    };
    row![
        view_select(app, session, window),
        dirty_pill,
        space().width(Length::Fill),
        ai_progress,
        save_state,
        collab_pills,
        ai_pills,
        text(zoom_label).size(pal::fs_caption()).color(pal::text_muted()),
        text(stats).size(pal::fs_caption()).color(pal::text_secondary()),
        icon_btn(window, "ellipsis", i18n::t("更多"), Message::Table(TableMsg::OpenMoreMenu(window))),
    ]
    .spacing(10)
    .padding(iced::Padding::ZERO.horizontal(10.0))
    .height(Length::Fixed(TOOLBAR_H))
    .align_y(alignment::Vertical::Center)
    .into()
}

/// 视图切换下拉：触发器显示当前视图名（内置网格 / 插件表格视图同一弹层切换）。
fn view_select<'a>(
    app: &crate::App,
    session: &TableSession,
    window: iced::window::Id,
) -> Element<'a, Message> {
    let label = crate::layout_view::view_label(
        app,
        session.view.active_view.as_deref().unwrap_or("table"),
    );
    row![
        text(i18n::t("视图：")).size(pal::fs_caption()).color(pal::text_muted()),
        crate::ui::controls::dropdown_trigger(
            &label,
            VIEW_TRIGGER_W,
            Some(Message::Table(TableMsg::OpenViewMenu(window))),
        ),
    ]
    .spacing(4)
    .align_y(alignment::Vertical::Center)
    .into()
}

fn icon_btn(
    window: iced::window::Id,
    name: &'static str,
    tip: &'static str,
    on_press: Message,
) -> Element<'static, Message> {
    let btn = iced::widget::button(crate::ui::icon::icon(name, 13.0, pal::text_secondary()))
        .padding(4.0)
        .style(|_t, status| iced::widget::button::Style {
            background: matches!(status, iced::widget::button::Status::Hovered)
                .then_some(pal::hover().into()),
            ..Default::default()
        })
        .on_press(on_press);
    crate::hover_tip::with_tip(iced::widget::mouse_area(btn), window, tip, 21.0).into()
}

/// 编辑器浮层（覆盖阶段画布仍显示原值；可见编辑 = 画布停画原值、浮层即单元格本身）。
fn editor_overlay<'a>(session: &'a TableSession) -> Option<Element<'a, Message>> {
    let edit = session.view.editing.as_ref()?;
    let (ri, ci) = session.cell_index(&edit.row_id, &edit.field_id)?;
    // 只取位置换算：单元格矩形不依赖视口宽高
    let pos = layout_positions(session);
    let cell = pos.cell_rect(ri, ci);
    let field = &session.data.fields[ci];
    let st = table_ops::style_of(&session.data.rows[ri], &field.id);
    let is_text = !matches!(field.field_type.as_str(), "number" | "duration" | "image" | "singleSelect");
    let zoom = session.view.zoom;
    let size = style_size(&st, base_font_size(field) * zoom, zoom);
    // 浮层内衬 = 画布绘制内衬；数字/时长格画布垂直居中，等值上内衬复现同一落点
    let pad_y = if is_text {
        CELL_PAD_Y * zoom
    } else {
        ((cell.height - size * LINE_FACTOR) / 2.0).max(0.0)
    };
    // AI 格按格高截断显示，原文在编辑态看：浮层按草稿行数临时加高，最多到网格底（不压状态栏）
    let mut height = cell.height.max(24.0);
    if field.field_type == "ai" {
        let lines = estimate_lines(&edit.content.text(), size, wrap_width(cell.width, zoom)).len();
        let want = lines as f32 * size * LINE_FACTOR + 2.0 * pad_y;
        let bottom = session.view.canvas_size.height - pos.status_h() - 4.0 * zoom;
        height = want.max(height).min(bottom.max(height));
    }
    // 加高后浮层压住下方行：给不透明底，下层行文字不透出来
    let expanded_bg = (height > cell.height.max(24.0) + 0.5).then_some(pal::bg_overlay());
    let style_color_value = style_color(&st);
    let editor = text_editor(&edit.content)
        .id(iced::widget::Id::new(CELL_EDITOR_ID))
        .on_action(move |a| Message::Table(TableMsg::Edited(a)))
        .key_binding(move |kp| table_key_binding(&kp, is_text))
        .size(size)
        .font(cell_text_font(&st))
        // 行高与折行同画布实测口径（行段测量用这一套参数）
        .line_height(iced::advanced::text::LineHeight::Relative(LINE_FACTOR))
        .wrapping(iced::advanced::text::Wrapping::WordOrGlyph)
        .padding(iced::Padding::ZERO.horizontal(CELL_PAD_X * zoom).vertical(pad_y))
        .width(cell.width.max(40.0))
        .height(height)
        .style(move |_t, _s| text_editor::Style {
            background: iced::Background::Color(expanded_bg.unwrap_or(Color::TRANSPARENT)),
            // 编辑框不另画边框：选中框（2px 强调色贴格缘）即编辑态边框（与单元格编辑同款式）
            border: iced::Border { color: Color::TRANSPARENT, width: 0.0, radius: 0.0.into() },
            placeholder: pal::text_muted(),
            value: style_color_value,
            selection: pal::selection(),
        });
    // 编辑框不另包 mouse_area：编辑器内按压必被 text_editor 捕获（外层观察不到），
    // 「按压在编辑器内」由 Edited 的鼠标动作（Click/Drag 等）作信号上报
    Some(
        container(editor)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(alignment::Horizontal::Left)
            .align_y(alignment::Vertical::Top)
            .padding(iced::Padding::ZERO.left(cell.x).top(cell.y))
            .into(),
    )
}

/// 编辑器键位重排：Enter = 提交下移（Shift+Enter 仅文本换行）、Esc = 取消；
/// Ctrl+Z/Y 全部吞掉（表格撤销统一走全局订阅路径，编辑器不内建文本撤销）。
fn table_key_binding(kp: &text_editor::KeyPress, is_text: bool) -> Option<text_editor::Binding<Message>> {
    use iced::keyboard::{key::Named, Key, Modifiers};
    use text_editor::Binding as B;
    let m: &Modifiers = &kp.modifiers;
    match &kp.key {
        Key::Named(Named::Enter) if !m.shift() => Some(B::Custom(Message::Table(TableMsg::CommitEnter))),
        Key::Named(Named::Enter) if m.shift() && is_text => Some(B::Enter),
        Key::Named(Named::Enter) => Some(B::Custom(Message::Table(TableMsg::Noop))),
        Key::Named(Named::Escape) => Some(B::Custom(Message::Table(TableMsg::CancelEdit))),
        Key::Character(c)
            if (c.eq_ignore_ascii_case("z") || c.eq_ignore_ascii_case("y")) && m.control() =>
        {
            Some(B::Custom(Message::Table(TableMsg::Noop)))
        }
        _ => text_editor::Binding::from_key_press(kp.clone()),
    }
}

/// 格式气泡的窗口落位（矩形为窗口坐标；宽高均为估算，渲染尺寸由内容自适应）。
struct BarPlacement {
    rect: Rectangle,
    summary: table_ops::StyleSummary,
}

/// 格式气泡落位（单击已选中格弹出；编辑态 / 换选即隐藏）：锚 = 选区左上角，
/// 上方放不下翻到选区下缘，两端按窗口视口钳制——气泡叠在窗口覆盖层，不受面板边界约束。
fn bar_placement(
    session: &TableSession,
    window: iced::window::Id,
    viewport: Size,
) -> Option<BarPlacement> {
    let view = &session.view;
    // 面板内替掉网格的形态（灯箱全屏遮罩、插件表格面）期间不出气泡：气泡在窗口层会盖过它们
    if view.editing.is_some()
        || view.lightbox.is_some()
        || view.active_view.is_some()
        || !view.bar_shown
        || view.selection.is_none()
    {
        return None;
    }
    let (_, origin) = view.canvas_origin.filter(|(w, _)| *w == window)?;
    let region = table_ops::region_of(view.selection.as_ref(), &session.data.fields, &session.data.rows)?;
    // 只取位置换算：气泡锚点由行高列宽与滚动量决定，不依赖视口宽高
    let pos = layout_positions(session);
    let cell = pos.cell_rect(region.row_start, region.col_start);
    let x0 = cell.x.max(8.0);
    let y0 = cell.y;
    let y1 = pos.row_bottom(region.row_end);
    let summary = table_ops::style_summary(&session.data.fields, &session.data.rows, &region);
    let w = bar_est_width(&bar_font_label(&summary), &bar_size_label(&summary));
    let h = bar_est_height();
    // 竖向留在网格区（画布矩形）内：上方贴不进（首行、或选区已滚出网格顶缘）就翻到选区下缘，
    // 越界则贴网格上下缘——气泡只横向越出面板，不压宿主标题栏与状态栏
    let grid_top = origin.y;
    let grid_bottom = (origin.y + view.canvas_size.height).min(viewport.height);
    let spec = popup::PopupSpec {
        anchor: Point::new(origin.x + x0, grid_top + y1 + BAR_GAP),
        width: w,
        height: h,
        // 上方候选位的下缘：优先贴选区上缘，上方放不下才翻到下方
        flip_y: Some(grid_top + y0 - BAR_GAP),
        min_width: 0.0,
    };
    let bounds = popup::PopupBounds {
        // 横向按窗口收口，竖向按网格区收口（top 留白 = 网格区顶缘）
        area: Rectangle::new(Point::ORIGIN, Size::new(viewport.width, grid_bottom)),
        left: pal::VIEWPORT_GAP,
        top: grid_top,
        right: pal::VIEWPORT_GAP,
        bottom: pal::VIEWPORT_GAP,
    };
    let geom = popup::resolve_in(&spec, bounds, popup::VFlip::AboveFirst);
    Some(BarPlacement {
        rect: Rectangle::new(Point::new(geom.x, geom.y), Size::new(w, h)),
        summary,
    })
}

/// 格式气泡估高：按钮字阶行高（12px 档 = 16，与菜单条目同口径）随界面基准字号放大 + 上下内衬。
/// 驱动窗口内的翻转与钳制判据，渲染高度仍由内容自适应（不做实测回填）。
fn bar_est_height() -> f32 {
    pal::fs_caption() * (16.0 / 12.0) + 2.0 * (BAR_PAD_Y + BAR_BTN_PAD_Y)
}

/// 格式气泡估宽：当前标签的估字宽 + 固定件之和 + 余量（仅供钳制与命中判定，不参与渲染）。
fn bar_est_width(font_label: &str, size_label: &str) -> f32 {
    let fs = pal::fs_caption();
    let chip = |label: &str| estimate_width(label, fs) + 2.0 * BAR_BTN_PAD_X;
    2.0 * BAR_PAD_X
        + chip(font_label)
        + chip(size_label)
        + 4.0 * chip("B")
        + 2.0 * (estimate_width("字", fs) + BAR_SWATCH + BAR_SWATCH_GAP + 2.0 * BAR_BTN_PAD_X)
        + (BAR_ERASER_ICON + 2.0 * BAR_ERASER_PAD_X)
        + 3.0 * BAR_DIVIDER_W
        + 11.0 * BAR_ITEM_GAP
        + BAR_W_MARGIN
}

/// 本窗口是否渲染表格视图，及其格式气泡落位（面板已切走 / 不满足弹出条件 = None）。
fn bar_in_window<'a>(
    app: &'a crate::App,
    window: iced::window::Id,
    viewport: Size,
) -> Option<(&'a TableSession, BarPlacement)> {
    // 设置整页把整窗内容换掉（布局真源不动），此时网格不在场
    if app.main_id == Some(window) && app.settings_open {
        return None;
    }
    if !crate::layout_view::window_shows_table(app, window) {
        return None;
    }
    let session = app.table.as_ref()?;
    let placement = bar_placement(session, window, viewport)?;
    Some((session, placement))
}

/// 格式气泡的矩形（窗口坐标，宽高为估算）：供全局按压判定「点在气泡上 = 表格面按压」。
pub fn format_bar_rect(app: &crate::App, window: iced::window::Id, viewport: Size) -> Option<Rectangle> {
    bar_in_window(app, window, viewport).map(|(_, p)| p.rect)
}

/// 格式气泡覆盖层：由窗口覆盖层作为追加子叠在面板之上（显隐不重建面板子树）。
pub fn format_bar_overlay<'a>(
    app: &'a crate::App,
    window: iced::window::Id,
    viewport: Size,
) -> Option<Element<'a, Message>> {
    let (_session, placement) = bar_in_window(app, window, viewport)?;
    let summary = &placement.summary;
    let bar = row![
        font_pick(app, window, summary),
        size_pick(window, summary),
        controls::divider(true, pal::border(), Length::Fixed(18.0)),
        tri_btn("B", StyleKey::Bold, &summary.bold),
        tri_btn("I", StyleKey::Italic, &summary.italic),
        tri_btn("U", StyleKey::Underline, &summary.underline),
        tri_btn("S", StyleKey::Strike, &summary.strike),
        controls::divider(true, pal::border(), Length::Fixed(18.0)),
        color_btn(app, window, false, &summary.color),
        color_btn(app, window, true, &summary.bg),
        controls::divider(true, pal::border(), Length::Fixed(18.0)),
        clear_btn(),
    ]
    .spacing(BAR_ITEM_GAP)
    .padding(iced::Padding::ZERO.horizontal(BAR_PAD_X).vertical(BAR_PAD_Y));
    // 气泡矩形内的按下不穿透到表格画布：内边距 / 按钮间隙按下若落到画布会改选区并收起气泡
    let bar = opaque(container(bar).style(|_t| iced::widget::container::Style {
        background: Some(pal::bg_overlay().into()),
        border: iced::border::rounded(pal::RADIUS_SM).color(pal::border_strong()).width(1.0),
        ..Default::default()
    }));
    Some(
        container(bar)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(alignment::Horizontal::Left)
            .align_y(alignment::Vertical::Top)
            .padding(iced::Padding::ZERO.left(placement.rect.x).top(placement.rect.y))
            .into(),
    )
}

/// 字体按钮标签（估宽与渲染同一取词口径）。
fn bar_font_label(summary: &table_ops::StyleSummary) -> String {
    match &summary.font {
        OptState::Mixed => i18n::t("字体").to_string(),
        OptState::Value(None) => i18n::t("默认").to_string(),
        OptState::Value(Some(f)) => table_ops_font_label(f),
    }
}

/// 字号按钮标签（估宽与渲染同一取词口径）。
fn bar_size_label(summary: &table_ops::StyleSummary) -> String {
    match &summary.size {
        OptState::Value(Some(s)) => format!("{}", *s as i32),
        _ => i18n::t("字号").to_string(),
    }
}

fn font_pick<'a>(app: &'a crate::App, window: iced::window::Id, summary: &table_ops::StyleSummary) -> Element<'a, Message> {
    let btn = iced::widget::button(text(bar_font_label(summary)).size(pal::fs_caption()).color(pal::text_primary()))
        .padding(iced::Padding::ZERO.horizontal(BAR_BTN_PAD_X).vertical(BAR_BTN_PAD_Y))
        .style(bar_btn_style())
        .on_press_maybe(app.table.as_ref().map(|_| Message::Table(TableMsg::OpenFontMenu(window))));
    btn.into()
}

fn size_pick(window: iced::window::Id, summary: &table_ops::StyleSummary) -> Element<'static, Message> {
    iced::widget::button(text(bar_size_label(summary)).size(pal::fs_caption()).color(pal::text_primary()))
        .padding(iced::Padding::ZERO.horizontal(BAR_BTN_PAD_X).vertical(BAR_BTN_PAD_Y))
        .style(bar_btn_style())
        .on_press(Message::Table(TableMsg::OpenSizeMenu(window)))
        .into()
}

/// 单元格字体值的菜单标签：旧中文预设键保留中文名，其余值即已安装族名，原样显示。
fn table_ops_font_label(key: &str) -> String {
    match key {
        "default" => i18n::t("默认"),
        "sans" => i18n::t("无衬线"),
        "serif" => i18n::t("衬线"),
        "mono" => i18n::t("等宽"),
        "hei" => i18n::t("黑体"),
        "song" => i18n::t("宋体"),
        "kai" => i18n::t("楷体"),
        "fang" => i18n::t("仿宋"),
        other => return other.to_string(),
    }
    .to_string()
}

fn bar_btn_style() -> impl Fn(&iced::Theme, iced::widget::button::Status) -> iced::widget::button::Style {
    |_t, status| iced::widget::button::Style {
        background: matches!(status, iced::widget::button::Status::Hovered).then_some(pal::hover().into()),
        ..Default::default()
    }
}

/// 布尔三态按钮：全开 = 强调实底，mixed = 淡强调底。
fn tri_btn(label: &'static str, key: StyleKey, state: &OptState<bool>) -> Element<'static, Message> {
    let (on, mixed) = match state {
        OptState::Value(Some(true)) => (true, false),
        OptState::Mixed => (false, true),
        _ => (false, false),
    };
    iced::widget::button(text(label).size(pal::fs_caption()).color(if on { pal::accent() } else { pal::text_primary() }))
        .padding(iced::Padding::ZERO.horizontal(BAR_BTN_PAD_X).vertical(BAR_BTN_PAD_Y))
        .style(move |_t, status| iced::widget::button::Style {
            background: (on || mixed || matches!(status, iced::widget::button::Status::Hovered))
                .then_some(if on { pal::accent_soft() } else { pal::hover() }.into()),
            ..Default::default()
        })
        .on_press(Message::Table(TableMsg::StyleToggle(key)))
        .into()
}

fn color_btn<'a>(app: &'a crate::App, window: iced::window::Id, bg: bool, state: &OptState<String>) -> Element<'a, Message> {
    let current = match state {
        OptState::Value(Some(c)) => parse_hex(c),
        OptState::Value(None) => None,
        OptState::Mixed => None,
    };
    let swatch = container(space())
        .width(Length::Fixed(BAR_SWATCH))
        .height(Length::Fixed(BAR_SWATCH))
        .style(move |_t| iced::widget::container::Style {
            background: Some(current.unwrap_or(pal::text_primary()).into()),
            border: iced::border::rounded(pal::RADIUS_XS).color(pal::border_strong()).width(1.0),
            ..Default::default()
        });
    let label = if bg { "底" } else { "字" };
    let btn = iced::widget::button(
        row![text(label).size(pal::fs_caption()).color(pal::text_primary()), swatch].spacing(BAR_SWATCH_GAP),
    )
    .padding(iced::Padding::ZERO.horizontal(BAR_BTN_PAD_X).vertical(BAR_BTN_PAD_Y))
    .style(bar_btn_style())
    .on_press_maybe(
        app.table
            .as_ref()
            .map(|_| Message::Table(TableMsg::OpenColorMenu { window, bg })),
    );
    btn.into()
}

fn clear_btn() -> Element<'static, Message> {
    iced::widget::button(crate::ui::icon::icon("eraser", BAR_ERASER_ICON, pal::text_primary()))
        .padding(iced::Padding::ZERO.horizontal(BAR_ERASER_PAD_X).vertical(BAR_BTN_PAD_Y))
        .style(bar_btn_style())
        .on_press(Message::Table(TableMsg::ClearFormat))
        .into()
}

// ===== 灯箱 =====

/// 当前灯箱图片的缓存（索引越界或未加载 = None）。
pub fn lightbox_image<'a>(session: &'a TableSession, lb: &Lightbox) -> Option<&'a CachedImage> {
    let images = session
        .data
        .rows
        .iter()
        .find(|r| r.id == lb.row_id)?
        .values
        .get(&lb.field_id)
        .map(table_ops::image_entries)?;
    let index = lb.index.min(images.len().checked_sub(1)?);
    session.view.images.get(images[index])
}

// ===== SRT 字幕弹窗（导出 / 导入共用一张卡） =====

/// 导出 SRT：文案列 / 时长列胶囊选择 + 起始时间 + 实时预览。
fn srt_export_overlay<'a>(
    session: &'a TableSession,
    dialog: &'a SrtExportDialog,
    window: iced::window::Id,
) -> Element<'a, Message> {
    let text_chips = srt_chip_row(
        atelyx_core::table_srt::text_field_candidates(&session.data)
            .into_iter()
            .map(|f| (f.name.clone(), f.id.clone(), dialog.text_field.as_deref() == Some(f.id.as_str())))
            .collect(),
        TableMsg::SrtPickTextField,
        i18n::t("无可用列"),
    );
    let duration_chips = srt_chip_row(
        atelyx_core::table_srt::duration_field_candidates(&session.data)
            .into_iter()
            .map(|f| (f.name.clone(), f.id.clone(), dialog.duration_field.as_deref() == Some(f.id.as_str())))
            .collect(),
        TableMsg::SrtPickDurationField,
        i18n::t("无可用列"),
    );
    let offset_input = iced::widget::text_input(SRT_OFFSET_DEFAULT, &dialog.offset_text)
        .on_input(|s| Message::Table(TableMsg::SrtOffsetInput(s)))
        .size(pal::fs_caption())
        .padding(iced::Padding::ZERO.horizontal(8.0).vertical(5.0))
        .width(Length::Fixed(150.0))
        .style(|_t, status| controls::form_input_style(status));
    let mut body = iced::widget::Column::new().spacing(10);
    body = body.push(srt_field_row(i18n::t("文案列"), text_chips));
    body = body.push(srt_field_row(i18n::t("时长列"), duration_chips));
    body = body.push(srt_field_row(i18n::t("起始时间"), offset_input.into()));
    body = body.push(srt_span_text(
        dialog.preview(),
        i18n::t("没有可导出的字幕"),
        i18n::t("跳过 {n} 行有文案无时长"),
    ));
    let can_export = matches!(dialog.preview(), Ok(p) if p.cues > 0);
    let cancel = Message::Table(TableMsg::SrtDialogClose);
    let footer = srt_footer(
        controls::btn(i18n::t("取消"), &controls::btn_sm(), controls::Variant::Ghost, Some(cancel)).into(),
        controls::btn(
            i18n::t("导出…"),
            &controls::btn_md(),
            controls::Variant::Primary,
            can_export.then(|| Message::Table(TableMsg::SrtExportPick)),
        )
        .into(),
    );
    srt_card(
        i18n::t("导出 SRT 字幕"),
        Message::Table(TableMsg::SrtDialogClose),
        window,
        body.into(),
        footer,
    )
}

/// 导入 SRT：解析摘要 + 目标列选择 + 是否先清空现有行。
fn srt_import_overlay<'a>(
    session: &'a TableSession,
    dialog: &'a SrtImportDialog,
    window: iced::window::Id,
) -> Element<'a, Message> {
    let text_chips = srt_chip_row(
        atelyx_core::table_srt::text_field_candidates(&session.data)
            .into_iter()
            .map(|f| (f.name.clone(), f.id.clone(), dialog.text_field.as_deref() == Some(f.id.as_str())))
            .collect(),
        TableMsg::SrtImportPickTextField,
        i18n::t("无可用列，导入时新建"),
    );
    let duration_chips = srt_chip_row(
        atelyx_core::table_srt::duration_field_candidates(&session.data)
            .into_iter()
            .map(|f| (f.name.clone(), f.id.clone(), dialog.duration_field.as_deref() == Some(f.id.as_str())))
            .collect(),
        TableMsg::SrtImportPickDurationField,
        i18n::t("无可用列，导入时新建"),
    );
    let mut body = iced::widget::Column::new().spacing(10);
    body = body.push(
        text(i18n::fmt(
            "{name} · 共 {n} 条字幕 · {from} → {to}",
            &[
                ("name", &dialog.file_name),
                ("n", &dialog.parsed.cues.len().to_string()),
                ("from", &atelyx_core::table_srt::format_timecode(dialog.span_ms().0)),
                ("to", &atelyx_core::table_srt::format_timecode(dialog.span_ms().1)),
            ],
        ))
        .size(pal::fs_caption())
        .color(pal::text_secondary()),
    );
    if dialog.parsed.skipped > 0 {
        body = body.push(
            text(i18n::fmt("跳过 {n} 行无法识别", &[("n", &dialog.parsed.skipped.to_string())]))
                .size(pal::fs_micro())
                .color(pal::text_muted()),
        );
    }
    body = body.push(srt_field_row(i18n::t("文案列"), text_chips));
    body = body.push(srt_field_row(i18n::t("时长列"), duration_chips));
    let clear_state = if dialog.clear_rows { controls::CheckState::On } else { controls::CheckState::Off };
    body = body.push(
        button(
            row![
                controls::checkbox::<Message>(clear_state, None),
                text(i18n::t("导入前清空现有行")).size(pal::fs_caption()).color(pal::text_secondary()),
            ]
            .spacing(6)
            .align_y(iced::alignment::Vertical::Center),
        )
        .padding(iced::Padding::ZERO.vertical(2.0))
        .style(controls::row_style(false, pal::RADIUS_SM))
        .on_press(Message::Table(TableMsg::SrtImportToggleClear(!dialog.clear_rows))),
    );
    let cancel = Message::Table(TableMsg::SrtImportClose);
    let footer = srt_footer(
        controls::btn(i18n::t("取消"), &controls::btn_sm(), controls::Variant::Ghost, Some(cancel)).into(),
        controls::btn(
            i18n::t("导入"),
            &controls::btn_md(),
            controls::Variant::Primary,
            Some(Message::Table(TableMsg::SrtImportConfirm)),
        )
        .into(),
    );
    srt_card(
        i18n::t("导入 SRT 字幕"),
        Message::Table(TableMsg::SrtImportClose),
        window,
        body.into(),
        footer,
    )
}

/// 弹窗摘要行：有效条目数 + 起止时间；无条目或格式错误给红字。
fn srt_span_text(
    preview: &Result<atelyx_core::table_srt::SrtPreview, String>,
    empty: &'static str,
    skipped: &'static str,
) -> Element<'static, Message> {
    let mut col: iced::widget::Column<'static, Message> = iced::widget::Column::new().spacing(4);
    match preview {
        Ok(p) if p.cues > 0 => {
            col = col.push(
                text(i18n::fmt(
                    "共 {n} 条字幕 · {from} → {to}",
                    &[
                        ("n", &p.cues.to_string()),
                        ("from", &atelyx_core::table_srt::format_timecode(p.first_ms)),
                        ("to", &atelyx_core::table_srt::format_timecode(p.end_ms)),
                    ],
                ))
                .size(pal::fs_caption())
                .color(pal::text_secondary()),
            );
            if p.skipped > 0 {
                col = col.push(
                    text(i18n::fmt(skipped, &[("n", &p.skipped.to_string())]))
                        .size(pal::fs_micro())
                        .color(pal::text_muted()),
                );
            }
        }
        Ok(_) => col = col.push(text(empty.to_string()).size(pal::fs_caption()).color(pal::danger())),
        Err(e) => col = col.push(text(e.clone()).size(pal::fs_caption()).color(pal::danger())),
    }
    col.into()
}

/// 选择器行：左固定宽标签 + 右侧内容（胶囊行横向滚动兜底）。
fn srt_field_row<'a>(label: &'a str, content: Element<'a, Message>) -> Element<'a, Message> {
    row![
        container(text(label).size(pal::fs_caption()).color(pal::text_muted())).width(Length::Fixed(SRT_LABEL_W)),
        content,
    ]
    .spacing(8)
    .align_y(iced::alignment::Vertical::Center)
    .into()
}

/// 列选择胶囊行：选中 = 强调淡底；候选为空时显示占位文案（导入可新建列）。
fn srt_chip_row(
    options: Vec<(String, String, bool)>,
    pick: fn(String) -> TableMsg,
    empty: &'static str,
) -> Element<'static, Message> {
    if options.is_empty() {
        return text(empty).size(pal::fs_caption()).color(pal::text_muted()).into();
    }
    let mut items: iced::widget::Row<'static, Message> = iced::widget::Row::new().spacing(6);
    for (name, id, selected) in options {
        let variant = if selected { controls::Variant::AccentSoft } else { controls::Variant::Soft };
        items = items.push(controls::btn(name, &controls::btn_sm(), variant, Some(Message::Table(pick(id)))));
    }
    crate::ui::scroll::h(items).width(Length::Fill).into()
}

/// 弹窗底栏：右侧动作按钮组。
fn srt_footer<'a>(cancel: Element<'a, Message>, confirm: Element<'a, Message>) -> Element<'a, Message> {
    container(row![space().width(Length::Fill), cancel, confirm].spacing(8))
        .width(Length::Fill)
        .padding(iced::Padding::ZERO.horizontal(12.0).vertical(10.0))
        .into()
}

/// 弹窗外壳：标题 + 关闭钮 + 内容 + 底栏（居中模态，遮罩点击走同一个关闭消息）。
fn srt_card<'a>(
    title: &'a str,
    close: Message,
    window: iced::window::Id,
    body: Element<'a, Message>,
    footer: Element<'a, Message>,
) -> Element<'a, Message> {
    let header = container(
        row![
            text(title).size(pal::fs_body()).color(pal::text_primary()).font(crate::ui::bold()),
            space().width(Length::Fill),
            controls::icon_button(
                "x",
                14.0,
                26.0,
                controls::Variant::Ghost,
                Some(close.clone()),
                Some((window, i18n::t("关闭").into())),
            ),
        ]
        .spacing(8)
        .align_y(iced::alignment::Vertical::Center),
    )
    .width(Length::Fill)
    .padding(iced::Padding::ZERO.horizontal(12.0).vertical(10.0));
    let card = container(column![
        header,
        controls::h_divider_subtle(),
        container(body).width(Length::Fill).padding(iced::Padding::ZERO.horizontal(12.0).vertical(12.0)),
        controls::h_divider_subtle(),
        footer,
    ])
    .width(Length::Fixed(SRT_CARD_W))
    .style(|_t| iced::widget::container::Style {
        background: Some(pal::bg_overlay().into()),
        border: iced::border::rounded(pal::RADIUS_MD).color(pal::border()).width(1.0),
        ..Default::default()
    });
    crate::ui::popup::modal_overlay_with(close, card.into())
}

/// 灯箱：共享灯箱层（缩放 / 平移 / 双击复位 / 点图片外关闭 / 右键菜单 / 多图翻页）。
/// 当前图先出缩略图，高清原图就绪后叠加在同一矩形上。
fn lightbox_overlay<'a>(
    session: &'a TableSession,
    lb: &'a Lightbox,
    window: iced::window::Id,
) -> Element<'a, Message> {
    let images = session
        .data
        .rows
        .iter()
        .find(|r| r.id == lb.row_id)
        .and_then(|r| r.values.get(&lb.field_id))
        .map(table_ops::image_entries)
        .unwrap_or_default();
    let empty = images.is_empty();
    let index = lb.index.min(images.len().saturating_sub(1));
    let cached = lightbox_image(session, lb);
    let current = lightbox_rel(session, lb);
    let detail = lb
        .original
        .as_ref()
        .filter(|_| lb.original_rel.as_deref() == current.as_deref());
    let picture = cached.and_then(|c| {
        (c.size.0 > 0.0 && c.size.1 > 0.0).then(|| crate::lightbox::Picture {
            base: &c.thumb,
            detail,
            size: c.size,
            drawn: Some(&c.drawn),
        })
    });
    let placeholder = if empty {
        Some("图片已清空")
    } else if picture.is_none() {
        let failed = current
            .as_deref()
            .is_some_and(|rel| session.view.image_failed.contains_key(rel));
        Some(if failed { "图片加载失败，重试中" } else { "图片加载中" })
    } else {
        None
    };
    crate::lightbox::overlay(crate::lightbox::Spec {
        host: crate::lightbox::Host::Table(window),
        view: lb.view,
        picture,
        placeholder,
        error: lb.original_error.as_deref(),
        nav: (!empty).then_some((index, images.len())),
    })
}

impl TableSession {
    pub fn cell_index(&self, row_id: &str, field_id: &str) -> Option<(usize, usize)> {
        let r = self.data.rows.iter().position(|r| r.id == row_id)?;
        let c = self.data.fields.iter().position(|f| f.id == field_id)?;
        Some((r, c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{AiFieldConfig, TableField, TableFile, TableRow};

    fn text_session(values: &[&str]) -> TableSession {
        let field = TableField {
            id: "f1".to_string(),
            name: "正文".to_string(),
            field_type: "text".to_string(),
            options: None,
            width: Some(120.0),
            calc_type: None,
            ai: None,
        };
        let rows = values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let mut cell = serde_json::Map::new();
                cell.insert("f1".to_string(), serde_json::Value::String(v.to_string()));
                TableRow { id: format!("r{i}"), values: cell, height: None, styles: None, ai: None }
            })
            .collect();
        TableSession::new(
            "t.atb".to_string(),
            TableFile {
                schema: String::new(),
                id: "t".to_string(),
                title: String::new(),
                fields: vec![field],
                rows,
                created_at: 0,
                updated_at: 0,
            },
        )
    }

    /// 多行多列会话：列宽固定，部分行带手工行高（覆盖布局缓存的两种行高来源）。
    fn grid_session(rows: usize, widths: &[f64], heights: &[Option<f64>]) -> TableSession {
        let fields = widths
            .iter()
            .enumerate()
            .map(|(i, w)| TableField {
                id: format!("f{i}"),
                name: i18n::fmt("字段{i}", &[("i", &i.to_string())]),
                field_type: "text".to_string(),
                options: None,
                width: Some(*w),
                calc_type: None,
                ai: None,
            })
            .collect();
        let rows = (0..rows)
            .map(|r| {
                let mut cell = serde_json::Map::new();
                for c in 0..widths.len() {
                    cell.insert(format!("f{c}"), serde_json::Value::String(format!("r{r}c{c}")));
                }
                TableRow {
                    id: format!("r{r}"),
                    values: cell,
                    height: heights.get(r).copied().flatten(),
                    styles: None,
                    ai: None,
                }
            })
            .collect();
        TableSession::new(
            "t.atb".to_string(),
            TableFile {
                schema: String::new(),
                id: "t".to_string(),
                title: String::new(),
                fields,
                rows,
                created_at: 0,
                updated_at: 0,
            },
        )
    }

    fn rand01(seed: &mut u32) -> f32 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((*seed >> 8) & 0xFF_FFFF) as f32 / 16_777_216.0
    }

    /// 落点只认图片字段的单元格：文本格 / 表头 / 状态栏与表外区域都不接收。
    #[test]
    fn image_drop_target_only_hits_image_cells() {
        let mut s = grid_session(2, &[120.0, 140.0], &[None, None]);
        s.data.fields[1].field_type = "image".to_string();
        s.rebuild_layout();
        let size = Size::new(640.0, 480.0);
        let g = geo(&s, size);
        let image_cell = cell_rect(&g, 1, 1);
        assert_eq!(
            image_cell_at(&s, size, image_cell.center()),
            Some(("r1".to_string(), "f1".to_string()))
        );
        // 文本格不接收
        assert!(image_cell_at(&s, size, cell_rect(&g, 0, 0).center()).is_none());
        // 表头与表外不接收
        assert!(image_cell_at(&s, size, Point::new(200.0, 8.0)).is_none());
        assert!(image_cell_at(&s, size, Point::new(2000.0, 900.0)).is_none());
    }

    /// 队列窗口以当前页居中：当前页两侧都有缩略图，多图不会被「恰好排满一窗」遮住；
    /// 当前页贴两端时窗口贴边，不出现空位或越界下标。窗口外还有图的一侧出叠层提示，
    /// 贴边一侧不出。
    #[test]
    fn carousel_queue_window_centers_current_page() {
        let v = serde_json::json!({
            "images": ["a.png", "b.png", "c.png", "d.png", "e.png"],
        });
        // 内宽 118（格宽 130 - 左右内衬），缩略图步长 32 → 一窗 3 张
        let cell = Rectangle::new(Point::new(100.0, 100.0), Size::new(130.0, 140.0));
        let indices = |current: usize| -> Vec<usize> {
            image_layout_of(cell, &v, 1.0, current).thumbs.iter().map(|(i, _, _)| *i).collect()
        };
        assert_eq!(indices(2), vec![1, 2, 3], "中间页须落在窗口中间");
        assert_eq!(indices(0), vec![0, 1, 2], "首页窗口贴左边");
        assert_eq!(indices(4), vec![2, 3, 4], "末页窗口贴右边");
        // 两侧都有更多图 → 两端都出叠层；贴边一侧不出
        let fades = |current: usize| {
            let layout = image_layout_of(cell, &v, 1.0, current);
            (layout.fade_left.is_some(), layout.fade_right.is_some())
        };
        assert_eq!(fades(2), (true, true));
        assert_eq!(fades(0), (false, true), "首页左侧没有更多图");
        assert_eq!(fades(4), (true, false), "末页右侧没有更多图");
        // 叠层盖在边界缩略图外侧，宽为缩略图的 55%
        let layout = image_layout_of(cell, &v, 1.0, 2);
        let left = layout.fade_left.expect("左侧还有图");
        let right = layout.fade_right.expect("右侧还有图");
        assert!((left.x - layout.thumbs[0].2.x).abs() < 0.01);
        assert!((right.x + right.width - (layout.thumbs[2].2.x + layout.thumbs[2].2.width)).abs() < 0.01);
        assert!((left.width - IMAGE_THUMB * IMAGE_FADE_FRAC).abs() < 0.01);
        // 极窄格一窗一张：窗口恒为当前页；图数不足一窗时全部显示
        let narrow = Rectangle::new(Point::new(100.0, 100.0), Size::new(40.0, 140.0));
        let single = image_layout_of(narrow, &v, 1.0, 3).thumbs;
        assert_eq!(single.iter().map(|(i, _, _)| *i).collect::<Vec<_>>(), vec![3]);
        let pair = serde_json::json!({ "images": ["a.png", "b.png"] });
        let all = image_layout_of(cell, &pair, 1.0, 1).thumbs;
        assert_eq!(all.iter().map(|(i, _, _)| *i).collect::<Vec<_>>(), vec![0, 1]);
        // 九宫格没有队列条，也就没有叠层
        let grid = serde_json::json!({ "images": ["a.png", "b.png", "c.png", "d.png"], "display": "grid" });
        let grid_layout = image_layout_of(cell, &grid, 1.0, 0);
        assert!(grid_layout.fade_left.is_none() && grid_layout.fade_right.is_none());
    }

    /// 位置入口与真实尺寸 Geo 的逐格坐标一致（行列数 / 列宽 / 手工行高 / 滚动 / 缩放组合）。
    #[test]
    fn layout_positions_match_geo_coordinates() {
        let sizes = [Size::new(640.0, 480.0), Size::new(1600.0, 900.0), Size::new(80.0, 60.0)];
        let zooms = [0.5, 1.0, 1.75, 2.0];
        let mut seed = 0x1234_5678u32;
        for case in 0..8 {
            let rows = (rand01(&mut seed) * 20.0) as usize;
            let cols = 1 + (rand01(&mut seed) * 5.0) as usize;
            let widths: Vec<f64> =
                (0..cols).map(|_| 40.0 + rand01(&mut seed) as f64 * 260.0).collect();
            let heights: Vec<Option<f64>> = (0..rows)
                .map(|_| (rand01(&mut seed) < 0.25).then(|| 40.0 + rand01(&mut seed) as f64 * 80.0))
                .collect();
            let mut s = grid_session(rows, &widths, &heights);
            s.view.zoom = zooms[case % zooms.len()];
            s.rebuild_layout();
            s.view.scroll_x = rand01(&mut seed) * 500.0;
            s.view.scroll_y = rand01(&mut seed) * 800.0;
            let pos = layout_positions(&s);
            for size in sizes {
                let g = geo(&s, size);
                assert_eq!(g.width, size.width, "真实尺寸进入 Geo");
                for r in 0..rows {
                    assert_eq!(
                        pos.row_bottom(r),
                        g.cache.row_y[r] + g.cache.row_h[r] - s.view.scroll_y + g.header_h()
                    );
                    for c in 0..cols {
                        assert_eq!(
                            pos.cell_rect(r, c),
                            cell_rect(&g, r, c),
                            "case {case} size {size:?} r{r} c{c}"
                        );
                    }
                }
            }
        }
    }

    /// 同键在途时的准入：Flush 记队列、其余顺延，绝不并发提交。
    #[test]
    fn save_inflight_defers_and_queues_flush() {
        let mut guard = SaveInflight::default();
        assert_eq!(guard.begin(1, "a.atb", false), SaveAdmission::Start);
        assert_eq!(guard.begin(1, "a.atb", false), SaveAdmission::Deferred);
        assert_eq!(guard.begin(1, "a.atb", true), SaveAdmission::Queued);
        // 回执看得见待续 Flush（消费由成功收尾单独做，只交付一次）
        assert!(guard.finish(1, "a.atb"), "在途期间排队的 Flush 要补发");
        guard.consume_flush(1, "a.atb");
        assert!(!guard.finish(1, "a.atb"), "结清后不再重复补发");
        assert_eq!(guard.begin(1, "a.atb", false), SaveAdmission::Start);
    }

    /// 会话改名的在途键必须失效：旧文件名的回执已被身份守卫丢弃，永远等不到结算。
    #[test]
    fn save_inflight_drops_keys_of_previous_name() {
        let mut guard = SaveInflight::default();
        assert_eq!(guard.begin(1, "旧名.atb", true), SaveAdmission::Start);
        // 改名后按新名提交：旧键与旧待续 Flush 一并作废，新名立刻可提交
        assert_eq!(guard.begin(1, "新名.atb", false), SaveAdmission::Start);
        assert_eq!(guard.begin(1, "新名.atb", false), SaveAdmission::Deferred, "新名仍在途");
        assert!(!guard.finish(1, "旧名.atb"), "旧名的回执不再结算任何队列");
    }

    /// 不可恢复的失败（冲突 / 只读）不排下一次重试；待续 Flush 一并丢弃，
    /// 否则挂起的关闭 / 切换会等一笔永远不会再来的回执。
    #[test]
    fn final_failure_arms_no_retry_and_drops_queued_flush() {
        let mut guard = SaveInflight::default();
        let mut book = crate::SaveFailureBook::new();
        assert_eq!(guard.begin(1, "a.atb", false), SaveAdmission::Start);
        assert_eq!(guard.begin(1, "a.atb", true), SaveAdmission::Queued);
        assert!(guard.finish(1, "a.atb"), "回执当场取到排队过的 Flush");
        let mut queued = vec![(1u64, "a.atb".to_string())];
        let plan = crate::apply_failed_save(
            &mut book,
            &mut Vec::new(),
            &mut queued,
            1,
            "a.atb",
            false,
            "文件已被外部修改",
            false,
            true,
        );
        assert_eq!(plan.retry_in, None, "不可恢复的失败不排下一次重试");
        assert!(queued.is_empty(), "不再重试就没有回执可交付待续项");
    }

    /// 可恢复失败按轮次退避，且待续 Flush 按「本笔是否 Flush」分流。
    #[test]
    fn retryable_failure_arms_retry_and_routes_queued_flush() {
        let mut book = crate::SaveFailureBook::new();
        let mut queued = vec![(1u64, "a.atb".to_string())];
        // 本笔不是 Flush：待续项放回队列等重试成功后收尾
        let plan = crate::apply_failed_save(
            &mut book,
            &mut Vec::new(),
            &mut queued,
            1,
            "a.atb",
            false,
            "磁盘忙：设备未就绪",
            false,
            true,
        );
        assert_eq!(plan.retry_in, Some(crate::next_retry_delay(1)), "退避按轮次升档");
        assert_eq!(queued, vec![(1u64, "a.atb".to_string())], "非 Flush 失败放回待续项");

        // 本笔就是 Flush：挂起动作已收口，待续项丢弃
        let mut queued = vec![(1u64, "b.atb".to_string())];
        crate::apply_failed_save(
            &mut book,
            &mut Vec::new(),
            &mut queued,
            1,
            "b.atb",
            true,
            "磁盘忙：设备未就绪",
            false,
            true,
        );
        assert!(queued.is_empty(), "本笔是 Flush：待续项丢弃");
    }

    /// 提示：一次失败序列只出声首轮；不可恢复失败的文案不承诺自动重试。
    #[test]
    fn failure_notice_only_fires_once_per_error() {
        let mut book = crate::SaveFailureBook::new();
        let msg = "磁盘忙：设备未就绪";
        let first = crate::plan_save_failure(&mut book, "t.atb", msg, false);
        assert!(first.notify, "首轮要提示");
        assert!(!crate::plan_save_failure(&mut book, "t.atb", msg, false).notify, "重试轮不再提示");
        let retryable_notice =
            crate::failed_save_notice(first, msg, false, "保存失败", false).expect("首轮有提示");
        assert!(
            retryable_notice.contains("自动重试"),
            "可恢复失败要说明稍后自动重试：{retryable_notice}"
        );
        // 不可恢复：文案改说「操作已暂停」，同时收口挂起动作
        let blocked = crate::plan_save_failure(&mut book, "x.atb", "文件已被外部修改", false);
        let notice =
            crate::failed_save_notice(blocked, "文件已被外部修改", true, "保存失败", true)
                .expect("不可恢复失败要出声");
        assert!(notice.contains("操作已暂停"), "不可恢复失败要交代操作已暂停：{notice}");
        assert!(!notice.contains("自动重试"), "不得承诺自动重试：{notice}");
    }

    /// 非 Flush 失败：待续 Flush 必须留在队列，重试成功后才消费。
    /// 守卫在失败回执里自己删队列会让挂起的关闭 / 切换永久等下去（挂起动作并未被取消）。
    #[test]
    fn non_flush_failure_keeps_flush_for_retry() {
        let mut guard = SaveInflight::default();
        let mut book = crate::SaveFailureBook::new();
        assert_eq!(guard.begin(1, "a.atb", false), SaveAdmission::Start);
        assert_eq!(guard.begin(1, "a.atb", true), SaveAdmission::Queued);
        // 失败回执只摘在途键；队列交给统一处置（本笔不是 Flush → 留下）
        assert!(guard.finish(1, "a.atb"), "回执当场拿到待续 Flush");
        let (mut keys, mut queued) = guard.into_parts();
        let plan = crate::apply_failed_save(
            &mut book,
            &mut keys,
            &mut queued,
            1,
            "a.atb",
            false,
            "磁盘忙：设备未就绪",
            false,
            true,
        );
        assert!(plan.retry_in.is_some(), "可恢复失败仍要重试");
        assert_eq!(queued, vec![(1u64, "a.atb".to_string())], "非 Flush 失败不得丢掉待续项");
        guard = SaveInflight::from_parts(keys, queued);
        // 重试成功后由回执消费：待续项还在，且只交付一次
        assert_eq!(guard.begin(1, "a.atb", false), SaveAdmission::Start, "重试仍可提交");
        assert!(guard.finish(1, "a.atb"), "保留的待续 Flush 要交付");
        guard.consume_flush(1, "a.atb");
        assert!(!guard.finish(1, "a.atb"), "同一待续项只交付一次");
    }

    /// 过期回执（世代 / 文件不符）不清别人的在途键。
    #[test]
    fn save_inflight_ignores_stale_receipt() {
        let mut guard = SaveInflight::default();
        assert_eq!(guard.begin(2, "a.atb", true), SaveAdmission::Start);
        assert!(!guard.finish(1, "a.atb"), "旧世代回执不结算");
        assert!(!guard.finish(2, "旧的.atb"), "旧文件回执不结算");
        assert_eq!(guard.begin(2, "a.atb", false), SaveAdmission::Deferred, "在途仍被守住");
    }


    /// 灯箱原图重试上限：用尽即停（只留缩略图），换图后重新获得完整次数。
    #[test]
    fn lightbox_original_retry_is_capped_and_resets_on_new_image() {
        let mut lb = Lightbox::new("r0".to_string(), "f1".to_string(), 0);
        assert_eq!(lb.original_retry_delay(), Some(std::time::Duration::from_millis(1000)));
        lb.original_attempts = 2;
        assert_eq!(lb.original_retry_delay(), Some(std::time::Duration::from_millis(2000)));
        lb.original_attempts = LIGHTBOX_MAX_ATTEMPTS;
        assert_eq!(lb.original_retry_delay(), None, "次数用尽不再自动重试");
        lb.reset_original_attempts();
        assert!(lb.original_retry_delay().is_some(), "换图后重新计次");
    }

    /// 兜底布局按数据版本复用：同版本内多次取用同一份，内容变更后才重建。
    /// 逐次重建会让同一帧的 geo() 与 layout_positions() 各跑一遍逐列自动计算。
    #[test]
    fn fallback_layout_is_reused_until_data_changes() {
        let mut s = text_session(&["短", "尾"]);
        s.view.layout = None;
        let size = Size::new(640.0, 480.0);
        let first = geo(&s, size).cache.row_y.clone();
        // 同一版本再取：复用会话里那份，而不是重新构建
        let second = geo(&s, size).cache.row_y.clone();
        assert_eq!(first, second);
        assert!(!s.fallback_stale(), "同版本兜底布局不算过期");
        // 内容变更后必须重建（行数变了，旧兜底布局对不上）
        s.data.rows.push(TableRow {
            id: "r2".to_string(),
            values: std::iter::once(("f1".to_string(), serde_json::json!("新增"))).collect(),
            height: None,
            styles: None,
            ai: None,
        });
        s.version += 1;
        assert!(s.fallback_stale(), "新版本要重建兜底布局");
        let third = geo(&s, size);
        assert_eq!(third.cache.row_h.len(), 3, "新内容重新兜底");
        assert!(s.view.layout.is_none(), "兜底不写正式缓存");
    }

    /// 布局缓存为 None（重建途中被 take 走、或上一次重建中途 panic）时几何仍可用：
    /// 兜底重建一份自持缓存，读路径不 panic 也不返回空几何。
    #[test]
    fn geo_without_layout_cache_falls_back_instead_of_panicking() {
        let mut s = text_session(&["短", "尾"]);
        s.view.layout = None;
        let size = Size::new(640.0, 480.0);
        let g = geo(&s, size);
        assert_eq!(g.cache.row_h.len(), 2, "兜底缓存覆盖全部行");
        assert_eq!(g.cache.col_w.len(), 1, "兜底缓存覆盖全部列");
        // 命中与位置换算同样可用
        assert!(matches!(hit_at(&g, Point::new(120.0, 42.0)), Hit::Cell(0, 0)));
        let pos = layout_positions(&s);
        assert_eq!(pos.cell_rect(1, 0).y, g.cache.row_y[1] - s.view.scroll_y + pos.header_h());
        // 兜底只服务读路径：会话本身不被写缓存（重建仍是唯一写者）
        assert!(s.view.layout.is_none());
    }

    /// 自动行高按实测行段累加：一行放不下的正文把行撑高（同批行段供画布绘制与编辑浮层共用）。
    #[test]
    fn auto_row_height_follows_measured_lines() {
        let long = "需要折行的很长很长很长很长很长很长很长很长很长的一段中文正文";
        let s = text_session(&["短", long]);
        let layout = s.view.layout.as_ref().expect("布局缓存在载入时建立");
        assert_eq!(layout.row_h[0], 32.0, "单行正文停在行高下限");

        let size = cell_font();
        let lines = layout
            .wrap
            .peek(long, size, cell_text_font(&CellStyle::default()), wrap_width(120.0, 1.0))
            .expect("布局实测后行段可取");
        assert!(lines.len() > 1, "放不进一行的正文要折出多行");
        assert_eq!(layout.row_h[1], lines.len() as f32 * size * LINE_FACTOR + 2.0 * CELL_PAD_Y);
    }

    /// 恰好一行的格不吞行：AI 格按格高截断时，可用高度等于一行也应画满这一行。
    #[test]
    fn clip_lines_keeps_exactly_fitting_line() {
        assert_eq!(clip_lines(20.3, 20.3), 1);
        assert_eq!(clip_lines(0.0, 20.0), 1);
        assert_eq!(clip_lines(45.0, 20.0), 2);
    }

    /// AI 单元格不撑高行：长文与长草稿都只按一行计，原文留给编辑浮层。
    #[test]
    fn ai_cell_does_not_grow_row() {
        let long = "需要折行的很长很长很长很长很长很长很长很长很长的一段中文正文";
        let mut s = text_session(&["短", long]);
        s.data.fields[0].field_type = "ai".to_string();
        s.data.fields[0].ai = Some(AiFieldConfig { prompt: "#正文".into(), ..Default::default() });
        s.rebuild_layout();
        let layout = s.view.layout.as_ref().expect("布局缓存");
        assert_eq!(layout.row_h[0], 32.0);
        assert_eq!(layout.row_h[1], 32.0, "长文不把行撑高");

        s.reflow_edit_row("r1", "f1", long);
        let layout = s.view.layout.as_ref().expect("布局缓存");
        assert_eq!(layout.row_h[1], 32.0, "在途草稿同样不撑高行");
    }

    /// 在途草稿即时撑高：未提交的正文按草稿实测写入行高，后续行与内容总高整体下移。
    #[test]
    fn edit_reflow_grows_auto_row() {
        let mut s = text_session(&["短", "尾"]);
        let long = "需要折行的很长很长很长很长很长很长很长很长很长的一段中文正文";
        s.reflow_edit_row("r0", "f1", long);
        let layout = s.view.layout.as_ref().expect("布局缓存");
        let lines =
            measure_live_lines(long, cell_font(), cell_text_font(&CellStyle::default()), wrap_width(120.0, 1.0));
        assert!(lines > 1, "放不进一行的草稿要折出多行");
        let want = lines as f32 * cell_font() * LINE_FACTOR + 2.0 * CELL_PAD_Y;
        assert_eq!(layout.row_h[0], want);
        assert_eq!(layout.row_y[1], want);
        assert_eq!(layout.content_h, want + layout.row_h[1] + NEW_ROW_H);
    }

    /// 删空草稿即时缩回下限高度（行位置与内容总高同步回退）。
    #[test]
    fn edit_reflow_shrinks_back_to_floor() {
        let mut s = text_session(&["短", "尾"]);
        s.reflow_edit_row("r0", "f1", "需要折行的很长很长很长很长很长很长很长很长很长的一段中文正文");
        s.reflow_edit_row("r0", "f1", "");
        let layout = s.view.layout.as_ref().expect("布局缓存");
        assert_eq!(layout.row_h[0], 32.0);
        assert_eq!(layout.row_y[1], 32.0);
    }

    /// 手动拖过行高的行不随输入变化。
    #[test]
    fn edit_reflow_keeps_manual_row_height() {
        let mut s = text_session(&["短", "尾"]);
        s.data.rows[0].height = Some(80.0);
        s.rebuild_layout();
        s.reflow_edit_row("r0", "f1", "需要折行的很长很长很长很长很长很长很长很长很长的一段中文正文");
        let layout = s.view.layout.as_ref().expect("布局缓存");
        assert_eq!(layout.row_h[0], 80.0);
    }

    /// 重建布局丢弃草稿口径：取消编辑后行高回到已落值内容。
    #[test]
    fn rebuild_drops_live_draft_height() {
        let mut s = text_session(&["短", "尾"]);
        s.reflow_edit_row("r0", "f1", "需要折行的很长很长很长很长很长很长很长很长很长的一段中文正文");
        s.rebuild_layout();
        let layout = s.view.layout.as_ref().expect("布局缓存");
        assert_eq!(layout.row_h[0], 32.0);
        assert_eq!(layout.row_y[1], 32.0);
    }

    /// 选中首列某格的格式气泡会话（origin = 画布在窗口中的原点，None = 画布未收到过事件）。
    fn bar_session(window: iced::window::Id, origin: Option<Point>, row_id: &str) -> TableSession {
        let mut s = text_session(&["短", "短"]);
        s.view.selection = Some(TableSelection::Cell {
            row_id: row_id.to_string(),
            field_id: "f1".to_string(),
        });
        s.view.bar_shown = true;
        s.view.canvas_origin = origin.map(|p| (window, p));
        // 画布尺寸与原点同源播种（气泡竖向留在网格区内）
        s.view.canvas_size = Size::new(600.0, 300.0);
        s
    }

    /// 网格几何里的选区上下缘换算到窗口坐标（zoom 1 时 header_h 与行高均为 32）。
    fn sel_edges(s: &TableSession, origin: Point, row: usize) -> (f32, f32) {
        let pos = layout_positions(s);
        (origin.y + pos.cell_rect(row, 0).y, origin.y + pos.row_bottom(row))
    }

    /// 靠右窗边的选区：气泡按窗口视口钳位、整条留在窗口内（钳制基准是窗口，不是面板）。
    #[test]
    fn format_bar_placement_clamps_inside_window() {
        let window = iced::window::Id::unique();
        let viewport = Size::new(900.0, 500.0);
        let origin = Point::new(700.0, 200.0);
        let s = bar_session(window, Some(origin), "r1");
        let p = bar_placement(&s, window, viewport).expect("锚点成立即落位");
        assert!(p.rect.x < 700.0, "越出右缘时向左收拢");
        assert!(
            p.rect.x + p.rect.width <= viewport.width - pal::VIEWPORT_GAP + 0.01,
            "估宽范围内整条不越出窗口"
        );
        let (sel_top, _) = sel_edges(&s, origin, 1);
        assert!(p.rect.y + p.rect.height <= sel_top, "上方有余量时贴在选区之上");
    }

    /// 选区首行上方贴不进网格区（再往上是本面板工具条与标签条）= 翻到选区下缘落位。
    #[test]
    fn format_bar_placement_flips_below_selection() {
        let window = iced::window::Id::unique();
        let viewport = Size::new(900.0, 500.0);
        let origin = Point::new(100.0, 200.0);
        let s = bar_session(window, Some(origin), "r0");
        let (_, sel_bottom) = sel_edges(&s, origin, 0);
        let p = bar_placement(&s, window, viewport).expect("上方无余量仍要落位");
        assert!(p.rect.y >= sel_bottom, "翻到选区下方");
        assert!(p.rect.y >= origin.y, "不越到网格区上方压工具条");
        assert!(p.rect.y + p.rect.height <= origin.y + s.view.canvas_size.height, "仍在网格区内");
    }

    /// 选区滚出网格下缘（下方无容身处）= 贴网格下缘，不越出去压宿主状态栏。
    #[test]
    fn format_bar_placement_clamps_to_canvas_bottom() {
        let window = iced::window::Id::unique();
        let viewport = Size::new(900.0, 500.0);
        let origin = Point::new(100.0, 200.0);
        let mut s = bar_session(window, Some(origin), "r1");
        s.view.canvas_size = Size::new(600.0, 40.0);
        s.view.scroll_y = 40.0;
        let p = bar_placement(&s, window, viewport).expect("选区滚出网格仍要落位");
        assert!(p.rect.y >= origin.y, "不越到网格区上方压工具条");
        assert!(p.rect.y + p.rect.height <= origin.y + s.view.canvas_size.height, "贴网格下缘不越出");
    }

    /// 锚点基准：画布原点未播种或来自别的窗口 = 落位不成立（气泡不弹）。
    #[test]
    fn format_bar_placement_requires_matching_canvas_origin() {
        let window = iced::window::Id::unique();
        let viewport = Size::new(900.0, 500.0);
        let s = bar_session(window, None, "r0");
        assert!(bar_placement(&s, window, viewport).is_none(), "画布未收到过事件即不弹");
        let s = bar_session(window, Some(Point::new(100.0, 200.0)), "r0");
        assert!(bar_placement(&s, iced::window::Id::unique(), viewport).is_none(), "换窗后旧原点不作数");
    }

    /// 面板内替掉网格的形态（编辑态 / 灯箱 / 插件表格面）期间不弹气泡：
    /// 气泡在窗口层，叠上去会盖过这些形态。
    #[test]
    fn format_bar_placement_hidden_by_covering_states() {
        let window = iced::window::Id::unique();
        let viewport = Size::new(900.0, 500.0);
        let origin = Some(Point::new(100.0, 200.0));
        let mut s = bar_session(window, origin, "r0");
        s.view.lightbox = Some(Lightbox {
            row_id: "r0".to_string(),
            field_id: "f1".to_string(),
            index: 0,
            view: crate::lightbox::ViewState::default(),
            original: None,
            original_rel: None,
            original_error: None,
            original_attempts: 0,
        });
        assert!(bar_placement(&s, window, viewport).is_none(), "灯箱预览期间不弹");
        let mut s = bar_session(window, origin, "r0");
        s.view.active_view = Some("plugin:view".to_string());
        assert!(bar_placement(&s, window, viewport).is_none(), "插件表格面在场时不弹");
    }

    /// 独立对照算式（伪尺寸几何 + 手写翻转/钳制）：只用于验证落位实现，不参与生产路径。
    fn reference_bar_rect(s: &TableSession, window: iced::window::Id, viewport: Size) -> Rectangle {
        let view = &s.view;
        let (_, origin) = view.canvas_origin.filter(|(w, _)| *w == window).expect("锚点");
        let region = table_ops::region_of(view.selection.as_ref(), &s.data.fields, &s.data.rows).expect("选区");
        // 只用位置量（列起点 / 行上下缘），视口尺寸不参与这一层的换算
        let cache = s.view.layout.as_ref().expect("布局缓存");
        let (header_h, gutter_w) = (HEADER_H * view.zoom, GUTTER_W * view.zoom);
        let x0 = (cache.col_x[region.col_start] - view.scroll_x + gutter_w).max(8.0);
        let y0 = cache.row_y[region.row_start] - view.scroll_y + header_h;
        let y1 = cache.row_y[region.row_end] + cache.row_h[region.row_end] - view.scroll_y + header_h;
        let summary = table_ops::style_summary(&s.data.fields, &s.data.rows, &region);
        let w = bar_est_width(&bar_font_label(&summary), &bar_size_label(&summary));
        let h = bar_est_height();
        let grid_top = origin.y;
        let grid_bottom = (origin.y + view.canvas_size.height).min(viewport.height);
        let above = grid_top + y0 - h - BAR_GAP;
        let want_y = if above >= grid_top { above } else { grid_top + y1 + BAR_GAP };
        let max_y = (grid_bottom - h - pal::VIEWPORT_GAP).max(grid_top);
        let max_x = (viewport.width - w - pal::VIEWPORT_GAP).max(pal::VIEWPORT_GAP);
        Rectangle::new(
            Point::new((origin.x + x0).clamp(pal::VIEWPORT_GAP, max_x), want_y.clamp(grid_top, max_y)),
            Size::new(w, h),
        )
    }

    /// 气泡落位与独立对照算式同矩形（亚像素内）：窗口 / 原点 / 滚动 / 网格高组合。
    #[test]
    fn format_bar_placement_matches_reference_rect() {
        let origins = [Point::new(0.0, 0.0), Point::new(100.0, 200.0), Point::new(640.0, 460.0)];
        let viewports = [Size::new(900.0, 500.0), Size::new(600.0, 320.0), Size::new(1920.0, 1080.0)];
        let canvases = [Size::new(600.0, 300.0), Size::new(200.0, 40.0)];
        for origin in origins {
            for viewport in viewports {
                for canvas in canvases {
                    for row in ["r0", "r1"] {
                        let window = iced::window::Id::unique();
                        let mut s = bar_session(window, Some(origin), row);
                        s.view.canvas_size = canvas;
                        s.view.scroll_x = 17.0;
                        s.view.scroll_y = 33.0;
                        let got = bar_placement(&s, window, viewport).expect("会话成立").rect;
                        let want = reference_bar_rect(&s, window, viewport);
                        assert!((got.x - want.x).abs() < 0.001, "x {got:?} vs {want:?}");
                        assert!((got.y - want.y).abs() < 0.001, "y {got:?} vs {want:?}");
                        assert_eq!(got.width, want.width);
                        assert_eq!(got.height, want.height);
                    }
                }
            }
        }
    }

    fn rels(keys: &[&str]) -> HashSet<String> {
        keys.iter().map(|key| (*key).to_string()).collect()
    }

    #[test]
    fn pin_budget_evicts_oldest_outside_view() {
        let mut budget = PinBudget::default();
        let half = THUMB_PIN_BUDGET / 2;
        assert!(budget.insert("a", half, &rels(&["a"])).is_empty());
        assert!(budget.insert("b", half, &rels(&["b"])).is_empty());
        assert_eq!(budget.insert("c", 1, &rels(&["c"])), vec!["a".to_string()]);
    }

    #[test]
    fn pin_budget_keeps_viewed_entries_over_limit() {
        let mut budget = PinBudget::default();
        let half = THUMB_PIN_BUDGET / 2;
        budget.insert("a", half, &rels(&["a"]));
        budget.insert("b", half, &rels(&["b"]));
        // 可见区放不下：宁可超预算，也不让正在看的图重传
        assert!(budget.insert("c", THUMB_PIN_BUDGET, &rels(&["a", "b", "c"])).is_empty());
    }

    #[test]
    fn pin_budget_never_evicts_the_new_entry() {
        let mut budget = PinBudget::default();
        budget.insert("a", THUMB_PIN_BUDGET, &rels(&[]));
        assert_eq!(budget.insert("b", THUMB_PIN_BUDGET, &rels(&[])), vec!["a".to_string()]);
    }

    /// 手工布局缓存（zoom 1、单行 32 高，直接指定内容宽高绕开实测）。
    fn extent_session(total_w: f32, content_h: f32) -> TableSession {
        let mut s = text_session(&["短"]);
        s.view.layout = Some(LayoutCache {
            version: s.version,
            zoom: 1.0,
            col_w: vec![total_w],
            col_x: vec![0.0, total_w],
            total_w,
            row_h: vec![32.0],
            row_y: vec![0.0, 32.0],
            content_h,
            wrap: Default::default(),
            calc: Vec::new(),
        });
        s
    }

    /// 仅纵向溢出：竖条占位、横条不出现，行区视口不收横向条带。
    #[test]
    fn extent_vertical_only() {
        let s = extent_session(100.0, 600.0);
        let g = geo(&s, Size::new(800.0, 600.0));
        let ext = g.scroll_extent();
        assert!(ext.v_visible);
        assert!(!ext.h_visible);
        assert_eq!(ext.max_x, 0.0);
        assert_eq!(ext.max_y, 600.0 + 32.0 - (600.0 - 32.0));
        assert_eq!(g.rows_viewport_bottom(), 568.0);
        assert_eq!(g.cols_viewport_right(), 792.0);
    }

    /// 仅横向溢出：横条占位，内容（含新行条带）在收口后的行区高内放得下则竖条不出现。
    #[test]
    fn extent_horizontal_only() {
        let s = extent_session(900.0, 500.0);
        let g = geo(&s, Size::new(800.0, 600.0));
        let ext = g.scroll_extent();
        assert!(!ext.v_visible);
        assert!(ext.h_visible);
        assert_eq!(ext.max_x, 940.0 - 800.0);
        assert_eq!(ext.max_y, 0.0);
        assert_eq!(g.rows_viewport_bottom(), 560.0);
        assert_eq!(g.cols_viewport_right(), 800.0);
    }

    /// 双向溢出：两轨互相挤占对方的视口，滚动上限都按对方条带收口。
    #[test]
    fn extent_both_axes() {
        let s = extent_session(900.0, 600.0);
        let g = geo(&s, Size::new(800.0, 600.0));
        let ext = g.scroll_extent();
        assert!(ext.v_visible && ext.h_visible);
        assert_eq!(ext.max_x, 940.0 - 792.0);
        assert_eq!(ext.max_y, 632.0 - 560.0);
        let bar = g.hscrollbar().expect("横条可见");
        assert_eq!(bar.y, 560.0);
        assert!(bar.x >= 40.0, "滑块从行号列右缘起");
        assert!(bar.x + bar.width <= 792.0, "滑块行程不越列区视口右缘");
        let vbar = g.vscrollbar().expect("竖条可见");
        assert_eq!(vbar.x, 792.0);
        assert!(vbar.y + vbar.height <= 560.0, "滑块行程不越行区视口底缘");
    }

    /// 横向溢出只在竖条占位后出现：竖条先判、横条按收口后的列区宽判。
    #[test]
    fn extent_horizontal_created_by_vertical_reservation() {
        // 内容宽 + gutter = 796 < 800（全宽放得下），但 > 792（竖条占位后放不下）
        let s = extent_session(756.0, 600.0);
        let g = geo(&s, Size::new(800.0, 600.0));
        let ext = g.scroll_extent();
        assert!(ext.v_visible && ext.h_visible);
        assert_eq!(ext.max_x, 796.0 - 792.0);
    }

    /// 纵向溢出只在横条占位后出现：横条先判可见，竖条按收口后的行区高判。
    #[test]
    fn extent_vertical_created_by_horizontal_reservation() {
        // 内容高 + header = 566：全高（568）放得下，横条占位后（560）放不下
        let s = extent_session(900.0, 534.0);
        let g = geo(&s, Size::new(800.0, 600.0));
        let ext = g.scroll_extent();
        assert!(ext.v_visible && ext.h_visible);
        assert_eq!(ext.max_y, 566.0 - 560.0);
    }

    /// 新行条带是内容最后一格：滚到最底时必须落在行区视口内并可命中
    /// （条带落在内容高度之外时，滚到底恰好被推出视口 → 永远点不到）。
    #[test]
    fn new_row_strip_is_reachable_at_max_scroll() {
        // content_h = 行高 + 条带（600 的最后 32 属于条带）
        let mut s = extent_session(100.0, 600.0);
        s.view.scroll_y = 64.0;
        let g = geo(&s, Size::new(800.0, 600.0));
        assert_eq!(g.max_scroll_y(), 64.0);
        let strip_h = NEW_ROW_H * g.z;
        let strip_top = g.cache.content_h - strip_h - s.view.scroll_y + g.header_h();
        assert!(
            strip_top + strip_h <= g.rows_viewport_bottom(),
            "滚到底条带须在行区视口内"
        );
        assert!(matches!(hit_at(&g, Point::new(100.0, strip_top + strip_h / 2.0)), Hit::NewRow));
    }

    /// 首帧重绘上报一次画布尺寸；同一窗口同一尺寸不重复发布（避免重绘回环）。
    #[test]
    fn redraw_reports_canvas_viewport_once() {
        let mut s = text_session(&["短"]);
        let window = iced::window::Id::unique();
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(640.0, 480.0));
        let event =
            canvas::Event::Window(iced::window::Event::RedrawRequested(std::time::Instant::now()));
        let mut state = ();
        let view = TableView { session: &s, window, remote: &[] };
        let action = canvas::Program::update(
            &view,
            &mut state,
            &event,
            bounds,
            iced::mouse::Cursor::Unavailable,
        )
        .expect("首帧重绘应上报视口");
        match action.into_inner().0 {
            Some(Message::Table(TableMsg::Viewport { window: reported, size, origin })) => {
                assert_eq!(reported, window);
                assert_eq!(size, bounds.size());
                assert_eq!(origin, bounds.position());
            }
            _ => panic!("首帧重绘应发布视口消息"),
        }
        s.view.record_viewport(window, bounds.size(), bounds.position());
        let view = TableView { session: &s, window, remote: &[] };
        assert!(
            canvas::Program::update(
                &view,
                &mut state,
                &event,
                bounds,
                iced::mouse::Cursor::Unavailable,
            )
            .is_none(),
            "同一尺寸不重复上报"
        );
    }

    /// 中键按压发布平移起手；平移中指针越出画布仍按窗口坐标回算局部坐标，
    /// 中键抬起同样要收口（不能只认画布内）。无会话时的松开不发布——
    /// 否则会连同捕获一起截走落在其它面板上的松手。
    #[test]
    fn middle_button_pans_beyond_canvas_bounds() {
        use iced::mouse::{Button, Cursor, Event as MouseEvent};
        let mut s = text_session(&["短"]);
        let window = iced::window::Id::unique();
        let bounds = Rectangle::new(Point::new(100.0, 50.0), Size::new(640.0, 480.0));
        let mut state = ();
        let mut dispatch = |s: &TableSession, ev: &canvas::Event, at: Point| {
            let view = TableView { session: s, window, remote: &[] };
            canvas::Program::update(&view, &mut state, ev, bounds, Cursor::Available(at))
        };

        let press = canvas::Event::Mouse(MouseEvent::ButtonPressed(Button::Middle));
        let action = dispatch(&s, &press, Point::new(120.0, 70.0)).expect("中键按下应发布平移起手");
        match action.into_inner().0 {
            Some(Message::Table(TableMsg::PanPress { pos })) => {
                assert_eq!(pos, Point::new(20.0, 20.0), "pos 是画布局部坐标")
            }
            _ => panic!("中键按下应发布 PanPress"),
        }

        s.view.pan_drag = Some(PanDrag { last: Point::new(20.0, 20.0) });
        let moved = canvas::Event::Mouse(MouseEvent::CursorMoved { position: Point::new(10.0, 10.0) });
        let action = dispatch(&s, &moved, Point::new(10.0, 10.0)).expect("平移中越出画布的移动仍要上报");
        match action.into_inner().0 {
            Some(Message::Table(TableMsg::Move { pos, .. })) => {
                assert_eq!(pos, Point::new(-90.0, -40.0), "画布外按窗口坐标回算")
            }
            _ => panic!("平移中应发布 Move"),
        }

        let left_release = canvas::Event::Mouse(MouseEvent::ButtonReleased(Button::Left));
        assert!(
            dispatch(&s, &left_release, Point::new(10.0, 10.0)).is_none(),
            "只有中键平移在途时不发布左键释放"
        );

        // 画布内松手无会话照旧发布：按压与松手可能落在同一批更新里
        let action = dispatch(&s, &left_release, Point::new(120.0, 70.0)).expect("画布内松手照旧发布");
        match action.into_inner().0 {
            Some(Message::Table(TableMsg::Release(pos))) => assert_eq!(pos, Point::new(20.0, 20.0)),
            _ => panic!("画布内松开左键应发布 Release"),
        }

        s.view.press = Some(PressState {
            start: Point::new(20.0, 20.0),
            active: false,
            anchor: (0, 0),
            no_range: false,
            img: None,
        });
        let action = dispatch(&s, &left_release, Point::new(10.0, 10.0)).expect("左键抬起落在画布外也要收口");
        match action.into_inner().0 {
            Some(Message::Table(TableMsg::Release(pos))) => assert_eq!(pos, Point::new(-90.0, -40.0)),
            _ => panic!("画布外松开左键仍应发布 Release"),
        }

        let release = canvas::Event::Mouse(MouseEvent::ButtonReleased(Button::Middle));
        // 无平移会话时画布内中键松手同样照旧发布：同批的 press+release 才不留悬挂平移
        s.view.pan_drag = None;
        let action = dispatch(&s, &release, Point::new(120.0, 70.0)).expect("画布内中键松手照旧发布");
        match action.into_inner().0 {
            Some(Message::Table(TableMsg::PanRelease(pos))) => assert_eq!(pos, Point::new(20.0, 20.0)),
            _ => panic!("画布内松开中键应发布 PanRelease"),
        }

        s.view.pan_drag = Some(PanDrag { last: Point::new(20.0, 20.0) });
        let action = dispatch(&s, &release, Point::new(10.0, 10.0)).expect("中键抬起必须收口");
        match action.into_inner().0 {
            Some(Message::Table(TableMsg::PanRelease(pos))) => assert_eq!(pos, Point::new(-90.0, -40.0)),
            _ => panic!("中键抬起应发布 PanRelease"),
        }
    }

    fn test_field(id: &str, name: &str, field_type: &str, width: f64) -> TableField {
        TableField {
            id: id.to_string(),
            name: name.to_string(),
            field_type: field_type.to_string(),
            options: None,
            width: Some(width),
            calc_type: None,
            ai: None,
        }
    }

    fn test_row(id: &str, values: serde_json::Map<String, serde_json::Value>) -> TableRow {
        TableRow { id: id.to_string(), values, height: None, styles: None, ai: None }
    }

    fn session_with(fields: Vec<TableField>, rows: Vec<TableRow>) -> TableSession {
        TableSession::new(
            "t.atb".to_string(),
            TableFile {
                schema: String::new(),
                id: "t".to_string(),
                title: String::new(),
                fields,
                rows,
                created_at: 0,
                updated_at: 0,
            },
        )
    }

    /// 图片只取当前真正画出来的：横向不可见列不加载，同路径去重。
    #[test]
    fn visible_images_follow_drawn_cells_and_columns() {
        let fields = vec![
            test_field("f1", "名称", "text", 120.0),
            test_field("f2", "图集", "image", 120.0),
            test_field("f3", "备注", "text", 120.0),
            test_field("f4", "封面", "image", 120.0),
        ];
        let mut values = serde_json::Map::new();
        values.insert("f1".to_string(), serde_json::json!("名"));
        values.insert("f2".to_string(), serde_json::json!({ "images": ["a.png", "b.png"] }));
        values.insert("f3".to_string(), serde_json::json!("注"));
        values.insert("f4".to_string(), serde_json::json!({ "images": ["a.png"] }));
        let mut s = session_with(fields, vec![test_row("r0", values)]);

        let wide = visible_image_rels(&s, Size::new(760.0, 300.0));
        assert_eq!(wide, vec!["a.png".to_string(), "b.png".to_string()]);

        // 横向滚到第二列：只看见图集列，同一路径跨格不重复
        s.view.scroll_x = 120.0;
        let mid = visible_image_rels(&s, Size::new(260.0, 300.0));
        assert_eq!(mid, vec!["a.png".to_string(), "b.png".to_string()]);

        // 只露出第一列（文本列）：不加载任何图片
        s.view.scroll_x = 0.0;
        assert!(visible_image_rels(&s, Size::new(120.0, 300.0)).is_empty());
    }

    /// 行 / 列命中按累计起点二分：边界归下一行 / 下一列，内容末尾之外 = None。
    #[test]
    fn row_and_column_hit_follow_cumulative_bounds() {
        let s = text_session(&["a", "b", "c"]);
        let g = geo(&s, Size::new(800.0, 600.0));
        assert_eq!(g.row_at(-1.0), None);
        assert_eq!(g.row_at(0.0), Some(0));
        assert_eq!(g.row_at(31.99), Some(0));
        assert_eq!(g.row_at(32.0), Some(1));
        assert_eq!(g.row_at(95.99), Some(2));
        assert_eq!(g.row_at(96.0), None);
        assert_eq!(g.col_at(0.0), Some(0));
        assert_eq!(g.col_at(119.99), Some(0));
        assert_eq!(g.col_at(120.0), None);
    }

    /// 行号列整列由三种行级命中铺满：行号、拖拽排序把手与行高把手指向同一行，
    /// 列内任意高度都不落到单元格或无命中——右键据此统一出该行菜单。
    #[test]
    fn gutter_column_is_all_row_menu_zone() {
        let s = text_session(&["a", "b"]);
        let g = geo(&s, Size::new(800.0, 600.0));
        let row_h = g.cache.row_h[0];
        let mut kinds = Vec::new();
        for frac in [0.05, 0.3, 0.5, 0.7, 0.95] {
            let y = g.header_h() + row_h * frac;
            let hit = hit_at(&g, Point::new(g.gutter_w() / 2.0, y));
            let kind = match hit {
                Hit::Gutter(0) => 0,
                Hit::GutterGrip(0) => 1,
                Hit::GutterHandle(0) => 2,
                _ => panic!("行号列 y 比例 {frac} 应命中行 0"),
            };
            kinds.push(kind);
        }
        // 三种命中在同一行高内都出现：菜单入口覆盖整列，不是只剩行号那一档
        assert!(kinds.contains(&0) && kinds.contains(&1) && kinds.contains(&2), "三种行级命中都应可达：{kinds:?}");
    }

    /// 表头左缘是字段拖拽把手，其余名称区仍是列选中 / 右键列菜单。
    #[test]
    fn header_grip_and_name_zone_are_distinct() {
        let s = text_session(&["a"]);
        let g = geo(&s, Size::new(800.0, 600.0));
        let y = g.header_h() / 2.0;
        assert!(matches!(hit_at(&g, Point::new(g.gutter_w() + 4.0, y)), Hit::HeaderGrip(0)));
        assert!(matches!(hit_at(&g, Point::new(g.gutter_w() + 40.0, y)), Hit::Header(0)));
    }

    /// 状态栏计算随布局重建：编辑后计数即时变，不靠绘制时重算。
    #[test]
    fn layout_calc_cache_tracks_data_version() {
        let mut s = text_session(&["a", "b", "c"]);
        s.data.fields[0].calc_type = Some("count".to_string());
        s.rebuild_layout();
        assert_eq!(s.view.layout.as_ref().unwrap().calc[0].as_deref(), Some("3"));
        s.data.rows[0].values.insert("f1".to_string(), serde_json::json!(""));
        s.touch();
        assert_eq!(s.view.layout.as_ref().unwrap().calc[0].as_deref(), Some("2"));
    }

    /// 状态栏悬停列只认状态带内的列区：行号列、列右界外与表格区都不亮。
    #[test]
    fn status_hover_only_inside_column_cells() {
        let s = text_session(&["a", "b", "c"]);
        let g = geo(&s, Size::new(800.0, 600.0));
        let y = g.rows_bottom() + g.status_h() / 2.0;
        let x0 = g.gutter_w() + g.cache.col_w[0] / 2.0;
        assert_eq!(status_hover_col(&g, Some(Point::new(x0, y))), Some(0));
        assert_eq!(status_hover_col(&g, Some(Point::new(g.gutter_w() / 2.0, y))), None);
        assert_eq!(status_hover_col(&g, Some(Point::new(g.gutter_w() + g.cols_w() + 20.0, y))), None);
        assert_eq!(status_hover_col(&g, Some(Point::new(x0, g.rows_bottom() - 4.0))), None);
    }

    fn layout_facts(s: &TableSession) -> (Vec<f32>, Vec<f32>, f32, Vec<f32>, Vec<f32>, f32) {
        let layout = s.view.layout.as_ref().expect("布局缓存");
        (
            layout.col_w.clone(),
            layout.col_x.clone(),
            layout.total_w,
            layout.row_h.clone(),
            layout.row_y.clone(),
            layout.content_h,
        )
    }

    /// 列宽拖拽的增量布局与松手后的整表重建同结果（被拖列短、未拖列长文本决定行高）。
    #[test]
    fn column_drag_layout_matches_full_rebuild() {
        let long = "需要折行的很长很长很长很长很长很长很长很长很长的一段中文正文";
        let fields = vec![
            test_field("f1", "正文", "text", 120.0),
            test_field("f2", "备注", "text", 120.0),
        ];
        let mut rows = Vec::new();
        for i in 0..3 {
            let mut values = serde_json::Map::new();
            values.insert("f1".to_string(), serde_json::json!(long));
            values.insert("f2".to_string(), serde_json::json!("短"));
            rows.push(test_row(&format!("r{i}"), values));
        }
        let mut s = session_with(fields, rows);
        let snapshot = s.col_drag_snapshot("f2").expect("布局存在");
        s.view.col_drag = Some(ColDrag {
            field_id: "f2".to_string(),
            start_x: 0.0,
            start_w: 120.0,
            pushed: true,
            snapshot: Some(snapshot),
        });
        assert!(table_ops::set_field_width(&mut s.data, "f2", Some(180.0)));
        s.touch_data_only();
        assert!(s.apply_col_drag_layout(), "快照有效时走增量布局");
        let incremental = layout_facts(&s);
        // 松手后拖拽态已清：重建走实测口径，对拍增量结果
        s.view.col_drag = None;
        s.rebuild_layout();
        assert_eq!(incremental, layout_facts(&s), "增量结果与整表重建一致");
    }

    /// 字号 / 字体等不改变数据版本的重建也要让拖拽快照失效。
    #[test]
    fn column_drag_snapshot_invalidated_by_rebuild() {
        let mut s = text_session(&["长文本"]);
        let snapshot = s.col_drag_snapshot("f1").expect("布局存在");
        let before = snapshot.layout_epoch;
        s.rebuild_layout();
        assert_ne!(before, s.view.layout_epoch, "重建后快照应失效");
    }

    /// 行高拖拽的增量布局与整表重建同结果（只移动该行之后的行位置）。
    #[test]
    fn row_drag_layout_matches_full_rebuild() {
        let mut s = text_session(&["a", "b", "c"]);
        assert!(table_ops::set_row_height(&mut s.data, "r0", Some(80.0)));
        s.touch_data_only();
        assert!(s.apply_row_drag_layout("r0"));
        let incremental = layout_facts(&s);
        s.rebuild_layout();
        assert_eq!(incremental, layout_facts(&s), "行高增量结果与整表重建一致");
    }

    /// 连续多步行高拖拽不累积浮点漂移：逐步增量结果与一次整表重建一致。
    #[test]
    fn row_drag_steps_match_full_rebuild() {
        let mut s = text_session(&["a", "b", "c"]);
        for step in 0..20 {
            let h = 40.0 + (step as f64) * 3.0;
            assert!(table_ops::set_row_height(&mut s.data, "r0", Some(h)));
            s.touch_data_only();
            assert!(s.apply_row_drag_layout("r0"));
        }
        let incremental = layout_facts(&s);
        s.view.col_drag = None;
        s.rebuild_layout();
        assert_eq!(incremental, layout_facts(&s), "连续拖拽结果与整表重建一致");
    }

    /// 灯箱索引越界（远端删图 / 陈旧轮播页）时与绘制同口径钳到末页，复制 / 原图读取不空转。
    #[test]
    fn lightbox_rel_clamps_stale_index() {
        let fields = vec![test_field("f1", "图集", "image", 120.0)];
        let mut values = serde_json::Map::new();
        values.insert("f1".to_string(), serde_json::json!({ "images": ["a.png", "b.png"] }));
        let s = session_with(fields, vec![test_row("r0", values)]);
        let lb = Lightbox::new("r0".to_string(), "f1".to_string(), 9);
        assert_eq!(lightbox_rel(&s, &lb).as_deref(), Some("b.png"));
    }

    /// 表格视图唯一：新窗口的上报替换旧条目，不保留陈旧的大尺寸。
    #[test]
    fn viewport_report_replaces_previous_window() {
        let mut s = text_session(&["短"]);
        s.view.record_viewport(
            iced::window::Id::unique(),
            Size::new(800.0, 600.0),
            Point::new(10.0, 20.0),
        );
        s.view.record_viewport(
            iced::window::Id::unique(),
            Size::new(400.0, 300.0),
            Point::new(5.0, 8.0),
        );
        assert_eq!(s.view.viewport_size(), Size::new(400.0, 300.0));
    }
}
