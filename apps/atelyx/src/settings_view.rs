//! 设置整页：左栏分组导航（应用级 / 仓库级 / 关于）+ 右侧分区内容（本模块或 `settings_view/` 子模块）。
//! 分区只渲染表单，配置真源在 `App.global`（应用级）与仓库 `VaultConfig`（仓库级）。

use crate::ui::i18n;
use std::borrow::Cow;

use iced::widget::{button, column, container, row, space};
use iced::{Element, Length, Padding, border, widget::container::Style};

use atelyx_core::plugin_runtime::ContributionSlot;

use crate::ui::palette::parse_hex_color;
use crate::ui::controls;
use crate::ui::icon::{icon, icon_stroke};
use crate::ui::palette as pal;
use crate::ui::scroll;
use crate::ui::{bold, mono, text};
use crate::{App, Message};

mod about;
pub(crate) mod ai;
pub(crate) mod editor;
mod editor_prefs;
mod files;
mod general;
pub(crate) mod plugins;
mod shortcuts;
mod workspace;

/// 当前仓库容器（本地仓库或协作空间）的展示名；未打开 = None。
pub(crate) fn repo_display_name(app: &App) -> Option<String> {
    if let Some(root) = &app.vault_root {
        return Some(atelyx_core::vault::vault_display_name(root));
    }
    crate::space_actions::session_of(app).map(|s| s.name)
}

struct SettingsItem {
    id: &'static str,
    label: &'static str,
    icon: &'static str,
}

const APP_SETTINGS: &[SettingsItem] = &[
    SettingsItem { id: "general", label: "通用", icon: "settings" },
    SettingsItem { id: "collab", label: "多人协作", icon: "users" },
    SettingsItem { id: "editorPrefs", label: "阅读", icon: "file-text" },
    SettingsItem { id: "shortcuts", label: "快捷键", icon: "keyboard" },
    SettingsItem { id: "plugins", label: "插件", icon: "puzzle" },
];

const REPO_SETTINGS: &[SettingsItem] = &[
    SettingsItem { id: "ai", label: "AI 设置", icon: "bot" },
    SettingsItem { id: "files", label: "文件与路径", icon: "folder-tree" },
    SettingsItem { id: "workspace", label: "工作区", icon: "panel-layout" },
    SettingsItem { id: "editor", label: "维护", icon: "wrench" },
];

fn settings_item(item: &SettingsItem, active_tab: &str) -> Element<'static, Message> {
    settings_item_dyn(item.id, item.label, item.icon, active_tab)
}

/// 动态导航项（插件设置 tab：id/label 取自贡献，icon 为内置名或自备图形限定名）。
fn settings_item_dyn(id: &str, label: &str, icon_name: &str, active_tab: &str) -> Element<'static, Message> {
    let active = id == active_tab;
    let label = i18n::translated(label).unwrap_or(label);
    button(
        row![
            icon_stroke(icon_name, 14.0, if active { pal::accent() } else { pal::text_secondary() }, 2.0),
            text(label.to_string())
                .size(pal::fs_caption())
                .color(if active { pal::accent() } else { pal::text_secondary() })
                .font(bold()),
        ]
        .spacing(8),
    )
    .padding(Padding::ZERO.horizontal(10.0).vertical(6.0))
    .width(Length::Fill)
    .style(move |_t, status| button::Style {
        background: if active {
            Some(pal::accent_soft().into())
        } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
            Some(pal::hover().into())
        } else {
            None
        },
        text_color: pal::text_primary(),
        border: border::rounded(pal::RADIUS_SM),
        ..Default::default()
    })
    .on_press(Message::SettingsTab(id.to_string()))
    .into()
}

/// 设置整页：左栏分组导航（应用级 / 仓库级 / 关于，可折叠）+ 右侧分区内容。
pub fn settings_view<'a>(app: &'a App, window: iced::window::Id) -> Element<'a, Message> {
    let collapsed = app.settings_collapsed;
    // 左栏宽度 = 内容区 20%，钳制 180–280；折叠态固定 44
    let nav_w = if collapsed {
        44.0
    } else {
        (app.main_size.width * 0.2).clamp(180.0, 280.0)
    };
    let active = app.settings_tab.as_str();
    let mut nav = column![].spacing(4);
    // 插件设置 tab：运行中插件的设置贡献（label/icon 取自注册表），与应用级设置并列
    let plugin_items: Vec<(String, String, Cow<'static, str>)> = app
        .registry
        .views_in(ContributionSlot::Settings)
        .map(|entry| (entry.id.clone(), entry.label.clone(), entry.icon.clone()))
        .collect();
    nav = push_group(nav, "应用级", "全局共享", false, APP_SETTINGS, active);
    if !plugin_items.is_empty() {
        nav = nav.push(container(controls::h_divider_subtle()).padding(Padding::ZERO.top(8.0).bottom(4.0)));
        let mut plugin_col = column![group_head("插件设置", "由插件提供", false)].spacing(4);
        for (id, label, icon_name) in &plugin_items {
            plugin_col = plugin_col.push(settings_item_dyn(id, label, icon_name, active));
        }
        nav = nav.push(plugin_col);
    }
    // 仓库级分组：本地仓库与协作空间（配置真源分别在本地 .atelyx/ 与服务端）都可达
    if let Some(repo_name) = repo_display_name(app) {
        nav = nav.push(container(controls::h_divider_subtle()).padding(Padding::ZERO.top(8.0).bottom(12.0)));
        nav = push_group(nav, "仓库级", &repo_name, true, REPO_SETTINGS, active);
    }

    let header: Element<'static, Message> = if collapsed {
        container(
            button(icon("arrow-left", 15.0, pal::text_secondary()))
                .padding(6.0)
                .style(|_t, status| button::Style {
                    background: matches!(status, button::Status::Hovered | button::Status::Pressed)
                        .then_some(pal::hover().into()),
                    border: border::rounded(pal::RADIUS_SM),
                    ..Default::default()
                })
                .on_press(Message::SettingsToggle),
        )
        .width(Length::Fill)
        .center_x(Length::Fill)
        .padding(Padding::ZERO.vertical(12.0))
        .into()
    } else {
        row![
            text(i18n::t("设置")).size(pal::fs_body()).color(pal::text_primary()).font(bold()),
            space().width(Length::Fill),
            button(icon("x", 14.0, pal::text_secondary()))
                .padding(4.0)
                .style(|_t, status| button::Style {
                    background: matches!(status, button::Status::Hovered | button::Status::Pressed)
                        .then_some(pal::hover().into()),
                    ..Default::default()
                })
                .on_press(Message::SettingsToggle),
        ]
        .spacing(8)
        .padding(Padding::ZERO.horizontal(12.0).vertical(12.0))
        .into()
    };

    // 左栏：标题行 + 滚动导航 + 底部「关于」（不随分组滚走）+ 折叠钮
    let mut aside_col = column![header];
    if !collapsed {
        aside_col = aside_col.push(scroll::v(container(nav).padding(8.0)).width(Length::Fill).height(Length::Fill));
        aside_col = aside_col.push(controls::h_divider_subtle());
        aside_col = aside_col.push(
            container(settings_item(&SettingsItem { id: "about", label: "关于", icon: "info" }, active))
                .width(Length::Fill)
                .padding(Padding::ZERO.horizontal(8.0).top(8.0)),
        );
    }
    let collapse_label: Element<'static, Message> = if collapsed {
        space().width(Length::Fixed(0.0)).into()
    } else {
        text(i18n::t("折叠").to_string()).size(pal::fs_caption()).color(pal::text_secondary()).into()
    };
    let collapse_btn = button(
        row![
            icon(if collapsed { "chevron-right" } else { "chevron-left" }, 14.0, pal::text_secondary()),
            collapse_label,
        ]
        .spacing(4),
    )
    .padding(Padding::ZERO.horizontal(8.0).vertical(6.0))
    .style(|_t, status| button::Style {
        background: matches!(status, button::Status::Hovered | button::Status::Pressed)
            .then_some(pal::hover().into()),
        border: border::rounded(pal::RADIUS_SM),
        ..Default::default()
    })
    .on_press(Message::SettingsNavCollapse);
    aside_col = aside_col.push(container(collapse_btn).padding(8.0).width(Length::Fill));

    let aside = container(aside_col.width(Length::Fill).height(Length::Fill))
        .width(Length::Fixed(nav_w))
        .height(Length::Fill)
        .style(|_t| Style {
            background: Some(pal::bg_primary().into()),
            ..Style::default()
        });

    // 页头：标题 + 作用域徽标 + 描述（含仓库名）
    let (title, scope_vault, desc) = tab_meta(active, app);
    let scope_pill = controls::badge(
        if scope_vault { i18n::t("仓库级") } else { i18n::t("应用级") },
        if scope_vault { pal::accent_soft() } else { pal::bg_tertiary() },
        if scope_vault { pal::accent() } else { pal::text_primary() },
    );
    let body = column![
        container(
            column![
                row![
                    text(title.to_string()).size(pal::fs_h2()).color(pal::text_primary()).font(bold()),
                    space().width(Length::Fill),
                    scope_pill,
                ],
                text(desc).size(pal::fs_caption()).color(pal::text_muted()),
            ]
            .spacing(2),
        )
        .width(Length::Fill)
        .max_width(CONTENT_MAX_W)
        .padding(Padding::ZERO.horizontal(20.0).vertical(12.0)),
        controls::h_divider_subtle(),
        settings_body(app, window),
    ]
    .width(Length::Fill)
    .height(Length::Fill);

    row![aside, controls::divider(true, pal::border_subtle(), Length::Fill), container(body).width(Length::Fill).height(Length::Fill)]
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// 分区内容分派（未实现分区 = 占位空态）。
fn settings_body<'a>(app: &'a App, window: iced::window::Id) -> Element<'a, Message> {
    // 外点收口：设置输入武装的待提交消息在点击别处时统一落盘（失焦提交）
    let body = settings_tab_body(app, window);
    iced::widget::mouse_area(body)
        .on_press(Message::Ui(crate::ui::UiMsg::CommitPendingInput))
        .into()
}

fn settings_tab_body<'a>(app: &'a App, window: iced::window::Id) -> Element<'a, Message> {
    match app.settings_tab.as_str() {
        "general" => general::view(app, window),
        "collab" => collab_settings_view(app, window),
        "editorPrefs" => editor_prefs::view(app),
        "shortcuts" => shortcuts::view(app, window),
        "plugins" => plugins::view(app),
        "ai" => ai::view(app, window),
        "files" => files::view(app),
        "workspace" => workspace::view(app, window),
        "editor" => editor::view(app),
        "about" => about::view(app),
        // 插件设置 tab：tab id = 插件面的 view kind，渲染复用面板的面树解释器
        tab if crate::plugin_actions::parse_view_kind(tab).is_some() => {
            crate::plugin_view::settings_view(app, window, tab)
        }
        _ => controls::empty_state(
            "puzzle",
            i18n::t("暂无设置项"),
            i18n::t("该分组暂无可配置项"),
            None,
        ),
    }
}

/// 设置正文最大宽度：宽屏下标题与控件不被推到天边，短行表单保持可扫读的行长。
pub(crate) const CONTENT_MAX_W: f32 = 820.0;

/// 设置分区正文：左对齐 + 限宽 + 分区滚动（各分区共用同一内边距与滚动形态）。
pub fn settings_page<'a>(col: iced::widget::Column<'a, Message>) -> Element<'a, Message> {
    let content = container(col)
        .width(Length::Fill)
        .max_width(CONTENT_MAX_W)
        .align_x(iced::Alignment::Start);
    scroll::v(
        container(content)
            .width(Length::Fill)
            .padding(Padding::ZERO.top(4.0).bottom(24.0)),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

/// 设置行：左标题与描述，右控件（垂直居中）；行本身透明，由 [`setting_group`] 统一承载卡片。
pub fn setting_row(
    title: &str,
    desc: &str,
    control: Element<'static, Message>,
) -> Element<'static, Message> {
    // 设置行文案统一在此取词：调用方写字面原文即可，缺译按原文显示
    let title = i18n::translated(title).unwrap_or(title);
    let desc = i18n::translated(desc).unwrap_or(desc);
    container(
        row![
            column![
                text(title.to_string())
                    .size(pal::fs_body())
                    .color(pal::text_primary())
                    .font(bold()),
                text(desc.to_string()).size(pal::fs_caption()).color(pal::text_muted()),
            ]
            .spacing(2)
            .width(Length::Fill),
            control,
        ]
        .spacing(12)
        .align_y(iced::alignment::Vertical::Center),
    )
    .width(Length::Fill)
    .padding(Padding::ZERO.horizontal(12.0).vertical(10.0))
    .into()
}

/// 一组设置行：同一张卡片 + 行间 1px 分隔线（行内衬 12，线两端内缩对齐文字）。
pub fn setting_group<'a>(rows: Vec<Element<'a, Message>>) -> Element<'a, Message> {
    let mut col = iced::widget::Column::<Message>::new()
        .spacing(0)
        .width(Length::Fill);
    for (i, row) in rows.into_iter().enumerate() {
        if i > 0 {
            col = col.push(
                container(controls::divider(false, pal::border(), Length::Fill))
                    .width(Length::Fill)
                    .padding(Padding::ZERO.horizontal(12.0)),
            );
        }
        col = col.push(row);
    }
    controls::card(col, Padding::ZERO)
}

/// 一组导航：分组头 + 条目（条目间距 4）。
fn push_group<'a>(
    nav: iced::widget::Column<'a, Message>,
    label: &str,
    hint: &str,
    repo_level: bool,
    items: &'static [SettingsItem],
    active_tab: &str,
) -> iced::widget::Column<'a, Message> {
    let mut col = column![group_head(label, hint, repo_level)].spacing(4);
    for item in items {
        col = col.push(settings_item(item, active_tab));
    }
    nav.push(col)
}

/// 设置页「多人协作」：登录身份、协作展示色、设备会话管理、退出登录。
fn collab_settings_view(app: &App, window: iced::window::Id) -> Element<'static, Message> {
    let mut col = iced::widget::Column::<Message>::new()
        .spacing(8)
        .padding(Padding::ZERO.horizontal(20.0));
    match &app.global.last_identity {
        None => {
            return container(controls::empty_state(
                "users",
                i18n::t("未登录"),
                i18n::t("登录后管理账号与设备会话"),
                None,
            ))
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        }
        Some(identity) => {
            col = col.push(group_head("登录身份", &identity.server_url, false));
            col = col.push(controls::card(
                row![
                    icon("user", 14.0, pal::accent()),
                    text(identity.display_name.clone())
                        .size(pal::fs_body())
                        .color(pal::text_primary())
                        .font(bold()),
                    text(format!("@ {}", identity.server_url))
                        .size(pal::fs_caption())
                        .color(pal::text_muted()),
                    space().width(Length::Fill),
                    controls::btn(
                        i18n::t("退出登录"),
                        &controls::btn_sm(),
                        controls::Variant::Ghost,
                        Some(Message::Space(crate::SpaceMsg::Logout)),
                    ),
                ]
                .spacing(8)
                .align_y(iced::alignment::Vertical::Center),
                Padding::ZERO.horizontal(12.0).vertical(10.0),
            ));
            // 协作展示色（取色器选色；远端光标 / 名单同源）
            col = col.push(group_head("协作展示色", i18n::t("远端光标 / 名单"), false));
            let color_swatch = app
                .global
                .collab_color
                .clone()
                .and_then(|hex| parse_hex_color(&hex))
                .unwrap_or(pal::text_muted());
            let swatch_row = row![
                controls::dot(color_swatch, 12.0),
                text(app.global.collab_color.clone().unwrap_or_else(|| i18n::t("未指派").into()))
                    .size(pal::fs_caption())
                    .color(pal::text_secondary())
                    .font(mono()),
                space().width(Length::Fill),
                text(i18n::t("选色")).size(pal::fs_micro()).color(pal::accent()),
            ]
            .spacing(8)
            .align_y(iced::alignment::Vertical::Center);
            col = col.push(controls::card(
                row![button(swatch_row)
                    .width(Length::Fill)
                    .padding(0.0)
                    .style(controls::card_row_style(false, pal::RADIUS_SM))
                    .on_press(Message::ColorPicker(
                        crate::color_picker_actions::ColorPickerMsg::OpenCollab { window },
                    ))],
                Padding::ZERO.horizontal(12.0).vertical(10.0),
            ));
            // 设备会话
            col = col.push(group_head(
                "设备会话",
                &i18n::fill(i18n::t("{count} 台在线记录"), &[("count", &app.space_devices.len().to_string())]),
                false,
            ));
            for d in &app.space_devices {
                let badge: Element<'static, Message> = if d.current {
                    text(i18n::t("本机")).size(pal::fs_micro()).color(pal::text_muted()).into()
                } else {
                    controls::btn(
                        i18n::t("吊销"),
                        &controls::btn_sm(),
                        controls::Variant::Ghost,
                        Some(Message::Space(crate::SpaceMsg::RevokeDevice(d.id.clone()))),
                    )
                    .into()
                };
                col = col.push(controls::card(
                    row![
                        icon(
                            if d.current { "monitor-check" } else { "monitor" },
                            14.0,
                            if d.current { pal::accent() } else { pal::text_muted() },
                        ),
                        text(d.device_name.clone())
                            .size(pal::fs_body())
                            .color(pal::text_primary())
                            .font(bold()),
                        text(i18n::fill(
                            i18n::t("最近活跃 {time}"),
                            &[(
                                "time",
                                &atelyx_core::date::format_minutes(d.last_seen_at * 1000),
                            )],
                        ))
                            .size(pal::fs_caption())
                            .color(pal::text_muted()),
                        space().width(Length::Fill),
                        badge,
                    ]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
                    Padding::ZERO.horizontal(12.0).vertical(10.0),
                ));
            }
            if app.space_devices.is_empty() {
                col = col.push(container(
                    text(i18n::t("暂无设备记录")).size(pal::fs_micro()).color(pal::text_muted()),
                ));
            }
        }
    }
    settings_page(col)
}

/// 分组头：竖条 + 标题 + 右对齐 hint（hint 空串 = 不展示）。
pub fn group_head(label: &str, hint: &str, repo_level: bool) -> Element<'static, Message> {
    // 分组标题同理：标签 / 提示都可能是服务端地址或仓库名，未收录时原样显示
    let label = i18n::translated(label).unwrap_or(label);
    let hint = i18n::translated(hint).unwrap_or(hint);
    let bar_color = if repo_level { pal::accent() } else { pal::border_strong() };
    let text_color = if repo_level { pal::accent() } else { pal::text_muted() };
    let mut head = row![
        container(space())
            .width(Length::Fixed(3.0))
            .height(Length::Fixed(11.0))
            .style(move |_t| Style {
                background: Some(bar_color.into()),
                border: border::rounded(2.0),
                ..Style::default()
            }),
        text(label.to_string())
            .size(pal::fs_micro())
            .color(text_color)
            .font(bold()),
    ]
    .spacing(8)
    .width(Length::Fill);
    if !hint.is_empty() {
        head = head
            .push(space().width(Length::Fill))
            .push(text(hint.to_string()).size(pal::fs_micro()).color(pal::text_muted()).font(mono()));
    }
    container(head)
        .padding(Padding::ZERO.horizontal(8.0).bottom(8.0))
        .into()
}

/// 页面标题 / 作用域 / 描述（仓库级描述含仓库名）。
fn tab_meta(tab: &str, app: &App) -> (String, bool, String) {
    let vault_name = repo_display_name(app).unwrap_or_default();
    let app_desc = i18n::t("全局共享配置").to_string();
    let vault_desc = i18n::fill(i18n::t("作用于当前仓库（{vault}）"), &[("vault", &vault_name)]);
    // 插件设置 tab：标题取贡献 label
    if let Some((plugin_id, contribution_id)) = crate::plugin_actions::parse_view_kind(tab) {
        let title = crate::plugin_actions::contribution(app, plugin_id, contribution_id)
            .map(|c| c.label.clone())
            .unwrap_or_else(|| i18n::t("插件设置").to_string());
        return (title, false, i18n::t("由插件提供").to_string());
    }
    let (title, repo_level, desc) = match tab {
        "general" => (i18n::t("通用"), false, app_desc),
        "collab" => (i18n::t("多人协作"), false, app_desc),
        "editorPrefs" => (i18n::t("阅读"), false, app_desc),
        "shortcuts" => (i18n::t("快捷键"), false, app_desc),
        "plugins" => (i18n::t("插件"), false, app_desc),
        "ai" => (i18n::t("AI 设置"), true, vault_desc),
        "files" => (i18n::t("文件与路径"), true, vault_desc),
        "workspace" => (i18n::t("工作区"), true, vault_desc),
        "editor" => (i18n::t("维护"), true, vault_desc),
        "about" => (i18n::t("关于"), false, i18n::t("版本 · 检查更新 · 项目主页").to_string()),
        _ => (i18n::t("设置"), false, String::new()),
    };
    (i18n::t(title).to_string(), repo_level, desc)
}
