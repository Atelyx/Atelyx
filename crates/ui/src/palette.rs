//! 主题调色板与度量常量：深浅两套颜色 token、字号、圆角与布局尺寸。
//!
//! 单位约定：颜色用 sRGB 8bit/alpha；尺寸为 logical px；字号 / 圆角为固定档位。

use iced::{Color, Theme, theme::Palette};
use std::sync::atomic::{AtomicU8, Ordering};

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::from_rgb8(r, g, b)
}

const fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color::from_rgba8(r, g, b, a)
}

/// 界面主题档：随设置切换，渲染侧一律经函数取色（常量只在 token 表里出现）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

impl ThemeMode {
    /// 配置键（`global.json` 的 `theme`）。
    pub fn key(self) -> &'static str {
        match self {
            ThemeMode::Dark => "dark",
            ThemeMode::Light => "light",
        }
    }

    /// 解析配置值；未知值回落深色。
    pub fn parse(value: &str) -> Self {
        match value {
            "light" => ThemeMode::Light,
            _ => ThemeMode::Dark,
        }
    }
}

static THEME_MODE: AtomicU8 = AtomicU8::new(0);

/// 当前主题档。
pub fn theme_mode() -> ThemeMode {
    match THEME_MODE.load(Ordering::Relaxed) {
        1 => ThemeMode::Light,
        _ => ThemeMode::Dark,
    }
}

/// 切换主题档（进程单例；调用方负责重建界面主题与缓存）。
pub fn set_theme_mode(mode: ThemeMode) {
    THEME_MODE.store(
        match mode {
            ThemeMode::Dark => 0,
            ThemeMode::Light => 1,
        },
        Ordering::Relaxed,
    );
}

/// 一套主题的全部颜色角色。
struct Tokens {
    bg_sunken: Color,
    bg_primary: Color,
    bg_secondary: Color,
    bg_tertiary: Color,
    bg_overlay: Color,
    scrim: Color,
    scrim_strong: Color,
    text_primary: Color,
    text_secondary: Color,
    text_muted: Color,
    border_subtle: Color,
    border: Color,
    border_strong: Color,
    hover: Color,
    hover_lift: Color,
    input_placeholder: Color,
    accent: Color,
    accent_hover: Color,
    accent_fg: Color,
    accent_soft: Color,
    selection: Color,
    ref_highlight: Color,
    success: Color,
    warning: Color,
    danger: Color,
    success_soft: Color,
    warning_soft: Color,
    danger_soft: Color,
    mark_bg: Color,
    callout_note: Color,
    callout_info: Color,
    callout_tip: Color,
    callout_question: Color,
    callout_warning: Color,
    callout_danger: Color,
    callout_important: Color,
    callout_example: Color,
    callout_quote: Color,
    event_colors: [Color; 7],
    canvas_group_colors: [Color; 6],
    titlebar_icon: Color,
    titlebar_hover: Color,
    titlebar_close_hover: Color,
    shadow: Color,
}

/// 深色档：暖炭底 + 黄铜金强调。
const DARK: Tokens = Tokens {
    bg_sunken: rgb(0x0c, 0x0d, 0x10),
    bg_primary: rgb(0x13, 0x14, 0x18),
    bg_secondary: rgb(0x1b, 0x1e, 0x23),
    bg_tertiary: rgb(0x23, 0x27, 0x2e),
    bg_overlay: rgb(0x2a, 0x2e, 0x36),
    scrim: rgba(0, 0, 0, 0.6),
    scrim_strong: rgba(0, 0, 0, 0.85),
    text_primary: rgb(0xe0, 0xdd, 0xd6),
    text_secondary: rgb(0xab, 0xa9, 0xa2),
    text_muted: rgb(0x91, 0x8f, 0x88),
    border_subtle: rgb(0x25, 0x2a, 0x31),
    border: rgb(0x2e, 0x33, 0x3a),
    border_strong: rgb(0x38, 0x3d, 0x44),
    hover: rgb(0x23, 0x27, 0x2e),
    hover_lift: rgba(255, 255, 255, 0.06),
    input_placeholder: rgb(0x91, 0x8f, 0x88),
    accent: rgb(0xe0, 0xa9, 0x4e),
    accent_hover: rgb(0xf0, 0xbc, 0x66),
    accent_fg: rgb(0x14, 0x14, 0x14),
    accent_soft: rgba(0xe0, 0xa9, 0x4e, 0.14),
    selection: rgba(0xe0, 0xa9, 0x4e, 0.25),
    ref_highlight: rgba(0xe0, 0xa9, 0x4e, 0.22),
    success: rgb(0x5f, 0xbf, 0x8b),
    warning: rgb(0xef, 0xc7, 0x5e),
    danger: rgb(0xe8, 0x77, 0x6c),
    success_soft: rgba(0x5f, 0xbf, 0x8b, 0.14),
    warning_soft: rgba(0xef, 0xc7, 0x5e, 0.14),
    danger_soft: rgba(0xe8, 0x77, 0x6c, 0.14),
    mark_bg: rgba(255, 214, 71, 0.35),
    callout_note: rgb(0x44, 0x8a, 0xff),
    callout_info: rgb(0x00, 0xb0, 0xff),
    callout_tip: rgb(0x00, 0xb0, 0xa6),
    callout_question: rgb(0xeb, 0x98, 0x4e),
    callout_warning: rgb(0xff, 0x95, 0x00),
    callout_danger: rgb(0xff, 0x4d, 0x4d),
    callout_important: rgb(0xff, 0x66, 0x80),
    callout_example: rgb(0xa8, 0x55, 0xf7),
    callout_quote: rgb(0x80, 0x80, 0x80),
    event_colors: [
        rgb(0xe0, 0x6c, 0x75),
        rgb(0x61, 0xaf, 0xef),
        rgb(0x98, 0xc3, 0x79),
        rgb(0xe5, 0xc0, 0x7b),
        rgb(0xc6, 0x78, 0xdd),
        rgb(0x56, 0xb6, 0xc2),
        rgb(0xd1, 0x9a, 0x66),
    ],
    canvas_group_colors: [
        rgb(0x5f, 0xbf, 0x8b),
        rgb(0xe0, 0xa9, 0x4e),
        rgb(0xe8, 0x77, 0x6c),
        rgb(0x64, 0xa8, 0xf0),
        rgb(0xb0, 0x8c, 0xe0),
        rgb(0x64, 0xc8, 0xc8),
    ],
    titlebar_icon: rgb(0xab, 0xa9, 0xa2),
    titlebar_hover: rgba(255, 255, 255, 0.07),
    titlebar_close_hover: rgb(0xe8, 0x11, 0x23),
    shadow: rgba(0, 0, 0, 0.35),
};

/// 浅色档：暖纸白底 + 深黄铜金强调（不用纯白，正文近墨棕）。
const LIGHT: Tokens = Tokens {
    bg_sunken: rgb(0xe6, 0xe0, 0xd2),
    bg_primary: rgb(0xf4, 0xf0, 0xe7),
    bg_secondary: rgb(0xec, 0xe7, 0xdb),
    bg_tertiary: rgb(0xfb, 0xf8, 0xf1),
    bg_overlay: rgb(0xfe, 0xfc, 0xf7),
    scrim: rgba(36, 30, 22, 0.45),
    scrim_strong: rgba(26, 21, 15, 0.82),
    text_primary: rgb(0x2b, 0x27, 0x21),
    text_secondary: rgb(0x5f, 0x58, 0x4c),
    text_muted: rgb(0x71, 0x67, 0x54),
    border_subtle: rgb(0xe4, 0xde, 0xd0),
    border: rgb(0xd5, 0xcd, 0xbb),
    border_strong: rgb(0xbd, 0xb2, 0x9c),
    hover: rgba(43, 39, 33, 0.075),
    hover_lift: rgba(43, 39, 33, 0.05),
    input_placeholder: rgb(0x71, 0x67, 0x54),
    accent: rgb(0x8f, 0x62, 0x18),
    accent_hover: rgb(0x7a, 0x53, 0x12),
    accent_fg: rgb(0xff, 0xf7, 0xe8),
    accent_soft: rgba(0x8f, 0x62, 0x18, 0.13),
    selection: rgba(0x8f, 0x62, 0x18, 0.2),
    ref_highlight: rgba(0x8f, 0x62, 0x18, 0.18),
    success: rgb(0x2c, 0x7a, 0x52),
    warning: rgb(0xa8, 0x5b, 0x09),
    danger: rgb(0xb3, 0x3a, 0x2e),
    success_soft: rgba(0x2c, 0x7a, 0x52, 0.12),
    warning_soft: rgba(0xa8, 0x5b, 0x09, 0.12),
    danger_soft: rgba(0xb3, 0x3a, 0x2e, 0.1),
    mark_bg: rgba(236, 178, 32, 0.32),
    callout_note: rgb(0x2f, 0x5f, 0xc4),
    callout_info: rgb(0x0b, 0x6e, 0x96),
    callout_tip: rgb(0x0a, 0x6e, 0x5c),
    callout_question: rgb(0xa6, 0x5a, 0x14),
    callout_warning: rgb(0xa8, 0x5a, 0x00),
    callout_danger: rgb(0xb3, 0x3a, 0x30),
    callout_important: rgb(0xb8, 0x3a, 0x5b),
    callout_example: rgb(0x6e, 0x3c, 0xb2),
    callout_quote: rgb(0x6f, 0x67, 0x5c),
    event_colors: [
        rgb(0xc0, 0x52, 0x5c),
        rgb(0x3e, 0x7c, 0xb1),
        rgb(0x5b, 0x8c, 0x42),
        rgb(0xa8, 0x79, 0x2a),
        rgb(0x8a, 0x56, 0xad),
        rgb(0x2c, 0x87, 0x91),
        rgb(0x96, 0x70, 0x3f),
    ],
    canvas_group_colors: [
        rgb(0x2c, 0x7a, 0x52),
        rgb(0x96, 0x63, 0x1a),
        rgb(0xb5, 0x48, 0x3c),
        rgb(0x33, 0x68, 0x9f),
        rgb(0x7c, 0x55, 0xb0),
        rgb(0x2a, 0x83, 0x91),
    ],
    titlebar_icon: rgb(0x5f, 0x58, 0x4c),
    titlebar_hover: rgba(43, 39, 33, 0.07),
    titlebar_close_hover: rgb(0xc4, 0x2b, 0x1c),
    shadow: rgba(60, 48, 30, 0.16),
};

fn tokens() -> &'static Tokens {
    match theme_mode() {
        ThemeMode::Dark => &DARK,
        ThemeMode::Light => &LIGHT,
    }
}

// ===== 背景色阶（sunken < primary < secondary < tertiary < overlay）=====
/// 内陷区域底（输入框 / 分段控件）；浅色档为比面板更深的一档纸灰。
pub fn bg_sunken() -> Color {
    tokens().bg_sunken
}
/// 面板内容区。
pub fn bg_primary() -> Color {
    tokens().bg_primary
}
/// 面板头 / 工具条 / 标题栏。
pub fn bg_secondary() -> Color {
    tokens().bg_secondary
}
/// 内嵌卡片 / 激活布局 tab 底。
pub fn bg_tertiary() -> Color {
    tokens().bg_tertiary
}
/// 浮层背景。
pub fn bg_overlay() -> Color {
    tokens().bg_overlay
}

// ===== 遮罩 =====
/// 小控件衬底（图片按钮圆底等）。
pub fn scrim() -> Color {
    tokens().scrim
}
/// 灯箱全屏底。
pub fn scrim_strong() -> Color {
    tokens().scrim_strong
}

// ===== 文本 =====
/// 主文字。
pub fn text_primary() -> Color {
    tokens().text_primary
}
/// 次要文字。
pub fn text_secondary() -> Color {
    tokens().text_secondary
}
/// 弱化文字（占位 / 说明）。
pub fn text_muted() -> Color {
    tokens().text_muted
}

// ===== 边与交互态 =====
/// 最弱分隔线。
pub fn border_subtle() -> Color {
    tokens().border_subtle
}
/// 常规边框。
pub fn border() -> Color {
    tokens().border
}
/// 强边框。
pub fn border_strong() -> Color {
    tokens().border_strong
}
/// 悬停底色（浅色档为半透明压深，叠在任何底上都不跳色）。
pub fn hover() -> Color {
    tokens().hover
}
/// `bg_tertiary()` 卡片内的悬停叠色。
pub fn hover_lift() -> Color {
    tokens().hover_lift
}
/// 浮层与外嵌卡的落影环。
pub fn shadow() -> Color {
    tokens().shadow
}

// ===== 表单 =====
/// 输入框占位文字色。
pub fn input_placeholder() -> Color {
    tokens().input_placeholder
}

// ===== 强调（黄铜金）=====
/// 强调色（浅色档为深黄铜，纸上仍可读）。
pub fn accent() -> Color {
    tokens().accent
}
/// 强调悬停（深色档提亮、浅色档压深）。
pub fn accent_hover() -> Color {
    tokens().accent_hover
}
/// 强调底上的前景。
pub fn accent_fg() -> Color {
    tokens().accent_fg
}
/// 强调淡底（激活态底色）。
pub fn accent_soft() -> Color {
    tokens().accent_soft
}
/// 文本选区高亮（全应用唯一取值：输入框、编辑器与自绘选区共用）。
pub fn selection() -> Color {
    tokens().selection
}
/// `#` 引用标签底（比 `accent_soft` 更实）。
pub fn ref_highlight() -> Color {
    tokens().ref_highlight
}

// ===== 状态语义色 =====
/// 成功。
pub fn success() -> Color {
    tokens().success
}
/// 警告（琥珀，与强调金区分）。
pub fn warning() -> Color {
    tokens().warning
}
/// 危险 / 错误。
pub fn danger() -> Color {
    tokens().danger
}
/// 成功软底（提示块 / 徽标底）。
pub fn success_soft() -> Color {
    tokens().success_soft
}
/// 警告软底。
pub fn warning_soft() -> Color {
    tokens().warning_soft
}
/// 危险软底。
pub fn danger_soft() -> Color {
    tokens().danger_soft
}

// ===== Markdown 语义色 =====
/// 行内高亮底色（`==文字==`）。
pub fn mark_bg() -> Color {
    tokens().mark_bg
}
/// callout 强调色（按类型取，未知类型回落强调金）。
pub fn callout_note() -> Color {
    tokens().callout_note
}
pub fn callout_info() -> Color {
    tokens().callout_info
}
pub fn callout_tip() -> Color {
    tokens().callout_tip
}
pub fn callout_question() -> Color {
    tokens().callout_question
}
pub fn callout_warning() -> Color {
    tokens().callout_warning
}
pub fn callout_danger() -> Color {
    tokens().callout_danger
}
pub fn callout_important() -> Color {
    tokens().callout_important
}
pub fn callout_example() -> Color {
    tokens().callout_example
}
pub fn callout_quote() -> Color {
    tokens().callout_quote
}

// ===== 日程色板 =====
/// 日程标记 7 色循环（`CalendarItem.color` 存对应 hex，顺序即循环序）。
pub fn event_colors() -> &'static [Color; 7] {
    &tokens().event_colors
}

// ===== 画布分组色板 =====
/// 画布分组卡 6 色（`data.color` 存 "1".."6"，序即取值）。
pub fn canvas_group_colors() -> &'static [Color; 6] {
    &tokens().canvas_group_colors
}

// ===== 标题栏窗口控制 =====
/// 标题栏按钮图标色。
pub fn titlebar_icon() -> Color {
    tokens().titlebar_icon
}
/// 标题栏按钮悬停底色。
pub fn titlebar_hover() -> Color {
    tokens().titlebar_hover
}
/// 关闭按钮悬停底色。
pub fn titlebar_close_hover() -> Color {
    tokens().titlebar_close_hover
}

// ===== 形状与度量 =====
/// 圆角 xs
pub const RADIUS_XS: f32 = 4.0;
/// 圆角 sm
pub const RADIUS_SM: f32 = 6.0;
/// 圆角 md
pub const RADIUS_MD: f32 = 10.0;

/// 字阶档位（rem 语义：实际 px = 档位 × 界面基准字号 / 16）。
const FS_MICRO_REM: f32 = 11.0;
const FS_CAPTION_REM: f32 = 12.0;
const FS_UI_REM: f32 = 13.0;
const FS_BODY_REM: f32 = 14.0;
const FS_H2_REM: f32 = 16.0;
const FS_H1_REM: f32 = 20.0;

/// 界面基准字号（px，12–20；缺省 16）。进程单例：视图每帧取值，改值即全局生效。
/// 不经 App 状态：字号进 palette 函数而非逐控件传参，与界面字体族同为进程内单例。
static UI_BASE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(16);

/// 当前界面基准字号（px）。
pub fn ui_base() -> f32 {
    UI_BASE.load(std::sync::atomic::Ordering::Relaxed) as f32
}

/// 设置界面基准字号（px；调用方负责钳制 12–20）。
pub fn set_ui_base(px: u32) {
    UI_BASE.store(px, std::sync::atomic::Ordering::Relaxed);
}

fn font_scale() -> f32 {
    ui_base() / 16.0
}

/// 字阶 micro
pub fn fs_micro() -> f32 {
    FS_MICRO_REM * font_scale()
}
/// 字阶 caption
pub fn fs_caption() -> f32 {
    FS_CAPTION_REM * font_scale()
}
/// 字阶 ui（默认文字档）
pub fn fs_ui() -> f32 {
    FS_UI_REM * font_scale()
}
/// 字阶 body
pub fn fs_body() -> f32 {
    FS_BODY_REM * font_scale()
}
/// 字阶 h2
pub fn fs_h2() -> f32 {
    FS_H2_REM * font_scale()
}
/// 字阶 h1（占位引导标题档）
pub fn fs_h1() -> f32 {
    FS_H1_REM * font_scale()
}

/// 标题栏高度
pub const TITLEBAR_H: f32 = 36.0;
/// 状态栏高度
pub const STATUSBAR_H: f32 = 26.0;
/// 面板标签条高度
pub const TAB_BAR_H: f32 = 28.0;
/// 视口钳制边距
pub const VIEWPORT_GAP: f32 = 6.0;
/// 菜单项高度（12px 字行高 16 + 上下 6px 内边距）
pub const MENU_ITEM_H: f32 = 28.0;
/// 菜单分隔线高度（上下 4px + 1px 线）
pub const MENU_DIVIDER_H: f32 = 9.0;
/// 菜单分组头高度
pub const MENU_GROUP_H: f32 = 22.0;
/// 浮层容器上下内边距
pub const POPUP_PAD_Y: f32 = 4.0;

/// 彩色底上的文字色（成员色名签等）：按底色亮度取近黑 / 白。
pub fn text_on(bg: Color) -> Color {
    if 0.299 * bg.r + 0.587 * bg.g + 0.114 * bg.b > 0.6 {
        rgb(0x1a, 0x1a, 0x1a)
    } else {
        Color::WHITE
    }
}

// ===== 协作远端标记（笔记远端光标；表格远端选区只用描边与悬停名签）=====
/// 笔记远端选区色块透明度：压在正文上仍可读。
pub const REMOTE_MARK_ALPHA: f32 = 0.18;
/// 远端名签内边距（笔记光标名签常驻；表格名签仅悬停时显示）。
pub const REMOTE_TAG_PAD_X: f32 = 4.0;
pub const REMOTE_TAG_PAD_Y: f32 = 2.0;
/// 远端名签圆角与名签底边到标记上缘的间距。
pub const REMOTE_TAG_RADIUS: f32 = 3.0;
pub const REMOTE_TAG_GAP: f32 = 1.0;
/// 远端名签最大宽度（超出省略）。
pub const REMOTE_TAG_MAX_W: f32 = 140.0;
/// 远端成员色缺失 / 为空时的兜底（中性灰；畸形非空色由渲染层回落，不在此归一）。
pub const FALLBACK_COLLAB_COLOR: &str = "#9aa0a6";
/// [`FALLBACK_COLLAB_COLOR`] 的已解析形态（直接绘制的链路用）；成员色属于数据，不随主题变。
pub fn fallback_collab() -> Color {
    rgb(0x9a, 0xa0, 0xa6)
}

/// 严格 `#rrggbb` 串 → Color；长度 / 前缀不符或非十六进制返回 None。
pub fn parse_hex_color(hex: &str) -> Option<Color> {
    if hex.len() != 7 || !hex.starts_with('#') {
        return None;
    }
    crate::color_picker::parse_hex(hex)
}

/// 成员色：协议原串 → (解析色, 保留原串)；缺失 / 畸形回落兜底灰（色值与兜底串一并回落）。
pub fn member_color(raw: Option<&str>) -> (Color, String) {
    match raw {
        Some(raw) => match parse_hex_color(raw) {
            Some(color) => (color, raw.to_string()),
            None => (fallback_collab(), FALLBACK_COLLAB_COLOR.to_string()),
        },
        None => (fallback_collab(), FALLBACK_COLLAB_COLOR.to_string()),
    }
}

/// 内置 iced 主题：按当前主题档定制（内置部件的 palette 色 = accent 等语义映射）。
pub fn app_theme() -> Theme {
    let t = tokens();
    let name = match theme_mode() {
        ThemeMode::Dark => "Atelyx Dark",
        ThemeMode::Light => "Atelyx Light",
    };
    Theme::custom(
        String::from(name),
        Palette {
            background: t.bg_primary,
            text: t.text_primary,
            primary: t.accent,
            success: t.success,
            warning: t.warning,
            danger: t.danger,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG 对比度（相对亮度口径）。
    fn contrast(a: Color, b: Color) -> f32 {
        fn lin(c: f32) -> f32 {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.05) / 1.05).powf(2.4)
            }
        }
        let lum = |c: Color| 0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b);
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn theme_mode_key_roundtrip() {
        assert_eq!(ThemeMode::parse("light"), ThemeMode::Light);
        assert_eq!(ThemeMode::Light.key(), "light");
        assert_eq!(ThemeMode::Dark.key(), "dark");
        // 未知值回落深色
        assert_eq!(ThemeMode::parse("sepia"), ThemeMode::Dark);
    }

    /// 浅色档是暖纸底而非纯白；正文与强调色在纸底上都要够读。
    #[test]
    fn light_is_paper_not_white() {
        let t = &LIGHT;
        for bg in [
            t.bg_sunken,
            t.bg_primary,
            t.bg_secondary,
            t.bg_tertiary,
            t.bg_overlay,
        ] {
            assert!(
                !(bg.r == 1.0 && bg.g == 1.0 && bg.b == 1.0),
                "浅色档底色不得为纯白"
            );
        }
        assert!(contrast(t.text_primary, t.bg_primary) >= 10.0);
        assert!(contrast(t.text_secondary, t.bg_primary) >= 5.0);
        // 弱化文字承载说明与元数据（12px 小字），纸底与卡片底都要过 AA 小字线
        assert!(contrast(t.text_muted, t.bg_primary) >= 4.5);
        assert!(contrast(t.text_muted, t.bg_tertiary) >= 4.5);
        assert!(contrast(t.accent, t.bg_primary) >= 4.5);
        assert!(contrast(t.accent_fg, t.accent) >= 4.5);
    }

    #[test]
    fn parse_hex_color_accepts_strict_rrggbb() {
        assert_eq!(
            parse_hex_color("#e05252"),
            Some(Color::from_rgb8(0xe0, 0x52, 0x52))
        );
    }

    #[test]
    fn parse_hex_color_rejects_non_strict_inputs() {
        // 省略 # / 三位短色 / 带空白 / 非法十六进制 / 长度不符 一律 None
        assert!(parse_hex_color("E05252").is_none());
        assert!(parse_hex_color("#f00").is_none());
        assert!(parse_hex_color(" #0f0 ").is_none());
        assert!(parse_hex_color("#12345").is_none());
        assert!(parse_hex_color("#ggghhh").is_none());
        assert!(parse_hex_color("").is_none());
    }

    #[test]
    fn member_color_keeps_raw_or_falls_back() {
        let (color, hex) = member_color(Some("#e0533d"));
        assert_eq!(color, Color::from_rgb8(0xe0, 0x53, 0x3d));
        assert_eq!(hex, "#e0533d");
        // 畸形与缺失同口径：色值与兜底串一起回落
        for raw in [Some("not-a-color"), None] {
            let (color, hex) = member_color(raw);
            assert_eq!(color, fallback_collab());
            assert_eq!(hex, FALLBACK_COLLAB_COLOR);
        }
    }
}
