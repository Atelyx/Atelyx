//! 设置-快捷键：可重映射命令的键位列表（按作用域分组；录制改键 / 恢复默认 / 同作用域冲突警示）。

use iced::alignment::Vertical;
use iced::widget::{column, container, mouse_area, row, space};
use iced::{border, Element, Length, Padding};

use crate::commands::{self, Scope};
use crate::settings_view::group_head;
use crate::ui::controls;
use crate::ui::i18n;
use crate::ui::palette as pal;
use crate::ui::scroll;
use crate::ui::text;
use crate::{App, Message};

pub fn view(app: &App, window: iced::window::Id) -> Element<'static, Message> {
    let resolved = commands::resolve(&app.global.command_shortcuts);
    let mut col = column![].spacing(8).padding(Padding::ZERO.horizontal(20.0));
    col = col.push(group_head("命令键位", "", false));
    col = col.push(
        text(i18n::t("点击键串框录制新键位；冲突时先登记者生效"))
            .size(pal::fs_micro())
            .color(pal::text_muted()),
    );
    // 领域分组卡片（组序随命令注册表：笔记在前；空领域不出组）
    for scope in [Scope::Note, Scope::Table, Scope::Canvas] {
        if resolved.iter().any(|(id, _)| id.scope() == scope) {
            col = col.push(scope_group(app, window, scope, &resolved));
        }
    }
    scroll::v(container(col).padding(Padding::ZERO.top(4.0).bottom(24.0)))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// 领域分组卡片：组标题行 + 组内命令行（归属由分组标题承载，行内不再标领域）。
fn scope_group(
    app: &App,
    window: iced::window::Id,
    scope: Scope,
    resolved: &[(commands::CommandId, String)],
) -> Element<'static, Message> {
    let mut inner = column![
        text(i18n::translated(scope.label()).unwrap_or(scope.label()))
            .size(pal::fs_caption())
            .color(pal::text_muted()),
    ]
    .spacing(2)
    .padding(Padding::ZERO.horizontal(12.0).top(8.0).bottom(4.0));
    for (id, binding) in resolved.iter().filter(|(id, _)| id.scope() == scope) {
        inner = inner.push(command_row(app, window, *id, binding, resolved));
    }
    controls::card(inner, Padding::ZERO)
}

/// 单命令行：命令名，右侧键串输入框（点击进入录制）+ 冲突警示 + 恢复默认。
fn command_row(
    app: &App,
    window: iced::window::Id,
    id: commands::CommandId,
    binding: &str,
    resolved: &[(commands::CommandId, String)],
) -> Element<'static, Message> {
    let recording = app.shortcut_recording == Some(id);
    // 键串框呈表单输入形态：默认态描边 BORDER_STRONG，录制（= 聚焦）态金描边
    let (label, label_color) = if recording {
        (i18n::t("按下组合键，Esc 取消").to_string(), pal::accent())
    } else {
        (display_keys(binding), pal::text_primary())
    };
    let key_box = container(
        text(label)
            .size(pal::fs_micro())
            .color(label_color)
            .font(if recording { crate::ui::regular() } else { crate::ui::mono() }),
    )
    .width(Length::Fixed(150.0))
    .padding(Padding::ZERO.horizontal(10.0).vertical(5.0))
    .style(move |_t| iced::widget::container::Style {
        background: Some(pal::bg_tertiary().into()),
        border: border::rounded(pal::RADIUS_SM)
            .color(if recording { pal::accent() } else { pal::border_strong() })
            .width(1.0),
        ..iced::widget::container::Style::default()
    });
    // 录制态不响应点击（等待组合键），非录制态点击 = 进入录制
    let key_input: Element<'static, Message> = if recording {
        key_box.into()
    } else {
        mouse_area(key_box).on_press(Message::ShortcutRecord(id)).into()
    };
    let mut r = row![].spacing(8).align_y(Vertical::Center);
    r = r.push(key_input);
    if let Some(mark) = conflict_mark(window, resolved, id) {
        r = r.push(mark);
    }
    // 有覆盖才可恢复默认
    if app.global.command_shortcuts.contains_key(id.key()) {
        r = r.push(controls::btn(
            i18n::t("恢复默认"),
            &controls::btn_sm(),
            controls::Variant::Ghost,
            Some(Message::ShortcutReset(id)),
        ));
    }
    container(
        row![
            text(i18n::translated(id.label()).unwrap_or(id.label()))
                .size(pal::fs_body())
                .color(pal::text_primary())
                .font(crate::ui::bold()),
            space().width(Length::Fill),
            r,
        ]
        .spacing(10)
        .align_y(Vertical::Center),
    )
    .width(Length::Fill)
    .padding(Padding::ZERO.vertical(8.0))
    .into()
}

/// 同领域键串冲突警示：底色随 UiTick 心跳两态交替（呼吸感），悬停列出相撞命令。
fn conflict_mark(
    window: iced::window::Id,
    resolved: &[(commands::CommandId, String)],
    id: commands::CommandId,
) -> Option<Element<'static, Message>> {
    let others = commands::conflicts(resolved, id);
    if others.is_empty() {
        return None;
    }
    let names: Vec<String> = others
        .iter()
        .map(|c| i18n::translated(c.label()).unwrap_or(c.label()).to_string())
        .collect();
    let separator = if i18n::language() == i18n::Lang::Zh { "、" } else { ", " };
    let tip = i18n::fill(
        i18n::t("与 {names} 冲突，按键时先登记的命令生效"),
        &[("names", &names.join(separator))],
    );
    let bg = if crate::now_secs().is_multiple_of(2) { pal::accent_soft() } else { pal::bg_tertiary() };
    Some(
        crate::hover_tip::with_tip(
            mouse_area(controls::badge(i18n::t("冲突"), bg, pal::warning())),
            window,
            tip,
            24.0,
        )
        .into(),
    )
}

/// 键串友好展示：mod → Ctrl，片段首字母大写（Ctrl+Z / Shift+Delete）。
fn display_keys(binding: &str) -> String {
    let Some(b) = commands::parse(binding) else {
        return binding.to_string();
    };
    let mut parts: Vec<String> = Vec::with_capacity(4);
    if b.mod_key {
        parts.push("Ctrl".into());
    }
    if b.alt {
        parts.push("Alt".into());
    }
    if b.shift {
        parts.push("Shift".into());
    }
    let mut chars = b.key.chars();
    parts.push(match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => b.key,
    });
    parts.join("+")
}
