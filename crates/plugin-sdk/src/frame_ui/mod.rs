//! 控件层：把按钮 / 输入框 / 下拉 / 勾选 / 滚动翻译成绘制指令与命中区，并把宿主回发的原始输入
//! 解释成语义事件。两阶段——[`FrameUi::event`] 拿事件并改状态，[`FrameUi::draw`] 在宿主重绘拍里
//! 声明这一面；量算与 Markdown 缺项都在同一次 draw 里补齐（宿主就在调用栈上）。

mod build;
mod geom;
mod host;
mod icons;
mod input;
mod markdown;
mod metrics;
mod model;
mod text;
mod theme;
mod widgets;

use atelyx_plugin_protocol::envelope::RpcError;
use atelyx_plugin_protocol::frame::{FrameInput, SurfaceFrame};

pub use build::Ui;
pub use build::Canvas;
pub use geom::Rect;
pub use host::{DrawFrame, DrawSurface};
pub use icons::Icon;
pub use theme::Theme;
pub use widgets::{TextRole, TextStyle};

/// 一次 draw 内最多补几轮缺项（文字量算 / Markdown 块）：补齐后按最新数据重建。
const MAX_REBUILD_PASSES: usize = 3;

/// Markdown 解析缓存条数上限：超出即按「本帧用到」收敛，避免长期运行的插件按历史内容累积。
const MAX_MARKDOWN_CACHE: usize = 8;

/// 原始输入解释出的语义事件。
#[derive(Clone, Debug, PartialEq)]
pub enum UiEvent {
    /// 按钮 / 勾选框 / 卡片被点击（勾选框的勾选值由插件自己翻转）。
    Click { id: String },
    /// 双击落在某控件上（在此之前已按一次按下处理：聚焦输入框并全选）。随后的抬起仍会另出 `Click`。
    DoubleClick { id: String },
    /// 右键落在某控件上（不改焦点；插件可据此展开行内菜单或走快捷动作）。
    RightClick { id: String },
    /// 输入框值变化：插件把新值写回自己的状态。
    Text { id: String, value: String },
    /// 输入框回车（提交语义由插件定，例如检索或写回设置）。
    Submit { id: String },
    /// 下拉选中一项（`index` 是声明时给出的选项下标）。
    Select { id: String, index: usize },
    /// 键盘焦点进入 / 离开某控件（输入框可据此提交草稿）。
    Focus { id: String, focused: bool },
    /// 滚动容器偏移变化：`offset` 为当前偏移，`max_offset` 为可滚动余量（滚到底翻页这类判断用）。
    Scroll { id: String, offset: f32, max_offset: f32 },
    /// 自绘子区上的拖拽越过起拖阈值（此后的抬起不再出 `Click`）。
    DragStart { id: String },
    /// 拖拽中：`dx` / `dy` 是从按下点的累计位移。
    Drag { id: String, dx: f32, dy: f32 },
    /// 拖拽结束（抬起时的累计位移）：插件据此落结果。
    DragEnd { id: String, dx: f32, dy: f32 },
    /// 拖拽被取消（Esc 或面失去焦点）：插件回退拖拽期间的预览。
    DragCancel { id: String },
    /// Esc 落在聚焦的输入框：先于 `Focus { focused: false }` 上报，插件据此放弃编辑草稿而不是提交。
    Cancel { id: String },
}

/// 一个面的控件层状态与驱动：交互态与量算缓存随它跨帧保留，主题每拍现取。
pub struct FrameUi {
    state: model::UiState,
    fps: Option<u16>,
    modal: bool,
}

impl Default for FrameUi {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameUi {
    pub fn new() -> Self {
        Self { state: model::UiState::default(), fps: None, modal: false }
    }

    /// 面最近一次绘制用的逻辑尺寸；宿主首次绘制前是缺省占位。
    pub fn size(&self) -> (f32, f32) {
        self.state.size
    }

    /// 声明宿主帧拍频率（1–120）：声明后宿主按该节拍回发 `host:frame.tick`，
    /// 插件的播放 / 动画在帧拍里推进并请求重绘；`None` = 不推帧拍。
    pub fn set_fps(&mut self, fps: Option<u16>) {
        self.fps = fps;
    }

    /// 声明本面为模态：宿主遮住并停用同一视图容器里该面之外的宿主命令区（表格视图工具条），
    /// 面本身照常绘制与命中。灯箱、确认框这类必须挡住宿主命令的场景在进入与退出时各调一次。
    pub fn set_modal(&mut self, modal: bool) {
        self.modal = modal;
    }

    /// 程序化聚焦输入框（如点开行内编辑）：光标与选区落到 `value` 末尾。已聚焦时不重复置位，
    /// 也不产生 `Focus` 事件（那是宿主输入的解释结果，插件自己知道刚聚焦了谁）。
    /// 须在声明该输入框之前调用——构建布局后 `prune` 会清掉未出现在帧里的焦点。
    pub fn focus_input(&mut self, id: &str, value: &str) {
        if self.state.focus.as_deref() == Some(id) {
            return;
        }
        if let Some(old) = self.state.focus.take() {
            if let Some(item) = self.state.inputs.get_mut(&old) {
                item.preedit.clear();
            }
        }
        let len = value.len();
        self.state
            .inputs
            .insert(id.to_string(), model::InputState { caret: len, anchor: len, preedit: String::new() });
        self.state.focus = Some(id.to_string());
    }

    /// 解释一条宿主输入：翻成语义事件并把交互态（焦点 / 光标 / 选区 / 滚动）就地更新。
    /// `value_of` 必须在每次调用时读插件的当前值——编辑永远从事实出发，而不是从上一帧的绘制快照。
    /// 返回后插件应立即应用事件并请求重绘，否则这次输入看不到结果。
    pub async fn event(
        &mut self,
        ctx: &crate::Context,
        input: &FrameInput,
        value_of: impl Fn(&str) -> Option<String>,
    ) -> Vec<UiEvent> {
        input::handle(&mut self.state, ctx, input, value_of).await
    }

    /// 声明这一面并交给宿主：`build` 只声明控件，位置与尺寸由容器算。
    /// `build` 会被调用多次（补齐缺项后重建），必须只读状态、不产生副作用。
    pub fn draw(
        &mut self,
        surface: &dyn DrawSurface,
        build: impl Fn(&mut Ui<'_, '_>),
    ) -> Result<(), RpcError> {
        let theme = surface.theme();
        let (width, height) = surface.size();
        self.state.size = (width, height);
        let area = geom::Rect::new(0.0, 0.0, width, height);
        let mut passes = 0usize;
        loop {
            let metrics = std::mem::take(&mut self.state.metrics);
            let out = {
                let mut ctxb = build::BuildCtx::new(&theme, metrics, &self.state);
                let items = {
                    let mut ui = build::Ui::new(&mut ctxb, area);
                    build(&mut ui);
                    ui.into_items()
                };
                build::layout_root(&mut ctxb, items, area);
                build::layout_overlays(&mut ctxb);
                ctxb.finish()
            };
            self.state.metrics = out.metrics;
            self.state.layouts = out.layouts;
            self.state.focusables = out.focusables;
            self.state.draggables = out.draggables;
            self.state.scroll = out.scrolls;
            self.state.scroll_max = out.scroll_max;
            self.state.follow_prev = out.follow_prev;
            self.state.overlays = out.overlays;
            self.state.float_menus = out.float_menus;
            self.state.overlay_scrolls = out.overlay_scrolls;
            // Markdown 缓存按条数上限收敛：滚出视口的内容不再算「本帧用到」，不能被立即剪掉
            if self.state.markdown.len() > MAX_MARKDOWN_CACHE {
                self.state.markdown.retain(|content, _| out.markdown_used.contains(content));
            }
            self.state.prune();
            if !out.markdown_misses.is_empty() {
                for content in out.markdown_misses {
                    let blocks = surface.markdown(&content);
                    self.state.markdown.insert(content, blocks);
                }
                if passes < MAX_REBUILD_PASSES {
                    passes += 1;
                    continue;
                }
            }
            if out.misses && passes < MAX_REBUILD_PASSES {
                let misses = self.state.metrics.take_misses();
                for item in misses {
                    let measured = surface.measure(
                        &item.text,
                        item.size,
                        item.weight,
                        item.family,
                        item.max_width,
                    );
                    self.state.metrics.apply(std::slice::from_ref(&item), &[measured]);
                }
                passes += 1;
                continue;
            }
            let mut frame = out.frame;
            frame.modal = self.modal;
            frame.validate().map_err(|err| {
                RpcError::failed(format!("面 {} 的帧不合法：{err}", surface.surface_id()))
            })?;
            emit(surface, &frame, self.fps);
            return Ok(());
        }
    }
}

/// 把这一帧交给宿主：指令与命中区按声明序推，最后给输入声明。
fn emit(surface: &dyn DrawSurface, frame: &SurfaceFrame, fps: Option<u16>) {
    for command in &frame.commands {
        surface.command(command);
    }
    for hit in &frame.hits {
        surface.hit(hit);
    }
    surface.policy(frame.ime, frame.keys, fps, frame.modal);
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use atelyx_plugin_protocol::envelope::{Envelope, RpcError};
    use atelyx_plugin_protocol::frame::{
        FrameInput, FrameRect, HitCursor, HitRegion, Key, KeyAction, Modifiers, MouseButton,
        NamedKey, SurfaceFrame,
    };
    use atelyx_plugin_protocol::method::{
        self, FontSizes, MarkdownBlock, MeasureTextResult, Radii, TextPayload,
    };
    use atelyx_plugin_protocol::paint::{ColorToken, DrawCommand, ImageFit, ImageSource, PaintColor};
    use tokio::sync::mpsc;

    use super::*;
    use crate::Context;

    /// 测试用宿主绘制面：同步回答量算 / Markdown / 主题，并收下推来的指令、命中区与输入声明。
    struct TestSurface {
        size: (f32, f32),
        commands: RefCell<Vec<DrawCommand>>,
        hits: RefCell<Vec<HitRegion>>,
        ime: Cell<Option<FrameRect>>,
        keys: Cell<bool>,
        fps: Cell<Option<u16>>,
        modal: Cell<bool>,
        /// 量算次数：同步通路下用来断言「命中缓存就不再量」。
        measures: Cell<usize>,
        /// Markdown 解析次数（同上）。
        parses: Cell<usize>,
    }

    impl TestSurface {
        fn new(width: f32, height: f32) -> Self {
            Self {
                size: (width, height),
                commands: RefCell::default(),
                hits: RefCell::default(),
                ime: Cell::new(None),
                keys: Cell::new(false),
                fps: Cell::new(None),
                modal: Cell::new(false),
                measures: Cell::new(0),
                parses: Cell::new(0),
            }
        }

        fn frame(&self) -> SurfaceFrame {
            SurfaceFrame {
                commands: self.commands.borrow().clone(),
                hits: self.hits.borrow().clone(),
                ime: self.ime.get(),
                keys: self.keys.get(),
                fps: self.fps.get(),
                modal: self.modal.get(),
            }
        }
    }

    impl DrawSurface for TestSurface {
        fn surface_id(&self) -> &str {
            "panel"
        }

        fn size(&self) -> (f32, f32) {
            self.size
        }

        fn measure(
            &self,
            text: &str,
            size: f32,
            _weight: Option<atelyx_plugin_protocol::paint::TextWeight>,
            _family: Option<atelyx_plugin_protocol::paint::TextFamily>,
            _max_width: Option<f32>,
        ) -> MeasureTextResult {
            self.measures.set(self.measures.get() + 1);
            MeasureTextResult { width: fake_width(text, size), height: size * 1.2, lines: 1 }
        }

        fn markdown(&self, content: &str) -> Vec<MarkdownBlock> {
            self.parses.set(self.parses.get() + 1);
            assert!(!content.is_empty());
            vec![MarkdownBlock::Paragraph {
                depth: 0,
                spans: vec![atelyx_plugin_protocol::method::MarkdownSpan {
                    text: "正文".into(),
                    strong: false,
                    code: false,
                    link: None,
                }],
            }]
        }

        fn theme(&self) -> Theme {
            Theme {
                sizes: FontSizes {
                    micro: 11.0,
                    caption: 12.0,
                    ui: 13.0,
                    body: 14.0,
                    h2: 16.0,
                    h1: 20.0,
                },
                radii: Radii { xs: 4.0, sm: 6.0, md: 10.0 },
                accent: Some([0xe0, 0xa9, 0x4e, 0xff]),
            }
        }

        fn command(&self, command: &DrawCommand) {
            self.commands.borrow_mut().push(command.clone());
        }

        fn hit(&self, hit: &HitRegion) {
            self.hits.borrow_mut().push(hit.clone());
        }

        fn policy(&self, ime: Option<FrameRect>, keys: bool, fps: Option<u16>, modal: bool) {
            self.ime.set(ime);
            self.keys.set(keys);
            self.fps.set(fps);
            self.modal.set(modal);
        }
    }

    /// 假宿主：应答剪贴板与输入期的量算，并记下发过的请求。
    struct Bench {
        ctx: Context,
        rx: mpsc::Receiver<Envelope>,
        ui: Arc<tokio::sync::Mutex<FrameUi>>,
        values: Arc<Mutex<HashMap<String, String>>>,
        clipboard: Arc<Mutex<String>>,
        frames: Vec<SurfaceFrame>,
        requests: Vec<String>,
        size: (f32, f32),
        /// 最近一次 draw 里的量算次数与 Markdown 解析次数（缓存断言用）。
        measures: usize,
        parses: usize,
    }

    impl Bench {
        async fn new(width: f32, height: f32) -> Self {
            let (tx, rx) = mpsc::channel(64);
            let mut bench = Self {
                ctx: Context::new(tx),
                rx,
                ui: Arc::new(tokio::sync::Mutex::new(FrameUi::new())),
                values: Arc::default(),
                clipboard: Arc::default(),
                frames: Vec::new(),
                requests: Vec::new(),
                size: (width, height),
                measures: 0,
                parses: 0,
            };
            // 面尺寸随绘制给出：先空画一次，后续输入按这个尺寸解释坐标
            bench.draw(|_| {});
            bench
        }

        async fn event(&mut self, input: FrameInput) -> Vec<UiEvent> {
            let ui = self.ui.clone();
            let ctx = self.ctx.clone();
            let values = self.values.clone();
            let task = tokio::spawn(async move {
                let mut guard = ui.lock().await;
                guard
                    .event(&ctx, &input, move |id| values.lock().unwrap().get(id).cloned())
                    .await
            });
            self.drive(task).await
        }

        /// 画一面：同步通路，宿主当场拿到这一拍的内容。
        fn draw(&mut self, build: impl Fn(&mut build::Ui<'_, '_>)) -> SurfaceFrame {
            self.try_draw(build).expect("帧应合法")
        }

        fn try_draw(
            &mut self,
            build: impl Fn(&mut build::Ui<'_, '_>),
        ) -> Result<SurfaceFrame, RpcError> {
            let mut guard = self.ui.try_lock().expect("控件层应空闲");
            let surface = TestSurface::new(self.size.0, self.size.1);
            guard.draw(&surface, build)?;
            self.measures = surface.measures.get();
            self.parses = surface.parses.get();
            let frame = surface.frame();
            self.frames.push(frame.clone());
            Ok(frame)
        }

        /// 换面尺寸（宿主改布局）：只影响下一次绘制。
        fn resize(&mut self, width: f32, height: f32) {
            self.size = (width, height);
        }

        fn set_fps(&mut self, fps: Option<u16>) {
            self.ui.try_lock().expect("控件层应空闲").set_fps(fps);
        }

        async fn click_and_collect(&mut self, id: &str) -> Vec<UiEvent> {
            let mut events = Vec::new();
            for input in click(id) {
                events.extend(self.event(input).await);
            }
            events
        }

        fn set_value(&self, id: &str, value: &str) {
            self.values.lock().unwrap().insert(id.to_string(), value.to_string());
        }

        async fn drive<T>(&mut self, mut task: tokio::task::JoinHandle<T>) -> T {
            loop {
                tokio::select! {
                    envelope = self.rx.recv() => {
                        if let Some(envelope) = envelope {
                            self.reply(envelope);
                        }
                    }
                    result = &mut task => return result.expect("任务不应 panic"),
                }
            }
        }

        /// 输入回调里仍会走宿主的异步能力面（剪贴板 / 输入期量算）：按请求方法应答。
        fn reply(&mut self, envelope: Envelope) {
            let Envelope::Request(request) = envelope else {
                panic!("插件只发请求");
            };
            self.requests.push(request.method.clone());
            let result = match request.method.as_str() {
                m if m == method::query::MEASURE => {
                    let params: atelyx_plugin_protocol::method::MeasureBatchParams =
                        serde_json::from_value(request.params).unwrap();
                    let sizes: Vec<MeasureTextResult> = params
                        .items
                        .iter()
                        .map(|item| MeasureTextResult {
                            width: fake_width(&item.text, item.size),
                            height: item.size * 1.2,
                            lines: 1,
                        })
                        .collect();
                    serde_json::json!({ "sizes": sizes })
                }
                m if m == method::clipboard::READ_TEXT => serde_json::to_value(TextPayload {
                    text: self.clipboard.lock().unwrap().clone(),
                })
                .unwrap(),
                m if m == method::clipboard::WRITE_TEXT => {
                    let params: TextPayload = serde_json::from_value(request.params).unwrap();
                    *self.clipboard.lock().unwrap() = params.text;
                    serde_json::json!({})
                }
                other => panic!("未预期的请求：{other}"),
            };
            let sender = self.ctx.remove_pending(request.id).expect("应有在途调用");
            let _ = sender.send(Ok(result));
        }
    }

    /// 量算替身：ASCII 半宽、其他宽度按 1 字宽（结果只用于断言相对位置）。
    fn fake_width(text: &str, size: f32) -> f32 {
        text.chars().map(|c| if c.is_ascii() { 0.5 } else { 1.0 }).sum::<f32>() * size
    }

    fn texts(frame: &SurfaceFrame) -> Vec<String> {
        frame
            .commands
            .iter()
            .filter_map(|command| match command {
                DrawCommand::Text { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    }

    fn has_hit(frame: &SurfaceFrame, id: &str) -> bool {
        frame.hits.iter().any(|hit| hit.id == id)
    }

    fn hit_top(frame: &SurfaceFrame, id: &str) -> Option<f32> {
        frame.hits.iter().find(|hit| hit.id == id).map(|hit| hit.y)
    }

    /// 命中声明序：宿主按声明逆序取最上面的一条，后声明者压住先声明者。
    fn hit_order(frame: &SurfaceFrame, id: &str) -> Option<usize> {
        frame.hits.iter().position(|hit| hit.id == id)
    }

    /// 某个坐标上最后声明的命中（宿主取最上面的一条）。
    fn top_hit(frame: &SurfaceFrame, x: f32, y: f32) -> Option<&str> {
        frame
            .hits
            .iter()
            .rev()
            .find(|hit| x >= hit.x && x <= hit.x + hit.w && y >= hit.y && y <= hit.y + hit.h)
            .map(|hit| hit.id.as_str())
    }

    fn key(name: NamedKey) -> FrameInput {
        FrameInput::Key {
            key: Key::Named { name },
            action: KeyAction::Press,
            modifiers: Modifiers::default(),
            text: None,
        }
    }

    fn typed(text: &str) -> FrameInput {
        FrameInput::Key {
            key: Key::Character { text: text.into() },
            action: KeyAction::Press,
            modifiers: Modifiers::default(),
            text: Some(text.into()),
        }
    }

    fn click(id: &str) -> Vec<FrameInput> {
        vec![
            FrameInput::PointerDown { x: 1.0, y: 1.0, button: MouseButton::Left, hit: Some(id.into()) },
            FrameInput::PointerUp { x: 1.0, y: 1.0, button: MouseButton::Left, hit: Some(id.into()) },
        ]
    }


    #[tokio::test]
    async fn render_declares_hits_text_and_keys() {
        let mut bench = Bench::new(320.0, 240.0).await;
        let frame = bench.draw(|ui| {
                ui.column(8.0, |c| {
                    c.text("服务", TextRole::Heading);
                    c.text_input("host", "127.0.0.1", "127.0.0.1");
                    c.button("go", "启动");
                });
            })
            ;
        assert!(frame.keys, "有可聚焦控件即声明收键盘");
        assert!(has_hit(&frame, "host") && has_hit(&frame, "go"));
        assert!(texts(&frame).iter().any(|text| text == "服务"));
        assert!(texts(&frame).iter().any(|text| text == "启动"));
        assert!(frame.ime.is_none(), "没有聚焦输入框时不声明输入法光标");
    }

    #[tokio::test]
    async fn modal_declaration_reaches_the_frame() {
        let mut bench = Bench::new(200.0, 100.0).await;
        bench.ui.try_lock().expect("控件层应空闲").set_modal(true);
        let frame = bench.draw(|ui| {
            ui.text("灯箱", TextRole::Label);
        });
        assert!(frame.modal, "声明模态后随帧交给宿主");
    }

    #[tokio::test]
    async fn overlay_draws_after_main_and_owns_the_wheel() {
        let mut bench = Bench::new(360.0, 300.0).await;
        let frame = bench.draw(|ui| {
                ui.scroll_sized("main-list", 240.0, 0.0, false, |ui| {
                    for index in 0..30 {
                        ui.text(format!("行{index}"), TextRole::Label);
                    }
                });
                ui.overlay(Rect::new(40.0, 40.0, 240.0, 140.0), |ui| {
                    ui.card("overlay-card", false, |ui| {
                        ui.scroll_sized("overlay-list", 80.0, 0.0, false, |ui| {
                            for index in 0..30 {
                                ui.text(format!("项{index}"), TextRole::Label);
                            }
                        });
                    });
                });
            })
            ;

        let all = texts(&frame);
        let first_overlay = all.iter().position(|text| text.starts_with('项')).expect("浮层文字");
        let last_main = all.iter().rposition(|text| text.starts_with('行')).expect("主内容文字");
        assert!(first_overlay > last_main, "浮层内容整体在主内容之后绘制：{all:?}");
        assert!(has_hit(&frame, "overlay-card"), "浮层命中区随帧交付");

        let scrolls = bench
            .event(FrameInput::Wheel { x: 80.0, y: 80.0, delta_x: 0.0, delta_y: 24.0, hit: None })
            .await;
        assert!(
            matches!(scrolls.as_slice(), [UiEvent::Scroll { id, .. }] if id == "overlay-list"),
            "浮层打开时滚轮只作用于浮层内：{scrolls:?}"
        );

        let outside = bench
            .event(FrameInput::Wheel { x: 330.0, y: 100.0, delta_x: 0.0, delta_y: 24.0, hit: None })
            .await;
        assert!(outside.is_empty(), "浮层外的滚轮不再落到下层列表：{outside:?}");

        let blank = bench
            .event(FrameInput::Wheel { x: 270.0, y: 170.0, delta_x: 0.0, delta_y: 24.0, hit: None })
            .await;
        assert!(blank.is_empty(), "浮层内、滚动区外的滚轮也不落到下层：{blank:?}");
    }

    #[tokio::test]
    async fn overlay_blocks_clicks_outside_its_children() {
        let mut bench = Bench::new(300.0, 200.0).await;
        let frame = bench.draw(|ui| {
                ui.button("under", "底层");
                ui.overlay(Rect::new(20.0, 20.0, 260.0, 160.0), |ui| {
                    ui.button("floating", "浮层按钮");
                });
            })
            ;
        assert_eq!(top_hit(&frame, 275.0, 175.0), Some("@overlay:0"), "浮层空白承接点击，不穿透下层");
        assert_ne!(top_hit(&frame, 5.0, 5.0), Some("@overlay:0"), "浮层外不受它拦截");
    }

    #[tokio::test]
    async fn click_completes_only_when_released_over_the_same_control() {
        let mut bench = Bench::new(200.0, 120.0).await;
        bench.draw(|ui| ui.button("go", "启动"));

        let events = bench.click_and_collect("go").await;
        assert_eq!(events, vec![UiEvent::Click { id: "go".into() }]);

        bench.event(click("go")[0].clone()).await;
        assert!(bench.event(click("other")[1].clone()).await.is_empty(), "抬起不在按下控件上不算点击");
    }

    #[tokio::test]
    async fn typing_edits_the_value_and_the_next_frame_shows_it_with_a_caret() {
        let mut bench = Bench::new(240.0, 120.0).await;
        bench.draw(|ui| ui.text_input("host", "", "127.0.0.1"));

        let events = bench
            .event(FrameInput::PointerDown { x: 20.0, y: 10.0, button: MouseButton::Left, hit: Some("host".into()) })
            .await;
        assert!(events.iter().any(|event| matches!(event, UiEvent::Focus { id, focused: true } if id == "host")));

        let events = bench.event(typed("a")).await;
        assert_eq!(events, vec![UiEvent::Text { id: "host".into(), value: "a".into() }]);
        bench.set_value("host", "a");

        let frame = bench.draw(|ui| ui.text_input("host", "a", "127.0.0.1"));
        assert!(texts(&frame).iter().any(|text| text == "a"), "重渲染显示新值");
        assert!(frame.ime.is_some(), "聚焦输入框后声明输入法光标");

        let events = bench.event(key(NamedKey::Backspace)).await;
        assert_eq!(events, vec![UiEvent::Text { id: "host".into(), value: String::new() }]);
    }

    #[tokio::test]
    async fn text_area_breaks_on_enter_and_moves_by_rows() {
        let mut bench = Bench::new(120.0, 200.0).await;
        let frame = bench.draw(|ui| ui.text_area("body", "line1\nline2", "写点什么", 60.0));
        assert_eq!(texts(&frame), vec!["line1".to_string(), "line2".to_string()], "显式换行各占一行");
        assert!(has_hit(&frame, "body"));

        let events = bench
            .event(FrameInput::PointerDown { x: 100.0, y: 30.0, button: MouseButton::Left, hit: Some("body".into()) })
            .await;
        assert!(events.iter().any(|event| matches!(event, UiEvent::Focus { id, focused: true } if id == "body")));

        // 多行的回车是插入换行，不是单行的「提交」
        let events = bench.event(key(NamedKey::Enter)).await;
        assert_eq!(events, vec![UiEvent::Text { id: "body".into(), value: "line1\nline2\n".into() }]);

        bench.set_value("body", "line1\nline2\n");
        let frame = bench.draw(|ui| ui.text_area("body", "line1\nline2\n", "", 60.0));
        assert!(frame.ime.is_some(), "聚焦的多行框声明输入法光标");

        // 光标在末尾空行：上键回到上一行的同一横向位置
        let events = bench.event(key(NamedKey::ArrowUp)).await;
        assert!(events.is_empty(), "上下键只挪光标");
        let events = bench.event(typed("X")).await;
        assert_eq!(events, vec![UiEvent::Text { id: "body".into(), value: "line1\nXline2\n".into() }]);
    }

    #[tokio::test]
    async fn submit_text_area_sends_on_enter_and_breaks_on_shift_enter() {
        let mut bench = Bench::new(200.0, 160.0).await;
        bench.draw(|ui| ui.text_area_submit("draft", "hi", "输入问题", 48.0));
        bench
            .event(FrameInput::PointerDown { x: 190.0, y: 20.0, button: MouseButton::Left, hit: Some("draft".into()) })
            .await;

        let shift = Modifiers { shift: true, ..Modifiers::default() };
        let events = bench
            .event(FrameInput::Key {
                key: Key::Named { name: NamedKey::Enter },
                action: KeyAction::Press,
                modifiers: shift,
                text: None,
            })
            .await;
        assert_eq!(events, vec![UiEvent::Text { id: "draft".into(), value: "hi\n".into() }], "Shift+回车换行");

        let events = bench.event(key(NamedKey::Enter)).await;
        assert_eq!(events, vec![UiEvent::Submit { id: "draft".into() }], "回车提交不插换行");
    }

    #[tokio::test]
    async fn tab_moves_focus_between_inputs() {
        let mut bench = Bench::new(240.0, 160.0).await;
        bench.draw(|ui| {
                ui.column(8.0, |c| {
                    c.text_input("first", "a", "");
                    c.text_input("second", "b", "");
                });
            })
            ;
        bench
            .event(FrameInput::PointerDown { x: 20.0, y: 10.0, button: MouseButton::Left, hit: Some("first".into()) })
            .await;

        let events = bench.event(key(NamedKey::Tab)).await;
        assert_eq!(
            events,
            vec![
                UiEvent::Focus { id: "first".into(), focused: false },
                UiEvent::Focus { id: "second".into(), focused: true },
            ]
        );

        let shift = Modifiers { shift: true, ..Modifiers::default() };
        let events = bench
            .event(FrameInput::Key {
                key: Key::Named { name: NamedKey::Tab },
                action: KeyAction::Press,
                modifiers: shift,
                text: None,
            })
            .await;
        assert_eq!(
            events,
            vec![
                UiEvent::Focus { id: "second".into(), focused: false },
                UiEvent::Focus { id: "first".into(), focused: true },
            ]
        );
    }

    #[tokio::test]
    async fn ime_composition_is_drawn_as_preedit_and_only_commits_on_commit() {
        let mut bench = Bench::new(240.0, 120.0).await;
        bench.draw(|ui| ui.text_input("host", "", ""));
        bench
            .event(FrameInput::PointerDown { x: 20.0, y: 10.0, button: MouseButton::Left, hit: Some("host".into()) })
            .await;

        let events = bench
            .event(FrameInput::Text { text: "zhong".into(), composing: true, caret: Some(5), candidates: None })
            .await;
        assert!(events.is_empty(), "组合串不进入值");
        let frame = bench.draw(|ui| ui.text_input("host", "", ""));
        assert!(texts(&frame).iter().any(|text| text == "zhong"), "组合串画在输入框里");

        let events = bench
            .event(FrameInput::Text { text: "中".into(), composing: false, caret: None, candidates: None })
            .await;
        assert_eq!(events, vec![UiEvent::Text { id: "host".into(), value: "中".into() }]);
    }

    #[tokio::test]
    async fn select_expands_inline_and_reports_the_chosen_option() {
        let mut bench = Bench::new(240.0, 200.0).await;
        let options = vec!["hf".to_string(), "hf-mirror".to_string()];
        let first = options.clone();
        bench.draw(move |ui| ui.select("mirror", first.clone(), 0));
        assert!(has_hit(&bench.frames.last().unwrap().clone(), "mirror"));

        let events = bench.click_and_collect("mirror").await;
        assert!(
            events.iter().all(|event| matches!(event, UiEvent::Focus { .. })),
            "展开由控件层自己处理，只上报聚焦：{events:?}"
        );

        let second = options.clone();
        let frame = bench.draw(move |ui| ui.select("mirror", second.clone(), 0));
        assert!(has_hit(&frame, "mirror::option:1"), "展开后就地列出选项");

        let events = bench.click_and_collect("mirror::option:1").await;
        assert_eq!(events, vec![UiEvent::Select { id: "mirror".into(), index: 1 }]);
    }

    #[tokio::test]
    async fn select_overlay_floats_over_content_without_moving_it() {
        let mut bench = Bench::new(240.0, 200.0).await;
        let options = vec!["hf".to_string(), "hf-mirror".to_string()];
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.column(6.0, |c| {
                c.select_overlay("mirror", options.clone(), 0);
                c.button("below", "下面");
            });
        };
        let closed = bench.draw(build);
        let y_closed = hit_top(&closed, "below").expect("下方按钮有命中");
        assert!(!has_hit(&closed, "mirror::option:1"), "未展开时没有选项行");

        bench.click_and_collect("mirror").await;
        let open = bench.draw(build);
        assert_eq!(hit_top(&open, "below"), Some(y_closed), "展开不撑开布局，下方内容不跳动");
        assert!(has_hit(&open, "mirror::option:1"), "选项以浮层出现");
        assert!(
            hit_order(&open, "mirror::option:0") > hit_order(&open, "below"),
            "浮层命中声明在主内容之后，压住下方内容"
        );

        let events = bench.click_and_collect("mirror::option:1").await;
        assert_eq!(events, vec![UiEvent::Select { id: "mirror".into(), index: 1 }]);
    }

    #[tokio::test]
    async fn select_overlay_inside_an_overlay_expands_inline_instead_of_vanishing() {
        let mut bench = Bench::new(240.0, 200.0).await;
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.overlay(Rect::new(20.0, 20.0, 200.0, 140.0), |o| {
                o.column(6.0, |c| {
                    c.select_overlay("inner", vec!["一".to_string(), "二".to_string()], 0);
                    c.button("ok", "确定");
                });
            });
        };
        bench.draw(build);
        bench.click_and_collect("inner").await;
        let frame = bench.draw(build);
        assert!(has_hit(&frame, "inner::option:1"), "浮层里的下拉就地展开，不回落成收不到的浮层");

        let events = bench.click_and_collect("inner::option:1").await;
        assert_eq!(events, vec![UiEvent::Select { id: "inner".into(), index: 1 }]);
    }

    #[tokio::test]
    async fn select_overlay_menu_scrolls_itself_without_blocking_the_page() {
        let mut bench = Bench::new(240.0, 200.0).await;
        let options: Vec<String> = (0..30).map(|index| format!("选项{index}")).collect();
        let build = {
            let options = options.clone();
            move |ui: &mut build::Ui<'_, '_>| {
                ui.scroll("page", 6.0, |s| {
                    s.select_overlay("mirror", options.clone(), 0);
                    for index in 0..12 {
                        s.button(format!("row{index}"), format!("行{index}"));
                    }
                });
            }
        };
        bench.draw(&build);
        bench.click_and_collect("mirror").await;
        let frame = bench.draw(&build);
        assert!(!has_hit(&frame, "mirror::option:29"), "长列表按菜单高度截住");
        let row = frame.hits.iter().find(|hit| hit.id == "mirror::option:5").cloned().expect("第五行有命中");

        let events = bench
            .event(FrameInput::Wheel { x: row.x + 8.0, y: row.y + row.h / 2.0, delta_x: 0.0, delta_y: 100.0, hit: None })
            .await;
        assert!(
            matches!(events.as_slice(), [UiEvent::Scroll { id, .. }] if id == "mirror::menu"),
            "滚轮落在菜单上只滚菜单：{events:?}"
        );
        let frame = bench.draw(&build);
        assert!(!has_hit(&frame, "mirror::option:0"), "菜单自身滚走了首行");
        assert!(has_hit(&frame, "mirror::option:8"), "滚出的下一段可见");

        // 键盘也要能把高亮行滚进视口，否则选到不可见的行
        for _ in 0..12 {
            bench.event(key(NamedKey::ArrowDown)).await;
        }
        let frame = bench.draw(&build);
        assert!(has_hit(&frame, "mirror::option:11"), "键盘移到第 12 项时菜单跟到该行");

        let events = bench
            .event(FrameInput::Wheel { x: 60.0, y: 10.0, delta_x: 0.0, delta_y: 100.0, hit: None })
            .await;
        assert!(
            matches!(events.as_slice(), [UiEvent::Scroll { id, .. }] if id == "page"),
            "菜单之外页面照常滚动，不把整面滚轮吞掉：{events:?}"
        );
    }

    #[tokio::test]
    async fn card_with_grab_cursor_reports_drag_instead_of_click() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.card_with_cursor("job", false, HitCursor::Grab, |c| {
                c.text("任务", TextRole::Label);
            });
        };
        let frame = bench.draw(build);
        let row = frame.hits.iter().find(|hit| hit.id == "job").cloned().expect("卡片有命中");
        let (x, y) = (row.x + 10.0, row.y + row.h / 2.0);
        bench.event(FrameInput::PointerDown { x, y, button: MouseButton::Left, hit: Some("job".into()) }).await;
        let events = bench.event(FrameInput::PointerMove { x: x + 40.0, y, hit: None }).await;
        assert_eq!(
            events,
            vec![UiEvent::DragStart { id: "job".into() }, UiEvent::Drag { id: "job".into(), dx: 40.0, dy: 0.0 }],
            "声明拖动光标的卡片按下后进入拖拽"
        );
        let events = bench
            .event(FrameInput::PointerUp { x: x + 40.0, y, button: MouseButton::Left, hit: None })
            .await;
        assert_eq!(events, vec![UiEvent::DragEnd { id: "job".into(), dx: 40.0, dy: 0.0 }], "抬起只收尾，不再算点击");
    }

    #[tokio::test]
    async fn checkbox_click_and_space_both_toggle() {
        let mut bench = Bench::new(240.0, 120.0).await;
        bench.draw(|ui| ui.checkbox("auto", false, "自动启动"));
        let events = bench.click_and_collect("auto").await;
        assert_eq!(
            events,
            vec![UiEvent::Focus { id: "auto".into(), focused: true }, UiEvent::Click { id: "auto".into() }]
        );

        let events = bench.event(key(NamedKey::Space)).await;
        assert_eq!(events, vec![UiEvent::Click { id: "auto".into() }], "聚焦后空格也能切换");
    }

    #[tokio::test]
    async fn wheel_scrolls_content_out_of_the_viewport() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.scroll("list", 4.0, |s| {
                for index in 0..6 {
                    s.button(format!("row{index}"), format!("行{index}"));
                }
            });
        };
        let frame = bench.draw(build);
        assert!(has_hit(&frame, "row0"), "起始位置第一行完整可见");

        bench
            .event(FrameInput::Wheel { x: 100.0, y: 60.0, delta_x: 0.0, delta_y: 100.0, hit: None })
            .await;
        let frame = bench.draw(build);
        assert!(!has_hit(&frame, "row0"), "滚出视口的行不再可命中");
        assert!(has_hit(&frame, "row5"), "滚到底后最后一行可见");
    }

    #[tokio::test]
    async fn layout_misses_are_filled_within_the_same_draw() {
        let mut bench = Bench::new(200.0, 160.0).await;
        let before = bench.frames.len();
        let frame = bench.draw(|ui| {
            ui.row(0.0, |r| {
                r.chip("abcdef", ColorToken::Accent);
                r.chip("尾巴", ColorToken::Accent);
            });
        });
        assert!(bench.measures > 0, "缺项当场量算");
        assert!(texts(&frame).iter().any(|text| text == "尾巴"), "补齐后在同一拍里画出");
        assert_eq!(bench.frames.len(), before + 1, "一次 draw 只产出一帧");
    }

    #[tokio::test]
    async fn measured_text_is_cached_across_draws() {
        let mut bench = Bench::new(200.0, 160.0).await;
        bench.draw(|ui| ui.text("中文说明", TextRole::Label));
        assert!(bench.measures > 0, "首帧要量一次");
        bench.draw(|ui| ui.text("中文说明", TextRole::Label));
        assert_eq!(bench.measures, 0, "同文字不再量算");
    }

    /// 逐字字宽与排版宽度无关：拖动改宽不得重新登记量算。
    #[tokio::test]
    async fn resizing_wrapped_text_queues_no_measurements() {
        let mut bench = Bench::new(260.0, 200.0).await;
        let lines: Vec<String> = (0..120)
            .map(|index| format!("[{index:04}] 普通输出行，包含中英文混排 abc 123 与足够触发换行的说明文字"))
            .collect();
        let build = move |ui: &mut build::Ui<'_, '_>| {
            ui.scroll_sized("logs", 180.0, 2.0, false, |list| {
                for line in &lines {
                    list.text_styled(line, TextStyle::new(TextRole::Caption).wrap());
                }
            });
        };
        bench.draw(build.clone());
        assert!(bench.measures > 0, "首帧应量算");

        for width in [260.0_f32, 259.0, 258.0, 200.0, 320.0] {
            bench.resize(width, 200.0);
            bench.draw(build.clone());
            assert_eq!(bench.measures, 0, "改宽后不得再登记量算");
        }
    }

    #[tokio::test]
    async fn row_gives_remaining_width_to_the_filling_child() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let frame = bench.draw(|ui| {
                ui.row(8.0, |r| {
                    r.text("很长的模型路径", TextRole::Label);
                    r.ghost_button("pick", "选择…");
                });
            })
            ;
        let button = frame.hits.iter().find(|hit| hit.id == "pick").expect("按钮应有命中区");
        assert!(button.x > 100.0, "收缩钮被推到行尾：{button:?}");
        assert!((button.x + button.w - 200.0).abs() < 1.0, "按钮贴右缘：{button:?}");
    }

    #[tokio::test]
    async fn clipboard_paste_and_select_all_clear_edit_the_value() {
        let mut bench = Bench::new(240.0, 120.0).await;
        bench.draw(|ui| ui.text_input("host", "abc", ""));
        bench.set_value("host", "abc");
        bench
            .event(FrameInput::PointerDown { x: 20.0, y: 10.0, button: MouseButton::Left, hit: Some("host".into()) })
            .await;

        // Ctrl+A 全选后 Backspace 清空
        let control = Modifiers { control: true, ..Modifiers::default() };
        bench
            .event(FrameInput::Key {
                key: Key::Character { text: "a".into() },
                action: KeyAction::Press,
                modifiers: control,
                text: None,
            })
            .await;
        let events = bench.event(key(NamedKey::Backspace)).await;
        assert_eq!(events, vec![UiEvent::Text { id: "host".into(), value: String::new() }]);
        bench.set_value("host", "");

        // Ctrl+V 粘贴：值从剪贴板进入
        *bench.clipboard.lock().unwrap() = "粘贴".into();
        let events = bench
            .event(FrameInput::Key {
                key: Key::Character { text: "v".into() },
                action: KeyAction::Press,
                modifiers: control,
                text: None,
            })
            .await;
        assert_eq!(events, vec![UiEvent::Text { id: "host".into(), value: "粘贴".into() }]);
    }

    #[tokio::test]
    async fn wheel_at_the_followed_end_keeps_the_bottom() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.scroll_sized("logs", 60.0, 4.0, true, |s| {
                for index in 0..4 {
                    s.button(format!("row{index}"), format!("行{index}"));
                }
            });
        };
        bench.draw(build);
        let events = bench
            .event(FrameInput::Wheel { x: 100.0, y: 60.0, delta_x: 0.0, delta_y: 2.0, hit: None })
            .await;
        assert!(events.is_empty(), "已在终点时继续向下滚不产生偏移变化：{events:?}");
        let frame = bench.draw(build);
        assert!(has_hit(&frame, "row3"), "贴底不被块吸附拉回");
    }

    #[tokio::test]
    async fn right_click_reports_the_hit_without_taking_focus() {
        let mut bench = Bench::new(240.0, 120.0).await;
        bench.draw(|ui| ui.text_input("host", "abc", ""));
        let events = bench
            .event(FrameInput::PointerDown {
                x: 20.0,
                y: 10.0,
                button: MouseButton::Right,
                hit: Some("host".into()),
            })
            .await;
        assert_eq!(events, vec![UiEvent::RightClick { id: "host".into() }]);
        let events = bench.event(key(NamedKey::Backspace)).await;
        assert!(events.is_empty(), "右键不取焦点");
    }

    #[tokio::test]
    async fn password_input_draws_masks_instead_of_the_value() {
        let mut bench = Bench::new(240.0, 120.0).await;
        let frame = bench.draw(|ui| ui.text_input_password("secret", "hunter2", ""));
        let painted = texts(&frame);
        assert!(!painted.iter().any(|text| text == "hunter2"), "值不得出现在绘制指令里");
        assert!(painted.iter().any(|text| text.contains('•')));
    }

    #[tokio::test]
    async fn card_lets_inner_controls_take_the_hit() {
        let mut bench = Bench::new(240.0, 160.0).await;
        let frame = bench.draw(|ui| {
                ui.card("row", false, |body| body.icon_button("inner", Icon::Copy));
            })
            ;
        let top = frame.hits.last().expect("应有命中区");
        assert_eq!(top.id, "inner", "卡片命中先登记，子控件压在上面");
    }

    #[tokio::test]
    async fn scrollbar_drag_moves_the_offset() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.scroll("list", 4.0, |s| {
                for index in 0..8 {
                    s.button(format!("row{index}"), format!("行{index}"));
                }
            });
        };
        let frame = bench.draw(build);
        assert!(frame.hits.iter().any(|hit| hit.id == "list::bar"), "内容超一屏时给滚动条命中区");

        let events = bench
            .event(FrameInput::PointerDown {
                x: 198.0,
                y: 60.0,
                button: MouseButton::Left,
                hit: Some("list::bar".into()),
            })
            .await;
        let UiEvent::Scroll { offset, max_offset, .. } = &events[0] else {
            panic!("按下滚动条应回滚动位置：{events:?}");
        };
        assert!(*offset > 0.0 && *offset < *max_offset, "落在轨道中部：{offset}/{max_offset}");

        let events = bench
            .event(FrameInput::PointerMove { x: 198.0, y: 400.0, hit: None })
            .await;
        let UiEvent::Scroll { offset, max_offset, .. } = &events[0] else {
            panic!("拖动滚动条应回滚动位置：{events:?}");
        };
        assert!((*offset - *max_offset).abs() < 0.5, "拖到底即最大偏移：{offset}/{max_offset}");

        bench
            .event(FrameInput::PointerUp { x: 198.0, y: 400.0, button: MouseButton::Left, hit: None })
            .await;
        let events = bench
            .event(FrameInput::PointerMove { x: 198.0, y: 60.0, hit: None })
            .await;
        assert!(events.is_empty(), "抬起后不再按拖动处理");
    }

    #[tokio::test]
    async fn wheel_reaches_panes_and_a_fixed_log_area() {
        let mut bench = Bench::new(400.0, 600.0).await;
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.column(8.0, |c| {
                c.pad(12.0, 10.0, |p| p.row(8.0, |r| r.button("start", "启动")));
                c.row_fill(10.0, |row| {
                    row.scroll("left", 6.0, |s| {
                        for index in 0..10 {
                            s.button(format!("l{index}"), "模型");
                        }
                    });
                    row.scroll("right", 8.0, |s| {
                        for index in 0..30 {
                            s.button(format!("r{index}"), "参数");
                        }
                    });
                });
                c.scroll_sized("logs", 220.0, 2.0, true, |s| {
                    for index in 0..50 {
                        s.text(format!("log{index}"), TextRole::Caption);
                    }
                });
            });
        };
        bench.draw(build);

        // 左栏（x 在面板左半）
        let events = bench
            .event(FrameInput::Wheel { x: 100.0, y: 300.0, delta_x: 0.0, delta_y: 40.0, hit: None })
            .await;
        assert!(
            matches!(events.first(), Some(UiEvent::Scroll { id, .. }) if id == "left"),
            "左栏滚动应命中：{events:?}"
        );

        // 右侧参数栏
        let events = bench
            .event(FrameInput::Wheel { x: 300.0, y: 300.0, delta_x: 0.0, delta_y: 40.0, hit: None })
            .await;
        assert!(
            matches!(events.first(), Some(UiEvent::Scroll { id, .. }) if id == "right"),
            "右栏滚动应命中：{events:?}"
        );

        // 底部日志区（固定高度，贴底）
        let events = bench
            .event(FrameInput::Wheel { x: 200.0, y: 580.0, delta_x: 0.0, delta_y: -40.0, hit: None })
            .await;
        assert!(
            matches!(events.first(), Some(UiEvent::Scroll { id, .. }) if id == "logs"),
            "日志区滚动应命中：{events:?}"
        );
    }

    /// 没改画面内容的重复出帧不该再提交：宿主每收一帧都要重投影并整窗重绘，
    /// 指针移动这类高频输入会把宿主拖进重绘风暴。
    #[tokio::test]
    async fn duplicate_control_ids_are_rejected_before_drawing() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let before = bench.frames.len();
        let error = bench
            .try_draw(|ui| {
                ui.button("same", "一");
                ui.button("same", "二");
            })
            .unwrap_err();
        assert!(error.message.contains("重复"), "{}", error.message);
        assert_eq!(bench.frames.len(), before, "非法帧不交付");
    }

    #[tokio::test]
    async fn enter_submits_the_focused_input() {
        let mut bench = Bench::new(240.0, 120.0).await;
        bench.draw(|ui| ui.text_input("q", "模型", ""));
        bench.set_value("q", "模型");
        bench
            .event(FrameInput::PointerDown { x: 20.0, y: 10.0, button: MouseButton::Left, hit: Some("q".into()) })
            .await;
        let events = bench.event(key(NamedKey::Enter)).await;
        assert_eq!(events, vec![UiEvent::Submit { id: "q".into() }], "回车只报提交，不改值");
    }

    #[tokio::test]
    async fn wheel_reports_the_scroll_offset_of_the_container() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.scroll("list", 4.0, |s| {
                for index in 0..6 {
                    s.button(format!("row{index}"), format!("行{index}"));
                }
            });
        };
        bench.draw(build);
        let events = bench
            .event(FrameInput::Wheel { x: 100.0, y: 60.0, delta_x: 0.0, delta_y: 80.0, hit: None })
            .await;
        let UiEvent::Scroll { id, offset, max_offset } = &events[0] else {
            panic!("滚轮应上报滚动位置：{events:?}");
        };
        assert_eq!(id, "list");
        assert!(*offset > 0.0 && *max_offset > 0.0);
    }

    /// 大块列表（卡片高过一格滚轮）也必须跟着滚轮走：偏移按像素累加，不吸附到块边界。
    #[tokio::test]
    async fn wheel_moves_a_list_of_tall_cards() {
        let mut bench = Bench::new(240.0, 200.0).await;
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.scroll("cards", 10.0, |s| {
                for index in 0..8 {
                    s.card(format!("c{index}"), false, |card| {
                        card.text(format!("模型 {index}"), TextRole::Label);
                    });
                }
            });
        };
        bench.draw(build);
        let events = bench
            .event(FrameInput::Wheel { x: 120.0, y: 100.0, delta_x: 0.0, delta_y: 40.0, hit: None })
            .await;
        let Some(UiEvent::Scroll { offset, max_offset, .. }) = events.first() else {
            panic!("一格滚轮就要动：{events:?}");
        };
        assert!((*offset - 40.0).abs() < 0.5, "偏移按像素累加，实际 {offset}");
        assert!(*max_offset > *offset);
    }

    #[tokio::test]
    async fn sized_scroll_follows_the_end_when_new_rows_arrive() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.scroll_sized("logs", 60.0, 4.0, true, |s| {
                for index in 0..4 {
                    s.button(format!("row{index}"), format!("行{index}"));
                }
            });
        };
        let frame = bench.draw(build);
        assert!(!has_hit(&frame, "row0"), "贴底跟随首帧即停在终点");
        assert!(has_hit(&frame, "row3"), "最新一行可见");
    }

    #[tokio::test]
    async fn markdown_is_parsed_once_and_painted_in_the_frame() {
        let mut bench = Bench::new(240.0, 160.0).await;
        let frame = bench.draw(|ui| ui.markdown("# 标题"));
        assert!(frame.commands.iter().any(|command| matches!(
            command,
            DrawCommand::Text { content, .. } if content == "正文"
        )));
        bench.draw(|ui| ui.markdown("# 标题"));
        assert_eq!(bench.parses, 0, "同内容只解析一次");
    }

    #[tokio::test]
    async fn sized_column_keeps_its_width_beside_a_filling_one() {
        let mut bench = Bench::new(400.0, 160.0).await;
        let frame = bench.draw(|ui| {
            ui.row(8.0, |row| {
                row.column_sized(120.0, 4.0, |left| left.card("sized", false, |body| body.text("边栏", TextRole::Label)));
                row.column(4.0, |right| right.card("fill", false, |body| body.text("主区", TextRole::Label)));
            });
        });
        let left = frame.hits.iter().find(|hit| hit.id == "sized").expect("定宽边栏应可见");
        let right = frame.hits.iter().find(|hit| hit.id == "fill").expect("撑满主区应可见");
        assert_eq!((left.x, left.w), (0.0, 120.0), "定宽栏不被行宽拉伸：{left:?}");
        assert_eq!(right.x, 128.0, "主区从定宽栏 + 间距处起排：{right:?}");
        assert_eq!(right.w, 272.0, "主区吃掉剩余宽度：{right:?}");
    }

    #[tokio::test]
    async fn fill_row_gives_a_sized_scroll_the_whole_row_height() {
        let mut bench = Bench::new(400.0, 200.0).await;
        let frame = bench.draw(|ui| {
                ui.row_fill(8.0, |row| {
                    row.scroll("left", 4.0, |s| {
                        for index in 0..8 {
                            s.button(format!("l{index}"), "左栏");
                        }
                    });
                    row.scroll("right", 4.0, |s| s.button("r0", "右栏"));
                });
            })
            ;
        let left = frame.hits.iter().find(|hit| hit.id == "l0").expect("左栏应有可见行");
        let right = frame.hits.iter().find(|hit| hit.id == "r0").expect("右栏应有可见行");
        assert!(left.x < 5.0 && right.x > 190.0, "两栏各占一半宽度：{left:?} / {right:?}");
        assert!(left.y < 100.0, "滚动区拿到整行高度，内容从顶部落位：{left:?}");
    }

    #[tokio::test]
    async fn badge_progress_and_icon_button_declare_their_hits() {
        let mut bench = Bench::new(240.0, 160.0).await;
        let frame = bench.draw(|ui| {
                ui.column(6.0, |c| {
                    c.chip("3 个", atelyx_plugin_protocol::paint::ColorToken::Accent);
                    c.progress(0.5);
                    c.icon_button("copy", Icon::Copy);
                });
            })
            ;
        assert!(has_hit(&frame, "copy"));
        assert!(texts(&frame).iter().any(|text| text == "3 个"));
    }

    #[tokio::test]
    async fn double_click_selects_the_input_and_reports_its_own_event() {
        let mut bench = Bench::new(240.0, 120.0).await;
        bench.draw(|ui| ui.text_input("host", "abc", ""));
        bench.set_value("host", "abc");

        let events = bench
            .event(FrameInput::DoubleClick { x: 20.0, y: 10.0, button: MouseButton::Left, hit: Some("host".into()) })
            .await;
        assert!(events.iter().any(|event| matches!(event, UiEvent::Focus { id, focused: true } if id == "host")));
        assert_eq!(events.last(), Some(&UiEvent::DoubleClick { id: "host".into() }));

        let events = bench.event(key(NamedKey::Backspace)).await;
        assert_eq!(events, vec![UiEvent::Text { id: "host".into(), value: String::new() }], "双击选中整个值");

        let events = bench
            .event(FrameInput::DoubleClick { x: 20.0, y: 10.0, button: MouseButton::Right, hit: Some("host".into()) })
            .await;
        assert_eq!(events, vec![UiEvent::RightClick { id: "host".into() }], "右键双击不按左键双击处理");
    }

    #[tokio::test]
    async fn canvas_draws_text_and_routes_sub_area_clicks_and_hover() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.canvas(60.0, |c| {
                let area = c.area();
                let fill = if c.hovered("cell") { ColorToken::Accent } else { ColorToken::Surface };
                c.draw(DrawCommand::Rect {
                    x: area.x,
                    y: area.y,
                    w: area.w,
                    h: area.h,
                    fill: Some(PaintColor::Token { name: fill }),
                    stroke: None,
                    stroke_width: None,
                    corner_radius: None,
                    shadow: None,
                });
                c.text("日", area.x + 4.0, area.y + 4.0, 12.0, PaintColor::Token { name: ColorToken::Text });
                c.hit("cell", Rect::new(area.x, area.y, 40.0, 40.0), HitCursor::Pointer);
            });
        };
        let frame = bench.draw(build);
        assert!(has_hit(&frame, "cell"));
        assert!(texts(&frame).iter().any(|text| text == "日"));

        let events = bench.click_and_collect("cell").await;
        assert_eq!(events, vec![UiEvent::Click { id: "cell".into() }]);

        bench
            .event(FrameInput::PointerMove { x: 5.0, y: 5.0, hit: Some("cell".into()) })
            .await;
        let frame = bench.draw(build);
        assert!(frame.commands.iter().any(|command| matches!(
            command,
            DrawCommand::Rect { fill: Some(PaintColor::Token { name: ColorToken::Accent }), .. }
        )), "悬停态反映在自绘外观里");
    }

    #[tokio::test]
    async fn custom_sub_area_drag_reports_deltas_and_suppresses_click() {
        let mut bench = Bench::new(200.0, 120.0).await;
        bench.draw(|ui| {
                ui.canvas(40.0, |c| {
                    let area = c.area();
                    c.hit("strip", Rect::new(area.x, area.y, area.w, area.h), HitCursor::Grab);
                });
            })
            ;
        let down = FrameInput::PointerDown { x: 20.0, y: 10.0, button: MouseButton::Left, hit: Some("strip".into()) };
        assert!(bench.event(down.clone()).await.is_empty(), "按下不起拖");

        let events = bench
            .event(FrameInput::PointerMove { x: 22.0, y: 10.0, hit: Some("strip".into()) })
            .await;
        assert!(events.is_empty(), "位移未过阈值仍按点击解释：{events:?}");

        let events = bench
            .event(FrameInput::PointerMove { x: 60.0, y: 10.0, hit: None })
            .await;
        assert_eq!(
            events,
            vec![
                UiEvent::DragStart { id: "strip".into() },
                UiEvent::Drag { id: "strip".into(), dx: 40.0, dy: 0.0 },
            ],
            "拖出子区也继续上报累计位移"
        );

        let events = bench
            .event(FrameInput::PointerUp { x: 60.0, y: 14.0, button: MouseButton::Left, hit: None })
            .await;
        assert_eq!(
            events,
            vec![UiEvent::DragEnd { id: "strip".into(), dx: 40.0, dy: 4.0 }],
            "起拖后的抬起只报结束，不再算点击"
        );

        assert!(bench.event(down).await.is_empty());
        assert!(bench
            .event(FrameInput::PointerMove { x: 23.0, y: 10.0, hit: Some("strip".into()) })
            .await
            .is_empty());
        let events = bench
            .event(FrameInput::PointerUp { x: 23.0, y: 10.0, button: MouseButton::Left, hit: Some("strip".into()) })
            .await;
        assert_eq!(events, vec![UiEvent::Click { id: "strip".into() }], "未过阈值仍是点击");
    }

    #[tokio::test]
    async fn pointer_sub_area_jitter_stays_a_click() {
        let mut bench = Bench::new(200.0, 120.0).await;
        bench.draw(|ui| {
                ui.canvas(40.0, |c| {
                    let area = c.area();
                    c.hit("cell", Rect::new(area.x, area.y, area.w, area.h), HitCursor::Pointer);
                });
            })
            ;
        bench
            .event(FrameInput::PointerDown { x: 20.0, y: 10.0, button: MouseButton::Left, hit: Some("cell".into()) })
            .await;
        let events = bench
            .event(FrameInput::PointerMove { x: 26.0, y: 10.0, hit: Some("cell".into()) })
            .await;
        assert!(events.is_empty(), "非拖动光标不上报拖拽：{events:?}");
        let events = bench
            .event(FrameInput::PointerUp { x: 26.0, y: 10.0, button: MouseButton::Left, hit: Some("cell".into()) })
            .await;
        assert_eq!(events, vec![UiEvent::Click { id: "cell".into() }], "普通点选区的小抖动仍算点击");
    }

    #[tokio::test]
    async fn escape_cancels_a_started_drag_then_an_input_edit() {
        let mut bench = Bench::new(200.0, 120.0).await;
        bench.draw(|ui| {
                ui.canvas(40.0, |c| {
                    let area = c.area();
                    c.hit("strip", Rect::new(area.x, area.y, area.w, area.h), HitCursor::Grab);
                });
            })
            ;
        bench
            .event(FrameInput::PointerDown { x: 20.0, y: 10.0, button: MouseButton::Left, hit: Some("strip".into()) })
            .await;
        bench
            .event(FrameInput::PointerMove { x: 80.0, y: 10.0, hit: None })
            .await;

        let events = bench.event(key(NamedKey::Escape)).await;
        assert_eq!(events, vec![UiEvent::DragCancel { id: "strip".into() }]);
        let events = bench
            .event(FrameInput::PointerUp { x: 80.0, y: 10.0, button: MouseButton::Left, hit: None })
            .await;
        assert!(events.is_empty(), "取消后的抬起不再报拖拽：{events:?}");

        bench.draw(|ui| ui.text_input("q", "abc", ""));
        bench
            .event(FrameInput::PointerDown { x: 20.0, y: 10.0, button: MouseButton::Left, hit: Some("q".into()) })
            .await;
        let events = bench.event(key(NamedKey::Escape)).await;
        assert_eq!(
            events,
            vec![UiEvent::Cancel { id: "q".into() }, UiEvent::Focus { id: "q".into(), focused: false }],
            "Esc 先报取消再离焦，插件据此放弃草稿"
        );
    }

    #[tokio::test]
    async fn image_declares_a_tile_with_the_requested_fit() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let frame = bench
            .draw(|ui| ui.image_fit(ImageSource::Vault { path: "a.png".into() }, 80.0, ImageFit::Cover))
            ;
        assert!(frame.commands.iter().any(|command| matches!(
            command,
            DrawCommand::Image { fit: Some(ImageFit::Cover), w, h, clip, .. }
                if *w == 200.0
                    && *h == 80.0
                    && clip.is_some_and(|clip| clip.w == 200.0 && clip.h == 80.0)
        )), "贴片按整框声明、裁剪交给宿主：{:#?}", frame.commands);
    }

    #[tokio::test]
    async fn scrolled_image_tile_is_clipped_to_the_viewport() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let build = |ui: &mut build::Ui<'_, '_>| {
            ui.scroll("feed", 0.0, |s| {
                s.image_fit(ImageSource::Vault { path: "a.png".into() }, 200.0, ImageFit::Cover);
            });
        };
        bench.draw(build);
        bench
            .event(FrameInput::Wheel { x: 100.0, y: 60.0, delta_x: 0.0, delta_y: 400.0, hit: None })
            .await;
        let frame = bench.draw(build);
        let Some((y, clip)) = frame.commands.iter().find_map(|command| match command {
            DrawCommand::Image { y, clip, .. } => Some((*y, *clip)),
            _ => None,
        }) else {
            panic!("应有图片指令：{:#?}", frame.commands);
        };
        assert!(y < 0.0, "滚到底后贴片上移出视口顶：{y}");
        let clip = clip.expect("滚动区的图片带裁剪");
        assert_eq!((clip.y, clip.h), (0.0, 120.0), "裁剪取视口可见带，半露的图按边界切断");
    }

    #[tokio::test]
    async fn declared_fps_rides_on_every_frame() {
        let mut bench = Bench::new(200.0, 120.0).await;
        let frame = bench.draw(|ui| ui.text("静止", TextRole::Label));
        assert_eq!(frame.fps, None, "未声明即不推帧拍");
        bench.set_fps(Some(30));
        let frame = bench.draw(|ui| ui.text("播放中", TextRole::Label));
        assert_eq!(frame.fps, Some(30));
    }
}
