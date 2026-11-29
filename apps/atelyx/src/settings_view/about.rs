//! 「关于」分区：居中品牌区（Logo / 名称 / 版本 / 定位）+ 信息卡片（检查更新 / 项目主页）。

use iced::alignment::{Horizontal, Vertical};
use iced::widget::{column, container, row, space};
use iced::{Element, Length, Padding};

use atelyx_core::markdown::LinkForm;

use crate::ui::controls;
use crate::ui::i18n;
use crate::ui::icon::icon;
use crate::ui::palette as pal;
use crate::ui::text;
use crate::app_icon::icon_handle;
use crate::ui::bold;
use crate::{update, App, Message};

/// 字节数 → MB 文案（一位小数）。
fn mb(bytes: u64) -> String {
    format!("{:.1}", bytes as f32 / (1024.0 * 1024.0))
}

pub fn view(app: &App) -> Element<'static, Message> {
    let version = env!("CARGO_PKG_VERSION");
    let mut col = column![].spacing(8).padding(Padding::ZERO.horizontal(20.0));
    col = col.push(brand_block(version));
    // 信息卡片限宽居中，与品牌区同轴（容器居中须包住限宽列，max_width 钳的是自身宽度）
    let mut cards = column![].spacing(8);
    cards = cards.push(info_card(
        "refresh",
        i18n::t("检查更新"),
        update_subline(app, version),
        update_button(app),
    ));
    cards = cards.push(info_card(
        "globe",
        i18n::t("项目主页"),
        row![text("github.com/Atelyx/Atelyx")
            .size(pal::fs_micro())
            .color(pal::text_secondary())
            .font(crate::ui::mono())]
            .into(),
        controls::btn(
            i18n::t("前往"),
            &controls::btn_pill(),
            controls::Variant::Outline,
            Some(Message::OpenLink(
                String::from("https://github.com/Atelyx/Atelyx"),
                LinkForm::External,
            )),
        )
        .into(),
    ));
    col = col.push(container(cards.max_width(CARD_AREA_WIDTH)).width(Length::Fill).align_x(Horizontal::Center));
    // 内容定长且必小于最小窗口高度：不滚动，整块在分区里垂直居中
    container(col)
        .width(Length::Fill)
        .height(Length::Fill)
        .center_y(Length::Fill)
        .into()
}

/// 信息卡片区宽度上限（与品牌区同轴的居中列）。
const CARD_AREA_WIDTH: f32 = 550.0;

/// 品牌区：Logo + 强调字重的名称 + 版本胶囊 + 一句话定位，整块居中。
fn brand_block(version: &str) -> Element<'static, Message> {
    container(
        column![
            iced::widget::image(icon_handle())
                .width(Length::Fixed(56.0))
                .height(Length::Fixed(56.0)),
            row![
                text("Atelyx")
                    .size(pal::fs_h1())
                    .color(pal::text_primary())
                    .font(bold()),
                controls::badge(version, pal::accent_soft(), pal::accent()),
            ]
            .spacing(10)
            .align_y(Vertical::Center),
            // 换行文本默认占满整行宽，须容器居中而非依赖列的 align_x
            container(text(i18n::t("AI时代下的可无限拓展桌面工作台"))
                    .size(pal::fs_caption())
                    .color(pal::text_secondary()))
                .center_x(Length::Fill),
        ]
        .spacing(10)
        .align_x(Horizontal::Center),
    )
    .width(Length::Fill)
    .padding(Padding::ZERO.bottom(16.0))
    .center_x(Length::Fill)
    .into()
}

/// 信息卡片行：图标槽 + 标题/说明 + 右侧动作。
fn info_card(
    icon_name: &'static str,
    title: &'static str,
    subline: Element<'static, Message>,
    action: Element<'static, Message>,
) -> Element<'static, Message> {
    controls::card(
        row![
            container(icon(icon_name, 14.0, pal::accent()))
                .width(Length::Fixed(30.0))
                .height(Length::Fixed(30.0))
                .center_x(Length::Fixed(30.0))
                .center_y(Length::Fixed(30.0))
                .style(|_t| iced::widget::container::Style {
                    background: Some(pal::bg_sunken().into()),
                    border: iced::border::rounded(pal::RADIUS_SM),
                    ..iced::widget::container::Style::default()
                }),
            column![
                text(title)
                    .size(pal::fs_body())
                    .color(pal::text_primary())
                    .font(crate::ui::bold()),
                subline,
            ]
            .spacing(2),
            space().width(Length::Fill),
            action,
        ]
        .spacing(12)
        .align_y(Vertical::Center),
        Padding::ZERO.horizontal(12.0).vertical(10.0),
    )
}

/// 检查更新行的说明文案（随流程态变化）。
fn update_subline(app: &App, version: &str) -> Element<'static, Message> {
    let label = match &app.update {
        update::UpdateState::Idle => i18n::fill(i18n::t("当前版本 {version}"), &[("version", version)]),
        update::UpdateState::Checking => i18n::t("检查中…").to_string(),
        update::UpdateState::Available { version: v, .. } => {
            i18n::fill(i18n::t("发现新版本 {version}"), &[("version", v)])
        }
        update::UpdateState::Downloading { received, total, .. } => i18n::fill(
            i18n::t("下载中 {done}/{total} MB"),
            &[("done", &mb(*received)), ("total", &mb(*total))],
        ),
        update::UpdateState::Ready { version: v, .. } => {
            i18n::fill(i18n::t("{version} 已就绪，重启安装生效"), &[("version", v)])
        }
    };
    text(label).size(pal::fs_micro()).color(pal::text_secondary()).into()
}

/// 检查更新行的动作按钮（Idle=检查 / Available=下载 / Ready=安装；Checking/Downloading 禁用）。
fn update_button(app: &App) -> Element<'static, Message> {
    let (label, action) = match &app.update {
        update::UpdateState::Idle => (
            i18n::t("检查更新"),
            Some(Message::Update(update::UpdateMsg::Check { manual: true })),
        ),
        update::UpdateState::Checking | update::UpdateState::Downloading { .. } => {
            (i18n::t("检查更新"), None)
        }
        update::UpdateState::Available { .. } => {
            (i18n::t("下载"), Some(Message::Update(update::UpdateMsg::Download)))
        }
        update::UpdateState::Ready { .. } => {
            (i18n::t("立即安装"), Some(Message::Update(update::UpdateMsg::Install)))
        }
    };
    controls::btn(label, &controls::btn_pill(), controls::Variant::Primary, action).into()
}
