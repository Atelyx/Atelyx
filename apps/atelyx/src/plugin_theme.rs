//! 插件面的宿主侧界面资源：绘制期的文字量算、Markdown 解析与主题取色。
//! 量算口径与原生视图同一套字体与行高：插件按它摆放，量出的占位就是宿主渲染的占位。
//! 主题取色把协议颜色 token 映射到当前调色板，插件与宿主观感不漂移。

use atelyx_core::plugin_runtime::{
    ColorToken, DrawHost, FontSizes, MarkdownBlock, MeasureRequest, MeasureTextResult, Radii,
    TextFamily, TextWeight, ThemeColors, ThemeResult,
};
use iced::advanced::text::paragraph;
use iced::advanced::text::{Alignment, LineHeight, Shaping, Text, Wrapping};
use iced::alignment::Vertical;
use iced::{Color, Font, Pixels, Renderer, Size};

use crate::ui::palette as pal;

type TextParagraph = <Renderer as iced::advanced::text::Renderer>::Paragraph;

/// 绘制期的宿主动作面：插件在自己的绘制调用里当场问、当场得到答案。
///
/// 实现全部落在界面层（core 不认识 iced），所以绘制必须跑在壳的重绘线程上。
pub struct SurfaceHost;

impl DrawHost for SurfaceHost {
    fn measure(&self, request: MeasureRequest<'_>) -> MeasureTextResult {
        measure_text(
            request.text,
            request.size,
            request.weight,
            request.family,
            request.max_width,
        )
    }

    fn markdown(&self, content: &str) -> Result<Vec<MarkdownBlock>, String> {
        Ok(atelyx_core::plugin_runtime::markdown_blocks(content))
    }

    fn theme(&self) -> ThemeResult {
        theme_result()
    }
}

/// 插件文字的排版定义：量算与绘制共用一份，否则同一段文字在两条路径下的换行与占位不一致。
/// `max_width` 必须是折行档位（`layout_width` 的结果）；`None` = 单行。
pub fn text_spec<'a>(
    content: &'a str,
    size: f32,
    weight: Option<TextWeight>,
    family: Option<TextFamily>,
    max_width: Option<f32>,
) -> Text<&'a str> {
    Text {
        content,
        bounds: Size::new(max_width.unwrap_or(f32::INFINITY), f32::INFINITY),
        size: Pixels(size),
        line_height: LineHeight::default(),
        font: text_font(weight, family),
        align_x: Alignment::Default,
        align_y: Vertical::Top,
        shaping: Shaping::default(),
        wrapping: match max_width {
            Some(_) => Wrapping::Word,
            None => Wrapping::None,
        },
    }
}

/// 量算一段文字：`max_width` 给定时按该宽度换行（折行落在固定档位上），缺省按单行。
/// 返回的宽高为排版实际占位（换行时宽不超过 `max_width`），行数按默认行高折算。
pub fn measure_text(
    content: &str,
    size: f32,
    weight: Option<TextWeight>,
    family: Option<TextFamily>,
    max_width: Option<f32>,
) -> MeasureTextResult {
    // 折行宽度落在固定档位上：与绘制侧同一档，量到的行数才与画出的行数一致
    let max_width = max_width.map(atelyx_core::plugin_runtime::layout_width);
    let line_height = LineHeight::default().to_absolute(Pixels(size)).0;
    let definition = text_spec(content, size, weight, family, max_width);
    let mut paragraph = paragraph::Plain::<TextParagraph>::default();
    paragraph.update(definition);
    let measured = paragraph.min_bounds();
    // 空文本的排版高度为 0：行数按 1 计，与「一个空行」的实际占位一致
    let lines = if measured.height <= 0.0 || line_height <= 0.0 {
        1
    } else {
        (measured.height / line_height).round().max(1.0) as u32
    };
    MeasureTextResult { width: measured.width, height: measured.height, lines }
}

/// 字体族与字重 → 字体（等宽族始终取系统等宽字体，不随界面字体族设置变化）。
pub fn text_font(weight: Option<TextWeight>, family: Option<TextFamily>) -> Font {
    let base = match family {
        Some(TextFamily::Mono) => crate::ui::font::mono(),
        _ => crate::ui::regular(),
    };
    Font { weight: weight.map(weight_of).unwrap_or(iced::font::Weight::Normal), ..base }
}

fn weight_of(weight: TextWeight) -> iced::font::Weight {
    match weight {
        TextWeight::Normal => iced::font::Weight::Normal,
        TextWeight::Medium => iced::font::Weight::Medium,
        TextWeight::SemiBold => iced::font::Weight::Semibold,
    }
}

/// 主题 token → 当前调色板颜色。
pub fn token_color(token: ColorToken) -> Color {
    match token {
        ColorToken::Text => pal::text_primary(),
        ColorToken::TextSecondary => pal::text_secondary(),
        ColorToken::TextMuted => pal::text_muted(),
        ColorToken::Accent => pal::accent(),
        ColorToken::AccentSoft => pal::accent_soft(),
        ColorToken::Danger => pal::danger(),
        ColorToken::DangerSoft => pal::danger_soft(),
        ColorToken::Success => pal::success(),
        ColorToken::SuccessSoft => pal::success_soft(),
        ColorToken::Warning => pal::warning(),
        ColorToken::WarningSoft => pal::warning_soft(),
        ColorToken::Surface => pal::bg_tertiary(),
        ColorToken::SurfaceMuted => pal::bg_secondary(),
        ColorToken::SurfaceSunken => pal::bg_sunken(),
        ColorToken::Hover => pal::hover(),
        ColorToken::Border => pal::border(),
        ColorToken::BorderStrong => pal::border_strong(),
        ColorToken::Transparent => Color::TRANSPARENT,
    }
}

/// 主题查询结果：颜色取界面 token（十六进制导出）、字号档与圆角档取界面常量、事件色板同调色板。
pub fn theme_result() -> ThemeResult {
    fn hex(color: Color) -> String {
        let [r, g, b, a] = color.into_rgba8();
        if a == u8::MAX {
            format!("#{r:02x}{g:02x}{b:02x}")
        } else {
            format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
        }
    }

    ThemeResult {
        colors: ThemeColors {
            text: hex(token_color(ColorToken::Text)),
            text_secondary: hex(token_color(ColorToken::TextSecondary)),
            text_muted: hex(token_color(ColorToken::TextMuted)),
            accent: hex(token_color(ColorToken::Accent)),
            accent_soft: hex(token_color(ColorToken::AccentSoft)),
            danger: hex(token_color(ColorToken::Danger)),
            danger_soft: hex(token_color(ColorToken::DangerSoft)),
            success: hex(token_color(ColorToken::Success)),
            success_soft: hex(token_color(ColorToken::SuccessSoft)),
            warning: hex(token_color(ColorToken::Warning)),
            warning_soft: hex(token_color(ColorToken::WarningSoft)),
            surface: hex(token_color(ColorToken::Surface)),
            surface_muted: hex(token_color(ColorToken::SurfaceMuted)),
            surface_sunken: hex(token_color(ColorToken::SurfaceSunken)),
            hover: hex(token_color(ColorToken::Hover)),
            border: hex(token_color(ColorToken::Border)),
            border_strong: hex(token_color(ColorToken::BorderStrong)),
            transparent: hex(token_color(ColorToken::Transparent)),
        },
        font_sizes: FontSizes {
            micro: pal::fs_micro(),
            caption: pal::fs_caption(),
            ui: pal::fs_ui(),
            body: pal::fs_body(),
            h2: pal::fs_h2(),
            h1: pal::fs_h1(),
        },
        radii: Radii { xs: pal::RADIUS_XS, sm: pal::RADIUS_SM, md: pal::RADIUS_MD },
        event_colors: pal::event_colors().iter().map(|color| hex(*color)).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_line_width_grows_with_content_and_size() {
        let short = measure_text("ab", 14.0, None, None, None);
        let long = measure_text("abcdef", 14.0, None, None, None);
        let larger = measure_text("ab", 28.0, None, None, None);
        assert_eq!(short.lines, 1);
        assert!(long.width > short.width, "字多则更宽");
        assert!(larger.width > short.width, "字号大则更宽");
        assert!(larger.height > short.height, "字号大则更高");
    }

    #[test]
    fn max_width_wraps_and_respects_the_limit() {
        let text = "把这段足够长的中文按较窄的宽度换行之后再量一次尺寸";
        let single = measure_text(text, 14.0, None, None, None);
        let wrapped = measure_text(text, 14.0, None, None, Some(60.0));
        assert!(single.lines == 1);
        assert!(wrapped.lines > 1, "窄宽度下应换行：{wrapped:?}");
        assert!(wrapped.width <= 60.5, "换行后宽度不得超过给定上限：{wrapped:?}");
        assert!(wrapped.height > single.height);
    }

    #[test]
    fn empty_text_still_takes_one_line() {
        let empty = measure_text("", 14.0, None, None, Some(100.0));
        assert_eq!(empty.lines, 1);
        assert_eq!(empty.width, 0.0);
    }

    #[test]
    fn mono_and_weight_change_the_font() {
        let ui = text_font(None, None);
        let mono = text_font(None, Some(TextFamily::Mono));
        assert!(matches!(mono.family, iced::font::Family::Monospace));
        assert_ne!(ui, mono);
        assert_eq!(text_font(Some(TextWeight::SemiBold), None).weight, iced::font::Weight::Semibold);
    }

    /// 主题表与 token 取色同源：十六进制导出必须就是渲染用的那个颜色。
    #[test]
    fn theme_table_matches_token_colors() {
        let theme = theme_result();
        let [r, g, b, _] = token_color(ColorToken::Accent).into_rgba8();
        assert_eq!(theme.colors.accent, format!("#{r:02x}{g:02x}{b:02x}"));
        assert_eq!(theme.colors.transparent, "#00000000");
        // 事件色板与界面同序：插件按索引取色即宿主日程色
        assert_eq!(theme.event_colors.len(), pal::event_colors().len());
        let [r, g, b, _] = pal::event_colors()[0].into_rgba8();
        assert_eq!(theme.event_colors[0], format!("#{r:02x}{g:02x}{b:02x}"));
    }
}
