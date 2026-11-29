//! 图片灯箱的共享几何、手势与渲染：表格图片单元格与文件图片预览共用同一份实现。

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use iced::alignment;
use iced::widget::canvas::{self, Canvas};
use iced::widget::{container, space};
use iced::{Element, Length, Point, Rectangle, Size, Vector};

use crate::ui::icon::icon;
use crate::ui::palette as pal;
use crate::ui::text;
use crate::Message;
use crate::ui::i18n;

/// 灯箱图片四周遮罩边距（px；点击遮罩关闭的命中区）。
const MARGIN: f32 = 48.0;
/// 缩放倍率上限（相对适应窗口）与滚轮指数系数（px → 倍率）。
const MAX_ZOOM: f32 = 8.0;
const ZOOM_RATE: f32 = 0.0035;
/// 滚轮一格的像素折算（winit Lines 档）。
const WHEEL_LINE_PX: f32 = 40.0;
/// 双击复位允许的按压位移（px）。
const CLICK_SLOP: f32 = 4.0;

/// 灯箱会话态：缩放 / 平移 / 拖动与双击记账（表格与文件预览各持一份）。
#[derive(Clone, Copy, Debug)]
pub struct ViewState {
    /// 缩放倍率（1 = 适应窗口）。
    pub zoom: f32,
    /// 图片中心相对可视区中心的平移（px，按显示尺寸夹紧）。
    pub pan: Vector,
    /// 拖动平移的上一光标点（None = 未拖动）。
    pub drag: Option<Point>,
    /// 上次按压（双击复位判定）。
    pub last_press: Option<(Instant, Point)>,
}

impl Default for ViewState {
    fn default() -> Self {
        Self { zoom: 1.0, pan: Vector::ZERO, drag: None, last_press: None }
    }
}

impl ViewState {
    /// 回到适应窗口（双击复位 / 翻页 / 换图）。
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// 滚轮缩放：以光标为锚点，倍率区间 [适应窗口, 上限]。
    pub fn zoom_at(&mut self, view: Size, img: (f32, f32), cursor: Point, delta_y: f32) {
        let next = zoom_level(self.zoom, delta_y);
        if (next - self.zoom).abs() < f32::EPSILON {
            return;
        }
        self.pan = zoom_pan(view, img, self.zoom, next, self.pan, cursor);
        self.zoom = next;
    }

    /// 图片按压：双击复位；否则进入拖动（放大后按住即平移）。
    pub fn press(&mut self, pos: Point) {
        let now = Instant::now();
        let double = self.last_press.take().is_some_and(|(t, p)| {
            now.duration_since(t).as_millis() < crate::ui::timing::DOUBLE_CLICK_MS
                && (p.x - pos.x).abs() < CLICK_SLOP
                && (p.y - pos.y).abs() < CLICK_SLOP
        });
        if double {
            self.reset();
        } else {
            self.last_press = Some((now, pos));
            self.drag = Some(pos);
        }
    }

    /// 拖动平移：按光标位移更新偏移（None = 松开）。
    pub fn drag_to(&mut self, view: Size, img: Option<(f32, f32)>, pos: Option<Point>) {
        match pos {
            Some(p) => {
                if let Some(last) = self.drag {
                    if let Some(img) = img {
                        self.pan = clamp_pan(view, img, self.zoom, self.pan + (p - last));
                    }
                    self.drag = Some(p);
                }
            }
            None => self.drag = None,
        }
    }
}

/// 灯箱可视区（四周留遮罩边距）。
fn inner(view: Size) -> Rectangle {
    Rectangle::new(
        Point::new(MARGIN, MARGIN),
        Size::new(
            (view.width - 2.0 * MARGIN).max(1.0),
            (view.height - 2.0 * MARGIN).max(1.0),
        ),
    )
}

/// 适应可视区并乘以倍率后的显示尺寸。
fn display(view: Size, img: (f32, f32), zoom: f32) -> Size {
    let inner = inner(view);
    let scale = (inner.width / img.0).min(inner.height / img.1) * zoom;
    Size::new(img.0 * scale, img.1 * scale)
}

/// 平移量按显示尺寸夹紧：放得下的方向居中，放不下的方向不露白边。
pub fn clamp_pan(view: Size, img: (f32, f32), zoom: f32, pan: Vector) -> Vector {
    let inner = inner(view);
    let d = display(view, img, zoom);
    let max_x = ((d.width - inner.width) / 2.0).max(0.0);
    let max_y = ((d.height - inner.height) / 2.0).max(0.0);
    Vector::new(pan.x.clamp(-max_x, max_x), pan.y.clamp(-max_y, max_y))
}

/// 图片显示矩形（可视区居中 + 夹紧后的平移）。
pub fn rect(view: Size, img: (f32, f32), zoom: f32, pan: Vector) -> Rectangle {
    let inner = inner(view);
    let d = display(view, img, zoom);
    let pan = clamp_pan(view, img, zoom, pan);
    let c = inner.center();
    Rectangle::new(Point::new(c.x + pan.x - d.width / 2.0, c.y + pan.y - d.height / 2.0), d)
}

/// 滚轮缩放后的倍率（指数曲线；winit 滚上为正 → 放大）。
pub fn zoom_level(zoom: f32, delta_y: f32) -> f32 {
    (zoom * (delta_y * ZOOM_RATE).exp()).clamp(1.0, MAX_ZOOM)
}

/// 以光标为锚点缩放：缩放前后光标下的图片点保持不动（两端平移均夹紧）。
fn zoom_pan(view: Size, img: (f32, f32), zoom: f32, next: f32, pan: Vector, cursor: Point) -> Vector {
    let c = inner(view).center();
    let cv = Vector::new(cursor.x - c.x, cursor.y - c.y);
    let pan = clamp_pan(view, img, zoom, pan);
    clamp_pan(view, img, next, cv - (cv - pan) * (next / zoom))
}

/// 一帧图：底图（缩略图即先出图）+ 可选高清原图 + 像素尺寸。
pub struct Picture<'a> {
    pub base: &'a iced::widget::image::Handle,
    /// 高清原图：仅当与 base 同源时才给（数据换掉后旧图不得盖在新图上）。
    pub detail: Option<&'a iced::widget::image::Handle>,
    /// 原图像素尺寸（适应窗口与平移夹紧用它）。
    pub size: (f32, f32),
    /// 底图已绘制的记账（表格缩略图常驻登记用；预览无此需求）。
    pub drawn: Option<&'a Cell<bool>>,
}

/// 画布产生的灯箱操作，由 [`overlay`] 按宿主映射成对应消息。
enum Act {
    Close,
    Press(Point),
    Zoom { pos: Point, view: Size, delta_y: f32 },
    Pan { pos: Option<Point>, view: Size },
    Nav(i32),
    Menu,
}

/// 灯箱的宿主：同一份渲染 / 手势，消息落点与右键菜单归属不同。
#[derive(Clone, Copy)]
pub enum Host {
    /// 表格图片单元格灯箱（窗口用于菜单锚定）。
    Table(iced::window::Id),
    /// 文件图片预览（窗口用于菜单锚定）。
    Preview(iced::window::Id),
}

/// 灯箱右键菜单动作（表格与文件预览共用同一份菜单）。
#[derive(Clone, Copy, Debug)]
pub enum MenuAction {
    Copy,
    Download,
}

fn message(host: Host, act: Act) -> Message {
    use crate::image_preview::Msg as P;
    use crate::table_view::TableMsg as T;
    match host {
        Host::Table(window) => Message::Table(match act {
            Act::Close => T::LightboxClose,
            Act::Press(pos) => T::LightboxPress(pos),
            Act::Zoom { pos, view, delta_y } => T::LightboxZoom { pos, view, delta_y },
            Act::Pan { pos, view } => T::LightboxPan { pos, view },
            Act::Nav(delta) => T::LightboxNav(delta),
            Act::Menu => T::OpenLightboxMenu(window),
        }),
        Host::Preview(window) => Message::ImagePreview(match act {
            Act::Close => P::Close,
            Act::Press(pos) => P::Press(pos),
            Act::Zoom { pos, view, delta_y } => P::Zoom { pos, view, delta_y },
            Act::Pan { pos, view } => P::Pan { pos, view },
            Act::Nav(delta) => P::Nav(delta),
            Act::Menu => P::OpenMenu(window),
        }),
    }
}

/// 灯箱一层：遮罩 + 交互画布 + 占位 / 原图错误提示 + 多图翻页与计数。
pub struct Spec<'a> {
    pub host: Host,
    pub view: ViewState,
    /// 当前图（未加载 / 已清空 = None）。
    pub picture: Option<Picture<'a>>,
    /// 无图时的提示（加载中 / 已清空 / 读取失败）。
    pub placeholder: Option<&'a str>,
    /// 高清原图读取失败的原因（缩略图仍可看，不静默）。
    pub error: Option<&'a str>,
    /// (当前下标, 总数)：总数 > 1 才显示左右翻页与计数。
    pub nav: Option<(usize, usize)>,
}

pub fn overlay<'a>(spec: Spec<'a>) -> Element<'a, Message> {
    let scrim = container(space())
        .width(Length::Fill)
        .height(Length::Fill)
        .style(|_t| iced::widget::container::Style {
            background: Some(iced::Background::Color(pal::scrim_strong())),
            ..Default::default()
        });
    let canvas: Element<'a, Message> =
        Canvas::new(CanvasLayer { host: spec.host, view: spec.view, picture: spec.picture })
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
    let mut stack = iced::widget::Stack::new().push(scrim).push(canvas);
    // 图片未就绪时由文字层提示；文字层不吃事件，滚轮与按压仍由画布接管
    if let Some(label) = spec.placeholder {
        stack = stack.push(placeholder(label));
    }
    if let Some(error) = spec.error {
        // 原图按需读取失败：继续显示已就绪的缩略图，同时给出可读状态
        let badge = container(
            text(i18n::fmt("原图读取失败：{error}", &[("error", &error.to_string())]))
                .size(pal::fs_micro())
                .color(pal::text_secondary()),
        )
        .padding(iced::Padding::ZERO.horizontal(pal::VIEWPORT_GAP).vertical(pal::VIEWPORT_GAP))
        .style(|_t| iced::widget::container::Style {
            background: Some(pal::bg_overlay().into()),
            border: iced::border::rounded(pal::RADIUS_SM).color(pal::border()).width(1.0),
            ..Default::default()
        });
        stack = stack.push(
            container(badge)
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(alignment::Horizontal::Left)
                .align_y(alignment::Vertical::Top)
                .padding(pal::VIEWPORT_GAP),
        );
    }
    if let Some((index, count)) = spec.nav.filter(|(_, count)| *count > 1) {
        let host = spec.host;
        let nav_btn = |name: &'static str, delta: i32| -> Element<'static, Message> {
            iced::widget::button(circle_btn_element(name))
                .padding(0.0)
                .style(|_t, _s| iced::widget::button::Style::default())
                .on_press(message(host, Act::Nav(delta)))
                .into()
        };
        stack = stack.push(
            container(nav_btn("chevron-left", -1))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_y(alignment::Vertical::Center)
                .align_x(alignment::Horizontal::Left)
                .padding(8.0),
        );
        stack = stack.push(
            container(nav_btn("chevron-right", 1))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_y(alignment::Vertical::Center)
                .align_x(alignment::Horizontal::Right)
                .padding(8.0),
        );
        stack = stack.push(
            container(text(format!("{}/{}", index + 1, count)).size(pal::fs_caption()).color(pal::text_primary()))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_y(alignment::Vertical::Bottom)
                .align_x(alignment::Horizontal::Center)
                .padding(8.0),
        );
    }
    stack.width(Length::Fill).height(Length::Fill).into()
}

fn placeholder(label: &str) -> Element<'_, Message> {
    container(text(label).size(pal::fs_caption()).color(pal::text_muted()))
        .width(Length::Fill)
        .height(Length::Fill)
        .center(Length::Fill)
        .into()
}

/// 灯箱翻页圆钮（组件库外自绘口径，与图片单元格 hover 圆钮同款）。
fn circle_btn_element(name: &'static str) -> Element<'static, Message> {
    container(icon(name, 16.0, pal::text_primary()))
        .padding(8.0)
        .style(|_t| iced::widget::container::Style {
            background: Some(iced::Background::Color(pal::scrim())),
            border: iced::border::rounded(16.0),
            ..Default::default()
        })
        .into()
}

/// 灯箱交互画布：绘制当前图，接管滚轮缩放、拖动平移、双击复位与遮罩点击关闭。
/// 覆盖整个宿主视图，预览期间下层收不到鼠标事件。
struct CanvasLayer<'a> {
    host: Host,
    view: ViewState,
    picture: Option<Picture<'a>>,
}

impl CanvasLayer<'_> {
    fn image_rect(&self, view: Size) -> Option<Rectangle> {
        let p = self.picture.as_ref()?;
        let (w, h) = p.size;
        (w > 0.0 && h > 0.0).then(|| rect(view, (w, h), self.view.zoom, self.view.pan))
    }
}

impl canvas::Program<Message> for CanvasLayer<'_> {
    type State = ();

    fn update(
        &self,
        _state: &mut Self::State,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> Option<iced::widget::Action<Message>> {
        use canvas::Event as Ev;
        use iced::mouse::Event as MouseEv;
        let host = self.host;
        match event {
            Ev::Mouse(MouseEv::WheelScrolled { delta }) => {
                let pos = cursor.position_in(bounds)?;
                let dy = match delta {
                    iced::mouse::ScrollDelta::Lines { y, .. } => y * WHEEL_LINE_PX,
                    iced::mouse::ScrollDelta::Pixels { y, .. } => *y,
                };
                Some(
                    iced::widget::Action::publish(message(
                        host,
                        Act::Zoom { pos, view: bounds.size(), delta_y: dy },
                    ))
                    .and_capture(),
                )
            }
            Ev::Mouse(MouseEv::ButtonPressed(iced::mouse::Button::Left)) => {
                let pos = cursor.position_in(bounds)?;
                let inside = self.image_rect(bounds.size()).is_some_and(|r| r.contains(pos));
                let act = if inside { Act::Press(pos) } else { Act::Close };
                Some(iced::widget::Action::publish(message(host, act)).and_capture())
            }
            Ev::Mouse(MouseEv::ButtonPressed(iced::mouse::Button::Right)) => {
                let pos = cursor.position_in(bounds)?;
                let inside = self.image_rect(bounds.size()).is_some_and(|r| r.contains(pos));
                if inside {
                    return Some(
                        iced::widget::Action::publish(message(host, Act::Menu)).and_capture(),
                    );
                }
                Some(iced::widget::Action::capture())
            }
            // 预览为模态：中键同样不得穿透到下层
            Ev::Mouse(MouseEv::ButtonPressed(iced::mouse::Button::Middle)) => {
                Some(iced::widget::Action::capture())
            }
            Ev::Mouse(MouseEv::CursorMoved { .. }) => {
                let pos = cursor.position_in(bounds)?;
                // 预览为模态：预览层内吞掉全部移动，下层不产生悬停提示
                if self.view.drag.is_none() {
                    return Some(iced::widget::Action::capture());
                }
                Some(
                    iced::widget::Action::publish(message(
                        host,
                        Act::Pan { pos: Some(pos), view: bounds.size() },
                    ))
                    .and_capture(),
                )
            }
            Ev::Mouse(MouseEv::ButtonReleased(iced::mouse::Button::Left)) => {
                self.view.drag?;
                let act = Act::Pan { pos: None, view: bounds.size() };
                Some(iced::widget::Action::publish(message(host, act)).and_capture())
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
        let Some(p) = self.picture.as_ref() else { return Vec::new() };
        let (w, h) = p.size;
        if w <= 0.0 || h <= 0.0 {
            return Vec::new();
        }
        if let Some(drawn) = p.drawn {
            drawn.set(true);
        }
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let rect = rect(bounds.size(), (w, h), self.view.zoom, self.view.pan);
        frame.draw_image(rect, iced::advanced::image::Image::new(p.base.clone()));
        if let Some(detail) = p.detail {
            frame.draw_image(rect, iced::advanced::image::Image::new(detail.clone()));
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        bounds: Rectangle,
        cursor: iced::mouse::Cursor,
    ) -> iced::mouse::Interaction {
        if self.view.zoom <= 1.0 {
            return iced::mouse::Interaction::default();
        }
        if self.view.drag.is_some() {
            return iced::mouse::Interaction::Grabbing;
        }
        let Some(pos) = cursor.position_in(bounds) else {
            return iced::mouse::Interaction::default();
        };
        if self.image_rect(bounds.size()).is_some_and(|r| r.contains(pos)) {
            iced::mouse::Interaction::Grab
        } else {
            iced::mouse::Interaction::default()
        }
    }
}

/// 图片字节来源快照：Task 创建时定下容器（本地仓库根 / 空间客户端），
/// 执行中切仓库不会改读别的仓库；回执由宿主按当前图片身份结算。
#[derive(Clone)]
pub enum Repo {
    Local(PathBuf),
    Space { client: Arc<atelyx_core::space_client::SpaceClient>, space_id: String },
}

pub fn repo_of(app: &crate::App) -> Option<Repo> {
    match &app.repo_kind {
        crate::RepoKind::Space(_) => crate::space_actions::session_of(app)
            .map(|s| Repo::Space { client: s.client, space_id: s.space_id }),
        crate::RepoKind::Local => app.vault.root().ok().map(Repo::Local),
    }
}

/// 读图片字节：`data:` 内嵌串直接解码；空间走服务端；本地经仓库根读盘。
pub async fn read_bytes(repo: Repo, rel: String) -> Result<Vec<u8>, String> {
    if rel.starts_with("data:") {
        return atelyx_core::table_xlsx::decode_data_url(&rel)
            .ok_or_else(|| "图片数据解码失败".to_string());
    }
    match repo {
        Repo::Space { client, space_id } => {
            client.get_file_bytes(&space_id, &rel).await.map_err(|e| e.to_string())
        }
        Repo::Local(root) => tokio::task::spawn_blocking(move || {
            let path = atelyx_core::vault::safe_join(&root, &rel, false)?;
            std::fs::read(&path).map_err(|e| i18n::fmt("读取图片失败：{e}", &[("e", &e.to_string())]))
        })
        .await
        .map_err(|e| e.to_string())?,
    }
}

/// 把图片字节保存到系统下载目录（文件名 = 附件名；重名自动加序号）。
/// 遗留内嵌 dataURL 没有文件名，按 MIME 子类型取扩展名。
pub fn save_download(rel: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    let name = match rel.strip_prefix("data:image/") {
        Some(rest) => {
            let ext = rest.split(';').next().unwrap_or("png");
            let ext = if ext == "jpeg" { "jpg" } else { ext };
            i18n::fmt("图片.{ext}", &[("ext", &ext.to_string())])
        }
        None => std::path::Path::new(rel)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "图片.png".into()),
    };
    atelyx_core::vault::save_image_to_downloads(&name, bytes)
}

/// 解码为 RGBA 后写系统剪贴板（调用方在线程池上执行）。
pub fn copy_to_clipboard(bytes: &[u8]) -> Result<(), String> {
    let pixels = atelyx_core::image_thumb::decode_rgba(bytes)?;
    crate::image_clipboard::write_image(pixels.width, pixels.height, pixels.rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1× 时图片按可视区等比铺满并居中（四周遮罩边距不变）。
    #[test]
    fn fit_is_centered_in_inner_area() {
        let view = Size::new(1000.0, 800.0);
        let r = rect(view, (4000.0, 2000.0), 1.0, Vector::ZERO);
        let area = inner(view);
        assert!((r.width - area.width).abs() < 0.01, "长边贴满可视区宽度");
        assert!((r.center().x - area.center().x).abs() < 0.01);
        assert!((r.center().y - area.center().y).abs() < 0.01);
    }

    /// 平移只在图片超出可视区的方向生效，且边缘不露白。
    #[test]
    fn pan_clamps_to_visible_edges() {
        let view = Size::new(1000.0, 800.0);
        let img = (4000.0, 2000.0);
        assert_eq!(clamp_pan(view, img, 1.0, Vector::new(100.0, -100.0)), Vector::ZERO, "放得下时居中");
        let d = display(view, img, 2.0);
        let area = inner(view);
        let max = ((d.width - area.width) / 2.0, (d.height - area.height) / 2.0);
        let clamped = clamp_pan(view, img, 2.0, Vector::new(1000.0, -1000.0));
        assert!((clamped.x - max.0).abs() < 0.01, "右缘不越过可视区");
        assert!((clamped.y + max.1).abs() < 0.01, "上缘不越过可视区");
    }

    /// 以光标为锚点缩放：光标下的图片点保持不动。
    #[test]
    fn zoom_keeps_cursor_anchor() {
        let view = Size::new(1000.0, 800.0);
        let img = (4000.0, 2000.0);
        let cursor = Point::new(700.0, 500.0);
        let old_pan = Vector::new(50.0, -20.0);
        let new_pan = zoom_pan(view, img, 2.0, 3.0, old_pan, cursor);
        let c = inner(view).center();
        let cv = Vector::new(cursor.x - c.x, cursor.y - c.y);
        let before = (cv - clamp_pan(view, img, 2.0, old_pan)) / 2.0;
        let after = (cv - clamp_pan(view, img, 3.0, new_pan)) / 3.0;
        assert!((before.x - after.x).abs() < 0.01);
        assert!((before.y - after.y).abs() < 0.01);
    }

    /// 倍率夹在 [1, 上限]，滚上放大、滚下缩小。
    #[test]
    fn zoom_level_is_clamped() {
        assert_eq!(zoom_level(1.0, -100.0), 1.0);
        assert_eq!(zoom_level(8.0, 100.0), 8.0);
        assert!(zoom_level(1.0, 40.0) > 1.0);
    }
}
