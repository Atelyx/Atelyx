//! 画布视图：视口（平移 / 缩放 / 适应视图）+ 卡与连线自绘 + 对话卡消息流浮层。
//! 世界层为 iced canvas 自绘（网格与内容两层缓存），富内容浮层以原生控件叠 Stack；
//! 命中几何是世界空间纯函数。

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use iced::advanced::layout::{self, Layout};
use iced::advanced::mouse;
use iced::advanced::overlay;
use iced::advanced::text::Shaping;
use iced::advanced::widget::{self, Widget};
use iced::advanced::{Clipboard, Renderer as _, Shell};
use iced::event::Event;
use iced::widget::canvas::{
    self, Canvas, Frame, LineDash, Path, Stroke, Text as CanvasText,
};
use iced::widget::{column, container, responsive, row, space, stack, text_editor};
use iced::{alignment, Color, Length, Padding, Point, Rectangle, Size, Vector};
use serde_json::Value;

use crate::ui::icon::{icon, polylines};
use crate::ui::timing::{DOUBLE_CLICK_MS, DOUBLE_CLICK_SLOP};
use crate::ui::{controls, palette as pal};
use crate::ui::i18n;
use crate::ui::scroll;
use crate::ui::text;
use crate::ui::text::{ellipsize_estimated, estimate_char_width, greedy_wrap};
use crate::{layout_view, App, Message};

// ===== 常量 =====

/// 适应视图的世界包围盒边距（屏幕像素）。
const FIT_PAD: f32 = 48.0;
/// 缩放上下限与滚轮档系数。
pub(crate) const MIN_ZOOM: f32 = 0.1;
pub(crate) const MAX_ZOOM: f32 = 3.0;
pub(crate) const ZOOM_STEP: f32 = 1.12;
/// 滚轮行模式每行像素。
pub(crate) const WHEEL_LINE_PX: f32 = 40.0;
/// 滚轮缩放灵敏度（滚动分量 → 指数系数：一档 40px 约放大 10%）。
pub(crate) const WHEEL_ZOOM_K: f32 = 0.0025;
/// resize 把手边长（屏幕像素）。
const HANDLE_SIZE: f32 = 9.0;
/// 卡圆角与头高（世界坐标）。
const CARD_RADIUS: f32 = 10.0;
/// 分组容器圆角（与卡区分：分组更圆）。
const GROUP_RADIUS: f32 = 14.0;
pub(crate) const CARD_HEADER_H: f32 = 30.0;
/// 卡内边距（世界坐标）。
const CARD_PAD: f32 = 10.0;
/// 卡片屏幕宽低于该值时只画卡头与居中图标（正文与输入不建）。
const NARROW_CARD_PX: f32 = 120.0;

/// 是否走窄卡形态（屏幕像素判断，与缩放无关）。
fn header_only(sw: f32) -> bool {
    sw <= NARROW_CARD_PX
}

/// 对话卡头控制段（流式标注 + 压缩）额定宽（屏幕像素 @ zoom 1）：
/// 标题省略与头控制浮层锚定共用 [`header_ctrl_reserve`] 一份口径。
const HEADER_CTRL_W: f32 = 64.0;

/// 对话卡头控制段占宽：额定宽按缩放取值，窄卡钳到留出最短标题（26 = 图标位，24 = 最短标题）。
fn header_ctrl_reserve(sw: f32, zoom: f32) -> f32 {
    let max = (sw - CARD_TITLE_X * zoom - 24.0 * zoom).max(0.0);
    // 按钮有像素下限：预留宽不低于 28px；窄卡再钳到可用宽
    (HEADER_CTRL_W * zoom).min(max).max(28.0f32.min(max))
}
/// 卡可缩放到的最小尺寸（世界坐标）。
pub(crate) const CARD_MIN_W: f64 = 120.0;
pub(crate) const CARD_MIN_H: f64 = 80.0;
/// 世界网格步长。
const GRID_STEP: f64 = 100.0;
/// 卡正文预览行数上限。
const PREVIEW_LINES: usize = 7;
/// 工具条高度（屏幕像素）。
const TOOLBAR_H: f32 = 36.0;
/// 网格吸附步长（世界坐标）。
pub(crate) const SNAP_GRID: f64 = 16.0;
/// 对齐参考线吸附阈值（世界坐标）。
const ALIGN_TOL: f64 = 6.0;
/// 框选起手最小位移（屏幕像素；低于 = 原地点击清选，不进框选）。
pub(crate) const MARQUEE_MIN: f32 = 4.0;
/// 创建分组时成员包围盒的外扩（世界坐标）。
pub(crate) const GROUP_PAD: f64 = 24.0;
/// 收起分组的折叠小卡尺寸（世界坐标；磁盘几何保持原值，展开即恢复）。
const COLLAPSED_GROUP_W: f64 = 180.0;
const COLLAPSED_GROUP_H: f64 = 46.0;
/// 撤销栈深度（快照式，对称表格）。
pub(crate) const UNDO_DEPTH: usize = 50;
/// 小地图尺寸与视口边距（屏幕像素）。
pub(crate) const MINIMAP_W: f32 = 180.0;
pub(crate) const MINIMAP_H: f32 = 120.0;
const MINIMAP_MARGIN: f32 = 12.0;
/// 连接点（四边中点）绘制半径与命中容差（屏幕像素；容差按缩放反推世界空间）。
const PORT_DOT_R: f32 = 4.5;
const PORT_HIT_TOL: f32 = 7.0;
/// 连线命中容差（屏幕像素）与贝塞尔采样段数（采样折线近似曲线距离）。
const EDGE_HIT_TOL: f32 = 7.0;
const EDGE_HIT_SAMPLES: usize = 24;
/// 文本卡底色叠色强度（叠在卡底上的色板色透明度）。
const TEXT_TINT_A: f32 = 0.16;
/// 卡头标题起点与右留白（世界坐标，按缩放换算）。
const CARD_TITLE_X: f32 = 26.0;
const CARD_TITLE_PAD: f32 = 8.0;
/// 连线箭头尺寸（屏幕像素）。
const ARROW_LEN: f32 = 9.0;
const ARROW_HALF: f32 = 4.0;
/// 小地图内边距与最大比例（防小画布放大失真）。
const MINIMAP_PAD: f64 = 8.0;
const MINIMAP_SCALE_MAX: f64 = 0.5;

/// 画布保存动机（与表格 SaveReason 同构）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveReason {
    Manual,
    AutoSave,
    Flush,
}

// ===== 视口 =====

/// 生效视口：世界 ↔ 屏幕的线性变换（screen = world × zoom + pan）。
#[derive(Clone, Copy)]
pub struct View {
    pub zoom: f32,
    pub pan: (f32, f32),
}

impl View {
    pub fn of(view: &CanvasViewState) -> Self {
        Self { zoom: view.zoom, pan: view.pan }
    }

    pub fn screen(&self, x: f64, y: f64) -> (f32, f32) {
        (x as f32 * self.zoom + self.pan.0, y as f32 * self.zoom + self.pan.1)
    }

    pub fn world(&self, x: f32, y: f32) -> (f64, f64) {
        (
            ((x - self.pan.0) / self.zoom) as f64,
            ((y - self.pan.1) / self.zoom) as f64,
        )
    }
}

/// 屏幕 → 世界坐标。
pub fn world_from_screen(view: &View, x: f32, y: f32) -> (f64, f64) {
    view.world(x, y)
}

/// 卡类型缺省尺寸。
/// 卡类型缺省尺寸（磁盘缺 width / height 时回落）。
pub(crate) fn default_size(node_type: &str) -> (f64, f64) {
    match node_type {
        "conversation" => (520.0, 420.0),
        "table" => (300.0, 110.0),
        "link" => (300.0, 100.0),
        "group" => (400.0, 300.0),
        _ => (360.0, 240.0),
    }
}

/// 卡显示尺寸（width/height 缺省按类型回落）。
pub(crate) fn node_size(n: &atelyx_core::vault::CanvasFileNode) -> (f64, f64) {
    let (dw, dh) = default_size(&n.node_type);
    (n.width.unwrap_or(dw), n.height.unwrap_or(dh))
}

/// 从起始点向下搜索不与现有卡相交的落点（世界坐标；分组长矩形也参与避让）。
/// 逐行下移固定步长直到无重叠；始终有解，不做上界。
pub fn find_free_spot(
    nodes: &[atelyx_core::vault::CanvasFileNode],
    start: (f64, f64),
    size: (f64, f64),
    step: f64,
) -> (f64, f64) {
    let overlaps = |x: f64, y: f64| {
        nodes.iter().any(|n| {
            let (w, h) = node_size(n);
            x < n.x + w && x + size.0 > n.x && y < n.y + h && y + size.1 > n.y
        })
    };
    let mut y = start.1;
    while overlaps(start.0, y) {
        y += step;
    }
    (start.0, y)
}

// ===== 分组与显示几何（纯函数） =====

/// 卡显示尺寸：收起分组 = 折叠小卡尺寸，其余 = 磁盘几何（`node_size`）。
/// 收起只是显示形态——width/height 不改磁盘，展开即恢复原尺寸。
pub fn display_size(n: &atelyx_core::vault::CanvasFileNode) -> (f64, f64) {
    if n.node_type == "group" && n.data.get("collapsed").and_then(Value::as_bool) == Some(true) {
        (COLLAPSED_GROUP_W, COLLAPSED_GROUP_H)
    } else {
        node_size(n)
    }
}

/// 节点中心点（世界坐标，按显示尺寸）。
fn node_center(n: &atelyx_core::vault::CanvasFileNode) -> (f64, f64) {
    let (w, h) = display_size(n);
    (n.x + w / 2.0, n.y + h / 2.0)
}

/// 分组是否收起（data.collapsed，缺省展开）。
fn group_collapsed(g: &atelyx_core::vault::CanvasFileNode) -> bool {
    g.node_type == "group" && g.data.get("collapsed").and_then(Value::as_bool) == Some(true)
}

/// 卡所属分组的下标（成员中心点落在组矩形内；多组重叠取后声明者）。
/// 分组自身不属于任何组（不嵌套）。成员判定按磁盘几何（展开矩形）：
/// 收起只改显示形态，不改归属。
pub fn group_of(nodes: &[atelyx_core::vault::CanvasFileNode], node_id: &str) -> Option<usize> {
    let n = nodes.iter().find(|n| n.id == node_id)?;
    if n.node_type == "group" {
        return None;
    }
    let (cx, cy) = node_center(n);
    nodes.iter().rposition(|g| {
        g.node_type == "group" && {
            let (w, h) = node_size(g);
            cx >= g.x && cx <= g.x + w && cy >= g.y && cy <= g.y + h
        }
    })
}

/// 分组的成员 id 列表（成员判定 = 中心点在组矩形内，纯空间关系不落盘）。
pub fn group_members(nodes: &[atelyx_core::vault::CanvasFileNode], group_id: &str) -> Vec<String> {
    nodes
        .iter()
        .filter(|n| {
            n.node_type != "group"
                && group_of(nodes, &n.id).is_some_and(|i| nodes[i].id == group_id)
        })
        .map(|n| n.id.clone())
        .collect()
}

/// 卡是否被收起分组隐藏（成员所属组处于收起态；隐藏 = 不绘制、不命中、浮层不建）。
pub fn hidden_by_collapsed(nodes: &[atelyx_core::vault::CanvasFileNode], node_id: &str) -> bool {
    group_of(nodes, node_id).is_some_and(|i| group_collapsed(&nodes[i]))
}

/// 框选命中：显示矩形与选择矩形相交的卡（不含分组——组是容器，单击可选中）。
pub fn marquee_hit(
    nodes: &[atelyx_core::vault::CanvasFileNode],
    rect: (f64, f64, f64, f64),
) -> Vec<String> {
    let (rx, ry, rw, rh) = rect;
    nodes
        .iter()
        .filter(|n| {
            if n.node_type == "group" || hidden_by_collapsed(nodes, &n.id) {
                return false;
            }
            let (w, h) = display_size(n);
            n.x < rx + rw && n.x + w > rx && n.y < ry + rh && n.y + h > ry
        })
        .map(|n| n.id.clone())
        .collect()
}

/// 对齐参考线（世界坐标的竖线 / 横线）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Guide {
    pub vertical: bool,
    pub at: f64,
}

/// 拖动吸附结果：位移修正量与生效参考线。
#[derive(Debug, Clone, PartialEq)]
pub struct SnapOutcome {
    pub dx: f64,
    pub dy: f64,
    pub guides: Vec<Guide>,
}

/// 拖动吸附（纯函数）：移动集包围盒的左 / 中 / 右对静态节点的边 / 中心线全配对做参考线
/// 吸附（阈值内取最近，两轴独立），该轴无参考线时坐标取整到网格。
pub fn snap_move(
    statics: &[(f64, f64, f64, f64)],
    bbox: (f64, f64, f64, f64),
) -> SnapOutcome {
    let (bx, by, bw, bh) = bbox;
    let (m_xs, m_ys) = ([bx, bx + bw / 2.0, bx + bw], [by, by + bh / 2.0, by + bh]);
    let mut best_x: Option<(f64, f64)> = None;
    let mut best_y: Option<(f64, f64)> = None;
    for &(sx, sy, sw, sh) in statics {
        let s_xs = [sx, sx + sw / 2.0, sx + sw];
        let s_ys = [sy, sy + sh / 2.0, sy + sh];
        for &m in &m_xs {
            for &s in &s_xs {
                let d = s - m;
                if d.abs() <= ALIGN_TOL && best_x.is_none_or(|(bd, _)| d.abs() < bd.abs()) {
                    best_x = Some((d, s));
                }
            }
        }
        for &m in &m_ys {
            for &s in &s_ys {
                let d = s - m;
                if d.abs() <= ALIGN_TOL && best_y.is_none_or(|(bd, _)| d.abs() < bd.abs()) {
                    best_y = Some((d, s));
                }
            }
        }
    }
    let mut guides = Vec::new();
    let dx = match best_x {
        Some((d, line)) => {
            guides.push(Guide { vertical: true, at: line });
            d
        }
        None => (bx / SNAP_GRID).round() * SNAP_GRID - bx,
    };
    let dy = match best_y {
        Some((d, line)) => {
            guides.push(Guide { vertical: false, at: line });
            d
        }
        None => (by / SNAP_GRID).round() * SNAP_GRID - by,
    };
    SnapOutcome { dx, dy, guides }
}

/// resize 网格取整（钳最小尺寸后取整到网格）。
pub fn snap_size(w: f64, h: f64) -> (f64, f64) {
    let snap = |v: f64, min: f64| ((v / SNAP_GRID).round() * SNAP_GRID).max(min);
    (snap(w, CARD_MIN_W), snap(h, CARD_MIN_H))
}

/// 矩形集包围盒 (x, y, w, h)；空集 = 原点零尺寸。
pub fn bbox_of_rects(rects: &[(f64, f64, f64, f64)]) -> (f64, f64, f64, f64) {
    let Some(&(x0, y0, _, _)) = rects.first() else {
        return (0.0, 0.0, 0.0, 0.0);
    };
    let (bx0, by0, bx1, by1) = rects
        .iter()
        .fold((x0, y0, x0, y0), |(ax0, ay0, ax1, ay1), (x, y, w, h)| {
            (ax0.min(*x), ay0.min(*y), ax1.max(x + w), ay1.max(y + h))
        });
    (bx0, by0, bx1 - bx0, by1 - by0)
}

/// 适应视图变换（纯函数）：全部可见内容卡包围盒装入视口（分组与收起组隐藏成员不计），无卡 = 复位原点。
pub fn fit_transform(
    nodes: &[atelyx_core::vault::CanvasFileNode],
    card_size: impl Fn(&atelyx_core::vault::CanvasFileNode) -> (f64, f64),
    vw: f32,
    vh: f32,
) -> (f32, (f32, f32)) {
    let mut bounds: Option<(f64, f64, f64, f64)> = None;
    for n in nodes {
        if n.node_type == "group" || hidden_by_collapsed(nodes, &n.id) {
            continue;
        }
        let (w, h) = card_size(n);
        let b = bounds.get_or_insert((n.x, n.y, n.x, n.y));
        b.0 = b.0.min(n.x);
        b.1 = b.1.min(n.y);
        b.2 = b.2.max(n.x + w);
        b.3 = b.3.max(n.y + h);
    }
    let zoom = match bounds {
        Some((x0, y0, x1, y1)) if x1 > x0 && y1 > y0 => {
            let zx = (vw - FIT_PAD * 2.0) / (x1 - x0) as f32;
            let zy = (vh - FIT_PAD * 2.0) / (y1 - y0) as f32;
            zx.min(zy).clamp(MIN_ZOOM, 1.0)
        }
        _ => 1.0,
    };
    let (cx, cy) = bounds
        .map(|(x0, y0, x1, y1)| ((x0 + x1) / 2.0, (y0 + y1) / 2.0))
        .unwrap_or((0.0, 0.0));
    (zoom, (vw / 2.0 - cx as f32 * zoom, vh / 2.0 - cy as f32 * zoom))
}

// ===== 会话状态 =====

/// 画布会话：磁盘真源的内存投影（对称表格会话）。
pub struct CanvasSession {
    /// 相对仓库根路径。
    pub file: String,
    pub data: atelyx_core::vault::CanvasFile,
    /// 落盘基线（上次保存成功时的快照；补丁 diff 源）。
    pub saved: atelyx_core::vault::CanvasFile,
    pub dirty: bool,
    pub save_error: Option<String>,
    /// 数据变更代：任何 data 变更自增（自动保存触发判据；视图态变化不动它）。
    pub version: u64,
    /// 保存在途守卫（按世代 + 文件分键）：同键在途时不并发提交，Flush 记账排队。
    pub save_inflight: crate::table_view::SaveInflight,
    /// 上一笔失败记账时的数据版本：版本变了 = 退避回到首档（提示闸门只认错误摘要，不随内容重开）。
    save_retry_version: u64,
    pub view: CanvasViewState,
}

impl CanvasSession {
    pub fn new(file: String, data: atelyx_core::vault::CanvasFile) -> Self {
        let saved = data.clone();
        let mut view = CanvasViewState::default();
        view.overlay_slots = data.nodes.iter().map(|n| n.id.clone()).collect();
        // 每张对话卡一份运行态（草稿 / 引用 / 附件 / 流式）；节点集合变化由 sync_card_chats 对齐
        for n in &data.nodes {
            if n.node_type == "conversation" {
                view.card_chat.insert(n.id.clone(), crate::canvas_chat::CardChat::default());
            }
        }
        Self {
            file,
            data,
            saved,
            dirty: false,
            save_error: None,
            version: 1,
            save_inflight: crate::table_view::SaveInflight::default(),
            save_retry_version: 0,
            view,
        }
    }

    /// 卡显示尺寸（收起分组 = 折叠小卡尺寸）。
    pub fn card_size(&self, n: &atelyx_core::vault::CanvasFileNode) -> (f64, f64) {
        display_size(n)
    }

    /// 数据已变更：置脏 + 版本自增 + 内容缓存失效。
    /// 失败记账随新内容复位：新的失败序列重新提示一次、退避从首档起步。
    pub fn touch(&mut self) {
        self.clear_failure_sequence();
        self.dirty = true;
        self.version += 1;
        self.view.content_cache.clear();
    }

    /// 新内容 = 新失败序列：错误位与连续失败计数一起清（拖拽路径直接置脏，也走这里）。
    pub fn clear_failure_sequence(&mut self) {
        self.save_error = None;
        self.clear_save_failure();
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

    /// 仅重绘（视图态变化，不动数据也不动版本代）。
    pub fn redraw(&mut self) {
        self.view.content_cache.clear();
    }

    /// 主题换档：网格与内容缓存都压着旧底色，一并作废。
    pub fn theme_changed(&mut self) {
        self.view.grid_cache.clear();
        self.view.content_cache.clear();
    }

    /// 请求适应视图：视图层随即按适配变换渲染，指针事件收口进会话状态。
    pub fn request_fit(&mut self) {
        self.view.fit_pending = true;
        self.view.grid_cache.clear();
        self.redraw();
    }

    /// 对话卡首次真实输入占锁（幂等，已有锁不刷新 since）。
    pub fn acquire_lock(&mut self, node_id: &str, now_ms: i64) {
        self.view.locks.entry(node_id.to_string()).or_insert(now_ms);
    }

    /// 是否正被本端拖拽（收起组的隐藏规则对拖拽中的卡失效，防拖动途中消失）。
    pub fn is_dragged(&self, id: &str) -> bool {
        self.view.drag.as_ref().is_some_and(|d| d.orig.contains_key(id))
    }

    /// 以已知视口尺寸提交适应视图。
    pub fn apply_fit(&mut self, vw: f32, vh: f32) {
        let (zoom, pan) = fit_transform(&self.data.nodes, |n| self.card_size(n), vw, vh);
        self.view.zoom = zoom;
        self.view.pan = pan;
        self.view.fit_pending = false;
        self.view.grid_cache.clear();
        self.redraw();
    }
}

/// 画布视图状态（视口 / 交互 / 对话卡只读流的渲染缓存）。
pub struct CanvasViewState {
    /// 世界 → 屏幕缩放。
    pub zoom: f32,
    /// 世界原点的屏幕偏移：screen = world * zoom + pan。
    pub pan: (f32, f32),
    /// 适应视图待收口（视图层先按适配变换渲染，首个带视口尺寸的指针事件提交）。
    pub fit_pending: bool,
    /// 选中卡 id（单选）。
    pub selection: Vec<String>,
    /// 悬停卡 id（连接点只在悬停 / 选中的卡上显形）。
    pub hover: Option<String>,
    /// 选中连线 id（与卡选中互斥；Delete 优先删边）。
    pub selected_edge: Option<String>,
    /// 悬停连线 id（Pointer 光标与强调描边）。
    pub hover_edge: Option<String>,
    /// 文本卡就地编辑（节点 id + 编辑器内容；正文逐次写回节点 data）。
    pub editing: Option<TextEditor>,
    /// 进行中的拖拽会话（平移 / 卡拖动 / resize / 拖线）。
    pub drag: Option<DragState>,
    /// 拖线中的光标屏幕坐标（仅拖线会话使用）。
    pub link_to: Option<(f32, f32)>,
    /// 对话卡折叠块展开集（键 = 消息 id + 步骤序）。
    pub expanded: HashSet<String>,
    /// 对话卡消息流 markdown 解析缓存（键 = 源哈希；载入时一次性预解析）。
    pub docs: HashMap<u64, atelyx_core::markdown::MarkdownDocument>,
    /// 文本卡正文解析结果（键 = 卡 id；正文由原生浮层渲染，载入时一次性预解析）。
    pub text_docs: HashMap<String, atelyx_core::markdown::MarkdownDocument>,
    /// 卡引用内容缓存（键 = 仓库相对路径；载入后异步回填）。
    pub refs: HashMap<String, RefContent>,
    /// 对话卡运行态（键 = 卡节点 id）。
    pub card_chat: HashMap<String, crate::canvas_chat::CardChat>,
    /// 本端持有的对话卡编辑锁（nodeId → 占锁时刻毫秒；锁主判定 = since 最小者）。
    pub locks: HashMap<String, i64>,
    /// 撤销栈（快照式；对话卡流式生成中不接撤销 / 重做）。
    pub undo: Vec<CanvasSnapshot>,
    pub redo: Vec<CanvasSnapshot>,
    /// 拖动中的对齐参考线（世界坐标；松手清空）。
    pub guides: Vec<Guide>,
    /// 框选中光标的屏幕坐标（仅框选会话使用）。
    pub marquee_to: Option<(f32, f32)>,
    /// 分组改名弹层草稿（节点 id，草稿）。
    pub group_rename: Option<(String, String)>,
    /// 最近一次上报的视口尺寸（粘贴落位与小地图跳转用；首帧指针事件前按典型窗口取默认值）。
    pub viewport: (f32, f32),
    /// 网格层缓存（随平移缩放失效）。
    pub grid_cache: canvas::Cache,
    /// 内容层缓存（随数据或视图态变化失效）。
    pub content_cache: canvas::Cache,
    /// viewer 只读提示是否已出（同一会话只提示一次）。
    pub readonly_hint: bool,
    /// 卡浮层槽位（节点 id，含已删节点的空槽）：按下标复用树状态，删卡不移位。
    pub overlay_slots: Vec<String>,
}

impl Default for CanvasViewState {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: (40.0, 40.0),
            fit_pending: false,
            selection: Vec::new(),
            hover: None,
            selected_edge: None,
            hover_edge: None,
            editing: None,
            drag: None,
            link_to: None,
            expanded: HashSet::new(),
            docs: HashMap::new(),
            text_docs: HashMap::new(),
            refs: HashMap::new(),
            card_chat: HashMap::new(),
            locks: HashMap::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            guides: Vec::new(),
            marquee_to: None,
            group_rename: None,
            viewport: (800.0, 600.0),
            grid_cache: canvas::Cache::new(),
            content_cache: canvas::Cache::new(),
            readonly_hint: false,
            overlay_slots: Vec::new(),
        }
    }
}

/// 拖拽会话：起始屏幕点 + 各受影响卡的起始几何（width/height 已按显示尺寸展开）。
pub struct DragState {
    pub kind: DragKind,
    pub start: (f32, f32),
    /// 起始几何（id → (x, y, width, height)）。
    pub orig: HashMap<String, (f64, f64, f64, f64)>,
    /// 拖拽期是否实际改写过几何（松手判定「无操作回退快照」用；点击不动 = false）。
    pub mutated: bool,
}

#[derive(Clone)]
pub enum DragKind {
    /// 中键拖拽 = 平移视口。
    Pan,
    /// 空白左键拖拽 = 框选（base = 起手时已选中的卡，Shift 框选并入）。
    Marquee { base: Vec<String> },
    /// 卡 / 分组拖动（松手落盘；分组拖动 orig 含成员几何联动平移）。
    Card,
    /// 右下角 resize（松手落盘；仅单选有把手）。
    Resize(String),
    /// 从卡连接点拖线（side = 起手侧；association = Shift 起手的无向关联边）。
    Link { source: String, side: &'static str, association: bool },
}

/// 文本卡就地编辑器：内容副本绑定节点 id；退出编辑即丢弃副本（正文逐次写回节点 data）。
pub struct TextEditor {
    pub node: String,
    pub content: text_editor::Content,
}

/// 撤销单元：节点与连线全量快照。消息内嵌在节点 data 里随快照走（剥离即丢数据）。
#[derive(Clone)]
pub struct CanvasSnapshot {
    pub nodes: Vec<atelyx_core::vault::CanvasFileNode>,
    pub edges: Vec<atelyx_core::vault::CanvasFileEdge>,
}

/// 卡引用内容（载入后异步回填；媒体字节转句柄在回执侧完成）。
pub enum RefContent {
    /// 笔记 / 文本附件正文。
    Text(String),
    /// 图片句柄 + 原始像素尺寸（等比绘制用）。
    Image {
        handle: iced::widget::image::Handle,
        width: u32,
        height: u32,
    },
    /// 表格薄卡摘要（字段数 · 行数）+ 注入用的整表文本。
    Table { summary: String, body: String },
    /// 二进制附件（非文本、非图片，只显示占位说明）。
    Binary,
    /// 图片字节无法解码（损坏 / 不支持的格式）：失败占位，不冒充"加载中"。
    BrokenImage,
    /// 引用缺失（外部删除 / 读取失败）。
    Missing,
}

// ===== 命中几何（世界空间纯函数） =====

/// 命中判定：顶层卡优先（数组逆序），分组最低优先（组内卡可点穿）。
/// 收起分组的成员不参与命中（不可见）。返回节点下标。
pub fn hit_card(canvas: &atelyx_core::vault::CanvasFile, world: (f64, f64)) -> Option<usize> {
    let contains = |n: &atelyx_core::vault::CanvasFileNode| {
        let (w, h) = display_size(n);
        world.0 >= n.x && world.0 <= n.x + w && world.1 >= n.y && world.1 <= n.y + h
    };
    // 分组置于其后判定（组矩形内的卡优先）
    canvas
        .nodes
        .iter()
        .rposition(|n| n.node_type != "group" && !hidden_by_collapsed(&canvas.nodes, &n.id) && contains(n))
        .or_else(|| canvas.nodes.iter().rposition(|n| n.node_type == "group" && contains(n)))
}

/// 右下角 resize 把手命中（仅单选卡有把手——多选不提供批量缩放；世界容差按缩放反推屏幕像素）。
pub fn hit_resize_handle(
    canvas: &atelyx_core::vault::CanvasFile,
    selection: &[String],
    zoom: f32,
    world: (f64, f64),
) -> Option<String> {
    if selection.len() != 1 {
        return None;
    }
    let tol = HANDLE_SIZE as f64 / zoom as f64;
    for n in canvas.nodes.iter().rev() {
        if n.node_type == "group"
            || hidden_by_collapsed(&canvas.nodes, &n.id)
            || !selection.iter().any(|s| s == &n.id)
        {
            continue;
        }
        let (w, h) = display_size(n);
        let (hx, hy) = (n.x + w, n.y + h);
        if world.0 >= hx - tol && world.0 <= hx + tol && world.1 >= hy - tol && world.1 <= hy + tol {
            // 视觉顶层才可操作：被后声明卡盖住的把手不截获按压；
            // 把手本身伸出卡角，落在卡外（None）仍应可点
            if hit_card(canvas, world).is_none_or(|i| canvas.nodes[i].id == n.id) {
                return Some(n.id.clone());
            }
            continue;
        }
    }
    None
}

/// 连接点命中（四边中点；仅悬停 / 选中的非分组卡显形，收起组成员不可见不命中）。
/// 返回 (节点 id, 侧名)。
pub fn hit_link_port(
    canvas: &atelyx_core::vault::CanvasFile,
    hover: Option<&str>,
    selection: &[String],
    zoom: f32,
    world: (f64, f64),
) -> Option<(String, &'static str)> {
    let tol = PORT_HIT_TOL as f64 / zoom.max(f32::EPSILON) as f64;
    for n in canvas.nodes.iter().rev() {
        if n.node_type == "group" || hidden_by_collapsed(&canvas.nodes, &n.id) {
            continue;
        }
        let active = hover == Some(n.id.as_str()) || selection.iter().any(|s| s == &n.id);
        if !active {
            continue;
        }
        let (w, h) = display_size(n);
        for side in ["right", "left", "top", "bottom"] {
            let (px, py) = anchor_of(n.x, n.y, w, h, side);
            if (world.0 - px).abs() <= tol && (world.1 - py).abs() <= tol {
                return Some((n.id.clone(), side));
            }
        }
    }
    None
}

/// 卡指定侧的连线锚点（世界坐标）。side = left/right/top/bottom。
fn anchor_of(x: f64, y: f64, w: f64, h: f64, side: &str) -> (f64, f64) {
    match side {
        "left" => (x, y + h / 2.0),
        "right" => (x + w, y + h / 2.0),
        "top" => (x + w / 2.0, y),
        _ => (x + w / 2.0, y + h),
    }
}

/// 从句柄名（如 "right-source" / "left-target"）取侧名；缺失 = None（回落最近侧）。
fn handle_side(handle: &Option<String>) -> Option<&str> {
    let h = handle.as_deref()?;
    let side = h.split('-').next()?;
    matches!(side, "left" | "right" | "top" | "bottom").then_some(side)
}

/// 无句柄时的最近侧回落（按两端卡中心连线方向）。
fn nearest_side(x: f64, y: f64, w: f64, h: f64, toward: (f64, f64)) -> &'static str {
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    let (dx, dy) = (toward.0 - cx, toward.1 - cy);
    if dx.abs() >= dy.abs() {
        if dx >= 0.0 { "right" } else { "left" }
    } else if dy >= 0.0 {
        "bottom"
    } else {
        "top"
    }
}

/// 连线两端锚点（世界坐标）：端点藏在收起组内时聚到组边缘（按对端方向取最近边），
/// 句柄缺失时按对端方向取最近侧。
pub fn edge_endpoints(
    canvas: &atelyx_core::vault::CanvasFile,
    e: &atelyx_core::vault::CanvasFileEdge,
) -> Option<((f64, f64), (f64, f64))> {
    let s = canvas.nodes.iter().find(|n| n.id == e.source)?;
    let t = canvas.nodes.iter().find(|n| n.id == e.target)?;
    let endpoint = |n: &atelyx_core::vault::CanvasFileNode,
                    other: &atelyx_core::vault::CanvasFileNode,
                    handle: &Option<String>| {
        if let Some(gi) = group_of(&canvas.nodes, &n.id) {
            let g = &canvas.nodes[gi];
            if group_collapsed(g) {
                let (ow, oh) = display_size(other);
                let toward = (other.x + ow / 2.0, other.y + oh / 2.0);
                let (w, h) = display_size(g);
                return anchor_of(g.x, g.y, w, h, nearest_side(g.x, g.y, w, h, toward));
            }
        }
        let (w, h) = display_size(n);
        let side = handle_side(handle)
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                let (ow, oh) = display_size(other);
                nearest_side(n.x, n.y, w, h, (other.x + ow / 2.0, other.y + oh / 2.0)).to_string()
            });
        anchor_of(n.x, n.y, w, h, &side)
    };
    Some((endpoint(s, t, &e.source_handle), endpoint(t, s, &e.target_handle)))
}

/// 目标卡面向源卡中心的一侧（拖线落点按它写 targetHandle，边贴着两端之间走）。
pub fn side_toward(
    canvas: &atelyx_core::vault::CanvasFile,
    source: &str,
    target: &str,
) -> &'static str {
    let (Some(s), Some(t)) = (
        canvas.nodes.iter().find(|n| n.id == source),
        canvas.nodes.iter().find(|n| n.id == target),
    ) else {
        return "left";
    };
    let (sw, sh) = display_size(s);
    let (tw, th) = display_size(t);
    nearest_side(t.x, t.y, tw, th, (s.x + sw / 2.0, s.y + sh / 2.0))
}

/// 建一条连线（同向同语义已存在时只更新两端句柄，不叠边）；返回是否新建。
/// 句柄按端点侧写入磁盘（"right-source" / "left-target" 形态）。
pub fn connect(
    canvas: &mut atelyx_core::vault::CanvasFile,
    source: &str,
    source_side: &str,
    target: &str,
    target_side: &str,
    association: bool,
) -> bool {
    let sh = Some(format!("{source_side}-source"));
    let th = Some(format!("{target_side}-target"));
    if let Some(e) = canvas
        .edges
        .iter_mut()
        .find(|e| e.source == source && e.target == target && association == (e.directed == Some(false)))
    {
        e.source_handle = sh;
        e.target_handle = th;
        return false;
    }
    canvas.edges.push(atelyx_core::vault::CanvasFileEdge {
        id: crate::chat_actions::uuid_v4(),
        source: source.to_string(),
        target: target.to_string(),
        source_handle: sh,
        target_handle: th,
        directed: association.then_some(false),
        link_mode: None,
        created_at: atelyx_core::vault::now_secs(),
    });
    true
}

/// 连线两端是否都藏在同一收起组内（组内成员互连的边随成员一起隐藏，绘制时整条跳过）。
pub fn edge_hidden(canvas: &atelyx_core::vault::CanvasFile, e: &atelyx_core::vault::CanvasFileEdge) -> bool {
    match (group_of(&canvas.nodes, &e.source), group_of(&canvas.nodes, &e.target)) {
        (Some(si), Some(ti)) => si == ti && group_collapsed(&canvas.nodes[si]),
        _ => false,
    }
}

/// 连线语义：关联（手工、可删）/ 资产引用（源 → 对话，虚实表达消费）/ 产出血缘（对话 → 资产）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeRole {
    Association,
    /// 资产 → 对话：虚线未消费 / 实线已消费
    Reference { consumed: bool },
    /// 对话 → 资产：产出血缘，恒实线
    Lineage,
    /// 其它有向边（资产 ↔ 资产等）：金色实线，无消费语义
    Flow,
}

/// 判定一条连线的语义（磁盘 `directed` 缺省 = 数据流）。
/// 引用边虚 = 尚未注入该资产；产出边恒实线（无消费语义）。
pub fn edge_role(canvas: &atelyx_core::vault::CanvasFile, e: &atelyx_core::vault::CanvasFileEdge) -> EdgeRole {
    if e.directed == Some(false) {
        return EdgeRole::Association;
    }
    let source_is_conversation = canvas
        .nodes
        .iter()
        .find(|n| n.id == e.source)
        .is_some_and(|n| n.node_type == "conversation");
    let target = canvas.nodes.iter().find(|n| n.id == e.target);
    match target {
        Some(t) if t.node_type == "conversation" && !source_is_conversation => {
            EdgeRole::Reference { consumed: reference_consumed(canvas, t, e) }
        }
        _ if source_is_conversation => EdgeRole::Lineage,
        _ => EdgeRole::Flow,
    }
}

/// 资产是否已被目标对话消费：消息 refs 的 nodeId、附件的 sourceNodeId，
/// 或 Agent 实际读取过来源卡引用的文件（read_file 工具步命中）。
fn reference_consumed(
    canvas: &atelyx_core::vault::CanvasFile,
    target: &atelyx_core::vault::CanvasFileNode,
    e: &atelyx_core::vault::CanvasFileEdge,
) -> bool {
    let Some(messages) = target.data.get("messages").and_then(Value::as_array) else {
        return false;
    };
    let source_file = canvas
        .nodes
        .iter()
        .find(|n| n.id == e.source)
        .and_then(|n| n.data.get("file").and_then(Value::as_str));
    messages.iter().any(|m| {
        let by_ref = m
            .get("refs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|r| r.get("nodeId").and_then(Value::as_str) == Some(e.source.as_str()));
        let by_attachment = m
            .get("attachments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|a| a.get("sourceNodeId").and_then(Value::as_str) == Some(e.source.as_str()));
        let by_read = source_file.is_some_and(|file| message_read_file(m, file));
        by_ref || by_attachment || by_read
    })
}

/// 卡可消费的读取工具（与产出落卡同一口径）。
const READ_TOOLS: [&str; 4] = ["read_file", "read_history", "table_read", "canvas_read"];

/// 消息的工具步里是否实际读取过该文件：只认成功步，路径按仓库相对路径归一后比较。
fn message_read_file(message: &Value, file: &str) -> bool {
    let Ok(target) = atelyx_core::vault::normalize_relative_path(file) else {
        return false;
    };
    message
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| s.get("kind").and_then(Value::as_str) == Some("tool"))
        .any(|s| {
            let run = s.get("run");
            let name = run.and_then(|r| r.get("name")).and_then(Value::as_str).unwrap_or("");
            if !READ_TOOLS.contains(&name) {
                return false;
            }
            // 缺 status 的历史消息按成功处理（旧版本步骤无该字段）；显式失败 / 未完成不算消费
            if matches!(
                run.and_then(|r| r.get("status")).and_then(Value::as_str),
                Some("error") | Some("running")
            ) {
                return false;
            }
            run.and_then(|r| r.get("args"))
                .and_then(|a| a.get("path"))
                .and_then(Value::as_str)
                .and_then(|p| atelyx_core::vault::normalize_relative_path(p).ok())
                .is_some_and(|p| p == target)
        })
}

/// 连线是否为数据流连线（directed 缺省 = 数据流）。
fn is_dataflow(e: &atelyx_core::vault::CanvasFileEdge) -> bool {
    e.directed != Some(false)
}

// ===== 消息 =====

#[derive(Debug, Clone)]
pub enum CanvasMsg {
    /// 载入回执（gen 守卫；含预解析的消息流文档与引用内容）。
    Loaded(u64, String, Result<LoadOut, String>),
    /// 保存回执（冻结快照供「落盘期间无新编辑」判定）。
    Saved(u64, String, SaveReason, Result<(), String>, atelyx_core::vault::CanvasFile),
    /// 保存失败 / 期间又有编辑的到期重试（gen 守卫：切仓库后旧任务作废）。
    RetrySave(u64, String),
    Press { pos: Point, size: Size },
    /// 中键按下 = 平移起手（不改变选中；卡上也可起手平移）。
    PanPress { pos: Point, size: Size },
    /// 右键 = 上下文菜单起手（命中判定在动作侧；拖拽会话进行中忽略）。
    Context { window: iced::window::Id, pos: Point, size: Size },
    /// 双击（分组标题改名 / 组体收起展开 / 表格卡与笔记卡打开）。
    DoublePress { window: iced::window::Id, pos: Point, size: Size },
    Move { pos: Point, size: Size },
    Release,
    Wheel { delta_y: f32, delta_x: f32, pos: Point, size: Size },
    /// 工具条缩放钮（视口中心锚定；尺寸由视图组装时携带）。
    Zoom { factor: f32, size: Size },
    /// 适应视图（覆盖变换渲染，指针事件收口；无需携带尺寸）。
    FitView,
    /// 对话卡折叠块开合（键 = 消息 id + 步骤序）。
    StreamToggle(String),
    /// 对话卡运行态消息（输入 / 发送 / 引用 / 附件 / 分支等）。
    Chat(crate::canvas_chat::CanvasChatMsg),
    /// 悬停卡变化（指针移出画布时清空连接点与拖入路由）。
    Hover(Option<String>),
    /// 新引用卡正文 / 图片载入回执（产出落卡后按需补内容）。
    RefsLoaded(u64, String, HashMap<String, RefRaw>),
    /// 右键菜单动作（菜单按压先关弹层再执行）。
    Menu(CanvasMenuAction),
    /// 文本卡编辑动作（text_editor 事件；正文逐次写回节点 data）。
    TextEdit(text_editor::Action),
    /// 进入 / 退出文本卡就地编辑（None = 退出）。
    EditText(Option<String>),
    /// 文本卡「保存为笔记」落盘回执（file = 发起时的画布文件，防切走误写）。
    NoteSaved {
        file: String,
        node: String,
        rel: String,
        result: Result<(), String>,
    },
    /// 粘贴回执（系统剪贴板文本；非画布格式忽略）。
    PasteText(String),
    /// 键盘命令（commands::Scope::Canvas 分派）。
    Key(CanvasKey),
    /// 分组改名弹层输入草稿。
    GroupRenameDraft(String),
    /// 小地图跳转：把世界点 (x, y) 置于视口中心（viewport = 小地图部件装配时的视口尺寸，
    /// 适应视图待收口与视口记录都按它走——小地图点击不经过世界层指针事件）。
    MinimapSeek { x: f64, y: f64, viewport: (f32, f32) },
}

/// 画布键盘命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasKey {
    Undo,
    Redo,
    Copy,
    Paste,
    SelectAll,
    DeleteSelection,
    /// 思维导图：建子卡（右侧，自动连线）。
    AddChild,
    /// 思维导图：建平级卡（下方，接同一父；无父则与选中卡相连）。
    AddSibling,
}

/// 右键菜单动作。
#[derive(Debug, Clone)]
pub enum CanvasMenuAction {
    DeleteSelection,
    CopySelection,
    Paste,
    /// 以选中卡包围盒建组（外扩 GROUP_PAD）。
    CreateGroupFromSelection,
    /// 空白处新建空组（世界坐标落点）。
    CreateGroupAt { x: f64, y: f64 },
    /// 空白处新建对话卡（世界坐标落点，网格取整）。
    CreateConversationAt { x: f64, y: f64 },
    /// 空白处新建画布内文本卡（正文空，随 `.atlx` 内嵌）。
    CreateTextAt { x: f64, y: f64 },
    GroupColor { node: String, index: usize },
    /// 文本卡改色（data.color "1"–"6"；便于按主题分色）。
    TextColor { node: String, index: usize },
    /// 进入文本卡就地编辑。
    EditTextCard { node: String },
    /// 把文本卡正文保存为仓库笔记（弹目录选择器）。
    SaveAsNote { node: String },
    /// 删除指定连线。
    DeleteEdge { edge: String },
    /// 反转连线方向（两端 id 与句柄一起换）。
    ReverseEdge { edge: String },
    /// 切换连线语义：数据流（有向）↔ 关联（无向）。
    ToggleEdgeKind { edge: String },
    /// 打开分组改名弹层（草稿在会话视图态）。
    GroupRenameStart { node: String },
    GroupRenameCommit { node: String, name: String },
    ToggleCollapse { node: String },
    OpenInPanel(String),
}

/// 载入产物：画布数据 + 预解析的 markdown 文档（对话消息流 / 文本卡正文）+ 引用内容。
#[derive(Debug, Clone)]
pub struct LoadOut {
    pub canvas: atelyx_core::vault::CanvasFile,
    pub docs: HashMap<u64, atelyx_core::markdown::MarkdownDocument>,
    /// 文本卡正文（键 = 卡 id；引用缺失 / 二进制 / 空正文的卡不入表）。
    pub text_docs: HashMap<String, atelyx_core::markdown::MarkdownDocument>,
    /// 引用内容（键 = 仓库相对路径；图片为原始字节 + 像素尺寸，回执侧转句柄）。
    pub refs: HashMap<String, RefRaw>,
}

/// 引用内容原始形态（载入任务内读取；图片在回执侧转渲染句柄）。
#[derive(Debug, Clone)]
pub enum RefRaw {
    Text(String),
    /// 图片字节 + 像素尺寸（解码失败 = 0，回执侧按占位绘制）。
    Image { bytes: Vec<u8>, width: u32, height: u32 },
    Table { summary: String, body: String },
    /// 存在但既非文本也非图片（二进制附件）。
    Binary,
    Missing,
}

// ===== 部件 =====

/// 画布世界层自绘部件（会话态在 App.canvas，视口由视图组装传入——
/// 适应视图待收口期间为适配变换，与后续提交值同源，显示不跳变）。
pub struct WorldLayer<'a> {
    pub session: &'a CanvasSession,
    pub view: View,
    /// 右键菜单 / 双击改名弹层的锚定窗口。
    pub window: iced::window::Id,
    /// 远端协作者在场条目（选中描边 / 名签 / 流式指示；非空间为空切片）。
    pub remote: &'a [crate::canvas_collab::RemotePeer],
}

/// 世界层自绘态：双击判定（上次左键按下的时刻与位置；存 tree::State 跨帧保留）。
#[derive(Default)]
pub struct ClickState {
    last: Option<(Instant, Point)>,
}

impl canvas::Program<Message> for WorldLayer<'_> {
    type State = ClickState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> Option<iced::widget::Action<Message>> {
        use canvas::Event as Ev;
        match event {
            Ev::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)) => {
                let p = cursor.position_in(bounds)?;
                // 双击判定：短间隔 + 近距 = DoublePress，否则普通 Press（选择 / 拖拽起手）
                let now = Instant::now();
                let double = state
                    .last
                    .take_if(|(t, last)| {
                        now.duration_since(*t).as_millis() < DOUBLE_CLICK_MS
                            && last.distance(p) <= DOUBLE_CLICK_SLOP
                    })
                    .is_some();
                state.last = Some((now, p));
                let msg = if double {
                    // 双击落在把手 / 连接点上 = 连续拖拽起手，不按双击打开处理
                    let world = self.view.world(p.x, p.y);
                    let on_handle = hit_resize_handle(
                        &self.session.data,
                        &self.session.view.selection,
                        self.view.zoom,
                        world,
                    )
                    .is_some()
                        || hit_link_port(
                            &self.session.data,
                            self.session.view.hover.as_deref(),
                            &self.session.view.selection,
                            self.view.zoom,
                            world,
                        )
                        .is_some();
                    if on_handle {
                        Message::Canvas(CanvasMsg::Press { pos: p, size: bounds.size() })
                    } else {
                        Message::Canvas(CanvasMsg::DoublePress {
                            window: self.window,
                            pos: p,
                            size: bounds.size(),
                        })
                    }
                } else {
                    Message::Canvas(CanvasMsg::Press { pos: p, size: bounds.size() })
                };
                Some(iced::widget::Action::publish(msg).and_capture())
            }
            // 右键 = 上下文菜单起手
            Ev::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Right)) => {
                cursor.position_in(bounds).map(|p| {
                    iced::widget::Action::publish(Message::Canvas(CanvasMsg::Context {
                        window: self.window,
                        pos: p,
                        size: bounds.size(),
                    }))
                    .and_capture()
                })
            }
            // 中键 = 平移起手（无论光标下是什么卡）
            Ev::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Middle)) => {
                cursor.position_in(bounds).map(|p| {
                    iced::widget::Action::publish(Message::Canvas(CanvasMsg::PanPress {
                        pos: p,
                        size: bounds.size(),
                    }))
                    .and_capture()
                })
            }
            Ev::Mouse(iced::mouse::Event::CursorMoved { .. }) => {
                // 拖拽中事件随捕获跟手（光标可越出画布区）；非拖拽只在光标于画布内时上报
                let p = if self.session.view.drag.is_some() {
                    // 拖拽捕获期间光标可越出画布：绝对坐标换算回 bounds 相对
                    cursor.position().map(|a| Point::new(a.x - bounds.x, a.y - bounds.y))
                } else {
                    cursor.position_in(bounds)
                };
                p.map(|p| {
                    iced::widget::Action::publish(Message::Canvas(CanvasMsg::Move {
                        pos: p,
                        size: bounds.size(),
                    }))
                })
            }
            // 指针移出画布：连接点与「拖入落到哪张卡」的路由依据同时清空
            Ev::Mouse(iced::mouse::Event::CursorLeft) => Some(
                iced::widget::Action::publish(Message::Canvas(CanvasMsg::Hover(None))),
            ),
            Ev::Mouse(iced::mouse::Event::ButtonReleased(
                iced::mouse::Button::Left | iced::mouse::Button::Middle,
            )) => {
                // 拖拽会话必须收口：按下时已捕获，抬起无论光标在不在画布内都发布
                Some(iced::widget::Action::publish(Message::Canvas(CanvasMsg::Release)).and_capture())
            }
            Ev::Mouse(iced::mouse::Event::WheelScrolled { delta }) => {
                // iced 把全窗口鼠标事件广播给所有 widget：只认光标落在画布内的滚轮（防跨面板串扰）
                let p = cursor.position_in(bounds)?;
                let (dx, dy) = match delta {
                    iced::mouse::ScrollDelta::Lines { x, y } => (x * WHEEL_LINE_PX, y * WHEEL_LINE_PX),
                    iced::mouse::ScrollDelta::Pixels { x, y } => (*x, *y),
                };
                Some(iced::widget::Action::publish(Message::Canvas(CanvasMsg::Wheel {
                    delta_y: dy,
                    delta_x: dx,
                    pos: p,
                    size: bounds.size(),
                })))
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
        _cursor: iced::mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let grid = self.session.view.grid_cache.draw(renderer, bounds.size(), |frame| {
            draw_grid(&self.view, frame, bounds.size());
        });
        let content = self.session.view.content_cache.draw(renderer, bounds.size(), |frame| {
            draw_world(self.session, &self.view, frame, bounds.size(), self.remote);
        });
        vec![grid, content]
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        bounds: Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> iced::mouse::Interaction {
        let Some(p) = cursor.position_in(bounds) else {
            return iced::mouse::Interaction::default();
        };
        if let Some(drag) = &self.session.view.drag {
            return match drag.kind {
                DragKind::Pan | DragKind::Card => iced::mouse::Interaction::Grabbing,
                DragKind::Marquee { .. } | DragKind::Link { .. } => iced::mouse::Interaction::Crosshair,
                DragKind::Resize(_) => iced::mouse::Interaction::ResizingDiagonallyUp,
            };
        }
        let world = self.view.world(p.x, p.y);
        if hit_resize_handle(&self.session.data, &self.session.view.selection, self.view.zoom, world).is_some() {
            return iced::mouse::Interaction::ResizingDiagonallyUp;
        }
        if hit_link_port(
            &self.session.data,
            self.session.view.hover.as_deref(),
            &self.session.view.selection,
            self.view.zoom,
            world,
        )
        .is_some()
        {
            return iced::mouse::Interaction::Crosshair;
        }
        if let Some(i) = hit_card(&self.session.data, world) {
            // 正文由浮层承载的卡（对话 / 文本卡）：只有卡头是拖动区，正文保持箭头；
            // 其余卡的整卡体都是拖动区，手形如实反映可拖动范围
            let n = &self.session.data.nodes[i];
            let body_overlay = matches!(n.node_type.as_str(), "conversation" | "text");
            if body_overlay && world.1 > n.y + CARD_HEADER_H as f64 {
                return iced::mouse::Interaction::default();
            }
            return iced::mouse::Interaction::Grab;
        }
        if hit_edge(&self.session.data, &self.view, (p.x, p.y)).is_some() {
            return iced::mouse::Interaction::Pointer;
        }
        iced::mouse::Interaction::default()
    }
}

impl<'a> From<WorldLayer<'a>> for Element<'a> {
    fn from(w: WorldLayer<'a>) -> Element<'a> {
        Canvas::new(w).width(Length::Fill).height(Length::Fill).into()
    }
}

type Element<'a> = iced::Element<'a, Message>;

// ===== 绘制 =====

/// 网格层：世界主网格线（随视口取整对齐）。
fn draw_grid(view: &View, frame: &mut Frame, size: Size) {
    let step = GRID_STEP * view.zoom as f64;
    if step < 12.0 {
        // 过密不画（深缩放时退化为纯背景）
        return;
    }
    let x0 = view.pan.0.rem_euclid(step as f32);
    let y0 = view.pan.1.rem_euclid(step as f32);
    let mut x = x0;
    while x <= size.width {
        let line = Path::line(Point::new(x, 0.0), Point::new(x, size.height));
        frame.stroke(
            &line,
            Stroke {
                style: canvas::Style::Solid(pal::border_subtle()),
                width: 1.0,
                ..Stroke::default()
            },
        );
        x += step as f32;
    }
    let mut y = y0;
    while y <= size.height {
        let line = Path::line(Point::new(0.0, y), Point::new(size.width, y));
        frame.stroke(
            &line,
            Stroke {
                style: canvas::Style::Solid(pal::border_subtle()),
                width: 1.0,
                ..Stroke::default()
            },
        );
        y += step as f32;
    }
}

/// 内容层：分组 → 连线 → 卡（数据序，后画者在上）→ 远端在场 → 框选与参考线。
/// 世界矩形是否与视口相交（绘制裁剪）。
/// `pad_px` 为屏幕像素余量：卡取少量描边余量，连线要容纳贝塞尔控制点外扩。
fn world_rect_visible(
    view: &View,
    viewport: Size,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    pad_px: f32,
) -> bool {
    let pad = pad_px as f64 / view.zoom.max(0.1) as f64;
    let (wx0, wy0) = view.world(0.0, 0.0);
    let (wx1, wy1) = view.world(viewport.width, viewport.height);
    x + w >= wx0 - pad && x <= wx1 + pad && y + h >= wy0 - pad && y <= wy1 + pad
}

fn draw_world(
    session: &CanvasSession,
    view: &View,
    frame: &mut Frame,
    size: Size,
    remote: &[crate::canvas_collab::RemotePeer],
) {
    let (frame_width, frame_height) = (size.width, size.height);
    let sel: HashSet<&str> = session.view.selection.iter().map(|s| s.as_str()).collect();

    // 分组背景（组内卡之上无内容，先画沉底；视口外整组跳过）
    for n in &session.data.nodes {
        if n.node_type != "group" {
            continue;
        }
        let (w, h) = session.card_size(n);
        if !world_rect_visible(view, size, n.x, n.y, w, h, 8.0) {
            continue;
        }
        draw_group(frame, view, n, w, h, sel.contains(n.id.as_str()));
    }

    // 连线（组内成员互连的边随收起隐藏；两端包围盒在视口外跳过）
    for e in &session.data.edges {
        if edge_hidden(&session.data, e) {
            continue;
        }
        let Some(((x0, y0), (x1, y1))) = edge_endpoints(&session.data, e) else {
            continue;
        };
        let (ex, ey) = (x0.min(x1), y0.min(y1));
        // 箭头控制点沿端点法线最多外扩 90px：余量按屏幕像素给足以免误裁曲线
        if !world_rect_visible(
            view,
            size,
            ex,
            ey,
            (x1 - x0).abs(),
            (y1 - y0).abs(),
            100.0,
        ) {
            continue;
        }
        draw_edge(session, view, frame, e);
    }

    // 卡（非分组，数据序；收起分组成员隐藏）
    for n in &session.data.nodes {
        if n.node_type == "group"
            || (hidden_by_collapsed(&session.data.nodes, &n.id) && !session.is_dragged(&n.id))
        {
            continue;
        }
        let (w, h) = session.card_size(n);
        if !world_rect_visible(view, size, n.x, n.y, w, h, 8.0) {
            continue;
        }
        let active = session.view.hover.as_deref() == Some(n.id.as_str()) || sel.contains(n.id.as_str());
        // resize 把手仅单选卡（多选不提供批量缩放）
        let resize_handle = sel.contains(n.id.as_str()) && session.view.selection.len() == 1;
        draw_card(session, view, frame, n, w, h, sel.contains(n.id.as_str()), active, resize_handle);
    }

    // 拖线落点卡高亮（可连目标 = 非分组、非自身）
    if let Some(DragState { kind: DragKind::Link { source, .. }, .. }) = &session.view.drag {
        if let Some(to) = session.view.link_to {
            let world = view.world(to.0, to.1);
            if let Some(i) = hit_card(&session.data, world) {
                let t = &session.data.nodes[i];
                if &t.id != source && t.node_type != "group" {
                    let (w, h) = session.card_size(t);
                    let (sx, sy) = view.screen(t.x, t.y);
                    let rect = rounded_rect(sx - 2.0, sy - 2.0, w as f32 * view.zoom + 4.0, h as f32 * view.zoom + 4.0, CARD_RADIUS * view.zoom);
                    frame.stroke(
                        &rect,
                        Stroke { style: canvas::Style::Solid(pal::accent()), width: 2.0, ..Stroke::default() },
                    );
                }
            }
        }
    }

    // 远端在场：对端选中描边与名签、流式生成指示
    draw_remote_presence(session, view, frame, remote);

    // 框选矩形（屏幕坐标：起点 → 光标）
    if let Some(DragState { kind: DragKind::Marquee { .. }, start, .. }) = &session.view.drag {
        if let Some((tx, ty)) = session.view.marquee_to {
            let rect = Path::rectangle(
                Point::new(start.0.min(tx), start.1.min(ty)),
                Size::new((tx - start.0).abs(), (ty - start.1).abs()),
            );
            frame.fill(&rect, iced::Color { a: 0.08, ..pal::accent() });
            frame.stroke(
                &rect,
                Stroke {
                    style: canvas::Style::Solid(pal::accent()),
                    width: 1.0,
                    ..Stroke::default()
                },
            );
        }
    }

    // 对齐参考线（世界坐标线横贯视口）
    for g in &session.view.guides {
        let line = if g.vertical {
            let x = view.screen(g.at, 0.0).0;
            Path::line(Point::new(x, 0.0), Point::new(x, frame_height))
        } else {
            let y = view.screen(0.0, g.at).1;
            Path::line(Point::new(0.0, y), Point::new(frame_width, y))
        };
        frame.stroke(
            &line,
            Stroke {
                style: canvas::Style::Solid(pal::accent()),
                width: 1.0,
                line_dash: LineDash { segments: &[4.0, 3.0], offset: 0 },
                ..Stroke::default()
            },
        );
    }

    // 拖线预览：起手连接点 → 光标
    if let Some(DragState { kind: DragKind::Link { source, side, association }, .. }) = &session.view.drag {
        if let Some(to) = session.view.link_to {
            if let Some(n) = session.data.nodes.iter().find(|n| &n.id == source) {
                let (w, h) = session.card_size(n);
                let (ax, ay) = anchor_of(n.x, n.y, w, h, side);
                let (sx, sy) = view.screen(ax, ay);
                let (tx, ty) = to;
                let path = Path::line(Point::new(sx, sy), Point::new(tx, ty));
                frame.stroke(
                    &path,
                    Stroke {
                        style: canvas::Style::Solid(if *association { pal::text_primary() } else { pal::accent() }),
                        width: 1.6,
                        line_dash: LineDash { segments: &[4.0, 3.0], offset: 0 },
                        ..Stroke::default()
                    },
                );
            }
        }
    }
}

/// 圆角矩形（`x`/`y` 为左上角；iced 的 `rounded_rectangle` 取左上角坐标）。
fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Path {
    Path::new(|p| {
        p.rounded_rectangle(Point::new(x, y), Size::new(w, h), r.into());
    })
}

/// 顶部两角圆角、底边平直的矩形（半透明底上不能靠补画直角覆盖——叠涂会显深色带）。
fn top_rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Path {
    let r = r.min(w / 2.0).min(h);
    Path::new(|p| {
        p.move_to(Point::new(x, y + h));
        p.line_to(Point::new(x, y + r));
        p.arc_to(Point::new(x, y), Point::new(x + r, y), r);
        p.line_to(Point::new(x + w - r, y));
        p.arc_to(Point::new(x + w, y), Point::new(x + w, y + r), r);
        p.line_to(Point::new(x + w, y + h));
        p.close();
    })
}

/// 分组虚线描边的间隔（屏幕像素；不随缩放，低缩放下不致虚线不可见）。
const GROUP_DASH: [f32; 2] = [6.0, 4.0];

/// 远端在场绘制：对端选中的卡画成员色描边（首个选中卡带名签胶囊）；
/// 对端流式生成中的对话卡在卡头右缘画成员色圆点与「生成中」标注。
fn draw_remote_presence(
    session: &CanvasSession,
    view: &View,
    frame: &mut Frame,
    remote: &[crate::canvas_collab::RemotePeer],
) {
    for peer in remote {
        let mut tagged = false;
        for id in &peer.selection {
            let Some(n) = session.data.nodes.iter().find(|n| &n.id == id) else { continue };
            if n.node_type == "group" || hidden_by_collapsed(&session.data.nodes, &n.id) {
                continue;
            }
            let (w, h) = session.card_size(n);
            let (sx, sy) = view.screen(n.x, n.y);
            let (sw, sh) = (w as f32 * view.zoom, h as f32 * view.zoom);
            if sw < 2.0 || sh < 2.0 {
                continue;
            }
            let halo = (2.0 * view.zoom).max(1.5);
            let rect = rounded_rect(sx - halo, sy - halo, sw + halo * 2.0, sh + halo * 2.0, CARD_RADIUS * view.zoom);
            frame.stroke(
                &rect,
                Stroke { style: canvas::Style::Solid(peer.color), width: 2.0, ..Stroke::default() },
            );
            if !tagged {
                tagged = true;
                draw_name_tag(frame, view, sx, sy, &peer.name, peer.color);
            }
        }
        for id in &peer.streaming {
            let Some(n) = session.data.nodes.iter().find(|n| &n.id == id) else { continue };
            if n.node_type != "conversation" || hidden_by_collapsed(&session.data.nodes, &n.id) {
                continue;
            }
            let (w, h) = session.card_size(n);
            let (sx, sy) = view.screen(n.x, n.y);
            let (sw, sh) = (w as f32 * view.zoom, h as f32 * view.zoom);
            if sw < 2.0 {
                continue;
            }
            draw_streaming_badge(frame, view, sx, sy, sw, sh, peer.color);
        }
    }
}

/// 名签胶囊（卡左上角外沿；成员色底 + 亮字，字宽按全角保守估算）。
fn draw_name_tag(frame: &mut Frame, view: &View, sx: f32, sy: f32, name: &str, color: iced::Color) {
    let z = view.zoom;
    let size = (pal::fs_micro() * z).max(8.0);
    let pad_x = (6.0 * z).max(4.0);
    let w = name.chars().count() as f32 * size + pad_x * 2.0;
    let h = size * 1.3 + (6.0 * z).max(4.0);
    let y = sy - h - (4.0 * z).max(3.0);
    frame.fill(&rounded_rect(sx, y, w, h, h / 2.0), color);
    frame.fill_text(CanvasText {
        content: name.to_string(),
        position: Point::new(sx + pad_x, y + (h - size * 1.3) / 2.0),
        max_width: f32::INFINITY,
        color: pal::text_primary(),
        size: size.into(),
        line_height: iced::advanced::text::LineHeight::Relative(1.3),
        font: crate::ui::bold(),
        align_x: iced::advanced::text::Alignment::Left,
        align_y: alignment::Vertical::Top,
        shaping: Shaping::Advanced,
    });
}

/// 流式生成标注（卡头右缘；不透明底胶囊，压住过长的标题尾也保持可读）。
fn draw_streaming_badge(
    frame: &mut Frame,
    view: &View,
    sx: f32,
    sy: f32,
    sw: f32,
    sh: f32,
    color: iced::Color,
) {
    let z = view.zoom;
    let head_h = (CARD_HEADER_H * z).min(sh);
    let size = (pal::fs_micro() * z).max(8.0);
    let dot_r = (3.0 * z).max(2.0);
    let pad = (5.0 * z).max(3.0);
    let text_w = size * 3.0;
    let w = pad + dot_r * 2.0 + pad + text_w + pad;
    let h = size * 1.3 + (4.0 * z).max(3.0);
    let (x, y) = (sx + sw - w - pad, sy + (head_h - h) / 2.0);
    frame.fill(&rounded_rect(x, y, w, h, h / 2.0), pal::bg_tertiary());
    let cy = y + h / 2.0;
    frame.fill(
        &Path::circle(Point::new(x + pad + dot_r, cy), dot_r),
        color,
    );
    frame.fill_text(CanvasText {
        content: "生成中".to_string(),
        position: Point::new(x + pad + dot_r * 2.0 + pad, y + (h - size * 1.3) / 2.0),
        max_width: f32::INFINITY,
        color: pal::text_secondary(),
        size: size.into(),
        line_height: iced::advanced::text::LineHeight::Relative(1.3),
        font: crate::ui::regular(),
        align_x: iced::advanced::text::Alignment::Left,
        align_y: alignment::Vertical::Top,
        shaping: Shaping::Advanced,
    });
}

/// 分组：半透明色块 + 虚线描边 + 顶部标题行（组色 25% 底、主文字色标题）。
/// 收起态 = 折叠小卡（显示尺寸已按收起换算）：整卡组色 25% 底、标题垂直居中。
fn draw_group(frame: &mut Frame, view: &View, n: &atelyx_core::vault::CanvasFileNode, w: f64, h: f64, selected: bool) {
    let (sx, sy) = view.screen(n.x, n.y);
    let (sw, sh) = (w as f32 * view.zoom, h as f32 * view.zoom);
    if sw < 2.0 || sh < 2.0 {
        return;
    }
    let z = view.zoom;
    let color = group_color(n.data.get("color").and_then(Value::as_str));
    let collapsed = n.data.get("collapsed").and_then(Value::as_bool) == Some(true);
    let rect = rounded_rect(sx, sy, sw, sh, GROUP_RADIUS * z);
    // 收起整卡即标题行：底色直接 25%，不叠涂（半透明叠涂会显深色带）
    frame.fill(&rect, iced::Color { a: if collapsed { 0.25 } else { 0.12 }, ..color });
    let border_color = if selected { pal::accent() } else { color };
    frame.stroke(
        &rect,
        Stroke {
            style: canvas::Style::Solid(border_color),
            width: if selected { 2.0 } else { 1.5 },
            line_dash: LineDash { segments: &GROUP_DASH, offset: 0 },
            ..Stroke::default()
        },
    );
    if !collapsed {
        // 标题行：组色 25% 底（顶部两角随容器圆角、底边平直，与下方组底不叠涂出深色带）
        let head_h = (CARD_HEADER_H * z).min(sh);
        let head = top_rounded_rect(sx, sy, sw, head_h, GROUP_RADIUS * z);
        frame.fill(&head, iced::Color { a: 0.25, ..color });
    }
    let label = n.data.get("label").and_then(Value::as_str).unwrap_or("");
    // 空标题画占位（哑色），不画空串
    let (content, title_color) = if label.is_empty() {
        ("分组", pal::text_muted())
    } else {
        (label, pal::text_primary())
    };
    let size = pal::fs_body() * z;
    let ty = if collapsed {
        sy + (sh - size * 1.3) / 2.0
    } else {
        let head_h = (CARD_HEADER_H * z).min(sh);
        sy + (head_h - size * 1.3) / 2.0
    };
    frame.fill_text(canvas::Text {
        content: ellipsize_estimated(content, (sw - CARD_PAD * 2.0 * z).max(0.0), size),
        position: Point::new(sx + CARD_PAD * z, ty),
        max_width: f32::INFINITY,
        color: title_color,
        size: size.into(),
        line_height: iced::advanced::text::LineHeight::Relative(1.3),
        font: crate::ui::bold(),
        align_x: iced::advanced::text::Alignment::Left,
        align_y: alignment::Vertical::Top,
        shaping: Shaping::Advanced,
    });
}

/// 数字色板索引（"1"-"6"）→ 分组色（磁盘 data.color 缺省 / 越界 = 中性灰）。
fn group_color(v: Option<&str>) -> Color {
    v.and_then(|s| s.parse::<usize>().ok())
        .and_then(|n| n.checked_sub(1))
        .and_then(|i| pal::canvas_group_colors().get(i).copied())
        .unwrap_or(pal::text_muted())
}

/// 连线：数据流（金，虚 = 未消费）与关联（白，箭头按 linkMode）。
/// 悬停加粗、选中再加粗并补一圈半透明光晕（卡的选中态同为强调色）。
fn draw_edge(session: &CanvasSession, view: &View, frame: &mut Frame, e: &atelyx_core::vault::CanvasFileEdge) {
    let Some((p0, c0, c1, p1)) = edge_curve(&session.data, view, e) else {
        return;
    };
    let path = Path::new(|p| {
        p.move_to(p0);
        p.bezier_curve_to(c0, c1, p1);
    });
    let role = edge_role(&session.data, e);
    let (color, width, dash) = match role {
        EdgeRole::Association => (pal::text_primary(), 1.7, false),
        // 引用边：未消费虚线 / 已消费实线；产出边恒实线
        EdgeRole::Reference { consumed: false } => (pal::accent(), 1.4, true),
        EdgeRole::Reference { consumed: true } => (pal::accent(), 1.8, false),
        EdgeRole::Lineage => (pal::accent(), 1.6, false),
        EdgeRole::Flow => (pal::accent(), 1.4, false),
    };
    let selected = session.view.selected_edge.as_deref() == Some(e.id.as_str());
    let hovered = session.view.hover_edge.as_deref() == Some(e.id.as_str());
    let width = if selected { 2.6 } else if hovered { width + 0.8 } else { width };
    if selected || hovered {
        frame.stroke(
            &path,
            Stroke {
                style: canvas::Style::Solid(iced::Color { a: 0.22, ..pal::accent() }),
                width: width + 3.0,
                ..Stroke::default()
            },
        );
    }
    frame.stroke(
        &path,
        Stroke {
            style: canvas::Style::Solid(color),
            width,
            line_dash: if dash {
                LineDash { segments: &[3.0, 4.0], offset: 0 }
            } else {
                LineDash { segments: &[], offset: 0 }
            },
            ..Stroke::default()
        },
    );
    // 箭头：数据流恒单箭头（指向消费方）；关联边按 linkMode
    let arrows = if is_dataflow(e) {
        1
    } else {
        match e.link_mode.as_deref() {
            Some("single") => 1,
            Some("double") => 2,
            _ => 0,
        }
    };
    if arrows >= 1 {
        let (t_side, s_side) = (edge_side(&session.data, e, false), edge_side(&session.data, e, true));
        let (t_out, s_out) = (side_normal(t_side), side_normal(s_side));
        draw_arrow(frame, p1, (-t_out.0, -t_out.1), color);
        if arrows >= 2 {
            draw_arrow(frame, p0, (-s_out.0, -s_out.1), color);
        }
    }
    // 选中在两端画小方块把手（提示这条边可被删除 / 可拖拽语义）
    if selected {
        for p in [p0, p1] {
            frame.fill(
                &Path::rectangle(Point::new(p.x - 3.0, p.y - 3.0), Size::new(6.0, 6.0)),
                pal::accent(),
            );
        }
    }
}

/// 连线端所属侧（句柄缺失回落最近侧的再推导）；端点已聚合到收起组边缘时按组取侧。
fn edge_side(canvas: &atelyx_core::vault::CanvasFile, e: &atelyx_core::vault::CanvasFileEdge, source: bool) -> &'static str {
    let (id, handle) = if source {
        (&e.source, &e.source_handle)
    } else {
        (&e.target, &e.target_handle)
    };
    let Some(n) = canvas.nodes.iter().find(|n| &n.id == id) else {
        return "right";
    };
    if let Some(gi) = group_of(&canvas.nodes, id) {
        let g = &canvas.nodes[gi];
        if group_collapsed(g) {
            let (gw, gh) = display_size(g);
            let other_id = if source { &e.target } else { &e.source };
            let toward = canvas
                .nodes
                .iter()
                .find(|n| &n.id == other_id)
                .map(|o| {
                    let (ow, oh) = display_size(o);
                    (o.x + ow / 2.0, o.y + oh / 2.0)
                })
                .unwrap_or((g.x, g.y));
            return nearest_side(g.x, g.y, gw, gh, toward);
        }
    }
    if let Some(side) = handle_side(handle) {
        return match side {
            "left" => "left",
            "top" => "top",
            "bottom" => "bottom",
            _ => "right",
        };
    }
    let (w, h) = display_size(n);
    let other_id = if source { &e.target } else { &e.source };
    let toward = canvas
        .nodes
        .iter()
        .find(|n| &n.id == other_id)
        .map(|o| {
            let (ow, oh) = display_size(o);
            (o.x + ow / 2.0, o.y + oh / 2.0)
        })
        .unwrap_or((n.x, n.y));
    nearest_side(n.x, n.y, w, h, toward)
}

/// 连线三次贝塞尔（屏幕坐标）：两端锚点 + 沿各端外向延伸的控制点。
/// 绘制与命中同源，命中不会与画出的曲线错位。
pub fn edge_curve(
    canvas: &atelyx_core::vault::CanvasFile,
    view: &View,
    e: &atelyx_core::vault::CanvasFileEdge,
) -> Option<(Point, Point, Point, Point)> {
    let ((x0, y0), (x1, y1)) = edge_endpoints(canvas, e)?;
    let (sx, sy) = view.screen(x0, y0);
    let (tx, ty) = view.screen(x1, y1);
    let p0 = Point::new(sx, sy);
    let p1 = Point::new(tx, ty);
    let (dx, dy) = (p1.x - p0.x, p1.y - p0.y);
    let dist = (dx * dx + dy * dy).sqrt().max(1.0);
    let ext = (dist / 2.0).min(90.0);
    let (s_side, t_side) = (edge_side(canvas, e, true), edge_side(canvas, e, false));
    let (s_out, t_out) = (side_normal(s_side), side_normal(t_side));
    let c0 = Point::new(p0.x + s_out.0 * ext, p0.y + s_out.1 * ext);
    let c1 = Point::new(p1.x + t_out.0 * ext, p1.y + t_out.1 * ext);
    Some((p0, c0, c1, p1))
}

/// 三次贝塞尔取点。
fn bezier_at(p0: Point, c0: Point, c1: Point, p1: Point, t: f32) -> Point {
    let u = 1.0 - t;
    let (u2, t2) = (u * u, t * t);
    let (u3, t3) = (u2 * u, t2 * t);
    Point::new(
        u3 * p0.x + 3.0 * u2 * t * c0.x + 3.0 * u * t2 * c1.x + t3 * p1.x,
        u3 * p0.y + 3.0 * u2 * t * c0.y + 3.0 * u * t2 * c1.y + t3 * p1.y,
    )
}

/// 点到线段距离（屏幕像素）。
fn point_segment_dist(p: (f32, f32), a: Point, b: Point) -> f32 {
    let (abx, aby) = (b.x - a.x, b.y - a.y);
    let (apx, apy) = (p.0 - a.x, p.1 - a.y);
    let len2 = abx * abx + aby * aby;
    let t = if len2 <= f32::EPSILON { 0.0 } else { ((apx * abx + apy * aby) / len2).clamp(0.0, 1.0) };
    let (cx, cy) = (a.x + abx * t, a.y + aby * t);
    ((p.0 - cx).powi(2) + (p.1 - cy).powi(2)).sqrt()
}

/// 连线命中：沿贝塞尔采样折线取与光标的最近屏幕距离（容差 `EDGE_HIT_TOL`）；
/// 同组收起的边不参与（不可见）。
pub fn hit_edge(
    canvas: &atelyx_core::vault::CanvasFile,
    view: &View,
    at: (f32, f32),
) -> Option<String> {
    let mut best: Option<(f32, String)> = None;
    for e in canvas.edges.iter().rev() {
        if edge_hidden(canvas, e) {
            continue;
        }
        let Some((p0, c0, c1, p1)) = edge_curve(canvas, view, e) else { continue };
        let mut prev = p0;
        let mut min = f32::INFINITY;
        for i in 1..=EDGE_HIT_SAMPLES {
            let t = i as f32 / EDGE_HIT_SAMPLES as f32;
            let cur = bezier_at(p0, c0, c1, p1, t);
            min = min.min(point_segment_dist(at, prev, cur));
            prev = cur;
        }
        if min <= EDGE_HIT_TOL && best.as_ref().is_none_or(|(d, _)| min < *d) {
            best = Some((min, e.id.clone()));
        }
    }
    best.map(|(_, id)| id)
}

/// 侧外向法线（世界方向，屏幕同向）。
fn side_normal(side: &str) -> (f32, f32) {
    match side {
        "left" => (-1.0, 0.0),
        "top" => (0.0, -1.0),
        "bottom" => (0.0, 1.0),
        _ => (1.0, 0.0),
    }
}

/// 箭头三角（tip 在端点上，指向 dir 方向）。
fn draw_arrow(frame: &mut Frame, tip: Point, dir: (f32, f32), color: Color) {
    let len = ARROW_LEN;
    let half = ARROW_HALF;
    // 法线方向
    let (nx, ny) = (-dir.1, dir.0);
    let base = Point::new(tip.x - dir.0 * len, tip.y - dir.1 * len);
    let a = Point::new(base.x + nx * half, base.y + ny * half);
    let b = Point::new(base.x - nx * half, base.y - ny * half);
    frame.fill(
        &Path::new(|p| {
            p.move_to(tip);
            p.line_to(a);
            p.line_to(b);
            p.close();
        }),
        color,
    );
}

/// 卡框体：背景 + 头部（图标 + 标题）+ 选中描边与 resize 把手；正文按类型分派。
#[expect(clippy::too_many_arguments)]
fn draw_card(
    session: &CanvasSession,
    view: &View,
    frame: &mut Frame,
    n: &atelyx_core::vault::CanvasFileNode,
    w: f64,
    h: f64,
    selected: bool,
    ports: bool,
    resize_handle: bool,
) {
    let (sx, sy) = view.screen(n.x, n.y);
    let (sw, sh) = (w as f32 * view.zoom, h as f32 * view.zoom);
    if sw < 2.0 || sh < 2.0 {
        return;
    }
    let (icon_name, title) = card_head(n);
    let z = view.zoom;

    // 框体（文本卡卡按 data.color 叠一层浅色：仅色相区分，不压正文对比度）
    frame.fill(&rounded_rect(sx, sy, sw, sh, CARD_RADIUS * z), pal::bg_secondary());
    if n.node_type == "text" {
        if let Some(color) = card_tint(n) {
            frame.fill(&rounded_rect(sx, sy, sw, sh, CARD_RADIUS * z), iced::Color { a: TEXT_TINT_A, ..color });
        }
    }

    // 头部条（异常小高度按卡高钳制，标题不得画到卡外）
    let head_h = (CARD_HEADER_H * z).min(sh);
    frame.fill(&rounded_rect(sx, sy, sw, head_h, CARD_RADIUS * z), pal::bg_tertiary());
    // 圆角矩形下半覆盖为直角（头底边平直）
    frame.fill(
        &Path::rectangle(Point::new(sx, sy + head_h / 2.0), Size::new(sw, head_h / 2.0)),
        pal::bg_tertiary(),
    );
    // 描边最后画：卡头填充不得压掉边框内侧（选中框保持完整）
    let border_color = if selected { pal::accent() } else { pal::border() };
    frame.stroke(
        &rounded_rect(sx, sy, sw, sh, CARD_RADIUS * z),
        Stroke {
            style: canvas::Style::Solid(border_color),
            width: if selected { 2.0 } else { 1.0 },
            ..Stroke::default()
        },
    );
    draw_icon_glyph(frame, icon_name, sx + 9.0 * z, sy + (head_h - 12.0 * z) / 2.0, 12.0 * z, pal::text_muted());
    let title_size = pal::fs_caption() * z;
    let title_x = sx + CARD_TITLE_X * z;
    // 对话卡头右段留给压缩控制（浮层见 card_overlays），标题省略到控制段前
    let title_limit = if n.node_type == "conversation" {
        (sx + sw - title_x - CARD_TITLE_PAD * z - header_ctrl_reserve(sw, z)).max(0.0)
    } else {
        (sx + sw - title_x - CARD_TITLE_PAD * z).max(0.0)
    };
    frame.fill_text(CanvasText {
        content: ellipsize_estimated(&title, title_limit, title_size),
        position: Point::new(title_x, sy + (head_h - title_size * 1.3) / 2.0),
        max_width: f32::INFINITY,
        color: pal::text_primary(),
        size: title_size.into(),
        line_height: iced::advanced::text::LineHeight::Relative(1.3),
        font: crate::ui::bold(),
        align_x: iced::advanced::text::Alignment::Left,
        align_y: alignment::Vertical::Top,
        shaping: Shaping::Advanced,
    });

    if header_only(sw) {
        // 窄卡：只画卡头与居中图标，正文 / 输入一并省掉（浮层侧同口径收敛）
        let icon = (18.0 * z).min(sw * 0.5).max(8.0);
        draw_icon_glyph(
            frame,
            icon_name,
            sx + (sw - icon) / 2.0,
            sy + (sh - icon) / 2.0,
            icon,
            pal::text_muted(),
        );
    } else {
        // 正文区（对话卡消息流与文本卡正文由原生浮层渲染，见 card_overlays）
        let body_y = sy + head_h;
        let body = Size::new(sw - CARD_PAD * 2.0 * z, (sh - head_h - CARD_PAD * 2.0 * z).max(0.0));
        draw_card_body(
            session,
            view,
            frame,
            n,
            Rectangle::new(Point::new(sx + CARD_PAD * z, body_y + CARD_PAD * z), body),
        );
    }

    // 选中 resize 把手（右下角，仅单选）
    if resize_handle {
        let hs = HANDLE_SIZE;
        frame.fill(
            &Path::rectangle(Point::new(sx + sw - hs, sy + sh - hs), Size::new(hs, hs)),
            pal::accent(),
        );
    }
    // 拖线连接点（四边中点；悬停 / 选中的卡显形，任意卡都可作为连线起止）
    if ports {
        for side in ["left", "right", "top", "bottom"] {
            let (px, py) = anchor_of(n.x, n.y, w, h, side);
            let (cx, cy) = view.screen(px, py);
            let dot = Path::circle(Point::new(cx, cy), PORT_DOT_R);
            frame.fill(&dot, pal::accent());
            frame.stroke(
                &dot,
                Stroke { style: canvas::Style::Solid(pal::bg_secondary()), width: 1.5, ..Stroke::default() },
            );
        }
    }
}

/// 文本卡卡色板色（data.color "1"-"6"；缺省 / 越界 = 无叠色）。
fn card_tint(n: &atelyx_core::vault::CanvasFileNode) -> Option<Color> {
    let v = n.data.get("color").and_then(Value::as_str)?;
    let i = v.parse::<usize>().ok()?.checked_sub(1)?;
    pal::canvas_group_colors().get(i).copied()
}

/// 文本卡标题：显式 title > 正文首个非空行（去 `#` 前缀）；都空 = 「文本」。
pub(crate) fn text_card_title(n: &atelyx_core::vault::CanvasFileNode) -> String {
    if let Some(t) = n.data.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()) {
        return t.to_string();
    }
    let first = n
        .data
        .get("bodyMd")
        .and_then(Value::as_str)
        .and_then(|b| b.lines().find(|l| !l.trim().is_empty()))
        .map(|l| l.trim().trim_start_matches('#').trim())
        .filter(|l| !l.is_empty());
    first.unwrap_or(i18n::t("文本")).to_string()
}

/// 卡类型 → 用户可见名称（属性面板等界面文案）。
fn node_type_label(node_type: &str) -> &'static str {
    match node_type {
        "conversation" => i18n::t("对话卡"),
        "text" => i18n::t("文本卡"),
        "media" => i18n::t("媒体卡"),
        "table" => i18n::t("表格卡"),
        "link" => i18n::t("链接卡"),
        "group" => i18n::t("分组"),
        _ => i18n::t("未知卡"),
    }
}

/// 卡头部（图标名 + 标题）。
fn card_head(n: &atelyx_core::vault::CanvasFileNode) -> (&'static str, String) {
    match n.node_type.as_str() {
        "conversation" => ("message-square", crate::canvas_chat::card_title(n)),
        "text" => match n.data.get("file").and_then(Value::as_str) {
            Some(f) => ("sticky-note", file_title(f)),
            None => ("align-left", text_card_title(n)),
        },
        "media" => (
            "image",
            n.data
                .get("name")
                .and_then(Value::as_str)
                .or_else(|| n.data.get("file").and_then(Value::as_str))
                .map(file_title)
                .unwrap_or_else(|| "附件".to_string()),
        ),
        "table" => (
            "table",
            n.data
                .get("title")
                .and_then(Value::as_str)
                .map(|s| s.to_string())
                .unwrap_or_else(|| n.data.get("file").and_then(Value::as_str).map(file_title).unwrap_or_default()),
        ),
        "link" => ("link", n.data.get("url").and_then(Value::as_str).unwrap_or(i18n::t("链接")).to_string()),
        other => ("box", other.to_string()),
    }
}

/// 路径取文件名（去扩展名后缀的显示标题；根级与子目录一致）。
pub(crate) fn file_title(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_string(),
        _ => name.to_string(),
    }
}

/// 非对话卡正文自绘（只读呈现）。
fn draw_card_body(
    session: &CanvasSession,
    view: &View,
    frame: &mut Frame,
    n: &atelyx_core::vault::CanvasFileNode,
    area: Rectangle,
) {
    let z = view.zoom;
    let size = pal::fs_caption() * z;
    match n.node_type.as_str() {
        // 对话卡正文 = 消息流浮层；无正文的文本卡按引用实况降级提示
        "conversation" => {}
        "text" => {
            if session.view.text_docs.contains_key(&n.id) {
                return;
            }
            let (hint, color) = match n.data.get("file").and_then(Value::as_str).map(|f| session.view.refs.get(f)) {
                Some(Some(RefContent::Missing)) => (i18n::t("引用文件缺失"), pal::danger()),
                Some(Some(RefContent::Binary)) => (i18n::t("二进制附件"), pal::text_muted()),
                Some(Some(RefContent::Image { .. } | RefContent::Table { .. })) => (i18n::t("引用内容非文本"), pal::text_muted()),
                Some(Some(RefContent::BrokenImage)) => (i18n::t("图片无法解码"), pal::danger()),
                Some(None) => (i18n::t("加载中…"), pal::text_muted()),
                // 画布内空文本卡：提示落笔路径（编辑中由编辑器承载，不再叠提示）
                _ => {
                    let editing = session.view.editing.as_ref().is_some_and(|e| e.node == n.id);
                    (if editing { "" } else { "双击输入内容" }, pal::text_muted())
                }
            };
            draw_hint(frame, hint, area, size, color);
        }
        "media" => {
            let f = n.data.get("file").and_then(Value::as_str).unwrap_or("");
            let kind = n.data.get("kind").and_then(Value::as_str).unwrap_or("file");
            match session.view.refs.get(f) {
                // 图片按卡体等比 contain 绘制
                Some(RefContent::Image { handle, width, height }) if kind == "image" && *width > 0 && *height > 0 => {
                    let scale = (area.width / *width as f32).min(area.height / *height as f32).min(1.0);
                    let iw = *width as f32 * scale;
                    let ih = *height as f32 * scale;
                    let ix = area.x + (area.width - iw) / 2.0;
                    let iy = area.y + (area.height - ih) / 2.0;
                    frame.draw_image(
                        Rectangle::new(Point::new(ix, iy), Size::new(iw, ih)),
                        iced::advanced::image::Image::new(handle.clone()),
                    );
                }
                Some(RefContent::Image { .. }) if kind == "image" => {
                    draw_hint(frame, i18n::t("图片加载中…"), area, size, pal::text_muted())
                }
                Some(RefContent::BrokenImage) => {
                    draw_hint(frame, i18n::t("图片无法解码"), area, size, pal::danger())
                }
                Some(RefContent::Text(body)) => draw_preview_lines(frame, body, area, size),
                Some(RefContent::Binary) => draw_hint(frame, i18n::t("二进制附件"), area, size, pal::text_muted()),
                Some(RefContent::Missing) => draw_hint(frame, i18n::t("附件缺失"), area, size, pal::danger()),
                _ => draw_hint(frame, i18n::t("加载中…"), area, size, pal::text_muted()),
            }
        }
        "table" => {
            let f = n.data.get("file").and_then(Value::as_str).unwrap_or("");
            match session.view.refs.get(f) {
                Some(RefContent::Table { summary, .. }) => {
                    draw_hint(frame, &i18n::fmt("双击打开表格 · {summary}", &[("summary", &summary.to_string())]), area, size, pal::text_secondary())
                }
                Some(RefContent::Missing) => draw_hint(frame, i18n::t("引用表格缺失"), area, size, pal::danger()),
                _ => draw_hint(frame, i18n::t("加载中…"), area, size, pal::text_muted()),
            }
        }
        "link" => {
            let url = n.data.get("url").and_then(Value::as_str).unwrap_or("");
            draw_hint(frame, &ellipsize_estimated(url, area.width, size), area, size, pal::accent());
        }
        _ => draw_hint(frame, i18n::t("未支持的卡类型（只读展示）"), area, size, pal::text_muted()),
    }
}

/// 预览文本：按估宽折行 + 超出区域截断。
fn draw_preview_lines(frame: &mut Frame, body: &str, area: Rectangle, size: f32) {
    // 高度不足以落一行时不画：异常小的卡不得把正文画到卡外
    if area.width <= 0.0 || area.height < size * 1.45 {
        return;
    }
    if body.trim().is_empty() {
        draw_hint(frame, i18n::t("（空）"), area, size, pal::text_muted());
        return;
    }
    let line_h = size * 1.45;
    let max_lines = ((area.height / line_h) as usize).clamp(1, PREVIEW_LINES);
    let mut y = area.y;
    let mut drawn = 0;
    for src_line in body.lines() {
        if drawn >= max_lines {
            break;
        }
        if src_line.trim().is_empty() {
            // 空行同样占预算：否则一屏空行可把正文顶出卡体
            y += line_h * 0.5;
            drawn += 1;
            continue;
        }
        let cells: Vec<(char, f32)> =
            src_line.chars().map(|c| (c, estimate_char_width(c, size))).collect();
        for (seg, _) in greedy_wrap(&cells, area.width) {
            if drawn >= max_lines {
                break;
            }
            frame.fill_text(CanvasText {
                content: seg,
                position: Point::new(area.x, y),
                max_width: f32::INFINITY,
                color: pal::text_secondary(),
                size: size.into(),
                line_height: iced::advanced::text::LineHeight::Relative(1.45),
                font: crate::ui::regular(),
                align_x: iced::advanced::text::Alignment::Left,
                align_y: alignment::Vertical::Top,
                shaping: Shaping::Advanced,
            });
            y += line_h;
            drawn += 1;
        }
    }
}

fn draw_hint(frame: &mut Frame, hint: &str, area: Rectangle, size: f32, color: Color) {
    if area.width <= 0.0 || area.height < size * 1.4 {
        return;
    }
    frame.fill_text(CanvasText {
        content: hint.to_string(),
        position: Point::new(area.x, area.y),
        max_width: f32::INFINITY,
        color,
        size: size.into(),
        line_height: iced::advanced::text::LineHeight::Relative(1.4),
        font: crate::ui::regular(),
        align_x: iced::advanced::text::Alignment::Left,
        align_y: alignment::Vertical::Top,
        shaping: Shaping::Advanced,
    });
}

/// 图标描边（24 单位视框缩放到 size 见方）。
fn draw_icon_glyph(frame: &mut Frame, name: &str, x: f32, y: f32, size: f32, color: Color) {
    let Some(subpaths) = polylines(name) else { return };
    let k = size / 24.0;
    frame.with_save(|f| {
        f.translate(Vector::new(x, y));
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
            f.stroke(
                &path,
                Stroke {
                    style: canvas::Style::Solid(color),
                    // 视框单位随图标尺寸缩放；小图标不足 1px 时保持可读
                    width: (2.0 * k).max(1.0),
                    line_cap: iced::widget::canvas::LineCap::Round,
                    line_join: iced::widget::canvas::LineJoin::Round,
                    ..Stroke::default()
                },
            );
        }
    });
}

// ===== 视图组装 =====

/// 画布视图（工具条 + 世界层 + 对话卡消息流浮层）；未打开文件 = 空态。
/// 整体经 responsive 组装：工具条缩放钮与浮层锚点共用同一视口尺寸（视口高 = 总高 − 工具条高）。
pub fn canvas_view<'a>(app: &'a App, window: iced::window::Id) -> Element<'a> {
    let Some(session) = &app.canvas else {
        return controls::empty_state(
            "canvas",
            i18n::t("打开画布"),
            i18n::t("在文件面板或搜索面板单击一个 .atlx 画布文件"),
            None,
        );
    };

    responsive(move |size| {
        let viewport = Size::new(size.width.max(1.0), (size.height - TOOLBAR_H).max(1.0));
        // 适应视图待收口：按本帧视口尺寸即时渲染（与 commit_fit 同一纯函数，提交后同值不跳变）
        let view = if session.view.fit_pending {
            let (zoom, pan) = fit_transform(&session.data.nodes, |n| session.card_size(n), viewport.width, viewport.height);
            View { zoom, pan }
        } else {
            View::of(&session.view)
        };
        let world: Element<'_> = WorldLayer {
            session,
            view,
            window,
            remote: app.canvas_collab.as_ref().map(|c| c.remote()).unwrap_or(&[]),
        }
        .into();
        let mut layered = stack![world];
        for overlay in card_overlays(app, session, view, viewport, window) {
            layered = layered.push(overlay);
        }
        layered = layered.push(minimap_layer(session, view, viewport));
        column![
            toolbar(app, session, window, viewport, view.zoom),
            layered.width(Length::Fill).height(Length::Fill)
        ]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    })
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

/// 工具条：统计 + 保存态 + 缩放钮（以视口中心为锚）；`zoom` 传本帧生效缩放（适应视图待收口时为适配值）。
fn toolbar<'a>(
    app: &'a crate::App,
    session: &'a CanvasSession,
    window: iced::window::Id,
    viewport: Size,
    zoom: f32,
) -> Element<'a> {
    let stats = if session.view.selection.is_empty() {
        format!("{} 卡 · {} 连线", session.data.nodes.len(), session.data.edges.len())
    } else {
        format!(
            "{} 卡 · {} 连线 · 已选 {}",
            session.data.nodes.len(),
            session.data.edges.len(),
            session.view.selection.len()
        )
    };
    let zoom_label = format!("{}%", (zoom * 100.0).round() as i32);
    let dirty_pill = if session.dirty {
        controls::status_pill(controls::PillStatus::Pending, i18n::t("未保存"))
    } else {
        space().width(Length::Shrink).into()
    };
    let save_state: Element<'_> = if let Some(err) = &session.save_error {
        text(ellipsize_estimated(err, 220.0, pal::fs_micro()))
            .size(pal::fs_micro())
            .color(pal::danger())
            .into()
    } else {
        space().width(Length::Shrink).into()
    };
    let zoom_msg = |factor| Message::Canvas(CanvasMsg::Zoom { factor, size: viewport });
    // 选中的对话卡：可打开到 AI 面板（同一会话双视图）
    let open_in_panel = session
        .view
        .selection
        .first()
        .and_then(|id| session.data.nodes.iter().find(|n| &n.id == id))
        .filter(|n| n.node_type == "conversation")
        .map(|n| {
            controls::icon_button(
                "message-square",
                13.0,
                24.0,
                controls::Variant::Ghost,
                Some(Message::Canvas(CanvasMsg::Chat(
                    crate::canvas_chat::CanvasChatMsg::OpenInPanel(n.id.clone()),
                ))),
                Some((window, i18n::t("在 AI 对话面板打开").into())),
            )
        });

    // AI 协作者胶囊（按当前画布过滤）
    let ai_remotes: Vec<crate::ai_presence::RemoteAi> = app
        .remote_ai
        .iter()
        .filter(|r| r.view == "canvas" && r.file.as_deref() == Some(session.file.as_str()))
        .cloned()
        .collect();
    let ai_pills: Element<'static> = layout_view::ai_pill_row(&ai_remotes, app.ai_pulse, window);
    row![
        space().width(Length::Fill),
        dirty_pill,
        save_state,
        ai_pills,
        open_in_panel,
        controls::icon_button("expand", 13.0, 24.0, controls::Variant::Ghost,
            Some(Message::Canvas(CanvasMsg::FitView)), Some((window, i18n::t("适应视图").into()))),
        controls::icon_button("zoom-in", 13.0, 24.0, controls::Variant::Ghost,
            Some(zoom_msg(ZOOM_STEP)), Some((window, i18n::t("放大").into()))),
        controls::icon_button("zoom-out", 13.0, 24.0, controls::Variant::Ghost,
            Some(zoom_msg(1.0 / ZOOM_STEP)), Some((window, i18n::t("缩小").into()))),
        text(zoom_label).size(pal::fs_caption()).color(pal::text_muted()),
        text(stats).size(pal::fs_caption()).color(pal::text_secondary()),
    ]
    .spacing(10)
    .padding(Padding::ZERO.horizontal(10.0))
    .height(Length::Fixed(TOOLBAR_H))
    .align_y(alignment::Vertical::Center)
    .into()
}

/// 卡体浮层：对话卡消息流与文本卡正文各自一个原生滚动区（锚点随视口换算）。
fn card_overlays<'a>(
    app: &'a App,
    session: &'a CanvasSession,
    view: View,
    viewport: Size,
    window: iced::window::Id,
) -> Vec<Element<'a>> {
    let (vw, vh) = (viewport.width, viewport.height);
    // 槽位按节点 id 持久化：中途删卡只留空槽，后续卡的滚动 / 输入状态不随下标前移串位
    let mut out = Vec::with_capacity(session.view.overlay_slots.len() * 2);
    for id in &session.view.overlay_slots {
        let Some(n) = session.data.nodes.iter().find(|n| &n.id == id) else {
            // 已删节点：正文与卡头各留一个空槽
            out.push(space().width(Length::Shrink).height(Length::Shrink).into());
            out.push(space().width(Length::Shrink).height(Length::Shrink).into());
            continue;
        };
        let (w, h) = session.card_size(n);
        let (sx, sy) = view.screen(n.x, n.y);
        let (sw, sh) = (w as f32 * view.zoom, h as f32 * view.zoom);
        // 完全越出视口的卡不建正文；每张卡仍占一个槽位，Stack 按子级下标复用树状态，
        // 动态增删层会让后续卡的滚动位置串到别的卡上（收起分组的隐藏成员同此槽位处理）
        let hidden = hidden_by_collapsed(&session.data.nodes, &n.id) && !session.is_dragged(&n.id);
        let offscreen = hidden || sx + sw < 0.0 || sy + sh < 0.0 || sx > vw || sy > vh;
        let editing = session
            .view
            .editing
            .as_ref()
            .filter(|e| e.node == n.id)
            .map(|e| &e.content);
        let inner: Option<Element<'a>> = if offscreen || header_only(sw) {
            None
        } else {
            match n.node_type.as_str() {
                "conversation" => conversation_card_overlay(app, session, n, view.zoom, window),
                "text" => match editing {
                    Some(content) => Some(text_card_editor(&n.id, content, view.zoom)),
                    None => session.view.text_docs.get(&n.id).map(|doc| {
                        // 正文复用笔记只读渲染，字号按视口缩放等比例（原生控件无整体缩放能力）
                        crate::markdown_view::document_body_scaled(
                            doc,
                            &app.theme,
                            &app.note_images,
                            app.global.soft_wrap,
                            view.zoom,
                        )
                    }),
                },
                _ => None,
            }
        };
        out.push(match inner {
            Some(inner) => {
                let content = container(inner)
                    .width(Length::Fill)
                    .padding(Padding::ZERO.right(4.0 * view.zoom));
                // 对话卡自带消息滚动区与固定输入行，外层不能再包滚动（否则输入行随正文滚走、
                // 回底命令打到被压缩的内层）；文本卡编辑中的 text_editor 自带滚动，同理；
                // 只读文本卡由外层滚动承载整篇正文。
                let body: Element<'_> = if n.node_type == "conversation"
                    || (n.node_type == "text" && session.view.editing.as_ref().is_some_and(|e| e.node == n.id))
                {
                    content.height(Length::Fill).into()
                } else {
                    scroll::v_scaled(content, view.zoom)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .into()
                };
                // 浮层自身不捕获按下：空白处按下落到画布层，由画布统一做命中与拖动
                // （正文里代码复制等按钮仍各自响应）
                place_card_overlay(body, sx, sy, sw, sh, view.zoom)
            }
            None => space().width(Length::Shrink).height(Length::Shrink).into(),
        });
    // 卡头控制（流式标注 / 压缩）与所属卡同槽相邻：z 序随卡走，
    // 不再恒压在其他卡正文浮层之上；不可见卡仍占空槽保证下标稳定
        let slot: Element<'_> = if n.node_type == "conversation"
            && (!hidden_by_collapsed(&session.data.nodes, &n.id) || session.is_dragged(&n.id))
        {
            let (w, _) = session.card_size(n);
            let (sx, sy) = view.screen(n.x, n.y);
            let sw = w as f32 * view.zoom;
            let reserve = header_ctrl_reserve(sw, view.zoom);
            let head_h = CARD_HEADER_H * view.zoom;
            let offscreen = sw < 2.0 || reserve <= 0.0 || sx + sw < 0.0 || sy + head_h < 0.0 || sx > vw || sy > vh;
            if offscreen {
                space().width(Length::Shrink).height(Length::Shrink).into()
            } else {
                let controls = crate::chat_composer::card_header_controls(app, window, n, view.zoom);
                ClipLayer::new(
                    controls,
                    Point::new(sx + sw - reserve, sy),
                    Size::new(reserve, head_h),
                )
                .into()
            }
        } else {
            space().width(Length::Shrink).height(Length::Shrink).into()
        };
        out.push(slot);
    }
    out
}

/// 把卡体浮层锚到卡的内容区：坐标与尺寸按世界坐标换算，可越出视口。
/// 下缘内缩让出选中卡右下角 resize 把手（把手只占角、不占整条右缘），滚动条贴卡片右缘。
fn place_card_overlay<'a>(
    inner: Element<'a>,
    sx: f32,
    sy: f32,
    sw: f32,
    sh: f32,
    zoom: f32,
) -> Element<'a> {
    // 卡内边距随视口缩放；把手让位为屏幕像素定值
    let pad = CARD_PAD * zoom;
    let bottom = pad.max(HANDLE_SIZE);
    let top = (CARD_HEADER_H + CARD_PAD) * zoom;
    ClipLayer::new(
        inner,
        Point::new(sx + pad, sy + top),
        Size::new((sw - pad).max(0.0), (sh - top - bottom).max(0.0)),
    )
    .into()
}

/// 文本卡编辑器部件 id（按节点稳定；进入编辑时按它聚焦）。
pub fn text_card_editor_id(node: &str) -> iced::widget::Id {
    iced::widget::Id::from(format!("canvas-note-editor:{node}"))
}

/// 文本卡就地编辑器：透明底、无边框（卡体自绘承担底色与描边），字号随视口缩放。
fn text_card_editor<'a>(node: &'a str, content: &'a text_editor::Content, zoom: f32) -> Element<'a> {
    text_editor(content)
        .id(text_card_editor_id(node))
        .size(pal::fs_body() * zoom)
        .font(crate::ui::regular())
        .padding(Padding::ZERO)
        .height(Length::Fill)
        .on_action(|a| Message::Canvas(CanvasMsg::TextEdit(a)))
        .style(|_t, _s| text_editor::Style {
            background: iced::Background::Color(Color::TRANSPARENT),
            border: iced::border::Border::default(),
            placeholder: pal::text_muted(),
            value: pal::text_primary(),
            selection: pal::selection(),
        })
        .into()
}

/// 对话卡浮层：消息流（只读渲染段 + 操作行）+ # 候选 / 附件托盘 / 输入行。
/// 输入面复用面板自绘部件（按卡草稿路由），字号随视口缩放。
fn conversation_card_overlay<'a>(
    app: &'a App,
    session: &'a CanvasSession,
    n: &'a atelyx_core::vault::CanvasFileNode,
    zoom: f32,
    window: iced::window::Id,
) -> Option<Element<'a>> {
    use crate::canvas_chat::CanvasChatMsg;
    let chat = session.view.card_chat.get(&n.id)?;
    let messages = n
        .data
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let streaming_id = chat
        .streaming
        .then(|| messages.last())
        .flatten()
        .and_then(|m| m.get("id").and_then(Value::as_str));
    let last_id = messages
        .last()
        .and_then(|m| m.get("id").and_then(Value::as_str).map(str::to_string));
    let streaming = chat.streaming;
    let action_node = n.id.clone();
    let actions: crate::chat_stream::ActionsHook<'a> = Box::new(move |m, is_assistant| {
        card_action_row(app, &action_node, window, m, is_assistant, streaming, last_id.as_deref())
    });
    let ctx = crate::chat_stream::StreamCtx {
        docs: &session.view.docs,
        images: &app.note_images,
        images_failed: &app.note_images_failed,
        expanded: &session.view.expanded,
        theme: &app.theme,
        scale: zoom,
        actions: Some(actions),
        streaming_id,
        retry: streaming_id.and_then(|id| app.chat.retrying.get(id)),
        waiting: streaming_id
            .and_then(|id| app.chat.waiting.get(id))
            .map(std::time::Instant::elapsed),
        toggle: crate::chat_stream::ToggleRoute::Canvas,
        selectable: false,
        selection: None,
    };
    let flow_inner: Element<'_> = if messages.is_empty() {
        container(text(i18n::t("输入消息开始对话")).size((pal::fs_caption() * zoom).max(9.0)).color(pal::text_muted()))
            .padding(Padding::new((10.0 * zoom).max(4.0)))
            .into()
    } else {
        crate::chat_stream::message_column(messages, &n.data, ctx)
    };
    let flow_node = n.id.clone();
    let flow = scroll::v_scaled(container(flow_inner).width(Length::Fill), zoom)
        .id(crate::canvas_chat::flow_id(&n.id))
        .on_scroll(move |v| {
            Message::Canvas(CanvasMsg::Chat(CanvasChatMsg::FlowScrolled {
                node: flow_node.clone(),
                y: v.relative_offset().y,
            }))
        })
        .width(Length::Fill)
        .height(Length::Fill);
    // 回底浮钮恒定 Stack 承载、按需追加：显隐不换型（Scrollable ↔ Stack 换型会整树重建、丢滚动位置）
    let mut layered = stack![flow].width(Length::Fill).height(Length::Fill);
    if !chat.follow_bottom && !messages.is_empty() {
        layered = layered.push(
            container(
                iced::widget::button(
                    row![
                        icon("chevron-down", (11.0 * zoom).clamp(8.0, 13.0), pal::text_secondary()),
                        text(i18n::t("回到底部").to_string())
                            .size((pal::fs_micro() * zoom).max(8.0))
                            .color(pal::text_secondary()),
                    ]
                    .spacing((4.0 * zoom).max(1.0)),
                )
                .padding(Padding::new(10.0 * zoom).vertical(5.0 * zoom))
                .style(controls::row_style(false, 999.0))
                .on_press(Message::Canvas(CanvasMsg::Chat(CanvasChatMsg::ScrollBottom(
                    n.id.clone(),
                )))),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(alignment::Horizontal::Center)
            .align_y(alignment::Vertical::Bottom)
            .padding(Padding::ZERO.bottom((8.0 * zoom).max(3.0))),
        );
    }
    let flow: Element<'_> = layered.into();

    let mut col = column![].spacing((3.0 * zoom).max(1.0)).width(Length::Fill).height(Length::Fill);
    if let Some(error) = &chat.error {
        let clear = Message::Canvas(CanvasMsg::Chat(CanvasChatMsg::ClearError(n.id.clone())));
        col = col.push(
            container(
                row![
                    text(ellipsize_estimated(
                        error,
                        200.0 * zoom,
                        (pal::fs_micro() * zoom).max(8.0),
                    ))
                    .size((pal::fs_micro() * zoom).max(8.0))
                        .color(pal::danger())
                        .width(Length::Fill),
                    controls::icon_button(
                        "x",
                        (11.0 * zoom).clamp(9.0, 14.0),
                        (20.0 * zoom).clamp(16.0, 24.0),
                        controls::Variant::Ghost,
                        Some(clear),
                        Some((window, "清除提示".to_string())),
                    ),
                ]
                .align_y(alignment::Vertical::Center),
            )
            .width(Length::Fill)
            .padding(Padding::ZERO.horizontal((4.0 * zoom).max(2.0))),
        );
    }
    col = col.push(flow);
    // viewer 只读：输入区收敛为提示条（写入口已在消息分派处统一拦截）
    if matches!(&app.repo_kind, crate::RepoKind::Space(session) if !session.role.can_write()) {
        col = col.push(
            container(
                text(i18n::t("只读身份，无法在此编辑"))
                    .size((pal::fs_caption() * zoom).max(9.0))
                    .color(pal::text_muted()),
            )
            .width(Length::Fill)
            .padding(Padding::new((6.0 * zoom).max(3.0))),
        );
        return Some(col.into());
    }
    // 被对端独占编辑：候选浮层 / 附件托盘 / 输入面一并收敛为只读提示条
    // （卡头与消息流保持可看；发送等已同源守卫）
    if let crate::space_actions::LockHolder::Peer { name, color_hex } =
        crate::space_actions::conversation_lock_holder(app, &n.id)
    {
        let color = pal::parse_hex_color(&color_hex).unwrap_or(pal::fallback_collab());
        col = col.push(
            container(
                text(i18n::fmt("{name} 编辑中", &[("name", &name.to_string())]))
                    .size((pal::fs_caption() * zoom).max(9.0))
                    .color(color),
            )
            .width(Length::Fill)
            .padding(Padding::new((6.0 * zoom).max(3.0))),
        );
        return Some(col.into());
    }
    // 输入区 = 共享组装器（# 候选 / 附件托盘 / 输入盒），与面板同一套渲染与路由
    let scope = crate::chat_composer::ComposerScope::Card { node: n.id.clone() };
    if let Some(composer) = crate::chat_composer::composer(app, window, &scope, zoom) {
        col = col.push(composer);
    }
    Some(col.into())
}

/// 卡内消息操作行（复制 / 删除其后消息 / 分支 / 重新生成）。
fn card_action_row<'a>(
    app: &'a App,
    node_id: &str,
    window: iced::window::Id,
    m: &Value,
    is_assistant: bool,
    streaming: bool,
    last_id: Option<&str>,
) -> Element<'a> {
    use crate::canvas_chat::CanvasChatMsg;
    let content = m.get("content").and_then(Value::as_str).unwrap_or("");
    let display = m
        .get("displayContent")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(content);
    let message_id = m.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    let confirm = app
        .canvas
        .as_ref()
        .and_then(|s| s.view.card_chat.get(node_id))
        .and_then(|c| c.rollback_confirm.as_deref())
        == Some(message_id.as_str());
    // viewer 只读：回滚 / 分支 / 重生成入口不出现（写入口同样被分派拦截）
    let readonly = matches!(&app.repo_kind, crate::RepoKind::Space(session) if !session.role.can_write());
    let mut row = row![].spacing(2);
    if !display.is_empty() {
        row = row.push(controls::icon_button(
            "copy",
            12.0,
            22.0,
            controls::Variant::Ghost,
            Some(Message::CopyText(display.to_string())),
            Some((window, "复制".to_string())),
        ));
    }
    if !readonly && is_assistant && !content.is_empty() && !content.starts_with("[错误]") && !streaming {
        // 末条消息之后没有可删内容：不出入口（分支仍可基于末条新建卡）
        if last_id != Some(message_id.as_str()) {
            row = row.push(controls::icon_button(
                "corner-up-left",
                12.0,
                22.0,
                controls::Variant::Ghost,
                Some(Message::Canvas(CanvasMsg::Chat(CanvasChatMsg::Rollback {
                    node: node_id.to_string(),
                    message_id: message_id.clone(),
                }))),
                Some((window, "删除此消息之后的全部消息（不可恢复）".to_string())),
            ));
        }
        row = row.push(controls::icon_button(
            "columns-2",
            12.0,
            22.0,
            controls::Variant::Ghost,
            Some(Message::Canvas(CanvasMsg::Chat(CanvasChatMsg::Branch {
                node: node_id.to_string(),
                message_id: message_id.clone(),
            }))),
            Some((window, "分支为新对话卡".to_string())),
        ));
        if last_id == Some(message_id.as_str()) {
            row = row.push(controls::icon_button(
                "refresh",
                12.0,
                22.0,
                controls::Variant::Ghost,
                Some(Message::Canvas(CanvasMsg::Chat(CanvasChatMsg::Regenerate(
                    node_id.to_string(),
                )))),
                Some((window, "重新生成回复".to_string())),
            ));
        }
    }
    if confirm {
        row = row.push(
            iced::widget::button(text(i18n::t("删除其后消息？")).size(pal::fs_micro()).color(pal::danger()))
                .padding(4.0)
                .style(controls::row_style(false, pal::RADIUS_XS))
                .on_press(Message::Canvas(CanvasMsg::Chat(CanvasChatMsg::Rollback {
                    node: node_id.to_string(),
                    message_id: message_id.clone(),
                }))),
        );
        row = row.push(
            iced::widget::button(text(i18n::t("取消")).size(pal::fs_micro()).color(pal::text_muted()))
                .padding(4.0)
                .style(controls::row_style(false, pal::RADIUS_XS))
                .on_press(Message::Canvas(CanvasMsg::Chat(CanvasChatMsg::RollbackCancel(
                    node_id.to_string(),
                )))),
        );
    }
    row.into()
}

/// 越界裁剪层：内容按固定尺寸锚到自身坐标系中的任意位置（可为负），
/// 图层自身填满视口，绘制与指针命中都裁到图层边界。
struct ClipLayer<'a> {
    content: Element<'a>,
    origin: Point,
    content_size: Size,
}

impl<'a> ClipLayer<'a> {
    fn new(content: Element<'a>, origin: Point, content_size: Size) -> Self {
        Self { content, origin, content_size }
    }
}

impl Widget<Message, iced::Theme, iced::Renderer> for ClipLayer<'_> {
    fn tag(&self) -> widget::tree::Tag {
        self.content.as_widget().tag()
    }

    fn state(&self) -> widget::tree::State {
        self.content.as_widget().state()
    }

    fn children(&self) -> Vec<widget::Tree> {
        self.content.as_widget().children()
    }

    fn diff(&self, tree: &mut widget::Tree) {
        self.content.as_widget().diff(tree);
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        tree: &mut widget::Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let size = limits.resolve(Length::Fill, Length::Fill, Size::ZERO);
        let mut node = self.content.as_widget_mut().layout(
            tree,
            renderer,
            &layout::Limits::new(Size::ZERO, self.content_size),
        );
        node.move_to_mut(self.origin);
        layout::Node::with_children(size, vec![node])
    }

    fn operate(
        &mut self,
        tree: &mut widget::Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        self.content.as_widget_mut().operate(
            tree,
            layout.children().next().unwrap(),
            renderer,
            operation,
        );
    }

    fn update(
        &mut self,
        tree: &mut widget::Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        // 视口外的指针不交给内容：越界部分不可见，不该截获滚轮与点击
        let cursor = if cursor.is_over(layout.bounds()) {
            cursor
        } else {
            cursor.levitate()
        };
        self.content.as_widget_mut().update(
            tree,
            event,
            layout.children().next().unwrap(),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &widget::Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        if !cursor.is_over(layout.bounds()) {
            return mouse::Interaction::None;
        }
        self.content.as_widget().mouse_interaction(
            tree,
            layout.children().next().unwrap(),
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &widget::Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &iced::advanced::renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let Some(clip) = layout.bounds().intersection(viewport) else {
            return;
        };
        renderer.with_layer(clip, |renderer| {
            self.content.as_widget().draw(
                tree,
                renderer,
                theme,
                style,
                layout.children().next().unwrap(),
                cursor,
                &clip,
            );
        });
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut widget::Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, iced::Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            tree,
            layout.children().next().unwrap(),
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a> From<ClipLayer<'a>> for Element<'a> {
    fn from(layer: ClipLayer<'a>) -> Self {
        Self::new(layer)
    }
}

// ===== 小地图 =====

/// 小地图映射（纯函数）：可见节点包围盒等比缩放居中到小地图（比例钳上限，防小画布放大失真）。
/// 返回 (scale, (ox, oy))：minimap = world × scale + offset（offset 已并入包围盒平移）。
fn minimap_transform(rects: &[(f64, f64, f64, f64)]) -> (f64, (f64, f64)) {
    if rects.is_empty() {
        return (0.0, (0.0, 0.0));
    }
    let (bx0, by0, bx1, by1) = rects.iter().fold(
        (f64::MAX, f64::MAX, f64::MIN, f64::MIN),
        |(x0, y0, x1, y1), (x, y, w, h)| {
            (x0.min(*x), y0.min(*y), x1.max(x + w), y1.max(y + h))
        },
    );
    let pad = MINIMAP_PAD;
    let avail_w = (MINIMAP_W as f64 - pad * 2.0).max(1.0);
    let avail_h = (MINIMAP_H as f64 - pad * 2.0).max(1.0);
    let scale = (avail_w / (bx1 - bx0).max(1.0))
        .min(avail_h / (by1 - by0).max(1.0))
        .min(MINIMAP_SCALE_MAX);
    let ox = (MINIMAP_W as f64 - (bx1 - bx0) * scale) / 2.0 - bx0 * scale;
    let oy = (MINIMAP_H as f64 - (by1 - by0) * scale) / 2.0 - by0 * scale;
    (scale, (ox, oy))
}

/// 小地图可见矩形集（世界坐标）：收起分组的隐藏成员不计。
fn visible_rects(canvas: &atelyx_core::vault::CanvasFile) -> Vec<(f64, f64, f64, f64)> {
    canvas
        .nodes
        .iter()
        .filter(|n| n.node_type == "group" || !hidden_by_collapsed(canvas.nodes.as_slice(), &n.id))
        .map(|n| {
            let (w, h) = display_size(n);
            (n.x, n.y, w, h)
        })
        .collect()
}

/// 小地图部件：全画布缩略（组色块 / 卡矩形 / 选中高亮 / 视口框），点击与拖动跳转视口中心。
struct Minimap<'a> {
    session: &'a CanvasSession,
    view: View,
    viewport: Size,
}

/// 小地图自绘态：拖拽跳转进行中（存 tree::State 跨帧保留）。
#[derive(Default)]
struct MinimapState {
    dragging: bool,
}

impl Minimap<'_> {
    /// 小地图点 → 世界点（映射的逆变换）。
    fn world_at(&self, scale: f64, offset: (f64, f64), p: Point) -> (f64, f64) {
        (
            (p.x as f64 - offset.0) / scale,
            (p.y as f64 - offset.1) / scale,
        )
    }

    fn seek_msg(&self, p: Point) -> Option<Message> {
        let (scale, offset) = minimap_transform(&visible_rects(&self.session.data));
        if scale <= 0.0 {
            // 空画布无可映射内容：不发布（除零会产生 inf 坐标）
            return None;
        }
        let (x, y) = self.world_at(scale, offset, p);
        Some(Message::Canvas(CanvasMsg::MinimapSeek {
            x,
            y,
            viewport: (self.viewport.width, self.viewport.height),
        }))
    }
}

impl canvas::Program<Message> for Minimap<'_> {
    type State = MinimapState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> Option<iced::widget::Action<Message>> {
        use canvas::Event as Ev;
        match event {
            Ev::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)) => {
                let p = cursor.position_in(bounds)?;
                state.dragging = true;
                self.seek_msg(p).map(|m| iced::widget::Action::publish(m).and_capture())
            }
            Ev::Mouse(iced::mouse::Event::CursorMoved { .. }) if state.dragging => {
                // 拖拽捕获期间光标可越出小地图：绝对坐标换算回 bounds 相对
                let p = cursor.position().map(|a| Point::new(a.x - bounds.x, a.y - bounds.y))?;
                self.seek_msg(p).map(|m| iced::widget::Action::publish(m).and_capture())
            }
            Ev::Mouse(iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left)) if state.dragging => {
                state.dragging = false;
                Some(iced::widget::Action::capture())
            }
            // 小地图上的滚轮就地吞掉：不透传到底层世界层（防光标扫过时缩放画布）
            Ev::Mouse(iced::mouse::Event::WheelScrolled { .. }) if cursor.position_in(bounds).is_some() => {
                Some(iced::widget::Action::capture())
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
        _cursor: iced::mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        // 小画布逐帧直绘（几十个矩形，不值一层 Cache）
        let mut frame = Frame::new(renderer, bounds.size());
        let (scale, offset) = minimap_transform(&visible_rects(&self.session.data));
        if scale > 0.0 {
            let sel: HashSet<&str> = self.session.view.selection.iter().map(|s| s.as_str()).collect();
            let at = |n: &atelyx_core::vault::CanvasFileNode| {
                let (w, h) = display_size(n);
                let (x, y) = (
                    (n.x * scale + offset.0) as f32,
                    (n.y * scale + offset.1) as f32,
                );
                (
                    x,
                    y,
                    ((w * scale) as f32).max(2.0),
                    ((h * scale) as f32).max(2.0),
                )
            };
            for n in &self.session.data.nodes {
                if n.node_type != "group" {
                    continue;
                }
                let (x, y, w, h) = at(n);
                frame.fill(
                    &rounded_rect(x, y, w, h, 3.0),
                    iced::Color { a: 0.45, ..group_color(n.data.get("color").and_then(Value::as_str)) },
                );
            }
            for n in &self.session.data.nodes {
                if n.node_type == "group" || hidden_by_collapsed(&self.session.data.nodes, &n.id) {
                    continue;
                }
                let (x, y, w, h) = at(n);
                let color = if sel.contains(n.id.as_str()) { pal::accent() } else { pal::border_strong() };
                frame.fill(&Path::rectangle(Point::new(x, y), Size::new(w, h)), color);
            }
            // 视口框：屏幕视口四角逆变换到世界再映射进小地图
            let (wx0, wy0) = self.view.world(0.0, 0.0);
            let (wx1, wy1) = self.view.world(self.viewport.width, self.viewport.height);
            let (x0, y0) = (wx0 * scale + offset.0, wy0 * scale + offset.1);
            let (x1, y1) = (wx1 * scale + offset.0, wy1 * scale + offset.1);
            frame.stroke(
                &Path::rectangle(
                    Point::new(x0 as f32, y0 as f32),
                    Size::new(((x1 - x0) as f32).max(2.0), ((y1 - y0) as f32).max(2.0)),
                ),
                Stroke {
                    style: canvas::Style::Solid(pal::accent()),
                    width: 1.5,
                    ..Stroke::default()
                },
            );
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        bounds: Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> iced::mouse::Interaction {
        // 区域外必须返回 None：上层若恒报非 None，Stack 会把光标对下层部件置为
        // levitating，世界层的命中判定将全部落空
        if cursor.is_over(bounds) {
            iced::mouse::Interaction::Pointer
        } else {
            iced::mouse::Interaction::None
        }
    }
}

/// 小地图浮层：右下角固定尺寸，容器自带底色与描边。
/// 外层对齐容器填满视口但只在内容矩形产生交互（小地图部件自身区域化 interaction）。
fn minimap_layer<'a>(session: &'a CanvasSession, view: View, viewport: Size) -> Element<'a> {
    // iced Canvas 缺省尺寸是 100×100：必须显式定尺寸，否则自绘面与 MINIMAP_W/H 映射不一致
    let inner = container(
        Canvas::new(Minimap { session, view, viewport })
            .width(Length::Fixed(MINIMAP_W))
            .height(Length::Fixed(MINIMAP_H)),
    )
    .width(Length::Fixed(MINIMAP_W))
    .height(Length::Fixed(MINIMAP_H))
    .style(|_| container::Style {
            background: Some(pal::bg_overlay().into()),
            border: iced::border::Border {
                width: 1.0,
                radius: pal::RADIUS_SM.into(),
                color: pal::border(),
            },
            ..Default::default()
        });
    container(inner)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(alignment::Horizontal::Right)
        .align_y(alignment::Vertical::Bottom)
        .padding(Padding {
            top: 0.0,
            right: MINIMAP_MARGIN,
            bottom: MINIMAP_MARGIN,
            left: 0.0,
        })
        .into()
}

// ===== 属性面板画布区 =====

/// 属性行（标签 + 值）。
fn props_row(label: &str, value: String) -> iced::Element<'static, Message> {
    // 长路径 / 长标题截断：属性面板宽度有限，值不得把面板撑高
    let value = ellipsize_estimated(&value, 240.0, pal::fs_micro());
    row![
        text(label.to_string()).size(pal::fs_micro()).color(pal::text_muted()),
        space().width(Length::Fill),
        text(value).size(pal::fs_micro()).color(pal::text_secondary()),
    ]
    .spacing(8)
    .padding(Padding::ZERO.vertical(2.0))
    .into()
}

/// 画布属性面板：选中卡 = 坐标尺寸 / 类型 / 引用来源 / 消费关系；无选中 = 画布概况。只读展示。
pub fn props_panel(app: &App) -> iced::Element<'static, Message> {
    let Some(session) = &app.canvas else {
        return controls::empty_state(
            "canvas",
            i18n::t("画布属性"),
            i18n::t("打开一篇画布后在此查看其属性"),
            None,
        );
    };
    let mut col = column![].spacing(4).padding(Padding::ZERO.horizontal(12.0).vertical(8.0));
    match session
        .view
        .selection
        .first()
        .and_then(|id| session.data.nodes.iter().find(|n| &n.id == id))
    {
        Some(n) => {
            // 尺寸取磁盘几何（收起只改显示形态，不是落盘尺寸）
            let (w, h) = node_size(n);
            let (icon_name, title) = card_head(n);
            col = col.push(
                row![
                    icon(icon_name, 12.0, pal::text_muted()),
                    text(title).size(pal::fs_caption()).color(pal::text_primary()),
                ]
                .spacing(6),
            );
            col = col.push(props_row(i18n::t("类型"), node_type_label(&n.node_type).to_string()));
            col = col.push(props_row(i18n::t("位置"), format!("x {:.0} · y {:.0}", n.x, n.y)));
            col = col.push(props_row(i18n::t("尺寸"), format!("{:.0} × {:.0}", w, h)));
            // 引用来源（笔记 / 媒体 / 表格卡的 file 字段）
            if let Some(f) = n.data.get("file").and_then(Value::as_str) {
                col = col.push(props_row(i18n::t("引用来源"), f.to_string()));
                let state = match session.view.refs.get(f) {
                    Some(RefContent::Text(_)) | Some(RefContent::Image { .. }) | Some(RefContent::Table { .. }) => i18n::t("已加载"),
                    Some(RefContent::Binary) => i18n::t("二进制"),
                    Some(RefContent::BrokenImage) => i18n::t("无法解码"),
                    Some(RefContent::Missing) => i18n::t("缺失"),
                    _ => i18n::t("加载中"),
                };
                col = col.push(props_row(i18n::t("引用状态"), state.to_string()));
            }
            // 消费关系：该卡参与的连线（方向 + 对端 + 消费状态）
            let mut edges: Vec<String> = Vec::new();
            for e in &session.data.edges {
                let (self_is_source, other) = if e.source == n.id {
                    (true, e.target.as_str())
                } else if e.target == n.id {
                    (false, e.source.as_str())
                } else {
                    continue;
                };
                let Some(o) = session.data.nodes.iter().find(|x| x.id == other) else {
                    continue;
                };
                let (_, o_title) = card_head(o);
                let dir = if self_is_source { "→" } else { "←" };
                let tag = match edge_role(&session.data, e) {
                    EdgeRole::Association => i18n::t("关联"),
                    EdgeRole::Reference { consumed: true } => i18n::t("数据流·已消费"),
                    EdgeRole::Reference { consumed: false } => i18n::t("数据流·未消费"),
                    EdgeRole::Lineage => i18n::t("数据流·产出"),
                    EdgeRole::Flow => i18n::t("数据流"),
                };
                edges.push(format!("{tag} {dir} {o_title}"));
            }
            if edges.is_empty() {
                col = col.push(props_row(i18n::t("连线"), "无".to_string()));
            } else {
                for line in edges {
                    col = col.push(props_row(i18n::t("连线"), line));
                }
            }
        }
        None => {
            let groups = session.data.nodes.iter().filter(|n| n.node_type == "group").count();
            // 标题取文件名主名：文件名是唯一真源，内嵌标题可能落后于改名
            col = col.push(props_row(i18n::t("标题"), crate::layout_view::file_label(&session.file)));
            col = col.push(props_row(i18n::t("卡"), format!("{}", session.data.nodes.len() - groups)));
            col = col.push(props_row(i18n::t("分组"), groups.to_string()));
            col = col.push(props_row(i18n::t("连线"), format!("{}", session.data.edges.len())));
            col = col.push(text(i18n::t("选中一张卡查看其属性")).size(pal::fs_micro()).color(pal::text_muted()));
        }
    }
    iced::widget::container(col)
        .width(Length::Fill)
        .into()
}

// ===== 测试 =====

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use atelyx_core::vault::{CanvasFile, CanvasFileEdge, CanvasFileNode};

    fn node(id: &str, node_type: &str, x: f64, y: f64, w: Option<f64>, h: Option<f64>) -> CanvasFileNode {
        CanvasFileNode { id: id.into(), node_type: node_type.into(), x, y, width: w, height: h, data: json!({}) }
    }

    fn edge(id: &str, source: &str, target: &str) -> CanvasFileEdge {
        CanvasFileEdge {
            id: id.into(),
            source: source.into(),
            target: target.into(),
            source_handle: None,
            target_handle: None,
            directed: None,
            link_mode: None,
            created_at: 0,
        }
    }

    fn canvas(nodes: Vec<CanvasFileNode>, edges: Vec<CanvasFileEdge>) -> CanvasFile {
        CanvasFile {
            schema: "atelyx-canvas/v1".into(),
            id: "c1".into(),
            title: "t".into(),
            nodes,
            edges,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn world_screen_roundtrip() {
        let view = View { zoom: 1.7, pan: (-120.0, 55.0) };
        let (sx, sy) = view.screen(33.0, -4.5);
        let (wx, wy) = world_from_screen(&view, sx, sy);
        // f32 往返存在缩放乘除的表示误差，取 1e-4 容差
        assert!((wx - 33.0).abs() < 1e-4 && (wy + 4.5).abs() < 1e-4);
    }

    #[test]
    fn hit_prefers_topmost_card_over_group() {
        let c = canvas(
            vec![
                node("g", "group", 0.0, 0.0, Some(500.0), Some(500.0)),
                node("a", "text", 10.0, 10.0, Some(100.0), Some(100.0)),
                node("b", "text", 200.0, 200.0, Some(100.0), Some(100.0)),
            ],
            vec![],
        );
        // 组内卡命中 = 卡
        assert_eq!(hit_card(&c, (50.0, 50.0)).map(|i| c.nodes[i].id.as_str()), Some("a"));
        // 组内空白 = 组
        assert_eq!(hit_card(&c, (450.0, 450.0)).map(|i| c.nodes[i].id.as_str()), Some("g"));
        // 顶层优先：后声明的卡在上
        let c2 = canvas(
            vec![
                node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
                node("b", "text", 50.0, 50.0, Some(100.0), Some(100.0)),
            ],
            vec![],
        );
        assert_eq!(hit_card(&c2, (60.0, 60.0)).map(|i| c2.nodes[i].id.as_str()), Some("b"));
        // 空白 = None
        assert_eq!(hit_card(&c, (900.0, 900.0)), None);
    }

    #[test]
    fn resize_handle_skips_hidden_and_covered_cards() {
        // 收起组内的成员不可见：其把手不得命中
        let c = canvas(
            vec![
                group("g", 0.0, 0.0, 500.0, 500.0, true),
                node("m", "text", 50.0, 50.0, Some(100.0), Some(100.0)),
            ],
            vec![],
        );
        assert_eq!(hit_resize_handle(&c, &["m".to_string()], 1.0, (150.0, 150.0)), None);
        // 被后声明卡完全覆盖的选中卡：把手让位给顶层卡
        let covered = canvas(
            vec![
                node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
                node("b", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
            ],
            vec![],
        );
        assert_eq!(
            hit_resize_handle(&covered, &["a".to_string()], 1.0, (100.0, 100.0)),
            None
        );
    }

    #[test]
    fn resize_handle_hits_bottom_right_corner() {
        let c = canvas(vec![node("a", "text", 100.0, 100.0, Some(200.0), Some(150.0))], vec![]);
        let sel = vec!["a".to_string()];
        assert_eq!(hit_resize_handle(&c, &sel, 1.0, (300.0, 250.0)).as_deref(), Some("a"));
        // 把手伸出卡角：卡外容差内仍可点
        assert_eq!(hit_resize_handle(&c, &sel, 1.0, (302.0, 252.0)).as_deref(), Some("a"));
        assert_eq!(hit_resize_handle(&c, &sel, 1.0, (280.0, 240.0)), None);
        assert_eq!(hit_resize_handle(&c, &sel, 1.0, (200.0, 180.0)), None);
        // 未选中卡无把手（与「仅选中卡绘制把手」同口径）
        assert_eq!(hit_resize_handle(&c, &[], 1.0, (300.0, 250.0)), None);
    }

    #[test]
    fn edge_endpoints_fall_back_to_nearest_side() {
        // 水平相邻：源右缘 → 目标左缘
        let c = canvas(
            vec![
                node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
                node("b", "text", 300.0, 10.0, Some(100.0), Some(100.0)),
            ],
            vec![edge("e", "a", "b")],
        );
        let ((x0, y0), (x1, y1)) = edge_endpoints(&c, &c.edges[0]).unwrap();
        assert_eq!((x0, y0), (100.0, 50.0));
        assert_eq!((x1, y1), (300.0, 60.0));
    }

    #[test]
    fn handle_side_overrides_nearest() {
        let mut e = edge("e", "a", "b");
        e.source_handle = Some("top-source".into());
        e.target_handle = Some("left-target".into());
        let c = canvas(
            vec![
                node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
                node("b", "text", 300.0, 10.0, Some(100.0), Some(100.0)),
            ],
            vec![e],
        );
        let ((x0, y0), (x1, _)) = edge_endpoints(&c, &c.edges[0]).unwrap();
        assert_eq!((x0, y0), (50.0, 0.0));
        assert_eq!(x1, 300.0);
    }

    fn role(c: &CanvasFile) -> EdgeRole {
        edge_role(c, &c.edges[0])
    }

    #[test]
    fn consumption_by_refs_node_id() {
        let mut conv = node("conv", "conversation", 300.0, 0.0, Some(200.0), Some(200.0));
        conv.data = json!({ "messages": [ { "id": "m1", "role": "user", "refs": [ { "nodeId": "src" } ] } ] });
        let c = canvas(
            vec![node("src", "text", 0.0, 0.0, Some(100.0), Some(100.0)), conv],
            vec![edge("e", "src", "conv")],
        );
        assert_eq!(role(&c), EdgeRole::Reference { consumed: true });
        // 无消息 = 未消费
        let mut conv2 = node("conv", "conversation", 300.0, 0.0, Some(200.0), Some(200.0));
        conv2.data = json!({ "messages": [] });
        let c2 = canvas(
            vec![node("src", "text", 0.0, 0.0, Some(100.0), Some(100.0)), conv2],
            vec![edge("e", "src", "conv")],
        );
        assert_eq!(role(&c2), EdgeRole::Reference { consumed: false });
        // 关联连线无消费语义
        let mut e2 = edge("e", "src", "conv");
        e2.directed = Some(false);
        let c3 = canvas(
            vec![
                node("src", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
                node("conv", "conversation", 300.0, 0.0, Some(200.0), Some(200.0)),
            ],
            vec![e2],
        );
        assert_eq!(role(&c3), EdgeRole::Association);
    }

    #[test]
    fn reads_of_all_tool_kinds_count_as_consumed() {
        let mut src = node("src", "text", 0.0, 0.0, Some(100.0), Some(100.0));
        src.data = json!({ "file": "笔记/a.md" });
        let conv = |step: serde_json::Value| {
            let mut conv = node("conv", "conversation", 300.0, 0.0, Some(200.0), Some(200.0));
            conv.data = json!({ "messages": [ { "id": "m1", "role": "assistant", "content": "",
                "steps": [ { "kind": "tool", "run": step } ] } ] });
            conv
        };
        let consumed = |step: serde_json::Value| {
            let c = canvas(vec![src.clone(), conv(step)], vec![edge("e", "src", "conv")]);
            role(&c) == EdgeRole::Reference { consumed: true }
        };
        // 等价路径写法归一后命中
        assert!(consumed(json!({ "name": "read_file", "status": "done", "args": { "path": "./笔记\\a.md" } })));
        // 其余读取工具同口径
        assert!(consumed(json!({ "name": "read_history", "status": "done", "args": { "path": "笔记/a.md" } })));
        // 失败步不算消费
        assert!(!consumed(json!({ "name": "read_file", "status": "error", "args": { "path": "笔记/a.md" } })));
        // 非读取工具不算消费
        assert!(!consumed(json!({ "name": "grep", "status": "done", "args": { "path": "笔记/a.md" } })));
    }

    #[test]
    fn lineage_edges_are_solid_and_reads_count_as_consumed() {
        // 对话 → 资产：产出血缘边恒实线（即使目标不是对话）
        let c = canvas(
            vec![
                node("conv", "conversation", 0.0, 0.0, Some(200.0), Some(200.0)),
                node("out", "text", 300.0, 0.0, Some(100.0), Some(100.0)),
            ],
            vec![edge("e", "conv", "out")],
        );
        assert_eq!(role(&c), EdgeRole::Lineage);
        // Agent 实际读取过来源文件 = 已消费（引用卡补齐已读边）
        let mut src = node("src", "text", 0.0, 0.0, Some(100.0), Some(100.0));
        src.data = json!({ "file": "笔记/a.md" });
        let mut conv = node("conv", "conversation", 300.0, 0.0, Some(200.0), Some(200.0));
        conv.data = json!({ "messages": [ { "id": "m1", "role": "assistant", "content": "", "steps": [ { "kind": "tool", "run": { "id": "t1", "name": "read_file", "status": "done", "args": { "path": "笔记/a.md" } } } ] } ] });
        let c2 = canvas(vec![src, conv], vec![edge("e", "src", "conv")]);
        assert_eq!(role(&c2), EdgeRole::Reference { consumed: true });
        // 资产 ↔ 资产的有向边不冒充「产出」语义
        let c3 = canvas(
            vec![
                node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
                node("b", "text", 300.0, 0.0, Some(100.0), Some(100.0)),
            ],
            vec![edge("e", "a", "b")],
        );
        assert_eq!(role(&c3), EdgeRole::Flow);
    }

    #[test]
    fn free_spot_moves_down_until_no_overlap() {
        let c = canvas(
            vec![
                node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
                node("b", "text", 0.0, 120.0, Some(100.0), Some(100.0)),
            ],
            vec![],
        );
        // 起点与 a 重叠 → 下移到 b 之下（120 + 100 = 220）
        let spot = find_free_spot(&c.nodes, (0.0, 0.0), (100.0, 100.0), 10.0);
        assert!(spot.1 >= 220.0);
    }

    /// 连接点：四边中点；仅悬停 / 选中的非分组卡命中（对话卡也可起线，任意卡都能连）。
    #[test]
    fn link_port_hits_four_sides_of_active_card() {
        let c = canvas(
            vec![
                node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
                node("conv", "conversation", 200.0, 0.0, Some(100.0), Some(100.0)),
                node("g", "group", 400.0, 0.0, Some(100.0), Some(100.0)),
            ],
            vec![],
        );
        // 未悬停 / 未选中：无连接点
        assert_eq!(hit_link_port(&c, None, &[], 1.0, (100.0, 50.0)), None);
        // 悬停命中右侧；左 / 上 / 下同样命中
        assert_eq!(
            hit_link_port(&c, Some("a"), &[], 1.0, (100.0, 50.0)),
            Some(("a".into(), "right"))
        );
        assert_eq!(
            hit_link_port(&c, Some("a"), &[], 1.0, (0.0, 50.0)),
            Some(("a".into(), "left"))
        );
        assert_eq!(
            hit_link_port(&c, Some("a"), &[], 1.0, (50.0, 0.0)),
            Some(("a".into(), "top"))
        );
        assert_eq!(
            hit_link_port(&c, Some("a"), &[], 1.0, (50.0, 100.0)),
            Some(("a".into(), "bottom"))
        );
        // 选中也可命中；对话卡有连接点；分组没有
        assert_eq!(
            hit_link_port(&c, None, &["a".to_string()], 1.0, (100.0, 50.0)),
            Some(("a".into(), "right"))
        );
        assert_eq!(
            hit_link_port(&c, Some("conv"), &[], 1.0, (200.0, 50.0)),
            Some(("conv".into(), "left"))
        );
        assert_eq!(hit_link_port(&c, Some("g"), &[], 1.0, (400.0, 50.0)), None);
    }

    /// 连线命中：画出的贝塞尔附近可点中；远处不命中；同组收起的边不可见不命中。
    #[test]
    fn edge_hit_follows_drawn_curve() {
        let c = canvas(
            vec![
                node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
                node("b", "text", 260.0, 0.0, Some(100.0), Some(100.0)),
            ],
            vec![edge("e", "a", "b")],
        );
        let view = View { zoom: 1.0, pan: (0.0, 0.0) };
        // 两端锚点中点（贝塞尔在对称布局下过中点附近）
        assert_eq!(hit_edge(&c, &view, (160.0, 50.0)), Some("e".into()));
        // 远离曲线
        assert_eq!(hit_edge(&c, &view, (160.0, 500.0)), None);
        // 同组收起：边不可见，不命中
        let mut g = node("g", "group", -20.0, -20.0, Some(420.0), Some(200.0));
        g.data = json!({ "collapsed": true });
        let c2 = canvas(
            vec![
                node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
                node("b", "text", 260.0, 0.0, Some(100.0), Some(100.0)),
                g,
            ],
            vec![edge("e", "a", "b")],
        );
        assert_eq!(hit_edge(&c2, &view, (160.0, 50.0)), None);
    }

    /// 建边幂等：同向重复拖线只更新句柄不叠边；Shift 关联边是无向的第二条。
    #[test]
    fn connect_is_idempotent_and_keeps_semantics() {
        let mut c = canvas(
            vec![
                node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0)),
                node("b", "text", 260.0, 0.0, Some(100.0), Some(100.0)),
            ],
            vec![],
        );
        assert!(connect(&mut c, "a", "right", "b", "left", false));
        assert!(!connect(&mut c, "a", "top", "b", "top", false));
        assert_eq!(c.edges.len(), 1);
        assert_eq!(c.edges[0].source_handle.as_deref(), Some("top-source"));
        // 关联边与数据流边是两种语义，各自独立存在
        assert!(connect(&mut c, "a", "right", "b", "left", true));
        assert_eq!(c.edges.len(), 2);
        assert_eq!(c.edges[1].directed, Some(false));
        // 目标卡面向来源卡的一侧（a 在 b 左侧 = a 的右侧朝向 b）
        assert_eq!(side_toward(&c, "b", "a"), "right");
        assert_eq!(side_toward(&c, "a", "b"), "left");
    }

    /// 文本卡标题：显式 title 优先，其次正文首个非空行（去 `#` 前缀），都空回落「文本」。
    #[test]
    fn text_card_title_falls_back_to_first_body_line() {
        let mut n = node("t", "text", 0.0, 0.0, Some(100.0), Some(100.0));
        n.data = json!({ "bodyMd": "" });
        assert_eq!(text_card_title(&n), "文本");
        n.data = json!({ "bodyMd": "\n\n## 头脑风暴\n细节" });
        assert_eq!(text_card_title(&n), "头脑风暴");
        n.data = json!({ "title": "显式标题", "bodyMd": "正文行" });
        assert_eq!(text_card_title(&n), "显式标题");
    }

    #[test]
    fn world_rect_culling_keeps_edge_overlap() {
        let view = View { zoom: 1.0, pan: (0.0, 0.0) };
        let size = Size::new(800.0, 600.0);
        // 视口 800×600：完全在外的不画
        assert!(!world_rect_visible(&view, size, 1000.0, 700.0, 100.0, 100.0, 8.0));
        // 只压边缘（含描边余量）仍要画
        assert!(world_rect_visible(&view, size, 795.0, 595.0, 100.0, 100.0, 8.0));
        assert!(world_rect_visible(&view, size, -50.0, -50.0, 100.0, 100.0, 8.0));
        // 视口内正常绘制
        assert!(world_rect_visible(&view, size, 100.0, 100.0, 200.0, 200.0, 8.0));
        // 连线余量更大：端点刚出视口但曲线外扩仍可见
        assert!(world_rect_visible(&view, size, 850.0, 100.0, 0.0, 0.0, 100.0));
        assert!(!world_rect_visible(&view, size, 950.0, 100.0, 0.0, 0.0, 100.0));
    }

    #[test]
    fn narrow_card_switches_to_header_only() {
        assert!(header_only(NARROW_CARD_PX));
        assert!(header_only(60.0));
        assert!(!header_only(NARROW_CARD_PX + 0.5));
        assert!(!header_only(320.0));
    }

    #[test]
    fn fit_transform_centers_and_clamps() {
        let nodes = vec![node("a", "text", 0.0, 0.0, Some(200.0), Some(100.0))];
        let size = |n: &CanvasFileNode| node_size(n);
        let (zoom, pan) = fit_transform(&nodes, size, 800.0, 600.0);
        // 200 宽内容 + 两侧 FIT_PAD 装入 800 → zoom 钳在 1.0
        assert_eq!(zoom, 1.0);
        // 包围盒中心 (100, 50) 对准视口中心 (400, 300)
        let (sx, sy) = View { zoom, pan }.screen(100.0, 50.0);
        assert!((sx - 400.0).abs() < 1e-4 && (sy - 300.0).abs() < 1e-4);
        // 超大内容被缩小钳在下限之上
        let big = vec![node("a", "text", 0.0, 0.0, Some(20000.0), Some(10000.0))];
        let (zoom2, _) = fit_transform(&big, size, 800.0, 600.0);
        assert!((zoom2 - MIN_ZOOM).abs() < 1e-6 || zoom2 < 1.0);
    }

    fn group(id: &str, x: f64, y: f64, w: f64, h: f64, collapsed: bool) -> CanvasFileNode {
        let mut n = node(id, "group", x, y, Some(w), Some(h));
        n.data = if collapsed { json!({ "collapsed": true }) } else { json!({}) };
        n
    }

    #[test]
    fn collapsed_group_displays_small_and_keeps_disk_geometry() {
        let g = group("g", 100.0, 100.0, 500.0, 400.0, true);
        assert_eq!(display_size(&g), (COLLAPSED_GROUP_W, COLLAPSED_GROUP_H));
        // 磁盘几何不动：展开（缺省）恢复原尺寸
        assert_eq!(node_size(&g), (500.0, 400.0));
        let open = group("g", 100.0, 100.0, 500.0, 400.0, false);
        assert_eq!(display_size(&open), (500.0, 400.0));
    }

    #[test]
    fn group_membership_by_center_point() {
        let c = canvas(
            vec![
                group("g", 0.0, 0.0, 300.0, 300.0, false),
                node("in", "text", 50.0, 50.0, Some(100.0), Some(100.0)),
                node("out", "text", 400.0, 400.0, Some(100.0), Some(100.0)),
            ],
            vec![],
        );
        // 中心 (100, 100) 在组内
        assert_eq!(group_of(&c.nodes, "in").map(|i| c.nodes[i].id.as_str()), Some("g"));
        assert_eq!(group_of(&c.nodes, "out"), None);
        // 分组自身不属于任何组
        assert_eq!(group_of(&c.nodes, "g"), None);
        let members = group_members(&c.nodes, "g");
        assert_eq!(members, vec!["in".to_string()]);
    }

    #[test]
    fn overlapping_groups_last_declared_wins() {
        let c = canvas(
            vec![
                group("g1", 0.0, 0.0, 300.0, 300.0, false),
                group("g2", 100.0, 0.0, 300.0, 300.0, false),
                node("mid", "text", 150.0, 100.0, Some(100.0), Some(100.0)),
            ],
            vec![],
        );
        // 中心 (200, 150) 落在两组重叠区：后声明者认领
        assert_eq!(group_of(&c.nodes, "mid").map(|i| c.nodes[i].id.as_str()), Some("g2"));
    }

    #[test]
    fn hidden_members_skip_hit_marquee_and_fit() {
        let c = canvas(
            vec![
                group("g", 0.0, 0.0, 500.0, 500.0, true),
                node("m", "text", 50.0, 50.0, Some(100.0), Some(100.0)),
            ],
            vec![edge("e", "m", "g")],
        );
        // 隐藏成员不可命中
        assert_eq!(hit_card(&c, (60.0, 60.0)).map(|i| c.nodes[i].id.as_str()), None);
        // 组自身按折叠小卡命中
        assert_eq!(hit_card(&c, (80.0, 20.0)).map(|i| c.nodes[i].id.as_str()), Some("g"));
        // 框选不含隐藏成员
        assert!(marquee_hit(&c.nodes, (0.0, 0.0, 400.0, 400.0)).is_empty());
        // 适应视图忽略隐藏成员与分组：无可见卡 = 复位
        let (zoom, pan) = fit_transform(&c.nodes, node_size, 800.0, 600.0);
        assert_eq!((zoom, pan), (1.0, (400.0, 300.0)));
    }

    #[test]
    fn marquee_hit_intersects_and_excludes_groups() {
        let c = canvas(
            vec![
                group("g", 0.0, 0.0, 500.0, 500.0, false),
                node("a", "text", 10.0, 10.0, Some(100.0), Some(100.0)),
                node("b", "text", 400.0, 400.0, Some(100.0), Some(100.0)),
            ],
            vec![],
        );
        let hit = marquee_hit(&c.nodes, (0.0, 0.0, 150.0, 150.0));
        assert_eq!(hit, vec!["a".to_string()]);
        // 相交（不要求包含）也算命中
        let partial = marquee_hit(&c.nodes, (50.0, 50.0, 100.0, 100.0));
        assert_eq!(partial, vec!["a".to_string()]);
        // 分组不进框选
        let all = marquee_hit(&c.nodes, (0.0, 0.0, 900.0, 900.0));
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn snap_move_aligns_to_edges_and_centers() {
        // 静态卡锚点 = 左 1000 / 中 1050 / 右 1100
        let statics = vec![(1000.0, 1000.0, 100.0, 100.0)];
        // 移动盒左缘 1094 距静态右缘 1100 差 6 → 贴齐
        let out = snap_move(&statics, (1094.0, 0.0, 100.0, 100.0));
        assert!((out.dx - 6.0).abs() < 1e-9);
        assert_eq!(out.guides, vec![Guide { vertical: true, at: 1100.0 }]);
        // 中线对齐：宽 60 的移动盒中心 1050 对静态中心（无参考线时网格取整会修正 +4，
        // 参考线优先生效为 0）
        let out = snap_move(&statics, (1020.0, 0.0, 60.0, 60.0));
        assert!(out.dx.abs() < 1e-9);
        assert_eq!(out.guides, vec![Guide { vertical: true, at: 1050.0 }]);
        // 阈值外不吸附
        let out = snap_move(&statics, (1200.0, 0.0, 100.0, 100.0));
        assert!(out.guides.is_empty());
    }

    #[test]
    fn snap_move_falls_back_to_grid() {
        let out = snap_move(&[], (33.0, 47.0, 50.0, 50.0));
        // 无参考线：坐标取整到 16px 网格
        assert!((out.dx - (-1.0)).abs() < 1e-9);
        assert!((out.dy - 1.0).abs() < 1e-9);
        assert!(out.guides.is_empty());
    }

    #[test]
    fn snap_size_rounds_and_clamps() {
        assert_eq!(snap_size(121.0, 70.0), (128.0, 80.0));
        // 低于最小尺寸钳回
        assert_eq!(snap_size(3.0, 3.0), (CARD_MIN_W, CARD_MIN_H));
    }

    /// 画布退避阶梯：内容再变回到首档（版本推进），成功也回到首档。
    #[test]
    fn failure_backoff_resets_on_new_content() {
        let c = canvas(vec![node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0))], vec![]);
        let mut s = CanvasSession::new("c.atlx".to_string(), c);
        assert!(s.failure_backoff_reset(), "首笔失败按首档退避（记下本次版本）");
        assert!(!s.failure_backoff_reset(), "同一版本内不再重置");
        // 内容再变：版本推进 = 新的退避起点
        s.touch();
        assert!(s.failure_backoff_reset(), "新内容从首档重排");
        // 落盘成功：序列结束，之后再次失败仍从首档起
        let mut book = crate::SaveFailureBook::new();
        for _ in 0..2 {
            crate::plan_save_failure(&mut book, "c.atlx", "磁盘忙：设备未就绪", false);
        }
        s.clear_save_failure();
        crate::clear_save_failure(&mut book, "c.atlx");
        let plan = crate::plan_save_failure(&mut book, "c.atlx", "磁盘忙：设备未就绪", false);
        assert_eq!(plan.retry_in, Some(std::time::Duration::from_secs(1)), "成功后复位");
    }

    /// 画布错误位随新内容复位（拖拽路径直接置脏也走同一条），但不改脏态与版本以外的语义。
    #[test]
    fn content_change_clears_error() {
        let c = canvas(vec![node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0))], vec![]);
        let mut s = CanvasSession::new("c.atlx".to_string(), c);
        s.save_error = Some("保存失败".to_string());
        s.clear_failure_sequence();
        assert!(s.save_error.is_none());
    }

    /// 不可恢复的失败不排下一次重试，待续 Flush 同时丢弃（挂起动作不能等一笔不会来的回执）。
    #[test]
    fn final_failure_arms_no_retry_but_still_routes_flush() {
        let c = canvas(vec![node("a", "text", 0.0, 0.0, Some(100.0), Some(100.0))], vec![]);
        let mut s = CanvasSession::new("c.atlx".to_string(), c);
        let mut book = crate::SaveFailureBook::new();
        assert_eq!(s.save_inflight.begin(1, "c.atlx", false), crate::table_view::SaveAdmission::Start);
        assert_eq!(
            s.save_inflight.begin(1, "c.atlx", true),
            crate::table_view::SaveAdmission::Queued
        );
        assert!(s.save_inflight.finish(1, "c.atlx"), "回执当场取到排队过的 Flush");
        let (mut keys, mut queued) = std::mem::take(&mut s.save_inflight).into_parts();
        assert_eq!(queued, vec![(1u64, "c.atlx".to_string())], "守卫不自己删队列");
        let plan = crate::apply_failed_save(
            &mut book,
            &mut keys,
            &mut queued,
            1,
            "c.atlx",
            false,
            "画布已被他人修改，请刷新后重试",
            s.failure_backoff_reset(),
            true,
        );
        assert_eq!(plan.retry_in, None, "不可恢复的失败不排期");
        assert!(queued.is_empty(), "不会再重试：待续项丢弃，挂起的关闭 / 切换不再等它");
        s.save_inflight = crate::table_view::SaveInflight::from_parts(keys, queued);
        assert_eq!(s.save_inflight.begin(1, "c.atlx", false), crate::table_view::SaveAdmission::Start);
        assert!(!s.save_inflight.finish(1, "c.atlx"), "不可恢复失败后不再有待续 Flush");
    }

    #[test]
    fn edges_aggregate_to_collapsed_group_edge() {
        let mut conv = node("conv", "conversation", 1000.0, 100.0, Some(200.0), Some(200.0));
        conv.data = json!({ "messages": [] });
        let c = canvas(
            vec![
                group("g", 0.0, 0.0, 500.0, 500.0, true),
                node("m", "text", 50.0, 50.0, Some(100.0), Some(100.0)),
                conv,
            ],
            vec![edge("e", "m", "conv")],
        );
        // 收起组成员端点聚到组矩形边缘（右缘中点，朝对端方向）
        let ((sx, sy), _) = edge_endpoints(&c, &c.edges[0]).unwrap();
        let g = &c.nodes[0];
        assert_eq!(
            (sx, sy),
            (g.x + COLLAPSED_GROUP_W, g.y + COLLAPSED_GROUP_H / 2.0)
        );
        // 组内成员互连的边整条隐藏
        let c2 = canvas(
            vec![
                group("g", 0.0, 0.0, 500.0, 500.0, true),
                node("a", "text", 50.0, 50.0, Some(100.0), Some(100.0)),
                node("b", "text", 200.0, 50.0, Some(100.0), Some(100.0)),
            ],
            vec![edge("e", "a", "b")],
        );
        assert!(edge_hidden(&c2, &c2.edges[0]));
    }
}
