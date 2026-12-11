//! 对话消息流渲染段：面板消息区与画布对话卡共用的可嵌入纯渲染层。
//! 文档缓存 / 图片句柄 / 折叠展开集 / 失败重试表经 [`StreamCtx`] 显式注入；
//! 消息操作钮由操作钩子提供，钩子内部按只读与消息条件决定是否出钮。

use std::collections::{HashMap, HashSet};

use iced::widget::text::{Span, Wrapping};
use iced::widget::{button, column, container, row, space};
use iced::{border, Length, Padding};
use serde_json::Value;

use crate::chat_actions::ChatMsg;
use crate::markdown_select::{ChatSelection, SelectRun, SelectScope, SelectableRich};
use crate::markdown_view::LinkTarget;
use crate::ui::icon::icon;
use crate::ui::{controls, palette as pal};
use crate::ui::scroll;
use crate::ui::text;
use crate::Message;
use crate::ui::i18n;

/// 折叠块开合的消息路由（开合状态落在谁的视图状态里由调用方定）。
#[derive(Debug, Clone, Copy)]
pub enum ToggleRoute {
    /// 对话面板：`ChatState.expanded`。
    Panel,
    /// 画布对话卡：画布会话视图状态。
    Canvas,
}

/// 消息操作按钮行钩子：参数 = (消息, 是否 assistant)，是否出钮由钩子按只读等条件决定。
pub type ActionsHook<'a> =
    Box<dyn for<'m> Fn(&'m Value, bool) -> iced::Element<'a, Message> + 'a>;

/// 请求重试的瞬时界面态（run 事件注入；首个增量 / 终态即清，不写会话）。
#[derive(Debug, Clone)]
pub struct RetryNotice {
    pub attempt: u32,
    /// 有界退避上限；0 = 无上限（等服务就绪）。
    pub max_attempts: u32,
    pub delay: std::time::Duration,
    /// true = 服务未就绪（本地模型加载等），按固定间隔探测。
    pub ready: bool,
    pub reason: String,
    /// 本次等待起点：倒计时与已等时长都按它算。
    pub started: std::time::Instant,
}

impl RetryNotice {
    /// 折叠态摘要：就绪等待报已等时长，退避报倒计时，到点改「正在重试」。
    fn summary(&self) -> String {
        let waited = self.started.elapsed();
        if self.ready {
            // 就绪等待只有时长有意义：探测次数是内部节拍，不该每秒跳数字
            let secs = waited.as_secs();
            if secs == 0 {
                "正在等待服务就绪".to_string()
            } else {
                i18n::fmt("已等 {secs}s", &[("secs", &secs.to_string())])
            }
        } else {
            let remaining = self.delay.saturating_sub(waited);
            let secs = remaining.as_millis().div_ceil(1000) as u64;
            if secs > 0 {
                format!("{secs}s 后重试（{}/{}）", self.attempt, self.max_attempts)
            } else {
                i18n::fmt("正在重试（{p0}/{p1}）", &[("p0", &(self.attempt).to_string()), ("p1", &(self.max_attempts).to_string())])
            }
        }
    }
}

/// 重试等待行：折叠态一行摘要，展开态给等待口径与失败原因（与思考 / 工具块同形态）。
fn retry_block<'a>(
    ctx: &StreamCtx<'a>,
    notice: &'a RetryNotice,
    message_id: &str,
) -> iced::Element<'a, Message> {
    let key = format!("{message_id}:retry");
    let waits = if notice.max_attempts == 0 {
        format!("每 {} 秒探测一次，服务就绪后自动继续", notice.delay.as_secs().max(1))
    } else {
        format!(
            "第 {} 次重试（上限 {}）· 等待 {} 毫秒",
            notice.attempt,
            notice.max_attempts,
            notice.delay.as_millis()
        )
    };
    details_block(
        ctx,
        &key,
        StepBlock {
            leading: vec![icon("loader", 12.0 * ctx.scale, pal::text_muted())],
            title: if notice.ready { "等待服务就绪" } else { "请求重试" }.to_string(),
            summary: notice.summary(),
            mono_summary: false,
            body: Some(step_text_body(
                &format!("{waits}\n\n失败原因：{}", notice.reason),
                ctx.scale,
            )),
            empty_hint: "",
            card: true,
        },
    )
}

/// 消息流渲染上下文。
pub struct StreamCtx<'a> {
    /// 消息正文 markdown 解析缓存（键 = 源哈希 / 源 + 引用签名哈希；未命中回落纯文本）。
    pub docs: &'a HashMap<u64, atelyx_core::markdown::MarkdownDocument>,
    /// 图片句柄缓存（键 = 相对路径；未命中回落占位块）。
    pub images: &'a crate::markdown_view::ImageHandles,
    /// 附件图片失败重试表（键 = 相对路径；用尽即显示失败占位）。
    pub images_failed: &'a HashMap<String, crate::ImageRetry>,
    /// 折叠块展开集（键 = 消息 id + 步骤序）。
    pub expanded: &'a HashSet<String>,
    /// 主题（markdown 渲染取色）。
    pub theme: &'a iced::Theme,
    /// 渲染缩放系数（画布卡浮层传视口缩放；面板传 1.0）：字号、图标与留白均按此等比。
    pub scale: f32,
    /// 消息操作按钮行钩子（None = 该渲染实例不出操作钮）。
    pub actions: Option<ActionsHook<'a>>,
    /// 流式中的消息 id（None = 无流式态；画布只读流恒 None）。
    pub streaming_id: Option<&'a str>,
    /// 当前流式消息的重试等待态（None = 无重试在途）。
    pub retry: Option<&'a RetryNotice>,
    /// 请求已发出、尚无输出时的已等时长（有输出即由编排方清掉）。
    pub waiting: Option<std::time::Duration>,
    /// 折叠块开合的消息路由。
    pub toggle: ToggleRoute,
    /// 正文可拖选（对话面板；画布只读流为假）。
    pub selectable: bool,
    /// 应用层对话选区（按消息段隔离；`selectable` 为假时不消费）。
    pub selection: Option<&'a ChatSelection>,
}

/// 正文渲染的只读参数（不含操作钩子与展开集）：可整体拷进 `responsive` 闭包按实际宽度重排。
#[derive(Clone, Copy)]
struct BodyCtx<'a> {
    docs: &'a HashMap<u64, atelyx_core::markdown::MarkdownDocument>,
    theme: &'a iced::Theme,
    scale: f32,
    selectable: bool,
    selection: Option<&'a ChatSelection>,
}

impl<'a> StreamCtx<'a> {
    fn body(&self) -> BodyCtx<'a> {
        BodyCtx {
            docs: self.docs,
            theme: self.theme,
            scale: self.scale,
            selectable: self.selectable,
            selection: self.selection,
        }
    }
}

/// 渲染消息列内容（无滚动容器，调用方自包 `scrollable`）：压缩标记 + 逐条消息。
pub fn message_column<'a>(
    messages: &'a [Value],
    session: &'a Value,
    ctx: StreamCtx<'a>,
) -> iced::Element<'a, Message> {
    // 压缩标记插在折叠块之后、首条未折叠消息之前（锚点由注解携带）
    let marker_idx = compaction_index(session);
    let s = ctx.scale;
    let mut col = column![].spacing(10.0 * s).padding(Padding::new(12.0 * s));
    for (i, m) in messages.iter().enumerate() {
        if Some(i) == marker_idx {
            if let Some(marker) = compaction_marker(session, s) {
                col = col.push(marker);
            }
        }
        let is_streaming_msg =
            ctx.streaming_id == Some(m.get("id").and_then(Value::as_str).unwrap_or(""));
        let message_id = m.get("id").and_then(Value::as_str).unwrap_or("");
        // 最新一条不折叠：正在读的回复（含刚发出的提问）不被收起
        let is_last = i + 1 == messages.len();
        match m["role"].as_str() {
            Some("user") => col = col.push(user_bubble(m, message_id, is_last, &ctx)),
            Some("assistant") => {
                col = col.push(assistant_block(m, is_streaming_msg, message_id, &ctx))
            }
            _ => {}
        }
    }
    // 折叠覆盖到末尾（刚压缩完的常态）：标记落在列表最后
    if marker_idx == Some(messages.len()) {
        if let Some(marker) = compaction_marker(session, s) {
            col = col.push(marker);
        }
    }
    col.into()
}

/// 消息正文段标识：消息 id + 段序哈希（同一消息内的步骤与正文互不串选）。
fn part_scope(message_id: &str, part: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    message_id.hash(&mut hasher);
    part.hash(&mut hasher);
    hasher.finish()
}

/// 压缩标记的插入位（消息数组下标；= 长度表示落在列表末尾）；无注解 / 锚点失配 = None。
fn compaction_index(session: &Value) -> Option<usize> {
    let compaction = session.get("compaction")?;
    if compaction.is_null() {
        return None;
    }
    let messages = session.get("messages").and_then(Value::as_array)?;
    let anchor = compaction.get("upToMessageId").and_then(Value::as_str)?;
    Some(
        messages
            .iter()
            .position(|m| m.get("id").and_then(Value::as_str) == Some(anchor))
            .map(|i| i + 1)
            .unwrap_or(messages.len()),
    )
}

/// 压缩注解标记（锚点为最后一条消息时渲染于列表末尾）。
fn compaction_marker(session: &Value, scale: f32) -> Option<iced::Element<'static, Message>> {
    let c = session.get("compaction")?;
    if c.is_null() {
        return None;
    }
    let summary = c.get("summary").and_then(Value::as_str).unwrap_or("");
    let count = c.get("messageCount").and_then(Value::as_u64).unwrap_or(0);
    let mut col = column![].spacing(4.0 * scale);
    col = col.push(
        text(i18n::fmt("上下文已压缩 · 以上 {count} 条已折叠为摘要", &[("count", &count.to_string())]))
            .size(pal::fs_micro() * scale)
            .color(pal::text_muted()),
    );
    if !summary.is_empty() {
        col = col.push(
            text(summary.to_string())
                .size(pal::fs_micro() * scale)
                .color(pal::text_secondary()),
        );
    }
    Some(
        container(col)
            .width(Length::Fill)
            .padding(8.0 * scale)
            .style(|_| container::Style {
                border: border::Border {
                    width: 0.5,
                    radius: pal::RADIUS_MD.into(),
                    color: pal::border(),
                },
                ..Default::default()
            })
            .into(),
    )
}

/// user 气泡（右对齐、按内容收缩、上限 560px、displayContent 优先；引用标签按
/// mention 胶囊渲染，图片附件出缩略图行；非末条的超长正文折叠到 [`USER_FOLD_LINES`] 行）。
fn user_bubble<'a>(
    m: &'a Value,
    message_id: &str,
    is_last: bool,
    ctx: &StreamCtx<'a>,
) -> iced::Element<'a, Message> {
    // displayContent 存在即以它为正文（可为空——纯图消息）；缺失（旧消息）回落 content
    let source = match m.get("displayContent") {
        Some(Value::String(s)) => s.as_str(),
        _ => m.get("content").and_then(Value::as_str).unwrap_or(""),
    };
    // 引用标签签名与解析缓存同源（前缀：标签），命中才走 mention 胶囊文档
    let sig = crate::chat_actions::mention_sig(m);
    let s = ctx.scale;
    let scope = part_scope(message_id, 0);
    let mut col = column![].spacing(4.0 * s);
    // 正文：单行纯文本直接按文本渲染（Markdown 整段渲染恒撑满宽度，短句会得到
    // 一个巨大的空盒子）；带引用的消息用 mention 候选解析（胶囊高亮）
    let body: iced::Element<'a, Message> = if !sig.is_empty() {
        let doc_key = crate::chat_actions::doc_key(source, &sig);
        foldable_doc(ctx, !is_last, user_key(message_id), source, doc_key, scope, USER_FOLD_LINES)
    } else if is_plain_line(source) {
        plain_body(ctx.body(), source, scope)
    } else {
        let doc_key = crate::chat_actions::source_hash(source);
        foldable_doc(ctx, !is_last, user_key(message_id), source, doc_key, scope, USER_FOLD_LINES)
    };
    col = col.push(
        container(body)
            .max_width(560.0 * s)
            .padding(10.0 * s)
            .style(|_| container::Style {
                background: Some(pal::bg_tertiary().into()),
                border: border::Border {
                    width: 0.5,
                    radius: pal::RADIUS_MD.into(),
                    color: pal::border(),
                },
                ..Default::default()
            }),
    );
    // 图片附件缩略图行（句柄未载入期间显示占位）
    let thumbs = m
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|a| a.get("kind").and_then(Value::as_str) == Some("image"))
        .filter_map(|a| a.get("file").and_then(Value::as_str))
        .map(|rel| attachment_thumb(ctx, rel));
    let thumbs: Vec<_> = thumbs.collect();
    if !thumbs.is_empty() {
        col = col.push(row(thumbs).spacing(6.0 * s));
    }
    if let Some(actions) = &ctx.actions {
        col = col.push(actions(m, false));
    }
    container(container(col).align_x(iced::alignment::Horizontal::Right).width(Length::Fill))
        .width(Length::Fill)
        .into()
}

/// 附件缩略图（上限 160px 见方；未载入显示占位块）。
fn attachment_thumb<'a>(ctx: &StreamCtx<'a>, rel: &str) -> iced::Element<'a, Message> {
    let s = ctx.scale;
    let placeholder = |failed: bool| {
        // 占位与成品同尺寸（160），载入完成时不引发行高跳变；失败态写明原因
        let body: iced::Element<'a, Message> = if failed {
            text(i18n::t("图片加载失败"))
                .size((pal::fs_micro() * s).max(9.0))
                .color(pal::text_muted())
                .into()
        } else {
            icon("image", 20.0 * s, pal::text_muted()).into()
        };
        container(body)
        .width(160.0 * s)
        .height(160.0 * s)
        .align_y(iced::alignment::Vertical::Center)
        .align_x(iced::alignment::Horizontal::Center)
        .style(|_| container::Style {
            background: Some(pal::bg_tertiary().into()),
            border: border::Border {
                width: 0.5,
                radius: pal::RADIUS_SM.into(),
                color: pal::border(),
            },
            ..Default::default()
        })
        .into()
    };
    match ctx.images.get(rel) {
        Some(handle) => iced::widget::image(handle.clone())
            .width(Length::Fixed(160.0 * s))
            .height(Length::Fixed(160.0 * s))
            .filter_method(iced::widget::image::FilterMethod::Linear)
            .into(),
        None => placeholder(
            ctx.images_failed
                .get(rel)
                .is_some_and(|retry| retry.exhausted()),
        ),
    }
}

/// assistant 块（无气泡全宽）：步骤块（思考 / 工具可折叠 / 叙述行 / 插话）+ 最终正文 + 操作。
/// 回复结束且有正文时工作步骤收进「工作过程」折叠行（默认收起），正文本身不折叠。
/// 插话把工作步骤切成多段：每段各自聚合，插话块始终可见。
fn assistant_block<'a>(
    m: &'a Value,
    streaming: bool,
    message_id: &str,
    ctx: &StreamCtx<'a>,
) -> iced::Element<'a, Message> {
    let content = m.get("content").and_then(Value::as_str).unwrap_or("");
    let steps = m.get("steps").and_then(Value::as_array);
    let s = ctx.scale;
    let final_scope = part_scope(message_id, steps.map_or(0, |s| s.len()) + 1);
    let mut col = column![].spacing(6.0 * s);
    // 流式中工作行平铺（看得见正在做什么）；回复结束且有正文才收起——中途还有工具调用时不藏
    let folded = !streaming && !content.is_empty();
    let mut rows: Vec<iced::Element<'a, Message>> = Vec::new();
    let mut seg = 0usize;
    let mut flat_rows = false;
    if let Some(steps) = steps {
        let last_step = steps.len().saturating_sub(1);
        for (idx, st) in steps.iter().enumerate() {
            let key = format!("{message_id}:{idx}");
            match st.get("kind").and_then(Value::as_str) {
                Some("steer") => {
                    // 插话是用户新输入：先收掉它之前的工作行，插话块本身不进折叠
                    if !rows.is_empty() {
                        let seg_rows = std::mem::take(&mut rows);
                        flat_rows |= !folded;
                        col = col.push(pack_segment(
                            ctx,
                            &process_key(message_id, seg),
                            seg_rows,
                            folded,
                        ));
                        seg += 1;
                    }
                    let text = st.get("text").and_then(Value::as_str).unwrap_or("");
                    col = col.push(steer_block(
                        ctx,
                        text,
                        steer_key(message_id, idx),
                        part_scope(message_id, idx + 1),
                    ));
                }
                Some("reasoning") => rows
                    .push(reasoning_block(ctx, st, streaming && idx == last_step, &key)),
                Some("text") => {
                    let t = st.get("text").and_then(Value::as_str).unwrap_or("");
                    if !t.is_empty() {
                        rows.push(markdown_doc(ctx.body(), t, part_scope(message_id, idx + 1)));
                    }
                }
                Some("tool") => rows.push(tool_block(ctx, st, &key)),
                _ => {}
            }
        }
    }
    if !rows.is_empty() {
        flat_rows |= !folded;
        col = col.push(pack_segment(ctx, &process_key(message_id, seg), rows, folded));
    }
    if flat_rows && !content.is_empty() {
        col = col.push(controls::h_divider_subtle());
    }
    if !content.is_empty() {
        let doc_key = crate::chat_actions::source_hash(content);
        col = col.push(doc_by_key(ctx.body(), content, doc_key, final_scope));
    }
    // 重试行只挂在流式末条消息上（历史消息即便存在等待态也不重绘）
    if let Some(notice) = ctx.retry.filter(|_| streaming) {
        col = col.push(retry_block(ctx, notice, message_id));
    } else if let Some(waited) = ctx.waiting.filter(|_| streaming) {
        col = col.push(waiting_row(ctx, waited));
    } else if streaming && steps.map(|ss| ss.is_empty()).unwrap_or(true) && content.is_empty() {
        col = col.push(text(i18n::t("生成中…")).size(pal::fs_caption() * s).color(pal::text_muted()));
    }
    if !streaming {
        if let Some(usage) = usage_row(m, message_id, ctx) {
            col = col.push(usage);
        }
    }
    if let Some(actions) = &ctx.actions {
        col = col.push(actions(m, true));
    }
    container(col).width(Length::Fill).into()
}

/// 等待行：请求已发出、模型还没吐任何东西时显示（loader + 文案）。
/// 旋转角按已等时长推进，靠界面心跳（100ms 一拍）持续重绘；不显示秒数，
/// 避免只在有事件时才重绘的画布卡停在「0 秒」。
fn waiting_row(ctx: &StreamCtx<'_>, waited: std::time::Duration) -> iced::Element<'static, Message> {
    let s = ctx.scale;
    let angle = (waited.as_millis() / 100) as f32 * WAITING_SPIN_STEP_RAD;
    row![
        crate::ui::icon::icon_spin("loader", 12.0 * s, pal::text_muted(), 1.5, angle),
        text(i18n::t("正在等待模型响应"))
            .size(pal::fs_caption() * s)
            .color(pal::text_secondary()),
    ]
    .spacing(6.0 * s)
    .align_y(iced::alignment::Vertical::Center)
    .into()
}

/// 等待行 loader 每拍（100ms）旋转角：约 1 圈 / 秒，与标题重生成转圈同口径。
const WAITING_SPIN_STEP_RAD: f32 = 0.63;

/// token 数缩写：<1000 原样、<100 万一位小数 k、其余一位小数 M（面板与画布卡同口径）。
pub fn token_count(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else if n < 1_000_000 {
        let k = n as f64 / 1000.0;
        // 四舍五入已到 1000.0k 就进位成 M，不显示「1000.0k」
        if k >= 999.95 {
            format!("{:.1}M", n as f64 / 1_000_000.0)
        } else {
            format!("{k:.1}k")
        }
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

/// 用量明细一行：标签次要色 + 值等宽（固定标签宽保证数列对齐）。
fn usage_line<'a>(label: &str, value: &str, s: f32) -> iced::Element<'a, Message> {
    row![
        text(label.to_string())
            .size(pal::fs_micro() * s)
            .color(pal::text_muted())
            .width(Length::Fixed(76.0 * s))
            .wrapping(Wrapping::None),
        text(value.to_string())
            .size(pal::fs_micro() * s)
            .color(pal::text_secondary())
            .font(crate::ui::mono()),
    ]
    .spacing(6.0 * s)
    .into()
}

/// 每轮用量行：折叠态「本次消耗 {n}」，展开态列模型与分项（输入 / 缓存读 / 输出 / 思考 / 上下文）。
/// 只在回复结束后出（流式中数字还在涨，收起后也不该跳字）；消息无 usage 字段（旧记录 / 网关不回计费）不渲染。
fn usage_row<'a>(
    m: &'a Value,
    message_id: &str,
    ctx: &StreamCtx<'a>,
) -> Option<iced::Element<'a, Message>> {
    let u = m.get("usage")?;
    let total = u.get("total").and_then(Value::as_u64).filter(|n| *n > 0)?;
    let s = ctx.scale;
    let num = |k: &str| u.get(k).and_then(Value::as_u64).filter(|n| *n > 0);
    let mut lines = column![].spacing(3.0 * s);
    if let Some(model) = u.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
        lines = lines.push(usage_line(i18n::t("模型"), model, s));
    }
    if let Some(prompt) = num("prompt") {
        lines = lines.push(usage_line(i18n::t("输入"), &token_count(prompt), s));
    }
    if let Some(cached) = num("cached") {
        lines = lines.push(usage_line(i18n::t("缓存读"), &token_count(cached), s));
    }
    if let Some(out) = num("completion") {
        lines = lines.push(usage_line(i18n::t("输出"), &token_count(out), s));
    }
    if let Some(reasoning) = num("reasoning") {
        lines = lines.push(usage_line(i18n::t("思考"), &token_count(reasoning), s));
    }
    if let Some(context) = num("context") {
        lines = lines.push(usage_line(i18n::t("上下文"), &token_count(context), s));
    }
    Some(details_block(
        ctx,
        &format!("{message_id}:usage"),
        StepBlock {
            leading: vec![icon("chart", 12.0 * s, pal::text_muted())],
            title: i18n::fmt("本次消耗 {n}", &[("n", &token_count(total))]),
            summary: String::new(),
            mono_summary: false,
            body: Some(lines.into()),
            empty_hint: "",
            card: false,
        },
    ))
}

/// 思考块：折叠态一行摘要（流式取最新一行、完成后取首行）。
fn reasoning_block<'a>(
    ctx: &StreamCtx<'a>,
    s: &'a Value,
    streaming: bool,
    key: &str,
) -> iced::Element<'a, Message> {
    let full = s.get("text").and_then(Value::as_str).unwrap_or("");
    let summary = if streaming {
        full.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("").trim()
    } else {
        full.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim()
    };
    details_block(
        ctx,
        key,
        StepBlock {
            leading: vec![icon("brain", 12.0 * ctx.scale, pal::text_muted())],
            title: "思考过程".to_string(),
            summary: summary.to_string(),
            mono_summary: false,
            body: (!full.is_empty()).then(|| step_text_body(full, ctx.scale)),
            empty_hint: "思考内容为空",
            card: true,
        },
    )
}

/// 工具块：折叠态 = 状态色图示 + 工具名 + 等宽参数/结果摘要；展开态 = 参数与结果分节。
fn tool_block<'a>(ctx: &StreamCtx<'a>, s: &'a Value, key: &str) -> iced::Element<'a, Message> {
    let run = s.get("run").cloned().unwrap_or(Value::Null);
    let name = run.get("name").and_then(Value::as_str).unwrap_or("tool").to_string();
    let status = run.get("status").and_then(Value::as_str).unwrap_or("running");
    let args_summary = run.get("argsSummary").and_then(Value::as_str).unwrap_or("");
    let result_summary = run.get("resultSummary").and_then(Value::as_str).unwrap_or("");
    let args_json = run.get("args").map(pretty_json).unwrap_or_default();
    let result = run.get("result").and_then(Value::as_str).unwrap_or("");
    let detail = format!(
        "参数\n{}\n\n结果\n{}",
        if args_json.is_empty() { "—" } else { args_json.as_str() },
        if status == "running" {
            "进行中…".to_string()
        } else if result.is_empty() {
            result_summary.to_string()
        } else {
            result.to_string()
        }
    );
    let summary = if result_summary.is_empty() {
        args_summary.to_string()
    } else {
        format!("{args_summary} · {result_summary}")
    };
    let (status_icon, status_color) = match status {
        "error" => ("circle-x", pal::danger()),
        "done" => ("check", pal::success()),
        _ => ("loader", pal::text_muted()),
    };
    details_block(
        ctx,
        key,
        StepBlock {
            leading: vec![
                icon(
                    atelyx_core::ai::tools::tool_icon(&name),
                    12.0 * ctx.scale,
                    pal::text_muted(),
                ),
                icon(status_icon, 11.0 * ctx.scale, status_color),
            ],
            title: atelyx_core::ai::tools::tool_label(&name).to_string(),
            summary,
            mono_summary: true,
            body: Some(step_text_body(&detail, ctx.scale)),
            empty_hint: "",
            card: true,
        },
    )
}

fn pretty_json(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
}

/// 步骤块的展示内容：折叠态（前置图形 + 标题 + 摘要）与展开态正文。
struct StepBlock<'a> {
    leading: Vec<iced::Element<'a, Message>>,
    title: String,
    summary: String,
    /// 摘要是否等宽字体（工具参数 / 结果摘要用）。
    mono_summary: bool,
    /// 展开态正文；`None` = 无正文（展开只显示 `empty_hint`）。
    body: Option<iced::Element<'a, Message>>,
    empty_hint: &'a str,
    /// 是否画卡片底与边框（步骤块自成卡片；工作过程只是承载层，内里步骤已各自成卡）。
    card: bool,
}

/// 步骤块展开态正文：小字次要色，超高在块内滚动（160px，随 scale 缩放）。
fn step_text_body<'a>(body: &str, s: f32) -> iced::Element<'a, Message> {
    scroll::v_scaled(
        container(
            text(body.to_string())
                .size(pal::fs_micro() * s)
                .color(pal::text_secondary()),
        )
        .width(Length::Fill)
        .padding(Padding::ZERO.vertical(6.0 * s)),
        s,
    )
    .height(160.0 * s)
    .into()
}

/// 折叠块摘要单行化：换行与制表并成空格、其余控制符丢弃（工具结果天然多行）。
fn one_line(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\n' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

/// 折叠块摘要槽：只占头部剩余宽，按实测宽截断加省略号并单行排版。
/// 摘要取自工具参数 / 结果，宽度远超剩余宽时若允许换行会把头部撑成两三行。
fn summary_slot(summary: String, size: f32, mono: bool) -> iced::Element<'static, Message> {
    let font = if mono { crate::ui::mono() } else { crate::ui::regular() };
    iced::widget::responsive(move |bounds| {
        let max_width = bounds.width.max(0.0);
        let clipped = crate::ui::text::ellipsize(&summary, max_width, |candidate| {
            crate::ui::text::measure(candidate, size, font)
        });
        container(
            text(clipped)
                .size(size)
                .color(pal::text_muted())
                .font(font)
                .wrapping(Wrapping::None),
        )
        .width(Length::Fill)
        .clip(true)
        .into()
    })
    .width(Length::Fill)
    .height(Length::Shrink)
    .into()
}

/// 可折叠步骤块（思考 / 工具共用）：折叠态一行，展开态正文（超高滚动）。
/// 展开集由调用方自持（键 = 消息 id + 步骤序），开合经 [`ToggleRoute`] 路由。
fn details_block<'a>(
    ctx: &StreamCtx<'a>,
    key: &str,
    spec: StepBlock<'a>,
) -> iced::Element<'a, Message> {
    let StepBlock {
        leading,
        title,
        summary,
        mono_summary,
        body,
        empty_hint,
        card,
    } = spec;
    let open = ctx.expanded.contains(key);
    let s = ctx.scale;
    let mut head = row![icon(
        if open { "chevron-down" } else { "chevron-right" },
        12.0 * s,
        pal::text_muted()
    )]
    .spacing(6.0 * s)
    .align_y(iced::alignment::Vertical::Center);
    for item in leading {
        head = head.push(item);
    }
    head = head.push(
        text(title)
            .size(pal::fs_micro() * s)
            .color(pal::text_secondary())
            .wrapping(Wrapping::None),
    );
    if !summary.is_empty() {
        head = head.push(summary_slot(
            one_line(&summary),
            pal::fs_micro() * s,
            mono_summary,
        ));
    }
    let toggle_msg = toggle_message(ctx.toggle, key.to_string());
    let header = button(container(head).width(Length::Fill))
        .width(Length::Fill)
        .padding(Padding::ZERO.vertical(5.0 * s))
        .style(controls::row_style(false, pal::RADIUS_XS))
        .on_press(toggle_msg);
    let mut col = column![header];
    if open {
        if let Some(body) = body {
            col = col.push(controls::h_divider_subtle());
            col = col.push(body);
        } else if !empty_hint.is_empty() {
            col = col.push(
                container(
                    text(empty_hint.to_string())
                        .size(pal::fs_micro() * s)
                        .color(pal::text_muted()),
                )
                .padding(Padding::ZERO.vertical(6.0 * s)),
            );
        }
    }
    // 卡片与回复正文同宽同位：正文已无根留白，卡片无需额外内缩（消息列边距即两者共同边界）
    let shell = container(col).width(Length::Fill);
    if card {
        shell
            .style(|_| container::Style {
                background: Some(pal::bg_sunken().into()),
                border: border::Border {
                    width: 0.5,
                    radius: pal::RADIUS_SM.into(),
                    color: pal::border(),
                },
                ..Default::default()
            })
            .into()
    } else {
        shell.into()
    }
}

/// 工作过程聚合行的开合键（内含的步骤块各自另有「消息 id:步骤序」键）。
/// 插话把工作行切成多段，每段的聚合行各占一个键。
fn process_key(message_id: &str, seg: usize) -> String {
    if seg == 0 {
        format!("{message_id}:process")
    } else {
        format!("{message_id}:process:{seg}")
    }
}

/// 一段连续工作行：结束态收进一条「工作过程」折叠行，流式中平铺。
fn pack_segment<'a>(
    ctx: &StreamCtx<'a>,
    key: &str,
    rows: Vec<iced::Element<'a, Message>>,
    folded: bool,
) -> iced::Element<'a, Message> {
    let mut body = column![].spacing(6.0 * ctx.scale);
    let count = rows.len();
    for r in rows {
        body = body.push(r);
    }
    if folded {
        process_block(ctx, key, count, body.into())
    } else {
        body.into()
    }
}

/// 插话块：正文之上的用户新输入，左侧强调条标出「这是你中途说的」，不参与折叠。
/// 插话本身也是用户写的话，超长同样收起到 [`USER_FOLD_LINES`] 行。
fn steer_block<'a>(
    ctx: &StreamCtx<'a>,
    body_text: &'a str,
    key: String,
    scope: u64,
) -> iced::Element<'a, Message> {
    let s = ctx.scale;
    let label = row![
        icon("message-square", 12.0 * s, pal::text_muted()),
        text(i18n::t("插话"))
            .size(pal::fs_micro() * s)
            .color(pal::text_muted()),
    ]
    .spacing(6.0 * s)
    .align_y(iced::alignment::Vertical::Center);
    let bar = container(iced::widget::space())
        .width(Length::Fixed(2.0 * s))
        .height(Length::Fill)
        .style(|_| container::Style {
            background: Some(pal::accent().into()),
            ..Default::default()
        });
    let body = foldable_doc(
        ctx,
        true,
        key,
        body_text,
        crate::chat_actions::source_hash(body_text),
        scope,
        USER_FOLD_LINES,
    );
    row![bar, column![label, body].spacing(4.0 * s)]
        .spacing(8.0 * s)
        .into()
}

/// 回复结束后的工作过程：一条折叠行（默认收起），展开后是原有步骤块。
fn process_block<'a>(
    ctx: &StreamCtx<'a>,
    key: &str,
    steps: usize,
    body: iced::Element<'a, Message>,
) -> iced::Element<'a, Message> {
    let count = steps.to_string();
    details_block(
        ctx,
        key,
        StepBlock {
            leading: Vec::new(),
            title: i18n::t("工作过程").to_string(),
            summary: i18n::fmt("{n} 个步骤", &[("n", &count)]),
            mono_summary: false,
            body: Some(body),
            empty_hint: "",
            card: false,
        },
    )
}

// ===== 长消息折叠（用户气泡） =====

/// 用户超长提问的可见行数：气泡里收紧便于扫读，可展开看全；助手正文不折叠。
const USER_FOLD_LINES: f32 = 6.0;

/// 折叠开合键：用户气泡「:user」（步骤块是「消息 id:步骤序」，步骤聚合是「消息 id:process」）。
fn user_key(message_id: &str) -> String {
    format!("{message_id}:user")
}

/// 插话块折叠键：按步骤序区分同一条回复里的多次插话。
fn steer_key(message_id: &str, idx: usize) -> String {
    format!("{message_id}:steer:{idx}")
}

/// 折叠块开合的消息路由：面板落 `ChatMsg::ToggleFold`，画布卡落 `CanvasMsg::StreamToggle`。
fn toggle_message(route: ToggleRoute, key: String) -> Message {
    match route {
        ToggleRoute::Panel => Message::Chat(ChatMsg::ToggleFold(key)),
        ToggleRoute::Canvas => Message::Canvas(crate::canvas_view::CanvasMsg::StreamToggle(key)),
    }
}

/// 正文渲染入口：`fold` 为假直出 Markdown 文档（键由调用方定：普通 = 源哈希，带引用 = 源 + 引用签名）；
/// 为真按实际宽度判长、超出 `lines` 行即裁剪。
fn foldable_doc<'a>(
    ctx: &StreamCtx<'a>,
    fold: bool,
    key: String,
    source: &'a str,
    doc_key: u64,
    scope: u64,
    lines: f32,
) -> iced::Element<'a, Message> {
    if fold {
        fold_body(ctx, key, source, doc_key, scope, lines)
    } else {
        doc_by_key(ctx.body(), source, doc_key, scope)
    }
}

/// 长正文折叠体：估高超过可见行数即按行高整数倍裁剪，底部给「展开全部 / 收起」；
/// 正文在 `responsive` 里按实际宽度重建，折叠点随栏宽移动。
fn fold_body<'a>(
    ctx: &StreamCtx<'a>,
    key: String,
    source: &'a str,
    doc_key: u64,
    scope: u64,
    lines: f32,
) -> iced::Element<'a, Message> {
    let body = ctx.body();
    let scale = ctx.scale;
    let max_h = (lines * pal::fs_body() * scale * crate::markdown_view::LINE_HEIGHT).round();
    let open = ctx.expanded.contains(&key);
    let toggle = toggle_message(ctx.toggle, key);
    iced::widget::responsive(move |bounds| {
        let doc = doc_by_key(body, source, doc_key, scope);
        if estimate_body_height(source, bounds.width.max(1.0), body.scale, max_h) <= max_h {
            return container(doc).width(Length::Fill).into();
        }
        let shown = if open {
            container(doc).width(Length::Fill)
        } else {
            // 裁剪走 stack 的绘制图层：container 的 clip 只收窄视口，块底色与表格线的 quad 仍会
            // 画到折叠线以下；stack 从第二个子项起画进裁剪层（首子项只作基准层，故垫一个空位）
            container(
                iced::widget::stack![space(), doc]
                    .width(Length::Fill)
                    .height(Length::Fixed(max_h))
                    .clip(true),
            )
            .width(Length::Fill)
        };
        column![shown, fold_footer(toggle.clone(), open, scale)]
            .width(Length::Fill)
            .into()
    })
    .width(Length::Fill)
    .height(Length::Shrink)
    .into()
}

/// 折叠钮行：细线 + 文本按钮（折叠态「展开全部」、展开态「收起」）。
/// 悬停取卡片档叠色：气泡底色是 bg_tertiary，普通档 hover() 与气泡同色看不见。
fn fold_footer<'a>(toggle: Message, open: bool, scale: f32) -> iced::Element<'a, Message> {
    let (label, chevron) = if open {
        (i18n::t("收起"), "chevron-up")
    } else {
        (i18n::t("展开全部"), "chevron-down")
    };
    let ink = pal::text_muted();
    column![
        controls::h_divider_subtle(),
        container(
            button(
                row![
                    text(label).size(pal::fs_micro() * scale).color(ink),
                    icon(chevron, 11.0 * scale, ink),
                ]
                .spacing(4.0 * scale)
                .align_y(iced::alignment::Vertical::Center),
            )
            .padding(Padding::new(6.0 * scale).vertical(4.0 * scale))
            .style(controls::card_row_style(false, pal::RADIUS_XS))
            .on_press(toggle),
        )
        .width(Length::Fill)
        .padding(Padding::ZERO.top(4.0 * scale)),
    ]
    .width(Length::Fill)
    .into()
}

/// 正文高度估算（折叠判定）：源码逐行按估宽折行 + 行高折算；围栏代码块在块内滚动不折行，
/// 空行按半个行距算。累积超过 `limit` 即停——判定只关心「是否超限」，超长源码不会每帧全量估宽。
fn estimate_body_height(source: &str, width: f32, scale: f32, limit: f32) -> f32 {
    let size = pal::fs_body() * scale;
    let line_h = size * crate::markdown_view::LINE_HEIGHT;
    let mut rows = 0.0f32;
    let mut fenced = false;
    for line in source.lines() {
        let lead = line.trim_start();
        if lead.starts_with("```") || lead.starts_with("~~~") {
            fenced = !fenced;
            rows += 1.0;
        } else if fenced {
            rows += 1.0;
        } else if lead.is_empty() {
            rows += 0.5;
        } else {
            let w = crate::ui::text::estimate_width(line.trim_end(), size);
            rows += (w / width).ceil().max(1.0);
        }
        if rows * line_h > limit {
            break;
        }
    }
    rows * line_h
}

/// 单行纯文本判定（无换行、无 Markdown 结构记号、短行）= 可直接按文本渲染并按内容收缩。
fn is_plain_line(source: &str) -> bool {
    !source.contains('\n')
        && source.chars().count() <= 200
        && !source.contains(['*', '_', '`', '[', ']', '#', '>', '|', '\\', '~'])
}

/// 单行纯文本行高：对齐 `text()` 的默认行高，短句气泡的行盒高度不随可拖选档改变。
const PLAIN_LINE_HEIGHT: f32 = 1.3;

/// 单行纯文本消息体（气泡按内容收缩）：可拖选档用单片段自绘，其余走轻量文本。
fn plain_body<'a>(body: BodyCtx<'a>, source: &'a str, scope: u64) -> iced::Element<'a, Message> {
    if !body.selectable {
        return text(source.to_string())
            .size(pal::fs_body() * body.scale)
            .color(pal::text_primary())
            .into();
    }
    let scope =
        SelectScope { id: scope, doc_key: crate::chat_actions::source_hash(source) };
    SelectableRich::new(
        vec![Span::<LinkTarget, iced::Font>::new(source).font(crate::ui::regular())],
        vec![SelectRun::new((0, source.len()), source.len())],
    )
    .size(pal::fs_body() * body.scale)
    .line_height(PLAIN_LINE_HEIGHT)
    .color_maybe(Some(pal::text_primary()))
    .width(Length::Shrink)
    .chat_selection(scope, body.selection)
    .into()
}

/// 消息 markdown 渲染（复用阅读面管线；解析缓存由调用方维护，未命中回落纯文本）。
fn markdown_doc<'a>(
    body: BodyCtx<'a>,
    source: &'a str,
    scope: u64,
) -> iced::Element<'a, Message> {
    doc_by_key(body, source, crate::chat_actions::source_hash(source), scope)
}

/// 按缓存键取解析文档渲染（键由调用方决定：普通 = 源哈希；带引用 = 源 + 引用签名）。
fn doc_by_key<'a>(
    body: BodyCtx<'a>,
    source: &'a str,
    key: u64,
    scope: u64,
) -> iced::Element<'a, Message> {
    static EMPTY_IMAGES: std::sync::OnceLock<crate::markdown_view::ImageHandles> =
        std::sync::OnceLock::new();
    let images = EMPTY_IMAGES.get_or_init(std::collections::HashMap::new);
    let doc = body.docs.get(&key);
    match doc {
        Some(doc) if body.selectable => crate::markdown_view::document_body_select(
            doc,
            body.theme,
            images,
            true,
            body.scale,
            SelectScope { id: scope, doc_key: key },
            body.selection,
        ),
        Some(doc) => {
            crate::markdown_view::document_body_scaled(doc, body.theme, images, true, body.scale)
        }
        None => text(source.to_string())
            .size(pal::fs_body() * body.scale)
            .color(pal::text_primary())
            .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 估高折算回行数（单位：正文行高；`f32::INFINITY` 关闭提前退出）。
    fn rows(source: &str, width: f32) -> f32 {
        estimate_body_height(source, width, 1.0, f32::INFINITY)
            / (pal::fs_body() * crate::markdown_view::LINE_HEIGHT)
    }

    /// 空行折半行、围栏代码块内不折行（块内横向滚动）。
    #[test]
    fn estimate_counts_rows_like_the_renderer() {
        assert!((rows("一行", 600.0) - 1.0).abs() < 0.01);
        assert!((rows("一\n\n二", 600.0) - 2.5).abs() < 0.01);
        assert!((rows("```\n{}\n```", 40.0) - 3.0).abs() < 0.01);
    }

    /// 同一段落窄栏折行更多：宽栏装得下 6 行，窄栏超出——折叠钮只在后者出现。
    #[test]
    fn estimate_wraps_at_the_given_width() {
        let paragraph = "很长的一段话".repeat(20);
        assert!(rows(&paragraph, 600.0) < USER_FOLD_LINES);
        assert!(rows(&paragraph, 200.0) > USER_FOLD_LINES);
    }
}
