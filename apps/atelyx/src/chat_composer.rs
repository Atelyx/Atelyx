//! 对话输入区共享组装：面板与画布对话卡同一套输入渲染与动作路由，差异只由作用域决定
//! （草稿 / 引用 / 附件归作用域；Agent 与模型配置按写入目标落到面板覆盖或卡节点配置）。

use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, operation, row, scrollable, stack, Space};
use iced::{border, Length, Padding, Task};
use serde_json::Value;

use crate::canvas_view::CanvasMsg;
use crate::chat_actions::{ChatMsg, MentionPicker, MentionTarget, PendingImage};
use crate::chat_input::TagSource;
use crate::ui::icon::icon;
use crate::ui::text::{ellipsize_estimated, estimate_width};
use crate::ui::{controls, palette as pal, scroll, text};
use crate::{App, Message};
use crate::ui::i18n;

/// 候选行尺寸（缩放前；与搜索结果行同口径）。
const PICKER_ROW_PAD_X: f32 = 10.0;
const PICKER_ROW_PAD_Y: f32 = 5.0;
const PICKER_ROW_LINE_GAP: f32 = 1.0;
const PICKER_ICON: f32 = 12.0;
const PICKER_ROW_GAP: f32 = 6.0;
/// 浮层列表最大高度（缩放前）。
const PICKER_MAX_H: f32 = 224.0;
/// 文字行高倍率（iced 文本默认 `LineHeight::Relative(1.3)`，估算行高随之）。
const PICKER_LINE_RATIO: f32 = 1.3;
/// 画布卡候选的次行标注（卡片没有所在文件夹）。
const CARD_SUB_LABEL: &str = "画布卡片";

/// 工具排尺寸口径（缩放前）：渲染与固定占用核算共用，改一处两处同时生效。
const TOOL_ROW_GAP: f32 = 6.0;
const TOOL_BTN_PAD_X: f32 = 6.0;
const PLUS_ICON_PX: f32 = 13.0;
const SEND_BOX_PX: f32 = 28.0;
const TRIGGER_PAD_X: f32 = 6.0;
const TRIGGER_PAD_Y: f32 = 3.0;
const TRIGGER_ICON_PX: f32 = 12.0;
const TRIGGER_CHEVRON_PX: f32 = 10.0;
const TRIGGER_GAP: f32 = 4.0;
/// 触发钮标签的最小可读宽（屏幕像素，不随缩放）：再窄就整段隐藏，宽度让给发送钮。
const LABEL_MIN_W: f32 = 16.0;

/// 输入区作用域：决定草稿 / 引用 / 附件托盘与消息动作落在谁身上。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerScope {
    /// 面板草稿（普通会话与面板绑定画布卡会话共用；后者的配置目标随会话指向卡）。
    Panel,
    /// 画布卡内输入：草稿归卡运行态，配置目标即本卡。
    Card { node: String },
}

/// Agent / 模型配置写入目标（与草稿作用域正交：面板绑定卡会话 = 面板草稿 + 卡配置）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigScope {
    /// 写面板级覆盖（模型 / 等级随面板持久化，Agent 写会话 agentId）。
    Panel,
    /// 写卡节点配置（`data.agentId` / `providerId` / `model` / `reasoningEffort`，随 `.atlx` 持久化）。
    Card { node: String },
}

/// 面板作用域的配置目标：绑定画布卡会话时写卡节点配置，其余写面板覆盖。
fn config_scope(app: &App, scope: &ComposerScope) -> ConfigScope {
    match scope {
        ComposerScope::Card { node } => ConfigScope::Card { node: node.clone() },
        ComposerScope::Panel => {
            match app.chat.active.as_deref().and_then(crate::canvas_chat::node_of_session) {
                Some(node) => ConfigScope::Card { node: node.to_string() },
                None => ConfigScope::Panel,
            }
        }
    }
}

/// 配置目标卡是否被对端独占编辑（配置属卡内容，锁作用范围内触发钮禁用）。
fn config_locked(app: &App, config: &ConfigScope) -> bool {
    match config {
        ConfigScope::Panel => false,
        ConfigScope::Card { node } => matches!(
            crate::space_actions::conversation_lock_holder(app, node),
            crate::space_actions::LockHolder::Peer { .. }
        ),
    }
}

/// 输入区整体（# 候选浮层 + 附件托盘 + 输入盒：输入面 + 工具排）。
/// 卡作用域下卡运行态缺失返回 None（节点集合与运行态由 `sync_card_chats` 对齐）。
pub fn composer<'a>(
    app: &'a App,
    window: iced::window::Id,
    scope: &ComposerScope,
    scale: f32,
) -> Option<iced::Element<'a, Message>> {
    let (draft, refs, picker, images, route) = match scope {
        ComposerScope::Panel => (
            &app.chat.input,
            &app.chat.mention_refs,
            &app.chat.mention_picker,
            &app.chat.pending_images,
            crate::chat_input::InputRoute::Panel,
        ),
        ComposerScope::Card { node } => {
            let chat = app.canvas.as_ref()?.view.card_chat.get(node)?;
            (
                &chat.draft,
                &chat.mention_refs,
                &chat.mention_picker,
                &chat.pending_images,
                crate::chat_input::InputRoute::Card(node.clone()),
            )
        }
    };
    let streaming = match scope {
        ComposerScope::Card { node } => crate::canvas_chat::is_streaming(app, node),
        ComposerScope::Panel => crate::chat_view::is_streaming(app),
    };
    // 运行中面板输入即插话：占位文案跟着换，免得用户以为按 Enter 会被丢
    let steer = streaming && steer_supported(app, scope);
    // 斜杠命令只挂面板输入区：画布卡的压缩入口在卡头，卡片输入保持纯文本
    let slash_open =
        matches!(scope, ComposerScope::Panel) && slash_command(draft).is_some();
    let s = scale;
    let mut inner = column![].spacing(0).width(Length::Fill);
    if let Some(picker) = picker {
        inner = inner.push(mention_picker_view(app, picker, scope, s));
    }
    if slash_open {
        inner = inner.push(slash_picker_view(s));
    }
    // 自绘输入面（# 标签高亮 / 整标签交互由部件托管）
    let surface = crate::chat_input::Input::new(draft, TagSource::Refs(refs), route)
        .picker_open(picker.is_some())
        .command_open(slash_open)
        .placeholder(if steer {
            i18n::t("输入消息，Enter 插话发送，Shift+Enter 换行")
        } else {
            i18n::t("输入消息，Enter 发送，Shift+Enter 换行")
        })
        .scale(s);
    inner = inner.push(
        container(iced::Element::new(surface))
            .width(Length::Fill)
            .padding(Padding::ZERO.left(2.0 * s).right(2.0 * s).top(8.0 * s)),
    );
    inner = inner.push(
        container(tool_row(app, window, scope, streaming, s))
            .width(Length::Fill)
            .padding(Padding::ZERO.top(4.0 * s)),
    );
    let input_box = container(inner)
        .width(Length::Fill)
        .padding(Padding::new(8.0 * s))
        .style(|_| container::Style {
            background: Some(pal::bg_sunken().into()),
            border: border::Border {
                width: 0.5,
                radius: pal::RADIUS_MD.into(),
                color: pal::border(),
            },
            ..Default::default()
        });
    let mut col = column![].width(Length::Fill);
    if !images.is_empty() {
        col = col.push(image_tray(scope, images, s));
    }
    col = col.push(input_box);
    if let Some(meter) = usage_footer(app, scope, s) {
        col = col.push(
            container(meter)
                .width(Length::Fill)
                .padding(Padding::ZERO.top(4.0 * s)),
        );
    }
    Some(col.into())
}

/// 作用域内的消息列表：卡会话取节点 `messages`，面板会话取会话侧车。
fn session_messages<'a>(app: &'a App, scope: &ComposerScope) -> Option<&'a [Value]> {
    let card_node = match scope {
        ComposerScope::Card { node } => Some(node.clone()),
        ComposerScope::Panel => app
            .chat
            .active
            .as_deref()
            .and_then(crate::canvas_chat::node_of_session)
            .map(str::to_string),
    };
    if let Some(node) = card_node {
        let session = app.canvas.as_ref()?;
        let n = session.data.nodes.iter().find(|n| n.id == node)?;
        return n.data.get("messages")?.as_array().map(Vec::as_slice);
    }
    let id = app.chat.active.as_deref()?;
    let session = app.chat.sessions.iter().find(|s| s["id"].as_str() == Some(id))?;
    session.get("messages")?.as_array().map(Vec::as_slice)
}

/// 生效模型的 (供应商 id, 模型 id)：与模型触发钮同一解析路径。
fn current_pick(app: &App, scope: &ComposerScope) -> Option<(String, String)> {
    if let ConfigScope::Card { node } = config_scope(app, scope) {
        return crate::layout_view::card_model_pick(app, &node);
    }
    let v = app.chat.model_override.as_ref()?;
    let pid = v.get("providerId").and_then(Value::as_str)?;
    let model = v.get("model").and_then(Value::as_str)?;
    Some((pid.to_string(), model.to_string()))
}

/// 生效模型的上下文窗口（模型行没填 = None）。
fn provider_window(app: &App, provider: &str, model: &str) -> Option<u32> {
    app.repo_config
        .providers
        .as_ref()?
        .iter()
        .find(|p| p.id == provider)?
        .models
        .iter()
        .find(|m| m.id == model)?
        .context_window
}

/// 输入区下方用量脚注：左 = 会话累计（总 token + 缓存命中率），右 = 当前上下文占用（条 + 百分比）。
/// 占用取末条消息的 `usage.context`（网关回的上一次请求 prompt 数，精确值）；
/// 窗口未配时只报已用量、不画条——没有分母的百分比是假精确。整段无用量（网关不回计费）不渲染。
fn usage_footer<'a>(
    app: &'a App,
    scope: &ComposerScope,
    s: f32,
) -> Option<iced::Element<'a, Message>> {
    let messages = session_messages(app, scope)?;
    let (mut total, mut prompt, mut cached) = (0u64, 0u64, 0u64);
    for m in messages {
        let Some(u) = m.get("usage") else { continue };
        total += u.get("total").and_then(Value::as_u64).unwrap_or(0);
        prompt += u.get("prompt").and_then(Value::as_u64).unwrap_or(0);
        cached += u.get("cached").and_then(Value::as_u64).unwrap_or(0);
    }
    let used = messages
        .iter()
        .rev()
        .find_map(|m| m.get("usage")?.get("context")?.as_u64().filter(|n| *n > 0));
    if total == 0 && used.is_none() {
        return None;
    }
    let fs = pal::fs_micro() * s;
    let mut line = row![].spacing(6.0 * s).align_y(iced::alignment::Vertical::Center);
    if total > 0 {
        line = line.push(
            text(i18n::fmt("会话 {tokens}", &[("tokens", &crate::chat_stream::token_count(total))]))
                .size(fs)
                .color(pal::text_muted()),
        );
        if prompt > 0 {
            let rate = format!("{:.0}%", cached as f64 / prompt as f64 * 100.0);
            line = line.push(
                text(i18n::fmt("缓存命中 {rate}", &[("rate", &rate)]))
                    .size(fs)
                    .color(pal::text_muted()),
            );
        }
    }
    line = line.push(Space::new().width(Length::Fill));
    if let Some(used) = used {
        let window = current_pick(app, scope)
            .and_then(|(pid, model)| provider_window(app, &pid, &model))
            .map(u64::from);
        if let Some(window) = window {
            let ratio = used as f32 / window.max(1) as f32;
            line = line.push(meter_bar(ratio, s));
            line = line.push(
                text(format!("{:.0}%", ratio * 100.0))
                    .size(fs)
                    .color(if ratio > 0.9 { pal::danger() } else { pal::text_muted() }),
            );
        }
        let used_text = match window {
            Some(w) => format!(
                "{} / {}",
                crate::chat_stream::token_count(used),
                crate::chat_stream::token_count(w)
            ),
            None => crate::chat_stream::token_count(used),
        };
        line = line.push(
            text(i18n::t("上下文").to_string())
                .size(fs)
                .color(pal::text_muted()),
        );
        line = line.push(
            text(used_text)
                .size(fs)
                .color(pal::text_secondary())
                .font(crate::ui::mono()),
        );
    }
    Some(container(line).width(Length::Fill).into())
}

/// 上下文占用细条（宽 56px、高 3px）：超 90% 转危险色，超 70% 转警告色。
fn meter_bar(ratio: f32, s: f32) -> iced::Element<'static, Message> {
    let w = 56.0 * s;
    let h = 3.0 * s;
    let fill = w * ratio.clamp(0.0, 1.0);
    let color = if ratio > 0.9 {
        pal::danger()
    } else if ratio > 0.7 {
        pal::warning()
    } else {
        pal::accent()
    };
    container(
        row![
            container(
                Space::new()
                    .width(Length::Fixed(fill))
                    .height(Length::Fixed(h))
            )
            .style(move |_| container::Style {
                background: Some(color.into()),
                border: border::rounded(h / 2.0),
                ..Default::default()
            }),
            Space::new().width(Length::Fill),
        ]
        .align_y(iced::alignment::Vertical::Center),
    )
    .width(Length::Fixed(w))
    .height(Length::Fixed(h))
    .style(move |_| container::Style {
        background: Some(pal::bg_tertiary().into()),
        border: border::rounded(h / 2.0),
        ..Default::default()
    })
    .into()
}

/// 工具排（输入盒内底部）：左 + / Agent / 模型·等级；右 停止 / 发送。
/// 运行中支持插话的作用域多一个发送钮（插话发送），停止钮另占一格。
/// 宽度按容器实测分配：标签够放给满、不够先截断、再窄整段隐藏，更窄时触发钮一并收起。
fn tool_row<'a>(
    app: &'a App,
    window: iced::window::Id,
    scope: &ComposerScope,
    streaming: bool,
    s: f32,
) -> iced::Element<'a, Message> {
    let config = config_scope(app, scope);
    let scope = scope.clone();
    let steer = streaming && steer_supported(app, &scope);
    let fixed = tool_row_fixed_width(s, steer);
    let label_size = label_font_size(s);
    iced::widget::responsive(move |size| {
        // 连两个触发钮的图标列都放不下：只留 + 与尾部动作钮，避免把发送钮挤出画面
        if size.width < fixed {
            return row![
                plus_trigger(app, window, &scope, s),
                Space::new().width(Length::Fill),
                tail_actions(window, &scope, streaming, steer, s),
            ]
            .spacing(TOOL_ROW_GAP * s)
            .width(Length::Fill)
            .align_y(iced::alignment::Vertical::Center)
            .into();
        }
        let [agent_w, model_w] = label_budgets(
            (size.width - fixed).max(0.0),
            estimate_width(&agent_label(app, &config), label_size),
            estimate_width(&model_full_label(app, &config), label_size),
        );
        row![
            plus_trigger(app, window, &scope, s),
            agent_trigger(app, window, &config, s, agent_w),
            model_trigger(app, window, &config, s, model_w),
            Space::new().width(Length::Fill),
            tail_actions(window, &scope, streaming, steer, s),
        ]
        .spacing(TOOL_ROW_GAP * s)
        .width(Length::Fill)
        .align_y(iced::alignment::Vertical::Center)
        .into()
    })
    // responsive 默认双轴 Fill，不限高会把工具排拉满输入盒剩余高度
    .height(Length::Shrink)
    .into()
}

/// 运行中能否插话：面板会话可以，画布卡会话（卡片输入或面板绑定卡会话）不行——
/// 卡的消息真源在节点上，run 中插话没有可追加的会话侧记录。
fn steer_supported(app: &App, scope: &ComposerScope) -> bool {
    matches!(scope, ComposerScope::Panel)
        && app
            .chat
            .active
            .as_deref()
            .and_then(crate::canvas_chat::node_of_session)
            .is_none()
}

/// 工具排尾部动作：运行中是「停止（+ 插话发送）」，空闲只有发送。
fn tail_actions<'a>(
    window: iced::window::Id,
    scope: &ComposerScope,
    streaming: bool,
    steer: bool,
    s: f32,
) -> iced::Element<'a, Message> {
    let mut actions = row![].spacing(TOOL_ROW_GAP * s).align_y(iced::alignment::Vertical::Center);
    if streaming {
        actions = actions.push(stop_trigger(window, scope, s));
    }
    if !streaming || steer {
        actions = actions.push(send_trigger(window, scope, steer, s));
    }
    actions.into()
}

fn send_stop_msg(scope: &ComposerScope, stop: bool) -> Message {
    match scope {
        ComposerScope::Panel => {
            if stop {
                Message::Chat(ChatMsg::Stop)
            } else {
                Message::Chat(ChatMsg::Send)
            }
        }
        ComposerScope::Card { node } => {
            let msg = if stop {
                crate::canvas_chat::CanvasChatMsg::Stop(node.clone())
            } else {
                crate::canvas_chat::CanvasChatMsg::Send(node.clone())
            };
            Message::Canvas(CanvasMsg::Chat(msg))
        }
    }
}

/// 只留 `+` 与尾部动作钮时的不可压缩宽（子项间距随动作钮个数变化）。
fn tool_row_min_width(s: f32, steer: bool) -> f32 {
    let plus = (PLUS_ICON_PX * s).max(8.0) + 2.0 * TOOL_BTN_PAD_X * s;
    let send = (SEND_BOX_PX * s).max(18.0);
    // 运行中：停止钮 + 插话发送钮，三段间距；空闲：只有发送钮，两段间距
    plus + send + 2.0 * TOOL_ROW_GAP * s + if steer { send + TOOL_ROW_GAP * s } else { 0.0 }
}

/// 工具排里不可压缩的宽度合计：最小排布 + 两个触发钮的宽度与间距。
/// 标签只能在这之外的余量里分配（漏算任一项都会把发送钮挤出面板）。
fn tool_row_fixed_width(s: f32, steer: bool) -> f32 {
    tool_row_min_width(s, steer) + 2.0 * TOOL_ROW_GAP * s + 2.0 * trigger_chrome_width(s)
}

fn trigger_icon_px(s: f32) -> f32 {
    (TRIGGER_ICON_PX * s).clamp(8.0, 14.0)
}

fn trigger_chevron_px(s: f32) -> f32 {
    (TRIGGER_CHEVRON_PX * s).clamp(7.0, 12.0)
}

fn trigger_gap(s: f32) -> f32 {
    (TRIGGER_GAP * s).max(1.0)
}

fn label_font_size(s: f32) -> f32 {
    (pal::fs_micro() * s).max(8.0)
}

/// 触发钮除标签外的固定宽：左右内衬 + 图标 + 箭头 + 两段内间距。
fn trigger_chrome_width(s: f32) -> f32 {
    2.0 * TRIGGER_PAD_X * s + trigger_icon_px(s) + trigger_chevron_px(s) + 2.0 * trigger_gap(s)
}

/// 触发钮高度（上下内衬 + 单行内容高），截断提示按它锚在钮下方。
fn trigger_height(s: f32) -> f32 {
    2.0 * TRIGGER_PAD_Y * s + (label_font_size(s) * PICKER_LINE_RATIO).max(trigger_icon_px(s))
}

/// 两个触发钮标签的可用宽：合计够放就各取固有宽；不够时短的一侧拿满、另一侧吃余量；
/// 任一侧被截到低于最小可读宽则两侧一起隐藏（返回 None），把宽度让给发送钮。
fn label_budgets(total: f32, agent: f32, model: f32) -> [Option<f32>; 2] {
    let (agent_w, model_w) = if agent + model <= total {
        (agent, model)
    } else if agent <= total / 2.0 {
        (agent, total - agent)
    } else if model <= total / 2.0 {
        (total - model, model)
    } else {
        (total / 2.0, total / 2.0)
    };
    // 固有宽本就低于最小可读宽的短名（如两三个字母）不算被截断，照原样显示
    let readable = |budget: f32, intrinsic: f32| budget >= intrinsic.min(LABEL_MIN_W);
    if readable(agent_w, agent) && readable(model_w, model) {
        [Some(agent_w), Some(model_w)]
    } else {
        [None, None]
    }
}

/// `+` 菜单触发钮（弹层归属本作用域的输入区）。
fn plus_trigger<'a>(
    app: &'a App,
    window: iced::window::Id,
    scope: &ComposerScope,
    s: f32,
) -> iced::Element<'a, Message> {
    let open = app.popup.as_ref().is_some_and(|(_, open)| {
        matches!(&open.state, crate::layout_view::PopupState::ChatPlusMenu { scope: open } if *open == *scope)
    });
    button(icon(
        "plus",
        (PLUS_ICON_PX * s).max(8.0),
        if open { pal::accent() } else { pal::text_secondary() },
    ))
    .padding(Padding::new(TOOL_BTN_PAD_X * s).vertical(4.0 * s))
    .style(controls::row_style(false, pal::RADIUS_XS))
    .on_press(crate::layout_view::btn_popup_min(
        window,
        app.cursor_for(window),
        crate::layout_view::PopupState::ChatPlusMenu { scope: scope.clone() },
        0.0,
    ))
    .into()
}

/// 发送圆钮；运行中即插话发送（进当前回复的下一步边界）。
fn send_trigger<'a>(
    window: iced::window::Id,
    scope: &ComposerScope,
    steer: bool,
    s: f32,
) -> iced::Element<'a, Message> {
    let box_px = (SEND_BOX_PX * s).max(18.0);
    let tip = if steer {
        i18n::t("插话发送（Enter）")
    } else {
        i18n::t("发送（Enter）")
    };
    controls::icon_button(
        "arrow-up",
        (14.0 * s).max(9.0),
        box_px,
        controls::Variant::Primary,
        Some(send_stop_msg(scope, false)),
        Some((window, tip.to_string())),
    )
}

/// 停止生成圆钮（只在运行中出现）。
fn stop_trigger<'a>(
    window: iced::window::Id,
    scope: &ComposerScope,
    s: f32,
) -> iced::Element<'a, Message> {
    controls::icon_button(
        "square",
        (14.0 * s).max(9.0),
        (SEND_BOX_PX * s).max(18.0),
        controls::Variant::Secondary,
        Some(send_stop_msg(scope, true)),
        Some((window, i18n::t("停止生成").to_string())),
    )
}

/// 标签被截断时给触发钮挂悬停全文，未截断不挂（避免多余提示）。
fn truncated_tip<'a>(
    trigger: impl Into<iced::Element<'a, Message>>,
    window: iced::window::Id,
    full: String,
    s: f32,
) -> iced::Element<'a, Message> {
    let area = iced::widget::mouse_area(trigger);
    crate::hover_tip::with_tip(area, window, full, trigger_height(s)).into()
}

/// Agent 配置当前显示名（缺省 = 内置「对话」）。
fn agent_label(app: &App, config: &ConfigScope) -> String {
    let id = match config {
        ConfigScope::Panel => app.chat.active_agent_id(),
        ConfigScope::Card { node } => app
            .canvas
            .as_ref()
            .and_then(|s| s.data.nodes.iter().find(|n| &n.id == node))
            .and_then(|n| n.data.get("agentId").and_then(Value::as_str).map(str::to_string)),
    };
    match id {
        Some(id) => app
            .agents
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.clone())
            .unwrap_or(id),
        None => i18n::t("对话").to_string(),
    }
}

/// 模型与推理等级文案（面板读面板覆盖，卡作用域读卡节点配置）。
fn model_parts(app: &App, config: &ConfigScope) -> (String, String) {
    match config {
        ConfigScope::Panel => (
            crate::layout_view::chat_model_trigger_label(app),
            crate::layout_view::chat_effort_label(app).to_string(),
        ),
        ConfigScope::Card { node } => (
            crate::layout_view::canvas_card_model_label(app, node),
            crate::layout_view::canvas_card_effort_label(app, node).to_string(),
        ),
    }
}

/// 模型钮完整文案「模型 · 推理等级」。
fn model_full_label(app: &App, config: &ConfigScope) -> String {
    let (model, effort) = model_parts(app, config);
    format!("{model} · {effort}")
}

/// 宽度不足时只截模型名、保留 `· 推理等级`；等级也放不下才截整串。
fn model_label_text(model: &str, effort: &str, max_w: f32, size: f32) -> String {
    let full = format!("{model} · {effort}");
    if estimate_width(&full, size) <= max_w {
        return full;
    }
    let tail = format!(" · {effort}");
    let tail_w = estimate_width(&tail, size);
    if max_w > tail_w {
        let short = format!("{}{tail}", ellipsize_estimated(model, max_w - tail_w, size));
        if estimate_width(&short, size) <= max_w {
            return short;
        }
    }
    ellipsize_estimated(&full, max_w, size)
}

/// Agent 触发钮：标签按可用宽截断，截断时悬停出全名。
fn agent_trigger<'a>(
    app: &'a App,
    window: iced::window::Id,
    config: &ConfigScope,
    s: f32,
    label_w: Option<f32>,
) -> iced::Element<'a, Message> {
    let locked = config_locked(app, config);
    let full = agent_label(app, config);
    let mut truncated = None;
    let mut content = row![icon("bot", trigger_icon_px(s), pal::text_secondary())]
        .spacing(trigger_gap(s))
        .align_y(iced::alignment::Vertical::Center);
    if let Some(w) = label_w {
        let shown = ellipsize_estimated(&full, w, label_font_size(s));
        if shown != full {
            truncated = Some(full.clone());
        }
        content = content.push(
            text(shown)
                .size(label_font_size(s))
                .wrapping(Wrapping::None)
                .color(pal::text_secondary()),
        );
    } else {
        // 窄宽整段隐藏标签：退化为图标时悬停仍给全名
        truncated = Some(full.clone());
    }
    if locked {
        truncated = Some(i18n::fmt("{full}（对端正在编辑该卡配置，暂不可改）", &[("full", &full.to_string())]));
    }
    content = content.push(icon("chevron-down", trigger_chevron_px(s), pal::text_muted()));
    let btn = button(content)
        .padding(Padding::new(TRIGGER_PAD_X * s).vertical(TRIGGER_PAD_Y * s))
        .style(controls::row_style(false, pal::RADIUS_XS))
        .on_press_maybe((!locked).then(|| {
            crate::layout_view::btn_popup_min(
                window,
                app.cursor_for(window),
                crate::layout_view::PopupState::ChatAgentMenu { scope: config.clone() },
                0.0,
            )
        }));
    match truncated {
        Some(full) => truncated_tip(btn, window, full, s),
        None => btn.into(),
    }
}

/// 模型/推理等级复合触发钮：显示「模型 · 等级」，两级菜单分别设置。
fn model_trigger<'a>(
    app: &'a App,
    window: iced::window::Id,
    config: &ConfigScope,
    s: f32,
    label_w: Option<f32>,
) -> iced::Element<'a, Message> {
    let (model, effort) = model_parts(app, config);
    let full = format!("{model} · {effort}");
    let locked = config_locked(app, config);
    let mut truncated = None;
    let mut content = row![icon("sparkles", trigger_icon_px(s), pal::text_secondary())]
        .spacing(trigger_gap(s))
        .align_y(iced::alignment::Vertical::Center);
    if let Some(w) = label_w {
        let shown = model_label_text(&model, &effort, w, label_font_size(s));
        if shown != full {
            truncated = Some(full.clone());
        }
        content = content.push(
            text(shown)
                .size(label_font_size(s))
                .wrapping(Wrapping::None)
                .color(pal::text_secondary()),
        );
    } else {
        // 窄宽整段隐藏标签：退化为图标时悬停仍给全名
        truncated = Some(full.clone());
    }
    if locked {
        truncated = Some(i18n::fmt("{full}（对端正在编辑该卡配置，暂不可改）", &[("full", &full.to_string())]));
    }
    content = content.push(icon("chevron-down", trigger_chevron_px(s), pal::text_muted()));
    let btn = button(content)
        .padding(Padding::new(TRIGGER_PAD_X * s).vertical(TRIGGER_PAD_Y * s))
        .style(controls::row_style(false, pal::RADIUS_XS))
        .on_press_maybe((!locked).then(|| {
            crate::layout_view::btn_popup_min(
                window,
                app.cursor_for(window),
                crate::layout_view::PopupState::ChatModelMenu { scope: config.clone() },
                0.0,
            )
        }));
    match truncated {
        Some(full) => truncated_tip(btn, window, full, s),
        None => btn.into(),
    }
}

/// 斜杠命令「会话压缩」的名称与英文别名（查询按子串匹配，空查询恒命中）。
const SLASH_COMPACT_NAME: &str = "会话压缩";
const SLASH_COMPACT_ALIAS: &str = "compact";

/// 面板输入区的斜杠命令触发点：`/` 在行首且其后到光标无空白，查询命中命令名或别名。
/// 返回 `/` 的字节位置（命令落地时从该处到光标整段从草稿移除）。
pub(crate) fn slash_command(draft: &crate::chat_input::Draft) -> Option<usize> {
    let at = draft.active_slash_at()?;
    let caret = draft.caret.min(draft.text.len());
    let query = draft.text[at + 1..caret].to_lowercase();
    let hit = query.is_empty()
        || SLASH_COMPACT_NAME.contains(&query)
        || SLASH_COMPACT_ALIAS.contains(&query);
    hit.then_some(at)
}

/// 斜杠命令浮层（输入面上方单行：图标 + 命令名 + 用途）。
fn slash_picker_view(s: f32) -> iced::Element<'static, Message> {
    let row = row![
        icon("layers", (PICKER_ICON * s).clamp(9.0, 14.0), pal::accent()),
        text(SLASH_COMPACT_NAME.to_string())
            .size((pal::fs_caption() * s).max(9.0))
            .color(pal::text_primary()),
        Space::new().width(Length::Fill),
        text(i18n::t("压缩以上对话内容").to_string())
            .size((pal::fs_micro() * s).max(8.0))
            .color(pal::text_muted()),
    ]
    .spacing((PICKER_ROW_GAP * s).max(2.0))
    .align_y(iced::alignment::Vertical::Center);
    let command = button(row)
        .width(Length::Fill)
        .padding(
            Padding::ZERO
                .horizontal((PICKER_ROW_PAD_X * s).max(2.0))
                .vertical((PICKER_ROW_PAD_Y * s).max(2.0)),
        )
        .style(controls::row_style(true, pal::RADIUS_SM))
        .on_press(Message::Chat(ChatMsg::SlashCompact));
    container(command)
        .width(Length::Fill)
        .style(|_| container::Style {
            background: Some(pal::bg_secondary().into()),
            border: border::Border {
                width: 0.5,
                radius: pal::RADIUS_MD.into(),
                color: pal::border(),
            },
            ..Default::default()
        })
        .into()
}

/// # 引用候选浮层（输入面上方；画布卡目标与仓库文件混排，字号随缩放）。
/// 条目为双行卡片：主行文件名（按可用宽省略，不换行）+ 次行所在文件夹；
/// 键盘选中的项用强调底色，其余项悬停时出浅底反馈。
fn mention_picker_view<'a>(
    app: &'a App,
    picker: &'a MentionPicker,
    scope: &ComposerScope,
    s: f32,
) -> iced::Element<'a, Message> {
    // 候选行的点击消息只差作用域来源：卡作用域把节点 id 取出来，浮层闭包不持有 scope 借用
    let card_node = match scope {
        ComposerScope::Panel => None,
        ComposerScope::Card { node } => Some(node.clone()),
    };
    let pad_x = PICKER_ROW_PAD_X * s;
    let pad_y = (PICKER_ROW_PAD_Y * s).max(2.0);
    let icon_px = (PICKER_ICON * s).clamp(9.0, 14.0);
    let gap = (PICKER_ROW_GAP * s).max(2.0);
    let indent = icon_px + gap;
    let fs_name = (pal::fs_caption() * s).max(9.0);
    let fs_sub = (pal::fs_micro() * s).max(8.0);
    let list = iced::widget::responsive(move |size| {
        // 主行可用宽 = 浮层宽 − 行内衬 − 图标列；次行再缩进一个图标列
        let name_w = (size.width - pad_x * 2.0 - indent).max(0.0);
        let sub_w = (name_w - indent).max(0.0);
        let rows = picker.candidates.iter().enumerate().map(|(i, target)| {
            let selected = i == picker.selected;
            let (icon_name, name) = match target {
                MentionTarget::Vault { rel, is_dir } => {
                    let icon_name = if *is_dir {
                        "folder"
                    } else {
                        match atelyx_core::ai::refs::kind_of_file(rel) {
                            Some(atelyx_core::ai::refs::RefKind::Table) => "table",
                            Some(atelyx_core::ai::refs::RefKind::Canvas) => "layers",
                            _ => "file-text",
                        }
                    };
                    let name = rel.rsplit('/').next().unwrap_or(rel).to_string();
                    (icon_name, name)
                }
                MentionTarget::Card { node_id } => {
                    let title = app
                        .canvas
                        .as_ref()
                        .and_then(|cvs| cvs.data.nodes.iter().find(|n| &n.id == node_id))
                        .map(crate::canvas_chat::card_title)
                        .unwrap_or_else(|| node_id.clone());
                    ("box", title)
                }
            };
            let press = match &card_node {
                None => Message::Chat(ChatMsg::MentionPick(i)),
                Some(node) => Message::Canvas(CanvasMsg::Chat(
                    crate::canvas_chat::CanvasChatMsg::MentionPick { node: node.clone(), index: i },
                )),
            };
            let mut lines = column![
                row![
                    icon(
                        icon_name,
                        icon_px,
                        if selected { pal::accent() } else { pal::text_secondary() },
                    ),
                    text(ellipsize_estimated(&name, name_w, fs_name))
                        .size(fs_name)
                        .wrapping(Wrapping::None)
                        .color(if selected { pal::text_primary() } else { pal::text_secondary() }),
                ]
                .spacing(gap)
                .align_y(iced::alignment::Vertical::Center),
            ]
            .spacing((PICKER_ROW_LINE_GAP * s).max(1.0));
            if let Some(sub) = picker_row_sub(target) {
                lines = lines.push(
                    container(
                        text(ellipsize_estimated(sub, sub_w, fs_sub))
                            .size(fs_sub)
                            .wrapping(Wrapping::None)
                            .color(pal::text_muted()),
                    )
                    .padding(Padding::ZERO.left(indent)),
                );
            }
            button(container(lines).width(Length::Fill))
                .width(Length::Fill)
                .padding(Padding::ZERO.horizontal(pad_x).vertical(pad_y))
                .style(controls::row_style(selected, pal::RADIUS_SM))
                .on_press(press)
        });
        column(rows.map(iced::Element::from)).spacing(0).width(Length::Fill).into()
    })
    .height(Length::Shrink);
    let list = container(
        scroll::v(list).id(mention_scroll_id(scope)).height(Length::Shrink).width(Length::Fill),
    )
    .max_height(PICKER_MAX_H * s);
    container(list)
        .width(Length::Fill)
        .style(|_| container::Style {
            background: Some(pal::bg_secondary().into()),
            border: border::Border {
                width: 0.5,
                radius: pal::RADIUS_MD.into(),
                color: pal::border(),
            },
            ..Default::default()
        })
        .into()
}

/// 候选浮层滚动区 id：面板与任一画布卡各一份（同屏并存时不互相定位）。
pub(crate) fn mention_scroll_id(scope: &ComposerScope) -> iced::widget::Id {
    match scope {
        ComposerScope::Panel => iced::widget::Id::new("chat-mention"),
        ComposerScope::Card { node } => {
            iced::widget::Id::from(format!("chat-mention-card:{node}"))
        }
    }
}

/// 选中项跟滚：把选中行带回可视区（未溢出、选中行本就在可视区内时不移动）。
pub(crate) fn mention_follow(
    scope: &ComposerScope,
    picker: &MentionPicker,
    scale: f32,
) -> Task<Message> {
    let heights: Vec<f32> = picker.candidates.iter().map(|t| picker_row_h(t, scale)).collect();
    let y = follow_ratio(&heights, picker.selected, PICKER_MAX_H * scale);
    operation::snap_to(mention_scroll_id(scope), scrollable::RelativeOffset { x: 0.0, y })
}

/// 候选行高（与浮层行排布同源：内衬 + 文字行高，次行另加行距）。
fn picker_row_h(target: &MentionTarget, scale: f32) -> f32 {
    let pad_y = (PICKER_ROW_PAD_Y * scale).max(2.0);
    let mut h = pad_y * 2.0 + (pal::fs_caption() * scale).max(9.0) * PICKER_LINE_RATIO;
    if picker_row_sub(target).is_some() {
        let gap = (PICKER_ROW_LINE_GAP * scale).max(1.0);
        h += gap + (pal::fs_micro() * scale).max(8.0) * PICKER_LINE_RATIO;
    }
    h
}

/// 候选的次行文本：仓库文件取所在文件夹（仓库根下的文件没有次行），画布卡给固定标注。
fn picker_row_sub(target: &MentionTarget) -> Option<&str> {
    match target {
        MentionTarget::Vault { rel, .. } => rel.rsplit_once('/').map(|(dir, _)| dir),
        MentionTarget::Card { .. } => Some(CARD_SUB_LABEL),
    }
}

/// 选中行跟滚的相对位置：滚动量取「选中行底缘贴到可视区底缘」，未越过时不滚。
/// 行高逐行累加（候选分单行 / 双行，不能按等行高折算）。
fn follow_ratio(heights: &[f32], selected: usize, viewport: f32) -> f32 {
    let total: f32 = heights.iter().sum();
    let range = total - viewport;
    if heights.is_empty() || range <= 0.0 {
        return 0.0;
    }
    let selected = selected.min(heights.len() - 1);
    let bottom: f32 = heights[..=selected].iter().sum();
    ((bottom - viewport).max(0.0) / range).clamp(0.0, 1.0)
}

/// 待发送图片托盘：输入盒上方一行缩略图 chip（文件名不上屏，多张靠画面本身区分；点整块移除）。
fn image_tray<'a>(
    scope: &ComposerScope,
    images: &'a [PendingImage],
    s: f32,
) -> iced::Element<'a, Message> {
    let side = (38.0 * s).clamp(26.0, 46.0);
    let radius = pal::RADIUS_SM;
    let chips = images.iter().enumerate().map(|(i, img)| {
        let remove = match scope {
            ComposerScope::Panel => Message::Chat(ChatMsg::RemoveAttachment(i)),
            ComposerScope::Card { node } => Message::Canvas(CanvasMsg::Chat(
                crate::canvas_chat::CanvasChatMsg::RemoveAttachment { node: node.clone(), index: i },
            )),
        };
        // 右上角删除角标叠在缩略图上：整块点击仍是移除，角标只是让「点掉它」有明确落点
        let tile = stack![
            iced::widget::image(img.thumb.clone())
                .width(Length::Fixed(side))
                .height(Length::Fixed(side))
                .content_fit(iced::ContentFit::Cover)
                .border_radius(radius),
            container(icon("x", (9.0 * s).clamp(7.0, 11.0), pal::text_on(pal::scrim())))
                .padding((3.0 * s).max(1.5))
                .style(|_| container::Style {
                    background: Some(pal::scrim().into()),
                    border: border::rounded(999.0),
                    ..Default::default()
                })
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(iced::alignment::Horizontal::Right)
                .align_y(iced::alignment::Vertical::Top),
        ];
        button(tile)
            .padding(0)
            .style(move |_t, status| button::Style {
                background: None,
                border: border::rounded(radius)
                    .color(match status {
                        button::Status::Hovered | button::Status::Pressed => pal::border_strong(),
                        _ => pal::border(),
                    })
                    .width(1.0),
                ..button::Style::default()
            })
            .on_press(remove)
    });
    container(scroll::v(row(chips.map(iced::Element::from)).spacing(6.0 * s)))
        .width(Length::Fill)
        .padding(Padding::new(12.0 * s).top(8.0 * s).bottom(0.0))
        .into()
}

/// 对话卡头控制段（流式标注 + 压缩）：浮层内容锚在卡头右段，
/// 标题省略宽度由画布侧 `canvas_view::header_ctrl_reserve` 预留同一定额。
/// Agent 与模型选择在输入区工具排（面板与卡同构），不重复放卡头。
/// 被对端独占编辑时压缩禁用（配置属卡内容，锁作用范围内不写）。
pub fn card_header_controls<'a>(
    app: &'a App,
    window: iced::window::Id,
    node: &'a atelyx_core::vault::CanvasFileNode,
    zoom: f32,
) -> iced::Element<'a, Message> {
    use crate::canvas_chat::CanvasChatMsg;
    let s = zoom;
    let node_id = &node.id;
    let locked = matches!(
        crate::space_actions::conversation_lock_holder(app, node_id),
        crate::space_actions::LockHolder::Peer { .. }
    );
    let streaming = crate::canvas_chat::is_streaming(app, node_id);
    let compacting = app
        .canvas
        .as_ref()
        .and_then(|cvs| cvs.view.card_chat.get(node_id))
        .is_some_and(|c| c.compacting);
    let mut row = row![].spacing((4.0 * s).max(1.0)).align_y(iced::alignment::Vertical::Center);
    row = row.push(Space::new().width(Length::Fill));
    // 流式占位槽：固定宽度让压缩钮不随流式起止横移
    let slot = (12.0 * s).clamp(8.0, 14.0);
    row = row.push(if streaming {
        iced::Element::from(icon("loader", slot, pal::accent()))
    } else {
        Space::new().width(Length::Fixed(slot)).into()
    });
    row = row.push(if compacting {
        controls::icon_button(
            "loader",
            (13.0 * s).clamp(8.0, 14.0),
            (24.0 * s).clamp(16.0, 26.0),
            controls::Variant::Ghost,
            None,
            None,
        )
    } else {
        controls::icon_button(
            "layers",
            (13.0 * s).clamp(8.0, 14.0),
            (24.0 * s).clamp(16.0, 26.0),
            controls::Variant::Ghost,
            (!streaming && !locked)
                .then(|| Message::Canvas(CanvasMsg::Chat(CanvasChatMsg::Compact(node_id.clone())))),
            Some((window, "压缩会话历史（折叠为摘要，原文保留）".to_string())),
        )
    });
    container(row)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_y(iced::alignment::Vertical::Center)
        .padding(Padding::ZERO.right((8.0 * s).max(2.0)))
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 选中行在首屏内不滚、越过底缘后按行贴底、末条滚到最底。
    #[test]
    fn follow_ratio_keeps_selection_visible() {
        let rows = [20.0f32; 10];
        assert_eq!(follow_ratio(&rows, 0, 60.0), 0.0);
        assert_eq!(follow_ratio(&rows, 2, 60.0), 0.0, "选中行仍整行在可视区内");
        // 第 4 行底缘越界 = 只滚一行，不是整屏
        let ratio = follow_ratio(&rows, 3, 60.0);
        assert!((ratio - 20.0 / 140.0).abs() < 1e-6, "越界一行滚一行：{ratio}");
        assert_eq!(follow_ratio(&rows, 9, 60.0), 1.0, "末条滚到底");
        assert_eq!(follow_ratio(&rows, 5, 400.0), 0.0, "未溢出不滚");
        assert_eq!(follow_ratio(&[], 0, 60.0), 0.0);
    }

    /// 单行与双行混排时按各自行高累加，不能按等行高折算。
    #[test]
    fn follow_ratio_accumulates_mixed_row_heights() {
        let rows = [26.0, 42.0, 26.0, 42.0];
        // 可视 68 = 26 + 42：选中第 2 行恰好贴底，不必滚
        assert_eq!(follow_ratio(&rows, 1, 68.0), 0.0);
        // 末行底缘 136，可视 68 → 滚到底
        assert_eq!(follow_ratio(&rows, 3, 68.0), 1.0);
    }

    /// 次行只在有内容时出现：仓库根下的文件单行，卡片恒双行。
    #[test]
    fn sub_line_only_for_nested_files_and_cards() {
        let file = |rel: &str| MentionTarget::Vault { rel: rel.into(), is_dir: false };
        assert_eq!(picker_row_sub(&file("甲.md")), None);
        assert_eq!(picker_row_sub(&file("笔记/乙.md")), Some("笔记"));
        assert_eq!(
            picker_row_sub(&MentionTarget::Card { node_id: "n1".into() }),
            Some(CARD_SUB_LABEL)
        );
        assert!(picker_row_h(&file("笔记/乙.md"), 1.0) > picker_row_h(&file("甲.md"), 1.0));
    }

    /// 斜杠命令只认行首触发段，查询按命令名 / 别名过滤；查询不命中或已离开行首即不出现。
    #[test]
    fn slash_command_matches_compact_only() {
        let draft = crate::chat_input::Draft::with_text;
        assert_eq!(slash_command(&draft("/")), Some(0));
        assert_eq!(slash_command(&draft("/压")), Some(0));
        assert_eq!(slash_command(&draft("/compact")), Some(0));
        // 换行后行首：返回该行行首的字节位置
        assert_eq!(slash_command(&draft("第一行\n/会")), Some(10));
        assert_eq!(slash_command(&draft("/x")), None);
        assert_eq!(slash_command(&draft("路径/")), None);
        // 空草稿 / 只有空白 / 命令后跟空格都不算命令段
        assert_eq!(slash_command(&draft("")), None);
        assert_eq!(slash_command(&draft("/压缩 内容")), None);
    }

    /// 标签分栏：两侧都够放就各给固有宽；不够时短的一侧拿满、长的一侧吃余量；
    /// 任一侧被截到低于最小可读宽就整组隐藏（发送钮不许被挤出）。
    #[test]
    fn label_budgets_share_remaining_width() {
        assert_eq!(label_budgets(400.0, 56.0, 180.0), [Some(56.0), Some(180.0)]);
        assert_eq!(label_budgets(120.0, 40.0, 300.0), [Some(40.0), Some(80.0)]);
        assert_eq!(label_budgets(100.0, 300.0, 40.0), [Some(60.0), Some(40.0)]);
        assert_eq!(label_budgets(120.0, 200.0, 200.0), [Some(60.0), Some(60.0)]);
        assert_eq!(label_budgets(20.0, 200.0, 200.0), [None, None]);
        // 短名（固有宽小于最小可读宽）没被截断就不算不可读，不能连带隐藏另一侧
        assert_eq!(label_budgets(400.0, 11.0, 180.0), [Some(11.0), Some(180.0)]);
    }

    /// 模型文案先截模型名、保留「· 推理等级」；等级都放不下才退化成截整串。
    #[test]
    fn model_label_keeps_effort_when_narrow() {
        let size = 10.0;
        let model = "官网-deepseek-v4.1-flash";
        assert_eq!(model_label_text(model, "默认", 400.0, size), i18n::fmt("{model} · 默认", &[("model", model)]));
        let budget = estimate_width("官网-… · 默认", size) + 1.0;
        let shown = model_label_text(model, "默认", budget, size);
        assert!(shown.ends_with(" · 默认"), "{shown}");
        assert!(estimate_width(&shown, size) <= budget, "{shown}");
        let shown = model_label_text(model, "默认", 20.0, size);
        assert!(estimate_width(&shown, size) <= 20.0, "{shown}");
    }

    /// 固定占用 = `+` 钮 + 发送钮 + 四个行间距 + 两个触发钮的图形列（运行中再加停止钮与其间距）；
    /// 漏算任一项，标签就会把发送钮挤出面板；最窄兜底只看最小排布（这条锁住核算公式）。
    #[test]
    fn fixed_width_accounts_for_every_tool() {
        // 1x：plus 13+12、send 28、间距 4×6、触发钮 (12+12+10+8)
        assert!((tool_row_fixed_width(1.0, false) - 161.0).abs() < 1e-3);
        // 运行中多一个停止钮 + 一段间距
        assert!((tool_row_fixed_width(1.0, true) - 195.0).abs() < 1e-3);
        // 收掉两个触发钮后只剩 plus + send + 两段间距，最窄面板也要放得下
        assert!((tool_row_min_width(1.0, false) - 65.0).abs() < 1e-3);
        assert!((tool_row_min_width(1.0, true) - 99.0).abs() < 1e-3);
    }
}
