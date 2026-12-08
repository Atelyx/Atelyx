//! Atelyx 原生壳：daemon 多窗口 + 布局模型（场景/布局/面板树）+ 各视图实现。
//!
//! 布局状态真源 = atelyx-core::layout：落盘 ui-state.json（磁盘格式由 schema
//! 版本标识，本壳只读不改格式）；本壳负责窗口副作用（OS 窗口、落盘防抖、输入路由）。
//!
//! 本 crate 同时是装配根：它认识全部功能模块（`pack`），并把它们的视图交给布局层。
//! 进程入口在 `main.rs`，只调 [`run`]。

mod autostart;
mod calendar_actions;
mod calendar_day;
mod calendar_grid;
mod calendar_heat;
mod calendar_month;
mod calendar_view;
mod canvas_actions;
mod canvas_chat;
mod canvas_view;
mod chat_actions;
mod chat_composer;
mod chat_input;
mod chat_stream;
mod cli;
mod ai_edit;
mod ai_fs_edit;
mod ai_presence;
mod app_icon;
mod chat_view;
mod color_picker_actions;
mod commands;
mod doc_save;
mod history_browser;
mod hover_tip;
mod image_cache;
mod image_clipboard;
mod image_preview;
mod layout_view;
mod lightbox;
mod main_window;
mod markdown_edit;
mod markdown_select;
mod markdown_table;
mod markdown_view;
mod pack;
mod plugin_actions;
mod plugin_theme;
mod plugin_frame;
mod plugin_paint;
mod plugin_view;
mod pointer;
mod popup;
mod properties_view;
mod recent_view;
mod registry;
mod repohistory_view;
mod settings_view;
mod single_instance;
mod space_actions;
mod table_actions;
mod table_ai;
mod table_ai_view;
mod table_collab;
mod note_collab_channel;
mod canvas_collab;
mod open_route;
mod note_session;
mod table_text;
mod table_view;
mod text_preedit;
mod tray;
pub use atelyx_ui as ui;
mod update;
mod actions;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use crate::ui::i18n;

use atelyx_core::credentials;
use atelyx_core::global_config::{self, LastActive};
use atelyx_core::layout::{self, apply_layout_op, normalize, op_passes_shape_check, AppUiState, DetachedWindow, LayoutOp, LEGACY_UI_STATE_SCHEMA, UI_STATE_SCHEMA};
use atelyx_core::markdown::{LinkForm, MarkdownDocument};
use atelyx_core::open_files::{DocKind, OpenFiles};
use atelyx_core::plugin_runtime::{EditorSelection, PluginEvent, PluginRuntime};
use atelyx_core::vault;
use atelyx_core::vault_refs;
use iced::widget::{space, text_editor};
use iced::window::{self, Level, Mode, Position, Settings};
use iced::{keyboard, mouse, Element, Event, Point, Size, Subscription, Task, Theme};

use crate::table_view::{self as tv, SaveInflight};
use properties_view::{PropsMsg, PropsPanel};
use ui::notify::{Level as NoticeLevel, Notification};

use layout_view::{PopupOpen, RenameState, RenameTarget};

/// 撕裂窗口建窗参数：bounds 恢复位置 + 条目 OS 选项（不进任务栏）；无系统边框。
fn panel_settings(w: &DetachedWindow) -> Settings {
    // 非 Windows 不动 platform_specific：mut 只在该平台分支下需要
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut settings = Settings {
        size: Size::new(w.bounds.width.max(200.0) as f32, w.bounds.height.max(160.0) as f32),
        min_size: Some(PANEL_MIN_SIZE),
        position: Position::Specific(Point::new(w.bounds.x as f32, w.bounds.y as f32)),
        exit_on_close_request: false,
        decorations: false,
        icon: app_icon::window_icon(),
        ..Settings::default()
    };
    #[cfg(windows)]
    {
        settings.platform_specific.skip_taskbar = w.options.skip_taskbar;
    }
    settings
}

/// 撕裂窗口最小尺寸（OS 缩放下限）。
const PANEL_MIN_SIZE: Size = Size::new(320.0, 240.0);

/// note 视图模式：只读渲染 / 预览编辑 / 源码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteMode {
    Read,
    Edit,
    Source,
}

/// 剥离开头的 frontmatter 块（阅读/编辑面只处理正文）；缺闭合定界符时按无 frontmatter 处理，全量正文。
fn strip_frontmatter(text: &str) -> &str {
    match atelyx_core::frontmatter::block_end(text) {
        Some(end) => &text[end..],
        None => text,
    }
}

/// 展平文件树中的全部文件（树序；(rel, 含扩展名文件名)）。
pub(crate) fn collect_md_files(tree: &[vault::FileTreeNode], out: &mut Vec<(String, String)>) {
    for node in tree {
        if node.is_dir {
            collect_md_files(&node.children, out);
        } else {
            out.push((node.path.clone(), node.name.clone()));
        }
    }
}

/// 历史署名身份：已登录用登录身份的显示名（与协作成员名同源），未登录回落本机用户名（用户名即设备名）。
/// id 随身份走——切换账号/空间即换身份，连续编辑合并只发生在同一身份内。
pub(crate) fn history_author(app: &App) -> atelyx_core::history::HistoryAuthor {
    if let Some(id) = app.global.last_identity.as_ref().filter(|i| !i.display_name.trim().is_empty()) {
        return atelyx_core::history::HistoryAuthor {
            id: format!("space:{}@{}", id.username, id.server_url),
            name: id.display_name.clone(),
            device: crate::space_actions::DEFAULT_DEVICE_NAME.to_string(),
        };
    }
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "本地".into());
    atelyx_core::history::HistoryAuthor { id: format!("desktop:{user}"), name: user.clone(), device: user }
}

/// 双链选中后的正文替换：`from` 为触发符起点、`caret` 为查询词末端（已写闭合符 `]]`
/// 时一并吃掉），插入 `[标题](编码路径)`。光标之后的正文原样保留。
/// 返回（新正文，替换段之后的正文偏移）。
fn wiki_splice(body: &str, from: usize, caret: usize, name: &str, file: &str) -> (String, usize) {
    // 区间端点按字符边界收回：越界或落在多字节字符中间时退到最近的合法边界，不切碎字符
    let floor = |mut b: usize| {
        b = b.min(body.len());
        while !body.is_char_boundary(b) {
            b -= 1;
        }
        b
    };
    let from = floor(from);
    let caret = floor(caret).max(from);
    let end = if body[caret..].starts_with("]]") { caret + 2 } else { caret };
    let label = name.trim_end_matches(".md").replace(['[', ']'], "");
    let insert = format!("[{}]({})", label, encode_md_href(file));
    let mut next = String::with_capacity(body.len() - (end - from) + insert.len());
    next.push_str(&body[..from]);
    next.push_str(&insert);
    next.push_str(&body[end..]);
    let after = from + insert.len();
    (next, after)
}

/// markdown 链接 href 编码：空格 / 括号 / 百分号百分号化，其余（含中文）原样。
fn encode_md_href(file: &str) -> String {
    let mut out = String::with_capacity(file.len());
    for ch in file.chars() {
        match ch {
            ' ' => out.push_str("%20"),
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            '%' => out.push_str("%25"),
            other => out.push(other),
        }
    }
    out
}

/// 前一个字符边界（`at` 为字符边界）。
fn prev_boundary(text: &str, at: usize) -> usize {
    let mut i = at.min(text.len());
    if i == 0 {
        return 0;
    }
    i -= 1;
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// 后一个字符边界。
fn next_boundary(text: &str, at: usize) -> usize {
    let mut i = (at + 1).min(text.len());
    while i < text.len() && !text.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// 退格删一个字符：光标先收到字符边界，返回（新正文，新光标）。
/// 光标落在字符中间时按整字符删，不按半字符切正文。
fn backspace_at(body: &str, caret: usize) -> Option<(String, usize)> {
    let caret = markdown_edit::floor_char_boundary(body, caret);
    if caret == 0 {
        return None;
    }
    let prev = prev_boundary(body, caret);
    let mut next = String::with_capacity(body.len());
    next.push_str(&body[..prev]);
    next.push_str(&body[caret..]);
    Some((next, prev))
}

/// 删除一个字符：光标先收到字符边界，返回新正文。
fn delete_at(body: &str, caret: usize) -> Option<String> {
    let caret = markdown_edit::floor_char_boundary(body, caret);
    if caret >= body.len() {
        return None;
    }
    let after = next_boundary(body, caret);
    let mut next = String::with_capacity(body.len());
    next.push_str(&body[..caret]);
    next.push_str(&body[after..]);
    Some(next)
}

/// `at` 所在行行首。
fn line_start_of(text: &str, at: usize) -> usize {
    let at = at.min(text.len());
    text[..at].rfind('\n').map_or(0, |i| i + 1)
}

/// `at` 所在行行尾。
fn line_end_of(text: &str, at: usize) -> usize {
    let at = at.min(text.len());
    text[at..].find('\n').map_or(text.len(), |i| at + i)
}

/// 外链交系统浏览器打开：只放行常见协议，命令行走原样拼接并整串加引号，
/// 拒绝引号/百分号/换行——避免 URL 内容被命令行解释成命令分隔或变量展开。
fn open_external(url: &str) {
    let scheme_ok = url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:");
    let clean = !url.contains('"') && !url.contains('%') && !url.contains('\n') && !url.contains('\r');
    if !scheme_ok || !clean {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .raw_arg(format!("/C start \"\" \"{url}\""))
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// 慢作业日志文件名：与崩溃日志同目录，按大小滚动保留最近若干份。
const SLOW_WRITE_LOG: &str = "slow-write.log";

/// 慢作业日志保留份数（含当前文件）。
const SLOW_WRITE_LOG_KEEP: usize = 3;

/// 单份慢作业日志的大小上限：超过即滚动，避免长期运行无界增长。
const SLOW_WRITE_LOG_MAX_BYTES: u64 = 256 * 1024;

/// 同一条路径的慢作业提示间隔：写盘慢通常是设备级问题，逐笔弹通知只会淹没界面。
const SLOW_WRITE_NOTICE_GAP: std::time::Duration = std::time::Duration::from_secs(60);

/// 慢作业提示的节流表：路径 → 上次提示时刻。
static SLOW_WRITE_NOTICED: std::sync::Mutex<Option<HashMap<String, Instant>>> =
    std::sync::Mutex::new(None);

/// 这条路径现在是否该发提示：首次或距上次提示已满 [`SLOW_WRITE_NOTICE_GAP`]。
fn slow_write_should_notice(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|at| now.saturating_duration_since(at) >= SLOW_WRITE_NOTICE_GAP)
}

/// 追加一行慢作业日志：超过大小上限即滚动（log → log.1 → log.2，最旧丢弃）。
/// 写盘失败静默——这条路径报告的正是磁盘慢，不能因为写不进去再起波澜。
fn append_slow_job_log(dir: &std::path::Path, line: &str) {
    // 目录可能还没建（启动早期即报慢作业）：建不出来就静默放弃，不在诊断路径上再起波澜
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let path = dir.join(SLOW_WRITE_LOG);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() >= SLOW_WRITE_LOG_MAX_BYTES) {
        for n in (1..SLOW_WRITE_LOG_KEEP).rev() {
            let from = if n == 1 {
                path.clone()
            } else {
                dir.join(format!("{SLOW_WRITE_LOG}.{}", n - 1))
            };
            let _ = std::fs::rename(from, dir.join(format!("{SLOW_WRITE_LOG}.{n}")));
        }
    }
    use std::io::Write;
    let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let _ = writeln!(file, "{line}");
}

/// 写盘慢作业的壳侧接线：日志 + 节流通知。
/// 回调跑在写盘工作线程上，只做一次 O(1) 追加与一次通道投递——不阻塞、不向写盘队列提交作业。
fn install_slow_job_reporter() {
    let tx = chat_actions::control_channel_sender();
    let _ = atelyx_core::write_queue::set_slow_job_reporter(move |path, elapsed| {
        let secs = elapsed.as_secs_f32();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(i18n::t("<未知目标>"))
            .to_string();
        // 日志写盘交给独立线程：回调持着写盘执行序，不能在磁盘慢时再同步等一次写
        let line =
            format!("{} {name} {secs:.1}s {}", now_secs(), path.display());
        std::thread::spawn(move || append_slow_job_log(&crash_log_dir(), &line));
        let now = Instant::now();
        let key = path.to_string_lossy().to_string();
        let should = {
            let mut guard = SLOW_WRITE_NOTICED.lock().unwrap_or_else(|e| e.into_inner());
            let map = guard.get_or_insert_with(HashMap::new);
            let last = map.get(&key).copied();
            let should = slow_write_should_notice(last, now);
            if should {
                map.insert(key, now);
            }
            // 节流表只为「同一路径 60s 内只提示一次」服务：过期条目随用随清，
            // 否则长时间运行会让每个写过的路径都留一条
            map.retain(|_, at| now.saturating_duration_since(*at) < SLOW_WRITE_NOTICE_GAP);
            should
        };
        if should {
            let _ = tx.send(chat_actions::ChatMsg::SlowWrite { name, secs });
        }
    });
}

/// 启动 daemon：建主窗口、装配功能模块、跑 iced 事件循环。
pub fn run() -> iced::Result {
    // 命令行分流在建窗口之前：扩展的打包 / 校验 / 装卸不需要界面，跑完直接退出
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = cli::dispatch(&args) {
        std::process::exit(code);
    }
    // 单实例：已有进程在跑就唤出它的主窗口，本进程不再建界面直接退出
    if !single_instance::ensure_single() {
        return Ok(());
    }
    // 崩溃日志先于窗口与渲染器安装：此后任一拍 panic 都不会无痕退出
    install_panic_hook();
    // 写盘慢作业的日志与提醒同样在建窗之前接上：启动期的落盘也能被看见
    install_slow_job_reporter();
    // 字体族清单必须在建渲染器之前备好：default_font 只在渲染器创建时读一次
    ui::font::init();
    iced::daemon(App::boot, App::update, App::view)
        .title(App::title)
        .theme(|app: &App, _id| app.theme.clone())
        .default_font(iced::Font {
            family: ui::family(),
            ..iced::Font::default()
        })
        .subscription(App::subscription)
        .run()
}

/// 主窗口默认大小（逻辑像素）。
const DEFAULT_WINDOW_SIZE: Size = Size::new(1440.0, 900.0);
/// 主窗口最小大小（逻辑像素）。
const MIN_WINDOW_SIZE: Size = Size::new(1100.0, 760.0);

/// 防抖落盘周期：期间多次模型变更合并为一次写盘（拖宽/拖拽等连续操作不逐帧写）。
const PERSIST_TICK: std::time::Duration = std::time::Duration::from_millis(800);

/// 帧拍的调度粒度（125 Hz，覆盖协议允许的最高帧率）：具体节拍由各画布与整面帧声明的 fps 决定，
/// 此值只决定检查密度——比它更慢会让 120 fps 的声明退化成按检查密度发帧。
const FRAME_TICK: std::time::Duration = std::time::Duration::from_millis(8);

/// 自动保存防抖：最近一次内容变更后停止输入该时长才写回（尾沿 debounce，单定时器链续排）。
pub(crate) const AUTOSAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);

/// 保存失败后的首次重试间隔（此后每次翻倍）。
pub(crate) const SAVE_RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(1000);

/// 保存失败重试间隔上限：正文没落盘要一直重试，但反复撞同一个失败没有意义。
pub(crate) const SAVE_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(30);

/// 第 `attempt` 次失败后的重试间隔（1s 起按 2 倍退避，封顶 [`SAVE_RETRY_MAX`]）。
pub(crate) fn next_retry_delay(attempt: u32) -> std::time::Duration {
    let shift = attempt.saturating_sub(1).min(5);
    SAVE_RETRY_BASE
        .saturating_mul(1u32 << shift)
        .min(SAVE_RETRY_MAX)
}

/// 单个文件的失败序列：连续失败次数 + 最近一次的错误摘要与可重试性。
/// 错误性质变了（如网络抖动变成并发冲突）就是新的一次需要出声的失败。
#[derive(Debug, Clone)]
pub(crate) struct SaveFailure {
    pub attempt: u32,
    /// 错误摘要：只用来判断「性质是否变了」，不进提示原文。
    pub summary: String,
    /// 是否值得自动重试。
    pub retryable: bool,
}

/// 保存失败计数表：按文件路径分键（笔记 / 空间笔记 / 空间表格 / 空间画布共用一张表，
/// 各自递进互不重置）。
pub(crate) type SaveFailureBook = HashMap<String, SaveFailure>;

/// 在途表与待续 Flush 所在的链：笔记 / 空间笔记 / 空间文档的在途表挂在 `App` 上，
/// 本地表格与画布的在途守卫由会话自持（调用方直接传它的两张表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SaveSlot {
    NoteLocal,
    NoteSpace,
    DocSpace,
}

impl SaveSlot {
    fn take(self, app: &mut App) -> (Vec<(u64, String)>, Vec<(u64, String)>) {
        match self {
            SaveSlot::NoteLocal => (
                std::mem::take(&mut app.note_save_inflight),
                std::mem::take(&mut app.note_save_flush_queued),
            ),
            SaveSlot::NoteSpace => (
                std::mem::take(&mut app.space_note_save_inflight),
                std::mem::take(&mut app.space_note_save_flush_queued),
            ),
            SaveSlot::DocSpace => (
                std::mem::take(&mut app.space_doc_save_inflight),
                std::mem::take(&mut app.space_doc_save_flush_queued),
            ),
        }
    }

    fn put(self, app: &mut App, inflight: Vec<(u64, String)>, queued: Vec<(u64, String)>) {
        match self {
            SaveSlot::NoteLocal => {
                app.note_save_inflight = inflight;
                app.note_save_flush_queued = queued;
            }
            SaveSlot::NoteSpace => {
                app.space_note_save_inflight = inflight;
                app.space_note_save_flush_queued = queued;
            }
            SaveSlot::DocSpace => {
                app.space_doc_save_inflight = inflight;
                app.space_doc_save_flush_queued = queued;
            }
        }
    }
}

/// 一次失败回执的处置结果（五条保存链唯一出口）：下一次期限、要不要出声、能否自动重试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FailedSave {
    /// 下一次重试间隔；`None` = 重试也写不进去，只留错误位等用户处置。
    pub retry_in: Option<std::time::Duration>,
    /// 是否出声：该文件的首轮失败，或错误性质与上一轮不同。
    pub notify: bool,
    /// 是否值得自动重试。
    pub retryable: bool,
}

/// 记一次失败并给出处置（纯逻辑）。`reset_backoff` = 内容在上一笔失败后变过：退避回到首档，
/// 但提示闸门只认错误摘要——每改一次内容就再弹一遍会把提示栏刷爆。
pub(crate) fn plan_save_failure(
    book: &mut SaveFailureBook,
    file: &str,
    message: &str,
    reset_backoff: bool,
) -> FailedSave {
    let summary = failure_summary(message);
    let retryable = save_failure_retryable(message);
    let prev = book.get(file);
    let attempt = if reset_backoff {
        1
    } else {
        prev.map_or(1, |p| p.attempt.saturating_add(1))
    };
    let notify = prev.is_none_or(|p| p.summary != summary);
    book.insert(file.to_string(), SaveFailure { attempt, summary, retryable });
    FailedSave {
        retry_in: retryable.then(|| next_retry_delay(attempt)),
        notify,
        retryable,
    }
}

/// 保存失败收口挂起动作的统一原因串（五条链共用；AI 文件操作回执在它后面接具体错误）。
pub(crate) const SAVE_FAILED_ABORT: &str = "保存失败，操作未执行";

/// 收口原因串：失败不可重试、或本笔就是 Flush，挂起动作都再没有回执来放行它。
/// Flush 的待续项已丢弃，重试以 AutoSave 下发（queued_flush = false），那条路径不调 after_any_flush。
fn abort_reason(plan: FailedSave, message: &str, flush: bool) -> Option<String> {
    (!plan.retryable || flush).then(|| format!("{SAVE_FAILED_ABORT}：{message}"))
}

/// 这次处置的提示文案；`None` = 不出声。是否收口挂起动作只由 `abort_reason` 判定，
/// 这里只管让用户看见：首轮失败、错误性质变化、或动作已被取消都要出声。
/// `forfeit` = 这次处置取走了挂起动作：提示闸门只管「别重复刷屏」，不拦「动作被取消却没交代」
/// ——关窗 / 切文件因保存失败被丢是用户必须看到的事实。
pub(crate) fn failed_save_notice(
    plan: FailedSave,
    message: &str,
    flush: bool,
    hint: &str,
    forfeit: bool,
) -> Option<String> {
    (plan.notify || forfeit).then(|| match (plan.retryable, flush, forfeit) {
        (false, _, _) => i18n::fmt("{hint}：{message}（操作已暂停，处理后重试）", &[("hint", hint), ("message", message)]),
        // 被放弃的关窗 / 切仓库 / 插件改名不会自动重试：只有自动保存链的 Flush 会
        (true, true, false) => {
            i18n::fmt("{hint}，操作未执行：{message}（未落盘内容已保留，稍后自动重试）", &[("hint", hint), ("message", message)])
        }
        (true, true, true) => {
            i18n::fmt("{hint}，操作未执行：{message}（该动作已取消，处理后请重试）", &[("hint", hint), ("message", message)])
        }
        (true, false, _) => i18n::fmt("{hint}：{message}（未落盘内容已保留，稍后自动重试）", &[("hint", hint), ("message", message)]),
    })
}

/// 收口挂起动作：能回填的（AI 文件操作 / 插件结构变更）交回可读错误，其余就地丢弃。
/// 挂起动作一律不执行——脏面没落盘时执行会丢掉未落盘内容。
/// 返回是否真的取走了挂起项：取走 = 用户动作被取消，调用方必须让用户看到原因。
pub(crate) fn abort_pending(
    pending: &mut Option<PendingAfterFlush>,
    resolve_plugin: &mut dyn FnMut(u64, String),
    why: &str,
) -> bool {
    match pending.take() {
        None => return false,
        Some(PendingAfterFlush::AiFs { id, .. }) => ai_fs_edit::settle(id, Err(why.to_string())),
        Some(
            PendingAfterFlush::PluginVaultRemove { request_id, .. }
            | PendingAfterFlush::PluginVaultRename { request_id, .. },
        ) => resolve_plugin(request_id, why.to_string()),
        // 关闭 / 切换 / 改名这类动作无处回执：就地丢弃，由调用方补一条提示
        Some(_) => {}
    }
    true
}

/// 内容变更后只重置退避阶梯：连续失败次数回到首档，「这条错误是否已提示过」的摘要保留。
pub(crate) fn reset_save_backoff(book: &mut SaveFailureBook, file: &str) {
    if let Some(entry) = book.get_mut(file) {
        entry.attempt = 0;
    }
}

/// 错误摘要（判「性质是否变了」用）：取首句并截断，避免长文案逐字变化都算新错误。
fn failure_summary(message: &str) -> String {
    let head = message.split(['：', '\n']).next().unwrap_or(message).trim();
    head.chars().take(40).collect()
}

/// 落盘成功：清掉该文件的失败记录（其它文件保留）。
pub(crate) fn clear_save_failure(book: &mut SaveFailureBook, rel: &str) {
    book.remove(rel);
}

/// 该文件最近一次失败（None = 无失败记录）。
pub(crate) fn save_failure<'a>(book: &'a SaveFailureBook, rel: &str) -> Option<&'a SaveFailure> {
    book.get(rel)
}

/// 错误文案的可重试性兜底判据。冲突 / 只读 / 权限这类重试也写不进去，
/// 反复重试只会把同一条错误刷满提示栏。空间冲突的真实文案带「已被他人修改」。
pub(crate) fn save_failure_retryable(message: &str) -> bool {
    const FINAL: [&str; 8] = [
        "已被外部修改",
        "已被他人修改",
        "并发冲突",
        "只读",
        "无权限",
        "权限不足",
        "不存在",
        "操作已取消",
    ];
    !FINAL.iter().any(|needle| message.contains(needle))
}

/// 一次失败回执的完整处置（五条保存链共用）：结清在途键、按语义处置待续 Flush、
/// 记账给出期限 / 提示，不可重试时收口挂起的后续动作。调用方只执行返回的结果。
/// `schedule_retry` = 这次失败还会自动重试：只有「失败面仍是当前面」才为真——
/// 别的面不会替它排重试，它的待续项就此摘掉（留着永远等不到消费它的人）。
/// 待续项去留只在这里判定一次：先摘本键，再按「要重试且本笔不是 Flush」放回。
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_failed_save(
    book: &mut SaveFailureBook,
    inflight: &mut Vec<(u64, String)>,
    queued_flush: &mut Vec<(u64, String)>,
    gen: u64,
    file: &str,
    flush: bool,
    message: &str,
    reset_backoff: bool,
    schedule_retry: bool,
) -> FailedSave {
    let key = (gen, file.to_string());
    inflight.retain(|entry| entry != &key);
    // 回执不删队列：本函数按「是否还会重试」决定去留。取走消费只发生在成功回执侧
    let was_queued = queued_flush.contains(&key);
    queued_flush.retain(|entry| entry != &key);
    let plan = plan_save_failure(book, file, message, reset_backoff);
    // 会重试且本笔不是 Flush：挂起动作没被取消，待续项留队列等重试成功后的回执收尾。
    // Flush 失败与不可重试的失败就地丢弃——挂起动作已被收口，补发会再执行一次关闭 / 切换
    if was_queued && schedule_retry && plan.retryable && !flush {
        queued_flush.push(key);
    }
    plan
}

/// 统一处置本体（五条保存链共用，不依赖整个 App）：记账 + 待续 Flush 去留，
/// 再按处置收口挂起动作、提示、排下一次期限。
/// `own` 为假 = 失败面已不是当前面：只记账与提示，不动当前面的期限；
/// 但 Flush 失败的挂起项仍要回填（取走动作不执行，不替用户取消当前面的动作），
/// 否则插件 / AI 调用空等到下一道闸门；
/// 该面也不会再排重试，它自己的待续项一并摘掉——留着永远等不到消费它的人。
/// `schedule` 只在需要排下一次期限时调用（收口侧已一致的链不该再排一遍）。
/// 返回处置结果与处置后的（在途键, 待续队列），调用方负责把它们放回原槽位。
#[allow(clippy::too_many_arguments)]
pub(crate) fn settle_failure_tables(
    book: &mut SaveFailureBook,
    pending: &mut Option<PendingAfterFlush>,
    resolve_plugin: &mut dyn FnMut(u64, String),
    mut keys: Vec<(u64, String)>,
    mut queued: Vec<(u64, String)>,
    gen: u64,
    file: &str,
    flush: bool,
    message: &str,
    reset_backoff: bool,
    hint: &str,
    own: bool,
    schedule: &mut dyn FnMut(std::time::Duration),
) -> (FailedSave, Option<String>, Vec<(u64, String)>, Vec<(u64, String)>) {
    // 只有失败面仍是当前面才会为它排重试，它自己的待续项才有回执来消费
    let plan = apply_failed_save(
        book,
        &mut keys,
        &mut queued,
        gen,
        file,
        flush,
        message,
        reset_backoff,
        own,
    );
    // 收口先做再算提示：只有真的取走挂起项才需要补一条「动作被取消」。
    // own=false 只在 Flush 失败时回填挂起项——那是用户动作当场被取消、等回执的一方在空等；
    // 旧文件的非 Flush 失败与当前面的挂起动作无关，不得替用户取消它。
    let mut taken = false;
    if own || flush {
        if let Some(why) = &abort_reason(plan, message, flush) {
            taken = abort_pending(pending, resolve_plugin, why);
        }
    }
    if own {
        if let Some(delay) = plan.retry_in {
            schedule(delay);
        }
    }
    let notice = failed_save_notice(plan, message, flush, hint, taken);
    (plan, notice, keys, queued)
}

/// 自动保存一拍是否真的把笔记提交顺延了：提交后该 (世代, 文件) 键本就在在途表里
/// （本笔没登记上），说明这次被顺延、不会有回执——期限必须留到下一拍重排。
/// 判键而不是判表长：同一拍里其它文件的键进出不会改变本键的在途事实。
pub(crate) fn note_submit_deferred(inflight: &[(u64, String)], gen: u64, rel: &str) -> bool {
    let key = (gen, rel.to_string());
    inflight.iter().any(|entry| *entry == key)
}

/// 一拍之后期限的去留：顺延则按退避重排到未来，否则清空（已到期的期限留在场上会让
/// 定时器链按 0 延迟续排，每拍空转发一个 AutosaveTick，打满一个核）。
pub(crate) fn tick_deadline(deferred: bool, now: Instant, attempt: u32) -> Option<Instant> {
    deferred.then(|| now + next_retry_delay(attempt))
}

/// 自动保存一拍的完整决策：先清期限（可能来自表格 / 画布），再决定是否顺延重排。
/// 顺序是关键——提交前清掉，顺延的那笔才不会被「已到期的旧期限」留在场上空转。
/// `note_submit` = 本拍确实要提交笔记（防抖到点，或本面失败过且可重试的重试拍）。
/// 返回（本拍是否顺延，本拍之后的期限）。
pub(crate) fn autosave_tick_decision(
    note_submit: bool,
    note_deferred: bool,
    attempt: u32,
    now: Instant,
) -> (bool, Option<Instant>) {
    let deferred = note_submit && note_deferred;
    (deferred, tick_deadline(deferred, now, attempt))
}

/// 标签候选词表的最小刷新间隔：反复点开/关闭候选不重复扫仓库（保存链不刷，只在开候选时刷）。
pub(crate) const TAG_VOCAB_REFRESH_GAP: std::time::Duration = std::time::Duration::from_secs(2);

/// 同一错误的提示节流窗口（键 = 失败面 + 文案性质）：索引重扫每轮都失败时不刷屏。
pub(crate) const NOTICE_THROTTLE: std::time::Duration = std::time::Duration::from_secs(60);

/// 应用数据目录（bundle identifier = com.atelyx.desktop）；ui-state.json 与 global.json 同放此处。
fn app_data_dir() -> Option<PathBuf> {
    // 单测不读写用户应用数据：启动装配（ui-state / global / 插件根）落进程隔离目录。
    // 目录名带 pid：并行 / 反复起的测试进程互不踩对方的 ui-state 与插件根。
    #[cfg(test)]
    {
        let dir = std::env::temp_dir().join(format!("atelyx-test-data-{}", std::process::id()));
        // 本进程首次取用时清一次：pid 被复用时不得继承上一轮留下的布局与全局配置
        static CLEAN: std::sync::Once = std::sync::Once::new();
        CLEAN.call_once(|| {
            let _ = std::fs::remove_dir_all(&dir);
        });
        return Some(dir);
    }
    #[cfg(not(test))]
    {
        #[cfg(windows)]
        let base = std::env::var("APPDATA").ok().map(PathBuf::from);
        #[cfg(not(windows))]
        let base = std::env::var("XDG_DATA_HOME")
            .ok()
            .map(PathBuf::from)
            .or_else(|| std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".local/share")));
        // 拼接写在 cfg 之外：紧跟 cfg 块的 `.map(...)` 会被同一条 cfg 一并裁掉，Windows 上会静默
        // 退回未加标识符的裸目录（应用级文件与插件根随之漂移）
        base.map(|d| d.join("com.atelyx.desktop"))
    }
}

/// ui-state.json 落盘路径（应用级 UI 状态）。
fn ui_state_path() -> Option<PathBuf> {
    app_data_dir().map(|d| d.join("ui-state.json"))
}

/// global.json 落盘路径（应用级全局配置：最近仓库列表）。
fn global_config_path() -> Option<PathBuf> {
    app_data_dir().map(|d| d.join("global.json"))
}

/// 更新包下载目录（应用数据目录下 updates；boot 即创建，失败留给下载侧如实报错；
/// 应用数据目录不可用（极少见）回落系统临时目录）。
fn update_download_dir() -> PathBuf {
    let dir = app_data_dir()
        .map(|d| d.join("updates"))
        .unwrap_or_else(|| std::env::temp_dir().join("atelyx-updates"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 崩溃日志保留上限（只留最近的若干份，避免反复崩溃刷满应用数据目录）。
const CRASH_LOG_KEEP: usize = 10;

/// 崩溃日志文件名前缀：`crash-<unix 秒>.log`。
const CRASH_LOG_PREFIX: &str = "crash-";

/// 崩溃日志落点目录：应用数据目录不可用时回落系统临时目录（进程已崩，不追求可发现性）。
fn crash_log_dir() -> PathBuf {
    app_data_dir().unwrap_or_else(std::env::temp_dir)
}

/// 崩溃日志路径：同名已存在时追加序号，同秒内的多次崩溃不互相覆盖。
fn crash_log_path(dir: &std::path::Path, unix_secs: u64) -> PathBuf {
    let base = dir.join(format!("{CRASH_LOG_PREFIX}{unix_secs}.log"));
    if !base.exists() {
        return base;
    }
    let mut n = 2u32;
    loop {
        let path = dir.join(format!("{CRASH_LOG_PREFIX}{unix_secs}-{n}.log"));
        if !path.exists() {
            return path;
        }
        n += 1;
    }
}

/// 崩溃日志的排序键 `(unix 秒, 同秒序号)`：文件名不同长度也不能按字典序比较。
fn crash_log_key(path: &std::path::Path) -> Option<(u64, u64)> {
    let stem = path
        .file_name()?
        .to_str()?
        .strip_prefix(CRASH_LOG_PREFIX)?
        .strip_suffix(".log")?;
    match stem.split_once('-') {
        Some((stamp, seq)) => Some((stamp.parse().ok()?, seq.parse().ok()?)),
        None => Some((stem.parse().ok()?, 0)),
    }
}

/// 裁剪崩溃日志：按排序键保留最新的 `keep` 份，其余删除。
/// 读目录失败或删不掉都静默——崩溃路径上不产生新的失败。
fn prune_crash_logs(dir: &std::path::Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut logs: Vec<((u64, u64), PathBuf)> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter_map(|p| crash_log_key(&p).map(|key| (key, p)))
        .collect();
    logs.sort_by_key(|(key, _)| *key);
    let drop = logs.len().saturating_sub(keep);
    for (_, path) in logs.into_iter().take(drop) {
        let _ = std::fs::remove_file(path);
    }
}

/// 安装崩溃日志 hook：release 无控制台，进程静默退出时只留这一份现场。
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        // hook 内只做格式化与一次写盘：此刻堆与锁都可能已被 panic 破坏，
        // 再取锁、再 panic 或让错误逃逸都会把一次崩溃变成静默死锁
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<未知位置>".to_string());
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<非字符串 panic>".to_string());
        let name = std::thread::current()
            .name()
            .map(str::to_string)
            .unwrap_or_else(|| "<未命名线程>".to_string());
        let text = format!(
            "版本: {}\n系统: {} {}\n线程: {name}\n信息: {message}\n位置: {location}\n\n{}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::backtrace::Backtrace::force_capture(),
        );
        let dir = crash_log_dir();
        let _ = std::fs::create_dir_all(&dir);
        // 写盘失败不重试也不外抛：崩溃现场已丢失，再失败一次只会让退出更不干净
        if std::fs::write(crash_log_path(&dir, now_secs()), text.as_bytes()).is_ok() {
            prune_crash_logs(&dir, CRASH_LOG_KEEP);
        }
        eprintln!("{text}");
    }));
}

/// 启动读全局配置；读错误（原文损坏且备份失败等）回传文案供通知。
fn load_global_boot() -> (global_config::GlobalConfig, Option<String>) {
    let Some(path) = global_config_path() else {
        return (global_config::GlobalConfig::default(), None);
    };
    match global_config::read_global_config(&path) {
        Ok((config, backup)) => (
            config,
            backup.map(|name| i18n::fmt("全局配置损坏，已留档为 {name}；最近仓库列表已重置", &[("name", &name.to_string())])),
        ),
        Err(e) => (global_config::GlobalConfig::default(), Some(e)),
    }
}

/// 当前 unix 秒（最近仓库的打开时间戳）。
pub(crate) fn now_secs() -> u64 {
    atelyx_core::time::now_secs().max(0) as u64
}

/// 当前 unix 毫秒（对话卡编辑锁的 since 取值）。
pub(crate) fn now_millis() -> i64 {
    atelyx_core::time::now_ms()
}

/// 命令候选键形态：Ctrl/Cmd + 单字符（撤销/重做/剪贴板类），或命名键（任意修饰，
/// 覆盖 NoMod 清空类与其余注册表键位）。全局订阅不持 App 状态，是否命中与消费
/// 由处理器按录制态与作用域焦点自守卫。
/// 宿主的键盘派生消息（整面帧持有键盘时一律不处理）。
/// 只列**无命令修饰**的键盘来源项——带 Ctrl / Alt / Super 的组合键归宿主（`KeyCommand` / `CopyKey`
/// 因此不在此列），鼠标、窗口与定时消息也不受插件焦点影响。
fn is_host_keyboard_message(message: &Message) -> bool {
    match message {
        Message::NavKey(..) | Message::EnterKey | Message::Escape(_) => true,
        Message::Table(table_view::TableMsg::NavKey(_) | table_view::TableMsg::CharKey(_)) => true,
        Message::Props(properties_view::PropsMsg::CommitMove(_)) => true,
        _ => false,
    }
}

/// 整面帧收键盘时的宿主键盘派生消息：帧声明 `keys` 即收全部按键（含命令组合），宿主不做键盘动作。
fn is_frame_keyboard_message(message: &Message) -> bool {
    match message {
        Message::KeyCommand { .. } | Message::CopyKey { .. } => true,
        other => is_host_keyboard_message(other),
    }
}

fn command_key_candidate(key: &keyboard::Key, mods: keyboard::Modifiers) -> bool {
    match key {
        keyboard::Key::Character(c) => c.len() == 1 && (mods.control() || mods.logo()),
        keyboard::Key::Named(_) => true,
        keyboard::Key::Unidentified => false,
    }
}

/// 注册表命令 → 表格消息（Note 域命令由编辑面部件内的绑定表消费，不产表格消息）。
fn table_msg_of(id: commands::CommandId) -> Option<tv::TableMsg> {
    match id {
        commands::CommandId::TableUndo => Some(tv::TableMsg::Undo),
        commands::CommandId::TableRedo => Some(tv::TableMsg::Redo),
        commands::CommandId::TableCopy => Some(tv::TableMsg::Copy),
        commands::CommandId::TableCut => Some(tv::TableMsg::Cut),
        commands::CommandId::TablePaste => Some(tv::TableMsg::Paste),
        commands::CommandId::TableClear => Some(tv::TableMsg::ClearSelection),
        _ => None,
    }
}

/// 从磁盘恢复布局状态：缺失/损坏/无法识别的 schema 一律回落默认态；上一版 schema 就地升级
/// （新增字段走 serde 默认值，normalize 补不变量并改写版本号），不能因升版丢掉用户布局。
fn load_ui_state() -> AppUiState {
    let mut ui = match ui_state_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|json| parse_ui_state(&json))
    {
        Some(ui) => ui,
        None => AppUiState::default(),
    };
    normalize(&mut ui);
    ui
}

/// 解析 ui-state JSON：当前版本与上一版直接采用（上一版由 normalize 升级），其余回落默认态。
fn parse_ui_state(json: &str) -> AppUiState {
    match serde_json::from_str::<AppUiState>(json) {
        Ok(ui) if ui.schema == UI_STATE_SCHEMA || ui.schema == LEGACY_UI_STATE_SCHEMA => ui,
        _ => AppUiState::default(),
    }
}

/// 分割把手拖拽在途：尺寸调整基于按下时冻结的起点（轴坐标/区域总长/尺寸数组）。
struct DividerDrag {
    split_id: String,
    gap: usize,
    horizontal: bool,
    drag_start: f32,
    split_len: f32,
    sizes: Vec<f64>,
}

/// 仓库级配置与元数据回执（config / 提示词标记 / 文件夹颜色）。
pub(crate) type VaultMetaResult =
    Result<(vault::VaultConfig, Vec<String>, HashMap<String, String>), String>;

/// 表格可见图片批量加载回执：相对路径 + 文件指纹 + 载入结果（单元格缩略图）或错误。
pub(crate) type ImageLoadBatch =
    Vec<(String, (u128, u64), Result<table_view::LoadedImage, String>)>;

#[derive(Debug, Clone)]
enum Message {
    WindowOpened(window::Id),
    WindowCloseRequested(window::Id),
    WindowClosed(window::Id),
    PickVault,
    VaultPicked(Result<PathBuf, String>),
    /// 从最近仓库列表进入指定仓库（脏拦截统一 flush 放行）。
    /// 启动自动进入 = from_boot；运行中切换在 gate 保存后关闭当前打开的文件。
    SelectVault { path: PathBuf, from_boot: bool },
    ToggleDir(String),
    /// gen = 发起任务时的仓库世代；回调落地前与当前世代比对，过期即丢弃。
    ChildrenLoaded(String, u64, Result<Vec<vault::DirChild>, String>),
    OpenFile(String),
    /// rel 恒为请求目标：成功与失败回执都按它与当前打开文件比对，过期回执不得动编辑面。
    FileLoaded(u64, String, Result<String, String>),
    Edited(text_editor::Action),
    Save,
    /// 携带保存发起时冻结的内容与保存动机：落地后与编辑器现值比对，区分保存完成与在途新编辑。
    /// Ok = 实际落盘正文（磁盘已被外部修改时先合流，可能不等于冻结内容）。
    Saved(u64, String, String, SaveReason, Result<String, String>),
    /// 自动保存防抖定时器到期（单定时器链，见 chain_autosave_timer）。
    AutosaveTick,
    /// 切换 note 视图模式（只读 / 预览编辑 / 源码）。
    NoteMode(NoteMode),
    /// 只读档正文双击：进预览编辑档并把光标落到双击点。
    NoteEnterEdit,
    /// 笔记面板内按压上报（PressRelay 转播；编辑档外点退出据此区分面板内外）。
    NotePressInside,
    /// 只读档正文拖选起点（文档源字节偏移）。
    NoteSelectStart(usize),
    /// 只读档拖选移动中的落点（文档源字节偏移）。
    NoteSelectTo(usize),
    /// 笔记正文滚动回执（编辑档窗口化据此截取可见行）。
    NoteScrolled(iced::widget::scrollable::Viewport),
    /// 对话正文拖选起点（消息段标识 + 段内文档源字节偏移）。
    ChatSelectStart { scope: markdown_select::SelectScope, offset: usize },
    /// 对话正文拖选移动中的落点（段标识 + 段内偏移）。
    ChatSelectTo { scope: u64, offset: usize },
    /// 选区复制（Ctrl/Cmd+C 未被输入部件捕获时；未命中选区则回落到命令路由）。
    CopyKey { key: keyboard::Key, mods: keyboard::Modifiers },
    /// 右键菜单「复制」。
    CopySelection(markdown_select::SelectionTarget),
    /// 编辑面事件（部件只上报，正文/光标/选区真相在应用层）。
    Editor(markdown_edit::EditorEvent),
    /// 属性面板消息（frontmatter 类型化编辑）。
    Props(PropsMsg),
    /// 反链扫描落地（gen 守卫 + 笔记身份守卫：慢扫描回执晚于切文件时丢弃，防串台）。
    BacklinksLoaded(u64, String, Result<Vec<vault::BacklinkRow>, String>),
    /// 标签词汇表落地（gen 守卫）。
    TagVocabLoaded(u64, Result<Vec<vault::TagRow>, String>),
    /// 全仓库笔记清单落地（双链候选数据源；gen 守卫）。
    NoteFilesLoaded(u64, Result<Vec<(String, String)>, String>),
    /// 方向键（先反链候选导航，无候选时调整分割把手）。
    NavKey(bool, bool),
    /// 编辑面 Enter（双链候选开启时 = 选中候选）。
    EnterKey,
    /// 双链候选选中（候选项序号）。
    WikiPick(usize),
    /// 搜索面板查询词输入。
    SearchInput(String),
    /// 搜索面板清空查询词（清空后回焦到输入框）。
    SearchClear,
    /// 历史版本列表落地（gen 守卫 + kind/文件身份守卫：版本快照随文件绑定，串台会跨文件回滚）。
    HistoryLoaded(u64, atelyx_core::history::HistoryKind, String, Vec<atelyx_core::history::HistoryVersion>),
    /// 历史记录弹层（打开 / 展开预览 / 回滚二段确认）。
    History(history_browser::HistoryBrowserMsg),
    /// 画布回滚写盘回执（gen 守卫；失败提示不阻塞）。
    CanvasHistoryRestored(u64, String, Result<(), String>),
    /// 重建内部链接（设置-维护：二段确认 / 队列执行 / 回执）。
    RebuildLinks(settings_view::editor::RebuildLinksMsg),
    /// 历史记录/回滚落盘完成 → 重读版本列表。
    HistoryRecorded(u64, Option<String>),
    /// 最近打开条目失效剔除（确认缺失的 (vaultKey, file) 对）。
    RecentPruned(Vec<(String, String)>),
    /// 仓库历史聚合落地（gen 守卫）。
    RepoHistoryLoaded(u64, Result<repohistory_view::RepoHistory, String>),
    /// 仓库历史面板刷新（失效重取）。
    RepoHistoryRefresh,
    /// AI 对话面板消息（会话 / run 事件 / 编排）。
    Chat(chat_actions::ChatMsg),
    /// AI 编辑请求（工具线程投递，update 内串行执行）。
    AiEdit(u64),
    /// AI 笔记编辑落盘回执（gen 守卫；失败恢复脏标记并提示）。
    AiEditDone(u64, String, String, Option<String>),
    /// AI 文档（表格 / 画布）落盘回执（盒装：载荷含冻结快照与落点）：交保存链结算脏态与基线。
    DocSaved(Box<doc_save::DocSaved>),
    /// AI 表格 / 画布编辑收尾（gen 守卫）：只收在场态；文件变更与历史由保存链回执结算。
    AiDocDone(u64),
    /// AI 表格 / 画布未落盘（gen 守卫）：提示原因并重取当前面，不按成功结算。
    AiDocFailed(u64, String),
    /// AI 文件系统操作回执（盒装：载荷含跟随语义所需的全部字段）。
    AiFsDone(Box<AiFsDone>),
    /// 无操作（后台任务回执无界面变化时的统一落点）。
    Noop,
    /// 打开链接（外链 / 仓库路径 / wiki）。
    OpenLink(String, LinkForm),
    /// 图片字节落地（gen 守卫 + 内容键 + 本地文件指纹；失败按退避重试，用尽次数回落占位）。
    ImageLoaded(u64, String, Result<image_cache::LoadedImage, String>),
    /// 一次失败重试到点（gen 守卫）：重扫插件界面里仍缺句柄的来源。
    ImageRetryDue(u64),
    /// 文件面板排序方式切换（落仓库 config 的 fileExplorerSort）。
    SetSort(String),
    /// 创建同目录副本（文件字节复制 / 文件夹递归复制）。
    DuplicateEntry(String, bool),
    /// 提示词标记注册/注销切换（.atelyx/prompt-notes.json）。
    PromptToggle(String),
    /// 设置/清除文件夹图标颜色（None = 恢复默认）。
    FolderColorSet(String, Option<String>),
    /// 取色器（表格字色/底色、文件夹图标色、协作展示色）。
    ColorPicker(color_picker_actions::ColorPickerMsg),
    /// 协作展示色落盘（远端光标 / 名单取色）。
    CollabColorSet(String),
    /// 仓库级配置与元数据（config / 提示词标记 / 文件夹颜色）落地（gen 守卫）。
    VaultMetaLoaded(u64, VaultMetaResult),
    /// 提示词标记清单落地（读或写回后的最新清单；gen 守卫）。
    PromptNotesLoaded(u64, Result<Vec<String>, String>),
    /// Agent 配置清单落地（agents.json 读或写后重读；gen 守卫）。
    AgentsLoaded(u64, Result<Vec<vault::AgentConfig>, String>),
    /// 文件夹颜色落盘完成（重读后的清单；gen 守卫）。
    FolderColorsLoaded(u64, Result<HashMap<String, String>, String>),
    /// 仓库级配置落盘回执（失败提示，不回滚界面选择）。
    ConfigSaved(u64, Result<(), String>),
    /// 文件行按压（拖拽候选；由行 mouse_area 上报，超阈值转正拖拽会话）。
    FileRowPress { window: window::Id, rel: String, is_dir: bool },
    /// 拖拽悬停进入某行 / 落点区（可放与否由会话与目标共同判定；无会话时忽略）。
    FileDragEnter { drop: FileDropKey, rel: String, is_dir: bool },
    /// 拖拽悬停离开某行 / 落点区（`drop` 与进入时一致才清除）。
    FileDragExit { drop: FileDropKey },
    /// 系统文件拖入窗口（仅路径，无落点；只用于点亮表格图片格目标）。
    OsFileHovered { window: window::Id, path: PathBuf },
    /// 系统文件拖出窗口（悬停取消）。
    OsFilesLeft(window::Id),
    /// 系统文件落在窗口（落点按系统光标重算；落在图片格即入库，其余交对话面板）。
    OsFileDropped { window: window::Id, path: PathBuf },
    /// 在系统文件管理器中显示条目（目录 = 打开，文件 = 打开所在目录并选中）。
    RevealEntry { rel: String, is_dir: bool },
    /// 复制条目路径到系统剪贴板（absolute = 绝对路径，否则仓库内相对路径）。
    CopyEntryPath { rel: String, absolute: bool },
    /// 文件树结构刷新（工具栏刷新钮；本地重读展开集，空间整树重拉）。
    FileTreeRefresh,
    /// 在文件面板定位：展开祖先目录并激活文件视图（主要面板标签右键）。
    LocateInFiles(String),
    /// 切换任务勾选框（携带列表项源起点）。
    ToggleTask(usize),
    /// 复制代码块正文到系统剪贴板。
    CopyCode(String),
    /// 只读面折叠代码块的展开 / 收起（携带块起始源偏移）。
    ToggleCodeBlock(usize),
    /// 复制任意文本到系统剪贴板（提示不带「代码」语义）。
    CopyText(String),
    PanelTab(String, String),
    /// 空面板右键添加视图。
    PanelAddView { panel_id: String, view: String },
    /// 右键切换标签视图。
    SetTabView { panel_id: String, tab_id: String, view: String },
    /// 右键切换撕裂窗口标签视图。
    DetachedSetTabView { window_id: String, tab_id: String, view: String },
    /// 关闭文件（×：摘下文件、标签保留回未打开态）。
    /// × = 关文件留标签（kind = "note" / "table" / "canvas"，只关对应面）。
    PanelTabFileClose(String),
    /// 主要面板投影标签：激活 / 关闭打开的文件实例（id = 集合实例 id）。
    DocInstanceActivate(String),
    DocInstanceClose(String),
    /// 类型槽「切换显示的文件」：把该槽切到集合里的同类型实例（path 为集合内路径）。
    SlotFileSet { panel_id: String, tab_id: String, path: String },
    /// 面板 ≡ 菜单：把该面板设为主要面板 / 取消主要身份。
    PrimaryPanelSet(String),
    PrimaryPanelClear(String),
    DetachedTabFileClose(String),
    /// 标签按下：拖拽候选由标签按钮自证命中（渲染自适应后几何不再可靠）。
    PanelTabPress { panel_id: String, tab_id: String },
    /// 主要面板投影标签按下（标签 id = 集合实例 id）：只做集合重排，不做标签拖拽。
    DocTabPress { panel_id: String, instance_id: String },
    DetachedTabPress { window_id: String, tab_id: String },
    LayoutTabPress { layout_id: String, name: String },
    PanelTabClose(String, String),
    /// 整块锁定/解锁面板全部标签。
    PanelTabLock(String),
    PanelSplit(String, String),
    PanelClose(String),
    DetachedTab(String, String),
    DetachedTabClose(String, String),
    /// 整块锁定/解锁撕裂窗口全部标签。
    DetachedTabLock(String),
    DetachedDockBack(String),
    DetachedPin(String),
    DetachedFocusLost(window::Id),
    WindowMoved(window::Id, Point),
    ScaleKnown(window::Id, f32),
    LayoutActivate(String),
    LayoutNew,
    LayoutRenameStart(String),
    LayoutRenameInput(String),
    LayoutRenameCommit,
    LayoutDelete(String),
    /// 布局 tab 拖拽排序落点（1-based 合成序，主页 = 0 不可动）。
    LayoutDropped(usize, usize),
    /// 标签条横向滚动偏移（None = 标题栏布局条，Some = 主窗面板 id；拖拽命中几何对齐渲染）。
    TabStripScrolled(Option<String>, f32),
    SceneActivate(String),
    SceneNew,
    SceneRenameStart(String),
    SceneRenameInput(String),
    SceneDelete(String),
    /// 场景删除确认 pane 入口（弹层内二段确认）。
    SceneDeleteAsk(String),
    PersistTick,
    PersistDone(Result<(), String>),
    /// 通知过期、悬停提示显现/收起与提醒条过期的统一心跳。
    UiTick,
    WindowResized(window::Id, Size),
    /// 窗口位置播种（建窗后主动查询；OS 移动事件为增量权威）。
    PositionKnown(window::Id, Option<Point>),
    Press(window::Id),
    CursorMoved(window::Id, Point),
    /// 指针离开窗口（悬停类的落点提示随之失效）。
    CursorLeft,
    Release,
    /// ui 层消息（悬停提示 / 弹层关闭与面板导航 / 通知关闭）。
    Ui(ui::UiMsg<Message>),
    /// 表格视图消息（交互 / 命令 / 保存链回执）。
    Table(table_view::TableMsg),
    /// 文件图片预览（灯箱查看 / 翻页 / 菜单动作）。
    ImagePreview(image_preview::Msg),
    /// 灯箱右键菜单动作（表格灯箱与文件预览共用；preview 决定落点，避免多窗口串台）。
    LightboxMenu { preview: bool, action: lightbox::MenuAction },
    Canvas(canvas_view::CanvasMsg),
    Calendar(calendar_actions::CalendarMsg),
    /// 表格可见图片批量加载落地（gen + 文件路径 + 表格 id 三重守卫）。
    TableImagesLoaded(u64, String, String, ImageLoadBatch),
    /// 键盘修饰态（Ctrl+滚轮缩放 / Shift+滚轮横滚判定源）。
    ModsChanged(keyboard::Modifiers),
    /// 标题栏空白区按下：拖拽窗口 / 双击最大化。
    TitleBarPress(window::Id),
    /// 边缘命中带按下：进入 OS 原生缩放循环（最大化态由 OS 拒绝）。
    WindowResizeStart(window::Id, window::Direction),
    WindowMinimize(window::Id),
    WindowMaximizeToggle(window::Id),
    /// 全屏切换（查询当前模式 → 反转）。
    FullscreenToggle(window::Id),
    ApplyFullscreen(window::Id, iced::window::Mode),
    /// Esc：先关弹层，再取消行内重命名。
    Escape(window::Id),
    /// 命令候选键（注册表键位 + Ctrl+S/A 兜底的统一入口）。
    KeyCommand { key: keyboard::Key, mods: keyboard::Modifiers },
    /// 设置-快捷键：命令行进入录制态。
    ShortcutRecord(commands::CommandId),
    /// 设置-快捷键：清除该命令的键位覆盖（恢复默认表）。
    ShortcutReset(commands::CommandId),
    /// 打开 / 关闭设置整页；设置左栏切 tab；折叠钮切换。
    SettingsToggle,
    /// 打开设置整页（托盘「设置」用：已打开时只把窗口唤回，不切换页面）。
    SettingsOpen,
    SettingsTab(String),
    SettingsNavCollapse,
    /// AI 设置页消息（子分区 / 供应商 / 模型服务 / Agent / 搜索）。
    Ai(settings_view::ai::AiMsg),
    /// 设置-插件页消息（安装 / 启停 / 卸载 / 详情）。
    Plugins(settings_view::plugins::PluginsMsg),
    /// 插件运行时事件（单一通道进 update）。
    PluginEvent(Box<PluginEvent>),
    /// 托盘选择（插件条目回发 `host:tray.click`，宿主条目由壳处理）。
    Tray(tray::TrayEvent),
    /// 插件请求打开独立窗口。
    PluginWindowOpen {
        request_id: u64,
        plugin_id: String,
        params: atelyx_core::plugin_runtime::WindowOpenParams,
    },
    /// 插件请求关闭自己的一个窗口。
    PluginWindowClose { request_id: u64, plugin_id: String, window_key: String },
    /// 插件请求运行时改一个已打开窗口的属性（尺寸 / 置顶 / 标题）。
    PluginWindowUpdate {
        request_id: u64,
        plugin_id: String,
        params: atelyx_core::plugin_runtime::WindowUpdateParams,
    },
    /// 插件请求重新显示一个因失焦被隐藏的窗口。
    PluginWindowShow { request_id: u64, plugin_id: String, window_key: String },
    /// 插件请求最小化自己的一个窗口。
    PluginWindowMinimize { request_id: u64, plugin_id: String, window_key: String },
    /// 插件请求切换自己打开窗口的最大化态。
    PluginWindowToggleMaximize { request_id: u64, plugin_id: String, window_key: String },
    /// 插件请求拖动承载某面的窗口（自绘标题栏）。
    PluginWindowBeginDrag { request_id: u64, plugin_id: String, surface_id: String },
    /// 整面帧的焦点请求 / 释放。
    PluginFrameFocus {
        window: window::Id,
        plugin_id: String,
        surface_id: String,
        focused: bool,
    },
    /// 帧节拍：给声明了帧率的整面帧发一条帧通知（只在有动画面时订阅）。
    PluginFrameTick,
    /// 某插件面画出的界面图片来源变了：壳按需载入这些图片。
    PluginFrameImages,
    /// 一拍帧通知已写完（复位在飞标记）。
    PluginFramePumped,
    /// 退出接管（常驻退出入口 / Esc）。
    /// 窗口获得焦点（接管请求作用域 = 最近聚焦窗口）。
    WindowFocused(window::Id),
    /// 打开弹层（几何规格 + 内容形态由 layout_view 定义）。
    PopupOpen(window::Id, PopupOpen),
    /// 仓库文件总数（打开仓库后异步统计；gen 守卫）。
    FileCount(u64, Result<usize, String>),
    /// 文件树：新建草稿输入行（落点 = 目标目录内部）。
    DraftStart(String, DraftKind),
    /// 文件树：就地重命名起点。
    RenameStartFile(String),
    RenameStartFolder(String),
    /// 页面内标题：就地重命名起点（窗口 = 标题所在窗口；注记 = 当前打开笔记，落点由处理时取值）。
    NoteTitleRenameStart(window::Id),
    /// 删除入口：文件直接进确认 pane；文件夹先计数（空目录免确认）。
    DeleteAsk(String),
    FolderDeleteAsk(String),
    /// 文件夹条目数落地（core 仅对非空目录回 needs_confirm；带条目数进确认 pane）。
    FolderCounted(String, usize),
    /// 取消删除确认。
    DeleteCancel,
    /// 文件/文件夹删除（菜单内确认后触发）。
    DeleteEntry(String, bool),
    /// 仓库行：在系统文件管理器中打开指定仓库根。
    RevealVaultAt(String),
    /// 最近仓库行：从列表移除入口（进弹层确认 pane）。
    RemoveVaultAsk(String),
    /// 从列表移除确认（只移出列表，不影响磁盘文件与激活态）。
    RemoveVaultConfirm(String),
    /// 取消从列表移除。
    RemoveVaultCancel,
    /// 全局配置落盘回执（失败提示，不回滚内存态）。
    GlobalSaved(Result<(), String>),
    /// 启动期全局配置读错误提示。
    StartupNotice(String),
    /// 文件操作落地（gen 守卫 + 结果通知 + 刷新子项 + 打开文件跟随）。
    OpDone(u64, String, Result<String, String>, FollowUp),
    /// 展开全部/收起全部文件夹（懒加载树递归展开）。
    ExpandAllToggle,
    /// 递归展开过程中的子项落地（累计入展开集并链式下发）。
    ExpandChildrenLoaded(String, u64, Result<Vec<vault::DirChild>, String>),
    /// 行内输入行被按下（重命名失焦提交的「点在输入行内」标志）。
    RenamePressInside,
    /// 分割把手键盘调整（上次拖动过的把手；horizontal + 正向）。
    DividerAdjust(bool, bool),
    /// 保存失败徽标的关闭。
    SaveErrorDismiss,
    /// 保存失败徽标：放弃未落盘的本地改动并按最新内容重载（首击进入确认，再击执行）。
    DiscardLocalEdits,
    /// 未实现功能的占位通知。
    NotImplemented(&'static str),
    /// 编辑面就地拒绝的操作（如剪贴板不可用时取消剪切）：只给一条提醒，不改正文。
    NoteNotice(&'static str),
    /// 协作空间消息（账号 / 空间切换 / 空间保存回执）。
    Space(SpaceMsg),
    /// 文件面板云钮：打开协作空间菜单（未登录先弹登录层）。
    SpaceMenuOpen,
    /// 登录层切换注册 / 登录模式（弹层保持打开）。
    SpaceLoginToggle(bool),
    /// 最近空间行：从列表移除（仅移出列表，不影响服务端数据与成员资格）。
    RemoveSpaceAsk { server_url: String, space_id: String },
    /// 设置-通用：界面字号草稿输入（数字过滤；合法档位实时生效）。
    FontSizeInput(String),
    /// 设置-通用：字号提交（非法草稿回退显示当前生效值）。
    FontSizeCommit,
    /// 字体选择弹层：过滤草稿（逐键收窄族清单）。
    FontPickerQuery(String),
    /// 设置-通用：界面字体族选定（None = 跟随系统）；立即生效并落盘。
    InterfaceFontSet(Option<String>),
    /// 设置-通用：界面主题档切换（深色 / 浅色）。
    ThemeSet(ui::palette::ThemeMode),
    /// 设置-通用：界面语言档切换（跟随系统 / 中文 / 英文）。
    LanguageSet(ui::i18n::LanguagePreference),
    /// 设置-通用：自动恢复上次打开文件开关。
    AutoRestoreToggle,
    /// 设置-通用：自动检查更新开关（启动与运行期轮询的开关源）。
    AutoUpdateToggle,
    /// 设置-通用：开机自启开关（写系统启动项；失败提示并回读真实状态）。
    AutostartToggle,
    /// 设置-阅读：宽松换行开关。
    SoftWrapToggle,
    /// 设置-阅读：页面内标题开关。
    InPageTitleToggle,
    /// 设置-阅读：正文行宽草稿输入（数字过滤）。
    ContentWidthInput(String),
    /// 设置-阅读：正文行宽提交（0 = 不限；越界非法值忽略）。
    ContentWidthCommit,
    /// 设置-文件：排除文件夹草稿输入（逗号分隔）。
    ExcludeFoldersInput(String),
    /// 设置-文件：排除文件夹提交（空 = 删除该键）。
    ExcludeFoldersCommit,
    /// 设置-文件：附件文件夹草稿输入。
    AttachmentFolderInput(String),
    /// 设置-文件：附件文件夹提交（空 = 删除该键）。
    AttachmentFolderCommit,
    /// 设置-工作区：启动场景选择（None = 跟随当前，删除该键）。
    EntryScenePick(Option<String>),
    /// 更新流程（检查 / 下载 / 安装状态机）。
    Update(update::UpdateMsg),
}

/// 文件树拖拽悬停区：进出配对凭它区分同目标的相邻落点区（三处根落点区都指向仓库根）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileDropKey {
    /// 文件树行（值为相对路径）。
    Row(String),
    /// 行的侧缝（值为该行相对路径 + 左右侧；缝隙指向仓库根）。
    Gutter { rel: String, right: bool },
    /// 激活仓库行。
    Vault,
    /// 激活协作空间行。
    Space,
    /// 列表下方空白落点区。
    Bottom,
}

/// AI 文件系统操作回执载荷（盒装：字段多，避免撑大消息枚举）。
#[derive(Debug, Clone)]
pub struct AiFsDone {
    /// 回执 id（工具线程在途登记表的主键）。
    pub id: u64,
    pub gen: u64,
    pub dir: String,
    pub from: String,
    pub to: String,
    pub rewritten: Vec<String>,
    pub deleted: Option<(String, bool)>,
    /// 主操作已落地但收尾步骤失败的原因（引用同步等）；None = 全成功。
    pub warning: Option<String>,
    pub result: Result<(), String>,
}

/// 文件操作成功后对打开中笔记的跟随语义。
#[derive(Debug, Clone)]
pub enum FollowUp {
    None,
    /// 新建文件 / 文件夹 / 副本：落点供 `vault:file.changed` 广播。
    Created { rel: String },
    /// 改名/移动：打开中笔记按前缀跟随；`rewritten` = 引用同步代写的笔记（打开中需重读）；
    /// `announce` = 成功出提示（移动要回执，改名由行内输入自证）。
    Renamed { from: String, to: String, rewritten: Vec<String>, announce: bool },
    /// 删除：命中打开中笔记即清空编辑器。
    Deleted { rel: String, is_dir: bool },
}

/// 行内重命名输入挂焦点并全选：输入行随本帧视图重建挂载，操作在重建后的树上执行；
/// 进入即整体替换，避免在原名末尾追加。
fn rename_focus_task() -> Task<Message> {
    let id = iced::widget::Id::new(ui::controls::INLINE_RENAME_INPUT);
    iced::widget::operation::focus(id.clone()).chain(iced::widget::operation::select_all(id))
}

/// 在系统文件管理器中定位路径：目录 = 打开该目录，文件 = 打开所在目录并选中该项。
/// Linux 无统一选中语义，一律打开所在目录。
fn reveal_in_file_manager(path: &Path, is_dir: bool) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("explorer");
        if is_dir {
            cmd.arg(path);
        } else {
            // explorer 自行解析命令行：`/select,<路径>` 必须作为一条原始参数传入
            cmd.raw_arg(format!("/select,\"{}\"", path.display()));
        }
        let _ = cmd.spawn();
    }
    #[cfg(not(windows))]
    {
        let target = if is_dir { path } else { path.parent().unwrap_or(path) };
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
}

/// 拖拽落点拒绝原因（驱动 ghost 文案）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReject {
    /// 目标不是目录（文件行）。
    NotADir,
    /// 目标就是源目录本身：落下去是原地不动。
    SameDir,
    /// 目标是自身 / 自身子树 / 自身祖先。
    SelfTree,
}

/// 拖拽落点判定：`target`（相对路径，`""` = 仓库根）能否接收当前拖拽会话。
/// 目录行与根落点区可收；文件行不接受拖入，自身 / 自身子树 / 自身祖先 / 源目录本身
/// 落下去都是原地 no-op。
fn file_drop_check(
    from: &str,
    from_is_dir: bool,
    target: &str,
    target_is_dir: bool,
) -> Result<(), DropReject> {
    if !target_is_dir {
        return Err(DropReject::NotADir);
    }
    if atelyx_core::vault::parent_rel(from) == target {
        return Err(DropReject::SameDir);
    }
    if target == from
        || (from_is_dir
            && (atelyx_core::path::under(target, from) || atelyx_core::path::under(from, target)))
    {
        return Err(DropReject::SelfTree);
    }
    Ok(())
}

/// 目录相对路径 + 条目名拼完整相对路径（dir = "" 即根）。
fn full_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// 同目录取不重名目标名：候选已占用（排除 `exclude_rel` 自身，如 case-only 改名）时按
/// `-2`、`-3` 递增。`ext` = 带前导点的扩展名（None/空 = 目录或无扩展名）。
fn dedupe_sibling(
    root: &Path,
    dir: &str,
    name: &str,
    ext: Option<&str>,
    exclude_rel: &str,
) -> Result<String, String> {
    let with_ext = |stem: &str| match ext {
        Some(e) if !e.is_empty() => format!("{stem}{e}"),
        _ => stem.to_string(),
    };
    let mut candidate = with_ext(name);
    let mut seq = 2;
    loop {
        let rel = full_rel(dir, &candidate);
        if rel == exclude_rel {
            return Ok(candidate);
        }
        if !vault::safe_join(root, &rel, false)?.exists() {
            return Ok(candidate);
        }
        candidate = with_ext(&format!("{name}-{seq}"));
        seq += 1;
    }
}

/// 分割把手两侧配额钳制：双侧各不小于 min，和不足以容纳双下限时对半分。
fn clamp_split_pair(s0: f64, s1: f64, min: f64) -> (f64, f64) {
    let pair = s0 + s1;
    if pair < min * 2.0 {
        (pair / 2.0, pair / 2.0)
    } else {
        let c0 = s0.clamp(min, pair - min);
        (c0, pair - c0)
    }
}

/// 新建草稿种类（决定扩展名与占位文案）。
#[derive(Debug, Clone, PartialEq)]
pub enum DraftKind {
    Note,
    Folder,
    Table,
    /// 画布（.atlx，初始空画布）。
    Canvas,
    /// 插件领域文档（扩展名与展示标签取自插件注册）。
    Doc { extension: String, label: String },
}

impl DraftKind {
    /// 该类条目的扩展名（文件夹为 None）。
    fn extension(&self) -> Option<&str> {
        match self {
            DraftKind::Note => Some("md"),
            DraftKind::Table => Some("atb"),
            DraftKind::Canvas => Some("atlx"),
            DraftKind::Doc { extension, .. } => Some(extension.as_str()),
            DraftKind::Folder => None,
        }
    }
}

/// 草稿提交名净化：剥掉手打的同名后缀（新建表格输入「表.atb」不落成「表.atb.atb」）。
fn draft_name(kind: &DraftKind, input: &str) -> Option<String> {
    vault::draft_file_name(input, kind.extension())
}

/// 跨窗口标签/布局 tab 拖拽会话：源窗口只产生输入事件，落点由全局面板几何命中。
struct DragSession {
    tab_id: String,
    /// ghost 图标来源（视图 kind；布局 tab 拖拽为空串 → 拼图兜底）。
    view: String,
    /// ghost 文案（视图名 / 布局名）。
    label: String,
    from_panel: Option<String>,
    from_detached: Option<String>,
    /// 布局 tab 拖拽的 1-based 合成序（标签拖拽恒为 0）。
    layout_from: usize,
    /// 来源是主要面板投影标签（实例 id 不是树里的标签）。
    from_docs: bool,
    /// 全局光标（源窗口位置 + 本地坐标）。
    current: Point,
    /// 光标当前所在窗口（ghost 显示归属）。
    cursor_window: window::Id,
}

/// 拖拽悬停落点。
struct DragHover {
    zone: layout_view::PanelZone,
    kind: layout_view::DropZone,
}

/// 拖拽候选来源（按下时由标签按钮自证命中，转正时再查锁定与标签信息）。
enum PressSource {
    Panel { panel_id: String, tab_id: String },
    /// 主要面板投影标签（tab_id = 集合实例 id）。
    Primary { panel_id: String, instance_id: String },
    Detached { window_id: String, tab_id: String },
    Layout { layout_id: String, name: String },
}

/// 拖拽按下候选（移动超阈值转正为拖拽会话；未转正释放 = 按钮自行激活）。
struct TabPress {
    window: window::Id,
    source: PressSource,
}

/// 保存动机：决定完成回执的处理（提示 / 清脏 / 放行待续动作）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveReason {
    /// Ctrl+S：完成提示「已保存」。
    Manual,
    /// 停止输入 500ms 防抖自动写回。
    AutoSave,
    /// 脏时放行动作前的收尾保存：落地且期间无新输入后放行 flush_pending（gate 挂起）。
    Flush,
}

/// flush 放行后继续的动作（挂起输入已落盘才可执行，否则动作会丢失未保存内容或在途写打到旧路径）。
#[derive(Debug, Clone)]
enum PendingAfterFlush {
    /// AI 发起的改名 / 移动 / 删除：先落盘未保存内容，再动磁盘并把回执交回工具线程。
    /// gen = 提交时的仓库世代：放行时容器已切换即作废，不得在另一容器上按相对路径执行。
    AiFs { op: atelyx_core::ai::edit_host::FsOp, id: u64, gen: u64 },
    OpenFile(String),
    PickVault,
    /// 从最近仓库列表进入指定仓库（from_boot 区分启动进入与运行中切换）。
    SelectVault { path: PathBuf, from_boot: bool },
    CloseMain(window::Id),
    /// 关主窗 = 隐藏到托盘：挂起输入先落盘，窗口藏起来但进程继续。
    HideMain(window::Id),
    /// 关文件留标签（kind = "note" / "table" / "canvas"，只关对应面）。
    CloseFileTab(String),
    /// 主要面板投影标签的 ×：按实例 id 关文件（先落盘再销毁实例）。
    CloseFileInstance(String),
    /// 主要面板投影标签的点击：换入该实例（先落盘再切活动会话）。
    ActivateInstance(String),
    /// 类型槽切换显示文件（先落盘再切活动会话）。
    SlotFileSet { panel_id: String, tab_id: String, path: String },
    /// 设为主要面板（先落盘再迁迁移挂槽到集合）。
    SetPrimaryPanel(String),
    /// 取消主要面板（先落盘再按集合塌缩成类型槽）。
    ClearPrimaryPanel(String),
    /// 画布历史回滚：挂起输入先落盘，再把快照写回真源（空间模式先写服务端再记史）。
    CanvasRestore { rel: String, version: atelyx_core::history::HistoryVersion },
    /// 仓库内笔记链接（已解码；能进 flush 的只有 Path/Wiki/Create 形态，外链直接打开）。
    OpenLink(String),
    Delete { rel: String, is_dir: bool },
    /// 文件树拖拽移动（挂起输入先落盘，防代写被未落盘内容回写覆盖）。
    MoveEntry { from: String, is_dir: bool, to_dir: String },
    RenameFile(RenameState),
    /// 插件发起的仓库删除（挂起输入先落盘，与文件树删除同一口径）。
    PluginVaultRemove { request_id: u64, path: String },
    /// 插件发起的仓库改名/移动（引用同步代写链接文件，挂起输入先落盘防代写被回写覆盖）。
    PluginVaultRename { request_id: u64, from: String, to: String },
    /// 从空间列表进入指定协作空间（会话恢复可能弹登录层）。
    SelectSpace { server_url: String, space_id: String, name: String },
    /// 安装就绪的更新包（挂起输入先落盘，安装器替换文件不丢未保存内容）。
    InstallUpdate,
}

/// 仓库容器身份：本地文件夹仓库 or 协作空间（同一时刻互斥激活）。
/// 本地分派 vault；空间分派 space_actions（内容真源在服务端，`vault` 会话保持空置）。
#[derive(Clone, Default)]
pub enum RepoKind {
    #[default]
    Local,
    Space(space_actions::SpaceSession),
}

/// 协作弹层表单草稿（登录 / 创建空间 / 邀请码加入共用一套草稿位）。
#[derive(Clone, Debug, Default)]
pub struct SpaceForm {
    pub server: String,
    pub username: String,
    pub password: String,
    pub device: String,
    /// 创建空间：空间名。
    pub name: String,
    /// 加入空间：邀请码。
    pub code: String,
    /// 登录层当前模式（true = 注册）。
    pub register: bool,
}

/// 协作弹层表单字段。
#[derive(Debug, Clone, Copy)]
pub enum SpaceField {
    Server,
    Username,
    Password,
    Device,
    Name,
    Code,
    /// 邀请码表单：有效时长（小时原文，空 = 服务端缺省）。
    InviteHours,
    /// 邀请码表单：次数上限（原文，空 = 不限）。
    InviteUses,
}

/// 协作空间消息：账号 / 空间切换 / 空间保存回执 / 实时事件。
/// 内容面回执尽量复用既有消息（FileLoaded / OpDone / VaultMetaLoaded 等，gen 守卫同源）。
#[derive(Debug, Clone)]
pub enum SpaceMsg {
    LoginField(SpaceField, String),
    /// 提交登录 / 注册（register = 注册模式）。
    LoginSubmit { register: bool },
    LoginDone {
        server_url: String,
        result: Result<atelyx_core::space_client::AuthInfo, atelyx_core::space_client::SpaceError>,
    },
    SpacesLoaded {
        server_url: String,
        result: Result<Vec<atelyx_core::space_client::SpaceSummary>, atelyx_core::space_client::SpaceError>,
        window: window::Id,
    },
    /// 选择要进入的空间（文件面板空间行 / 创建加入成功后）。
    SelectSpace { server_url: String, space_id: String, name: String, from_boot: bool },
    /// 会话恢复回执：Ok = 进入空间；Err = 弹登录层（启动自动进入则静默停留）。
    RestoreDone {
        server_url: String,
        space_id: String,
        name: String,
        from_boot: bool,
        result: Result<
            (Arc<atelyx_core::space_client::SpaceClient>, Vec<atelyx_core::space_client::SpaceSummary>),
            atelyx_core::space_client::SpaceError,
        >,
    },
    CreateSpace,
    CreateSpaceDone {
        result: Result<atelyx_core::space_client::SpaceSummary, atelyx_core::space_client::SpaceError>,
    },
    JoinSpace,
    JoinSpaceDone {
        result: Result<atelyx_core::space_client::AcceptAck, atelyx_core::space_client::SpaceError>,
    },
    /// 空间整树落地：切片填充 children / note_files / file_count。
    TreeLoaded {
        gen: u64,
        result: Result<Vec<atelyx_core::space_client::TreeNode>, atelyx_core::space_client::SpaceError>,
    },
    /// 空间画布载入回执（truncated = 部分引用超预算未取到，画布照常打开）。
    CanvasLoaded {
        gen: u64,
        rel: String,
        truncated: bool,
        result: Result<crate::canvas_view::LoadOut, String>,
    },
    /// 空间笔记保存回执（rel = 发起时文件；frozen = 发起时冻结的正文，Ok 携带服务端合流后的最终全文）。
    NoteSaved {
        gen: u64,
        rel: String,
        frozen: String,
        reason: SaveReason,
        result: Result<String, String>,
    },
    /// 文件夹确认删除（needsConfirm 二段式的 force 步）。
    ForceDeleteFolder { gen: u64, rel: String },
    HistoryRecorded { err: Option<String> },
    /// 画布回滚回执（成功且该画布仍打开则按服务端事实重读）。
    /// Ok(Some(msg)) = 正文已写回但历史记版失败（只警告，不判回滚失败）。
    CanvasRestored { gen: u64, rel: String, result: Result<Option<String>, String> },
    /// 设备会话列表落地（设置页「多人协作」）。
    DevicesLoaded {
        result: Result<Vec<atelyx_core::space_client::DeviceEntry>, atelyx_core::space_client::SpaceError>,
    },
    /// 吊销指定设备会话（回执经 DeviceRevoked）。
    RevokeDevice(String),
    /// 吊销设备会话回执（吊销后重拉列表）。
    DeviceRevoked { session_id: String, result: Result<(), atelyx_core::space_client::SpaceError> },
    /// 退出登录：清密钥链令牌、服务器清单与最近空间，摘掉激活空间身份。
    Logout,
    /// 帧泵订阅建立：命令入口回填（此后协作命令经它上行；身份回验防过期泵串会话）。
    PumpReady {
        server_url: String,
        space_id: String,
        cmds: tokio::sync::mpsc::UnboundedSender<atelyx_core::collab::SpaceCmd>,
    },
    /// 帧泵事件（连接 / 名册 / 协作帧 / 断线重连；身份随行供会话回验）。
    Event {
        server_url: String,
        space_id: String,
        event: Box<atelyx_core::collab::SpaceEvent>,
    },
    /// 他端结构变更的树刷新兜底 tick（合并窗口结束后的最终一次刷新）。
    FsTreeRefresh,
    /// 空间成员名册落地（协作房间视图与成员弹层共用缓存；gen 防跨空间串台）。
    MembersLoaded {
        gen: u64,
        result: Result<Vec<atelyx_core::space_client::MemberInfo>, atelyx_core::space_client::SpaceError>,
    },
    /// 成员行内二段确认进入 / 取消（转让或移除）。
    MemberAsk(String, space_actions::MemberConfirm),
    MemberAskCancel,
    MemberTransfer(String),
    MemberRemove(String),
    /// 成员操作回执（成功后重拉名册；转让另刷空间列表对齐自身角色；gen 防跨空间串台）。
    MemberOpDone {
        gen: u64,
        op: space_actions::MemberConfirm,
        result: Result<(), atelyx_core::space_client::SpaceError>,
    },
    /// 邀请码列表落地（owner 专属端点；gen 防跨空间串台）。
    InvitesLoaded {
        gen: u64,
        result: Result<Vec<atelyx_core::space_client::InviteInfo>, atelyx_core::space_client::SpaceError>,
    },
    /// 邀请码表单：角色选择（选后回根面板）。
    InviteRolePick(atelyx_core::space_client::SpaceRole),
    /// 按表单草稿生成邀请码。
    CreateInvite,
    InviteCreated {
        gen: u64,
        result: Result<atelyx_core::space_client::InviteInfo, atelyx_core::space_client::SpaceError>,
    },
    /// 撤销邀请码二段确认进入 / 取消（code）。
    InviteRevokeAsk(String),
    InviteRevokeCancel,
    RevokeInvite(String),
    InviteRevoked {
        gen: u64,
        code: String,
        result: Result<(), atelyx_core::space_client::SpaceError>,
    },
    /// 复制邀请码（按钮转「已复制」）。
    InviteCopy(String),
    /// 协作房间视图 → 设置页「多人协作」分区（SettingsTab + SettingsToggle 组合）。
    OpenCollabSettings,
}

impl ui::UiHost for Message {
    fn ui(msg: ui::UiMsg<Self>) -> Self {
        Message::Ui(msg)
    }
}

/// 图片载入失败记账：失败次数与下次可重试时刻。
///
/// 载入失败的常见原因是「内容还没就绪」——插件刚提交缩略图、异步写完的文件尚未落盘、外链
/// 短暂不可达。一次失败即本会话放弃会让占位永久空白，故退避重试（1s / 2s，共三次尝试），
/// 用尽才放弃；放弃后占位显示「图片加载失败」并不再自动重试，重开文档或切仓库清表时重来。
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImageRetry {
    attempts: u32,
    retry_at: Instant,
}

impl ImageRetry {
    /// 尝试次数上限（含首次）：用尽即本会话放弃，占位回落空白。
    const MAX_ATTEMPTS: u32 = 3;

    /// 第 `attempts` 次失败后的退避：1s、2s。上限与 [`ImageRetry::MAX_ATTEMPTS`] 对齐，
    /// 指数只在这里出现一次，不再各自写一遍。
    fn backoff(attempts: u32) -> std::time::Duration {
        let shift = attempts.saturating_sub(1).min(Self::MAX_ATTEMPTS - 1);
        std::time::Duration::from_millis(1000u64 << shift)
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.attempts >= Self::MAX_ATTEMPTS
    }
}

pub struct App {
    /// 布局状态真源（core 模型；磁盘格式由 schema 版本标识）。
    pub ui: AppUiState,
    /// 打开文件集合（应用级唯一、运行时不落盘；容器按它投影 / 选槽）。
    pub open_files: OpenFiles,
    /// 非激活笔记的会话（键 = 集合实例 id；活动笔记的会话在下面那批活动字段里）。
    pub notes: HashMap<String, note_session::NoteSession>,
    /// 非激活表格的会话（键 = 集合实例 id）。
    pub tables: HashMap<String, table_view::TableSession>,
    /// 非激活画布的会话（键 = 集合实例 id）。
    pub canvases: HashMap<String, canvas_view::CanvasSession>,
    /// 唯一注册表（视图 / 服务 / 文档类型；选择器、标签与设置页只读它）。
    /// 启动装配期与投影刷新时整体重建，运行期只读。
    pub registry: crate::registry::Registry,
    vault: Arc<vault::VaultState>,
    /// 打开的表格会话（数据 + 保存基线 + 视图态；None = 未打开）。
    pub table: Option<table_view::TableSession>,
    /// 表格实时在场（本端选区上行 + 远端选区；None = 不在任何表格上）。
    pub table_collab: Option<table_collab::TableCollab>,
    /// 画布会话（对称表格会话；None = 未打开）。
    pub canvas: Option<canvas_view::CanvasSession>,
    /// 画布实时在场（选中 / 对话卡锁 / 流式上行 + 远端条目；None = 不在任何画布上）。
    pub canvas_collab: Option<canvas_collab::CanvasCollab>,
    /// 日历视图会话态（月份偏移 / 选中日 / 手动日程；容器切换重置）。
    pub calendar: calendar_actions::CalendarState,
    /// flush 放行后待续的动作（笔记 / 表格 / 画布任一脏时挂起，全部落盘后执行）。
    pub(crate) flush_pending: Option<PendingAfterFlush>,
    /// 键盘修饰态（Ctrl+滚轮缩放判定源）。
    pub mods: keyboard::Modifiers,
    /// 历史面板当前作用的文件类型（载入笔记/表格/画布时置位；读/回滚按它分派）。
    pub history_kind: atelyx_core::history::HistoryKind,
    /// 表格弹层内联输入草稿（改名 / 插列 / 添加字段共用；弹层关闭清零）。
    pub table_popup_draft: String,
    pub theme: Theme,
    /// 应用内通知（右下角；自动消失）。
    pub(crate) notifications: Vec<Notification<Message>>,
    notify_seq: u64,
    /// 悬停提示（图标按钮；显现/收起由心跳按光标-锚点距离判定；
    /// 事件 enter 仅负责启动——批量事件中 exit 会被捕获状态吞掉，不可靠）。
    pub tooltip: Option<(window::Id, String, Instant, bool, Option<Instant>, Point)>,
    /// 触发钮半边长（提示锚定其下缘；菜单项 = 半行高）。
    pub tooltip_half: Option<f32>,
    /// 重名自动加序号的提醒条（文案 + 出现时刻 + 渲染位置；3s 自动消失）。
    pub rename_notice: Option<layout_view::RenameNotice>,
    /// 提醒条的待定渲染位置：发起处为页面内标题时为真，落盘确认去重时随提醒条一起定型。
    pub rename_origin_at_title: bool,
    /// 设置左栏折叠态。
    pub settings_collapsed: bool,
    /// 删除确认流（目标相对路径、是否目录、文件夹条目数）。
    pub delete_confirm: Option<(String, bool, Option<usize>)>,
    /// 展开全部文件夹进行中（懒加载递归展开的图标/文案双态）。
    pub expand_all: bool,
    expand_pending: usize,
    /// 各窗口最近光标位置（右键菜单锚点 / 提示定位）。
    pub cursors: HashMap<window::Id, Point>,
    /// 最近一次收到指针事件的窗口：窗口级浮层据此判定归属（不靠光标坐标猜）。
    pub(crate) last_cursor_window: Option<window::Id>,
    /// 打开的弹层（同窗口同时至多一个）。
    pub(crate) popup: Option<(window::Id, PopupOpen)>,
    /// 文件图片预览层（灯箱；同一时刻至多一个，按来源窗口呈现）。
    pub image_preview: Option<image_preview::Preview>,
    /// 弹层面板导航（两 pane 菜单）。
    pub popup_pane: usize,
    /// 设置输入的待提交消息（逐键武装；Enter/外点收口，见 UiMsg::InputSubmit / CommitPendingInput）。
    arm_commit: Option<Message>,
    /// 设置整页开启态与左栏 tab。
    pub settings_open: bool,
    pub settings_tab: String,
    /// 快捷键录制中的命令（None = 未录制；录制态吃掉命令候选键，
    /// Esc / 切设置分区 / 关弹层取消）。
    pub shortcut_recording: Option<commands::CommandId>,
    /// 插件宿主运行时（进程内单例；多窗口共享）。
    pub plugins: Arc<PluginRuntime>,
    /// 系统托盘（插件条目 + 宿主条目；点击经订阅回到 update）。
    pub tray: tray::Service,
    /// 设置-插件页状态（列表缓存 / 详情 / 卸载确认 / 安装在途）。
    pub plugins_state: settings_view::plugins::PluginsState,
    /// 已注册贡献投影（运行时事件后刷新；菜单、标签与面板渲染都读它）。
    pub plugin_contributions: Vec<atelyx_core::plugin_runtime::Contribution>,
    /// 当前呈现布局里已挂的插件面（布局变化时重算并差额通知插件）。
    pub plugin_surfaces: HashSet<(String, String)>,
    /// 已挂载的插件设置面（注册即挂载，贡献变化时差额通知插件）。
    pub plugin_settings_surfaces: HashSet<(String, String)>,
    /// 已挂载的插件表格视图面（表格面板内当前选中的视图；换视图 / 关表格即差额通知插件）。
    pub plugin_table_surfaces: HashSet<(String, String)>,
    /// 最近一次广播 `table:changed` 时的表格路径（身份差分用；None = 广播过「无打开表格」）。
    pub table_event_path: Option<String>,
    /// 最近一次广播 `table:selection.changed` 的载荷（选区差分用；None = 尚未广播）。
    pub table_selection_event: Option<atelyx_core::plugin_runtime::TableSelectionChangedPayload>,
    /// 整面帧的键盘焦点（全局单槽：OS 只给聚焦窗口发键盘，窗口失焦即清除）。
    pub plugin_frame_focus: Option<plugin_actions::FrameFocus>,
    /// 帧拍是否还在飞（同一时刻只推一拍，慢插件不积压帧任务）。
    pub plugin_frame_pumping: bool,
    /// 各窗口的接管态（键 = OS 窗口 id；布局真源不动，退出即恢复）。
    /// 插件窗口记账（键 = OS 窗口 id；随窗口关闭 / 插件停用收尾）。
    pub plugin_windows: HashMap<window::Id, plugin_actions::PluginWindowActive>,
    /// 打开中的插件文档实例（单实例；切换文件即换实例）。
    pub doc_open: Option<plugin_actions::DocOpenInstance>,
    /// 最近聚焦的窗口（插件接管请求的作用域）。
    pub focused_window: Option<window::Id>,
    /// 市场索引缓存落盘路径（应用数据目录不可用时为 None：不缓存，市场仅内存展示）。
    pub market_cache_path: Option<PathBuf>,
    /// 应用级全局配置（最近仓库列表；落盘 global.json）。
    pub global: global_config::GlobalConfig,
    /// 设置-通用：界面字号草稿（None = 显示当前生效值）。
    pub font_size_draft: Option<String>,
    /// 字体选择弹层的过滤草稿（打开弹层时清空）。
    pub font_picker_query: String,
    /// 设置-通用：开机自启系统态缓存（打开设置页 / 切换后刷新；None = 未读）。
    pub autostart_enabled: Option<bool>,
    /// 更新流程状态机（检查 / 下载 / 安装）。
    pub update: update::UpdateState,
    /// 在途下载的取消标志（None = 无在途下载）。
    update_cancel: Option<Arc<AtomicBool>>,
    /// 更新包下载目录（boot 定位并创建）。
    update_download_dir: PathBuf,
    /// 下载进度暂存（下载回调线程只写；ProgressTick 读走刷入状态与常驻通知）。
    update_progress: Arc<Mutex<(u64, u64)>>,
    /// 当前检查是否手动发起（Checked 回执据此决定提示方式）。
    update_manual_check: bool,
    /// 在途检查标志：定时轮询与手动入口共用，避免并发发起。
    update_check_in_flight: bool,
    /// 本次运行已跳过的版本（自动检查不再提示；手动检查不受限）。
    update_skipped: Option<String>,
    /// 本次运行已提示过「不可应用内安装」的版本（无安装包 / 缺摘录；自动检查同一版本只提示一次）。
    update_manual_only_notice: Option<String>,
    /// 更新流程常驻通知的 id（通知 × 据此识别为跳过）。
    update_notice_id: Option<u64>,
    /// 最近一次发起的切仓目标：flush 回放时只有与它一致才执行，防快速点选落到非最后目标。
    vault_switch_target: Option<PathBuf>,
    /// 从列表移除的确认态（目标仓库根；弹层确认 pane 数据源）。
    pub remove_vault_confirm: Option<String>,
    /// 当前仓库根（打开仓库后与 vault.root() 一致；仅用于展示与 files 视图判空）。
    pub vault_root: Option<PathBuf>,
    /// 仓库容器身份（本地 / 空间；内容面按它分派）。
    pub repo_kind: RepoKind,
    /// 空间整树缓存（进入空间后拉取；children / note_files / file_count 共同数据源）。
    pub space_tree: Option<Vec<atelyx_core::space_client::TreeNode>>,
    /// 服务端空间列表（登录后拉取；文件面板空间行展示）。
    pub space_list: Vec<atelyx_core::space_client::SpaceSummary>,
    /// 协作弹层表单草稿（登录 / 创建 / 加入）。
    pub space_form: SpaceForm,
    /// 协作请求在途（弹层提交按钮禁用）。
    pub space_busy: bool,
    /// 登录前挂起的目标空间（登录成功自动续接）。
    space_pending: Option<(String, String, String)>,
    /// 会话内令牌兜底（密钥链不可用时仅本次会话有效，不落盘）。
    session_token: Option<(String, String)>,
    /// 当前打开笔记的「上次确认落盘基线」（空间模式三方合流的祖先；None = 尚未落盘）。
    pub space_note_flushed: Option<String>,
    /// 空间笔记保存在途项（键 = 世代 + 相对路径，回执即摘）：空间保存无写队列可依赖，
    /// 同文件并发两笔会乱序落地覆盖服务端；按文件分键则切文件后旧回执不阻塞也不误伤新文件。
    space_note_save_inflight: Vec<(u64, String)>,
    /// 在途保存期间同一文件又收到 Flush：回执后补一笔串行收尾（关窗/切文件的脏拦截依赖它）。
    space_note_save_flush_queued: Vec<(u64, String)>,
    /// 空间表格 / 画布保存在途项（键 = 世代 + 相对路径，与笔记链同构）：慢网络下补丁
    /// 并发堆叠会乱序落地覆盖服务端，回执即摘。
    pub(crate) space_doc_save_inflight: Vec<(u64, String)>,
    /// 在途期间同一文档又收到 Flush：回执后补一笔串行收尾。
    pub(crate) space_doc_save_flush_queued: Vec<(u64, String)>,
    /// 各空间独立的文件树展开集（会话内记忆；键 = 服务器/空间 id）。
    expanded_by_space: HashMap<String, Vec<String>>,
    /// 设备会话列表（设置页「多人协作」；打开该页时拉取）。
    pub space_devices: Vec<atelyx_core::space_client::DeviceEntry>,
    /// 会话令牌（WS hello 用；登录/恢复会话时置位，登出/离开清空）。
    space_token: Option<String>,
    /// 协作帧泵命令入口（订阅建立后回填；None = 泵未就绪）。
    pub space_cmds: Option<tokio::sync::mpsc::UnboundedSender<atelyx_core::collab::SpaceCmd>>,
    /// 在线成员名册（Peers / Presence 事件维护）。
    pub space_peers: Vec<atelyx_core::collab::PeerInfo>,
    /// 帧泵连接态（Ready 置位；断开 / 服务端拒绝 / 摘泵清零）。
    pub space_connected: bool,
    /// 空间成员名册缓存（协作房间视图与成员弹层共用；进入/离开空间清空）。
    pub space_members: Option<Vec<atelyx_core::space_client::MemberInfo>>,
    pub space_members_loading: bool,
    /// 名册加载失败（弹层与视图内红字；操作失败走通知，不入此字段）。
    pub space_members_error: Option<String>,
    /// 成员行内二段确认（目标 userId + 动作）。
    pub space_member_confirm: Option<(String, space_actions::MemberConfirm)>,
    /// 邀请码列表缓存（owner 专属端点；进入/离开空间清空）。
    pub space_invites: Option<Vec<atelyx_core::space_client::InviteInfo>>,
    pub space_invites_loading: bool,
    pub space_invites_error: Option<String>,
    /// 邀请码表单草稿（角色 + 可空数字字段原文，空 = 服务端缺省）。
    pub space_invite_form: space_actions::InviteForm,
    /// 最近一次生成的邀请码（撤销后清除；跨弹层开关保留）。
    pub space_invite_result: Option<atelyx_core::space_client::InviteInfo>,
    /// 复制反馈（点击复制后按钮转「已复制」；重新生成或重开弹层复位）。
    pub space_invite_copied: bool,
    /// 撤销邀请码的二段确认（code）。
    pub space_invite_confirm: Option<String>,
    /// 他端结构变更的树刷新节流（上次刷新时刻 + 合并窗口内是否已排兜底 tick）。
    space_tree_refresh_at: Option<std::time::Instant>,
    fs_tree_refresh_pending: bool,
    /// 笔记协作文档绑定（空间模式且打开笔记时）。
    pub note_collab: Option<atelyx_core::note_collab::NoteCollab>,
    /// 协作绑定当前挂的文件（None = 未挂）。
    pub note_collab_file: Option<String>,
    /// 笔记在场通道（本端光标/选区上行与远端光标条目）。
    pub note_collab_channel: Option<note_collab_channel::NoteCollabChannel>,
    /// 远端成员光标（在场通道状态换算为 note_text 字节偏移；编辑面渲染）。
    pub remote_cursors: Vec<RemoteCursorView>,
    /// 本端帧泵 peerId（hello-ack 分配）：自声落地帧与名册自条目据此过滤。
    pub space_own_peer_id: Option<String>,
    /// 远端光标过期剔除的节流时刻（周期 tick 搭载刷新，避免每 100ms 全文换算）。
    space_cursor_prune_at: Option<std::time::Instant>,
    /// 泵被服务端拒绝后的停闸标志：订阅据此不再重生泵（重连无意义，防无退避风暴）。
    /// 容器切换时复位；重进空间重新放行。
    pub(crate) space_pump_denied: bool,
    /// 仓库文件总数（打开仓库后异步统计；统计在途为 None）。
    pub file_count: Option<usize>,
    /// 主窗口（渲染激活布局树）；None = 首帧在途。
    pub main_id: Option<window::Id>,
    /// 撕裂窗口 OS 注册：iced 窗口 id → 模型窗口 id（建窗前预注册，见 reconcile）。
    detached_os: HashMap<window::Id, String>,
    /// OS 窗口当前可见态（调和比对基准；建窗即视为可见）。
    os_shown: HashMap<window::Id, bool>,
    /// files 视图懒加载子项缓存（key = 目录相对路径，根为 ""；运行态不落盘）。
    pub children: HashMap<String, Vec<vault::DirChild>>,
    /// note 正文真相（与磁盘逐字节一致；源码档与编辑档共用）。
    pub note_text: String,
    /// 上次落盘正文（打开 / 保存 / 回滚时更新；AI 三方合流的共同祖先）。
    pub note_base: String,
    /// AI 协作者在场（空间模式：本端上行状态 + 远端条目）。
    pub ai_presence: Option<ai_presence::AiPresence>,
    /// 远端 AI 条目（工具条胶囊；随瞬时通道帧与 tick 刷新）。
    pub remote_ai: Vec<ai_presence::RemoteAi>,
    /// AI 胶囊脉冲相位（编辑中闪烁；tick 翻转）。
    pub ai_pulse: bool,
    /// 源码档编辑器（进出档按正文重建）。
    pub source_editor: text_editor::Content,
    /// 编辑档状态（光标 / 选区 / 活动块 / 撤销栈 / 组合态）。
    pub edit: markdown_edit::EditorState,
    /// 编辑档解析产物与块元数据（正文或档位变更时重建）。
    pub edit_doc: Option<MarkdownDocument>,
    pub edit_meta: Vec<markdown_view::BlockMeta>,
    /// 编辑档解析选项（链接形态判定；进程内只建一次）。
    pub edit_opts: atelyx_core::markdown::ParseOptions,
    /// 属性面板（frontmatter 类型化渲染与槽位编辑）。
    pub props: PropsPanel,
    pub dirty: bool,
    /// 上次保存失败原因（None = 无；保存成功或再次编辑即清除）。
    pub save_error: Option<String>,
    /// 「放弃改动」的二次确认：记它当时确认的那条错误，错误位一换即失效，避免误击丢草稿。
    pub(crate) save_error_discard_armed: Option<String>,
    /// 内容防抖期限（五条链共用）：每次内容变更覆盖为 now + 防抖时长，即尾沿后推。
    pub(crate) autosave_deadline: Option<Instant>,
    /// 失败重试期限（五条链共用）：只取最早，后失败 / 后变更的链不得把已排的更早期限往后推。
    pub(crate) autosave_retry_deadline: Option<Instant>,
    /// 自动保存定时器在途标志（单定时器链：到期检查期限，被推迟则续排剩余时长）。
    autosave_timer: bool,
    /// 保存失败的重试记账（按文件分键：笔记 / 空间笔记 / 空间表格 / 空间画布共用）：
    /// 下一次期限按该文件的连续失败次数退避，落盘成功或内容再变即清该键。
    save_retry: SaveFailureBook,
    /// 本地笔记保存在途项（键 = 世代 + 相对路径）：同文件不再并发提交——后一笔只能拿到
    /// 旧基线，会把本端上一笔刚写下的内容误判成外部修改。按文件分键，切文件不互相阻塞。
    note_save_inflight: Vec<(u64, String)>,
    /// 在途保存期间同一文件又收到 Flush：回执后补一笔收尾（关窗 / 切文件的拦截依赖它）。
    note_save_flush_queued: Vec<(u64, String)>,
    /// note 视图模式（缺省只读）。
    pub note_mode: NoteMode,
    /// 笔记面板内按压标志（NotePressInside 同批置位，全局 Press 消费）。
    note_press_inside: bool,
    /// 只读档选区（源字节偏移；预览解析产物重建、正文外松手或切文件即清空）。
    pub note_selection: Option<markdown_select::NoteSelection>,
    /// 本次按压落在选区右键菜单内（松手时保留选区：菜单项在释放时才回发复制）。
    selection_menu_press: bool,
    /// 进编辑档待落光标（只读档双击进入时置位，首个编辑面事件消化）。
    note_edit_caret_pending: bool,
    /// 只读档的解析产物：进入只读档或文件载入时重建，避免每帧重解析。
    pub preview_doc: Option<MarkdownDocument>,
    /// 已展开的长代码块（键 = 块起始源偏移；换文件即清，偏移属于上一份正文）。
    pub note_code_expanded: HashSet<usize>,
    /// 最近一次笔记载入失败原因（成功后清）：属性面板据此给失败态与「重试」而不是整块消失。
    pub note_load_error: Option<String>,
    /// 编辑档行高缓存（编辑面布局回写；应用层据此截取视口窗口）。
    pub(crate) note_row_metrics: Rc<RefCell<markdown_edit::RowMetrics>>,
    /// 只读档块高缓存（只读面布局回写；应用层据此截取块窗口）。
    pub(crate) note_block_metrics: Rc<RefCell<markdown_view::BlockMetrics>>,
    /// 只读档表格单元格行内解析缓存（正文重建即丢弃）。
    pub(crate) note_cell_cache: RefCell<markdown_view::InlineSpanCache>,
    /// 编辑面光标几何（块部件每帧回写；双链候选浮层贴着输入点落位）。
    pub(crate) note_caret_probe: markdown_edit::CaretProbeSlot,
    /// 编辑面滚动位置与视口尺寸（滚动事件播种；窗口计算用）。
    pub note_scroll_y: f32,
    pub note_viewport_h: f32,
    /// 已收到过滚动回执（未收到前不做窗口化，避免旧偏移截错行）。
    pub note_scroll_ready: bool,
    /// 笔记图片句柄缓存（key = src 原文；随文件载入清空，在途与失败集合防重复发起）。
    pub note_images: markdown_view::ImageHandles,
    /// 图片像素尺寸（key 同 `note_images`）：自绘画布按 contain / cover 摆放贴片要用原图长宽。
    pub note_image_sizes: HashMap<String, (u32, u32)>,
    /// 本地文件图片的载入时指纹（key 同 `note_images`）：刷新与窗口重新聚焦时据此判断
    /// 同路径文件是否已被换掉，换掉的句柄与尺寸整体作废后重载。
    note_image_stamps: HashMap<String, image_cache::FileStamp>,
    /// 图片句柄代数：句柄入表或整表清空即自增，自绘画布据此作废已缓存的几何。
    pub note_image_epoch: u64,
    note_images_inflight: HashSet<String>,
    note_images_failed: HashMap<String, ImageRetry>,
    /// ensure_image_srcs 收集的载入任务（update 收尾统一 chain，调用点不必逐个穿 Task）。
    image_loads: Option<Task<Message>>,
    /// 防抖落盘：有未写盘的模型变更。
    persist_dirty: bool,
    /// 主窗口内容区尺寸（logical；Resized 驱动，把手命中几何用）。
    pub main_size: Size,
    /// 各窗口逻辑位置（建窗播种 + Moved 增量；拖拽全局坐标换算用）。
    pub os_positions: HashMap<window::Id, Point>,
    /// 撕裂窗口逻辑尺寸（建窗播种 + Resized 增量；落点矩形用）。
    pub os_sizes: HashMap<window::Id, Size>,
    divider: Option<DividerDrag>,
    /// 上次拖动过的把手（键盘方向键 ±2% 调整的承接对象）。
    last_divider: Option<(String, usize, bool)>,
    /// 按压起点（本地坐标；移动超阈值 = 拖标签手势）。
    press: Option<(window::Id, Point)>,
    /// 标签/布局 tab 拖拽按下候选（标签按钮按下时自证命中）。
    tab_press: Option<TabPress>,
    /// 行内输入行按压标志（RenamePressInside 置位，全局 Press 消费后清零）。
    rename_press_inside: bool,
    drag: Option<DragSession>,
    drag_hover: Option<DragHover>,
    /// 各仓库独立的文件树展开集（会话内记忆；ui-state 仍只持久化当前仓库一份）。
    expanded_by_vault: HashMap<PathBuf, Vec<String>>,
    pub rename: Option<RenameState>,
    /// 上次标题栏空白按下（窗口 id + 时刻；双击最大化判定）。
    last_titlebar_press: Option<(window::Id, Instant)>,
    /// 上次布局 tab 按下（tab id + 时刻；双击进入改名判定）。
    layout_tab_last_press: Option<(String, Instant)>,
    /// 标题栏布局条横向滚动偏移（拖拽命中几何与渲染对齐）。
    titlebar_tab_scroll_x: f32,
    /// 各面板标签条横向滚动偏移（同上；key = 面板 id）。
    panel_tab_scroll_x: HashMap<String, f32>,
    /// 反链（当前笔记；文件载入与改名/移动后刷新）。
    pub backlinks: Vec<vault::BacklinkRow>,
    /// 全仓库标签词汇表（tags 候选；打开仓库、文件变更与打开标签候选时刷新）。
    pub tag_vocab: Vec<vault::TagRow>,
    /// 上次启动标签词表刷新的时刻（候选开启的合并窗口，见 TAG_VOCAB_REFRESH_GAP）。
    pub(crate) tag_vocab_at: Option<Instant>,
    /// 反链索引最近一次读取失败（None = 可用）：面板据此显示「索引不可用」。
    pub backlinks_error: Option<String>,
    /// 标签索引最近一次读取失败（None = 可用）：候选区据此给出不可用状态。
    pub tag_vocab_error: Option<String>,

    /// 同一条错误在本窗口内的最近提示时刻：同键在 THROTTLE 窗口内只出声一次。
    notice_throttle: HashMap<String, Instant>,
    /// 全仓库文件清单（双链候选与搜索面板数据源；树序，全部文件类型）。
    pub note_files: Vec<(String, String)>,
    /// 双链候选开启态（None = 关闭；from = 触发符之后的正文起点）。
    pub wiki_picker: Option<WikiPicker>,
    /// 最近一次 Esc 关闭的双链触发位置（同位置不再自动重开，直到出现新触发符）。
    wiki_dismissed_from: Option<usize>,
    /// 搜索面板查询词。
    pub search_query: String,
    /// 历史弹层/上下文的版本列表（打开弹层与每次保存后刷新；旧→新序）。
    pub history: Vec<atelyx_core::history::HistoryVersion>,
    /// 列表加载世代（回滚守卫：容器/仓库切换后列表过期）。
    pub history_gen: u64,
    /// 弹层版本列表加载中。
    pub history_loading: bool,
    /// 弹层展开预览的版本 seq（互斥；None = 全收起）。
    pub history_expanded: Option<u64>,
    /// 展开版本的预览内容缓存（按 seq 绑定；展开时算一次，避免每帧重算 diff）。
    pub history_preview: Option<history_browser::HistoryPreview>,
    /// 弹层回滚二段确认的版本 seq。
    pub history_confirm: Option<u64>,
    /// 回滚已发起、等待保存链稳定落盘的一次性标志（成功回执消费并提示，失败/切容器清除）。
    pub(crate) history_restore_pending: bool,
    /// 待落盘的笔记回滚目标（文件相对路径 + 回滚正文）：restore 版本只在回滚正文真正写盘后
    /// 记录，写失败或换文档即作废（否则历史里会留下一条从未落盘的「回滚」）。
    pending_restore_note: Option<(String, String)>,
    /// 仓库历史面板缓存（None = 未加载/已失效；Err = 加载失败待手动刷新）。
    pub repo_history: Option<Result<repohistory_view::RepoHistory, String>>,
    /// 仓库历史聚合在途。
    pub repo_history_loading: bool,
    /// 最近打开条目存在性校验的上次发起时刻（视图展示期节流）。
    recent_checked_at: Option<Instant>,
    /// 设置-维护：重建内部链接会话态。
    pub rebuild_links: settings_view::editor::RebuildLinksState,
    /// 文件面板排序（仓库 config 的 fileExplorerSort；缺省编辑时间从新到旧）。
    pub file_sort: String,
    /// 仓库级文件面板配置（打开仓库后随仓库配置读入；设置页展示与提交基线）。
    pub exclude_folders: Vec<String>,
    pub attachment_folder: Option<String>,
    /// 启动时切换的目标场景（仓库 config 的 entrySceneId；None = 跟随当前）。
    pub entry_scene_id: Option<String>,
    /// 仓库级配置基线（打开容器后随元数据读入；设置-AI 的展示与提交基线）。
    pub repo_config: vault::VaultConfig,
    /// Agent 配置清单（agents.json；打开 AI 设置页时读入）。
    pub agents: Vec<vault::AgentConfig>,
    /// 设置-AI 分区的会话内编辑状态（容器切换时整体清空）。
    pub ai: settings_view::ai::AiState,
    /// AI 设置子分区（供应商 | 模型服务 | Agent | 联网搜索）。
    /// 设置-AI 的子分区 tab 与会话内编辑状态（容器切换时整体清空）。
    pub ai_sub_tab: String,
    /// AI 对话面板状态（会话投影 / run 订阅 / 输入草稿）。
    pub chat: chat_actions::ChatState,
    /// 设置页文本项草稿（正文行宽 / 排除文件夹 / 附件文件夹；None = 显示当前值）。
    pub content_width_draft: Option<String>,
    pub exclude_folders_draft: Option<String>,
    pub attachment_folder_draft: Option<String>,
    /// 提示词标记清单（.atelyx/prompt-notes.json；会话内存态）。
    pub prompt_notes: Vec<String>,
    /// 文件夹图标颜色（.atelyx/folder-colors.json；会话内存态）。
    pub folder_colors: HashMap<String, String>,
    /// 文件树拖拽候选（行按压自证命中；超阈值转正会话，未转正释放 = 行为原样）。
    file_press: Option<FilePress>,
    /// 文件树拖拽会话（笔记/文件夹移动）。
    pub file_drag: Option<FileDrag>,
    /// 拖拽悬停中的落点（目标目录相对路径，`""` = 仓库根；None = 不在可落点上）。
    pub file_drag_target: Option<String>,
    /// 系统文件拖入悬停中的窗口（拖拽期间收不到指针移动，心跳按系统光标刷落点）。
    pub os_drag: Option<window::Id>,
    /// 窗口缩放比（系统光标物理坐标 → 窗口局部逻辑坐标；窗口建窗时查询、Rescaled 更新）。
    pub window_scales: HashMap<window::Id, f32>,
}

/// 编辑面渲染用的远端光标视图（字节偏移，UTF-16 已换算）。选区缺省 = 对端在场但
/// 光标不在文档内（只读档 / 未进编辑），此时只参与协作者胶囊，不画光标。
#[derive(Debug, Clone)]
pub struct RemoteCursorView {
    pub name: String,
    pub color: String,
    pub anchor: Option<usize>,
    pub head: Option<usize>,
}

/// 文件树拖拽按下候选。
struct FilePress {
    window: window::Id,
    rel: String,
    is_dir: bool,
}

/// 文件树拖拽会话（ghost 跟随光标；释放落入文件夹行 / 根落点区即移动）。
pub struct FileDrag {
    pub from: String,
    pub is_dir: bool,
    /// ghost 文案（末段名）。
    pub label: String,
    /// 全局光标（源窗口位置 + 本地坐标）。
    pub current: Point,
    pub cursor_window: window::Id,
    /// 悬停中的不可落点（目标相对路径 + 拒绝原因）：只驱动提示，不参与释放判定。
    pub reject: Option<(String, DropReject)>,
    /// 悬停折叠目录的自动展开挂起（目录相对路径 + 进入时刻；由 UI 心跳到点展开）。
    pub spring: Option<(String, Instant)>,
    /// 当前悬停区（进出配对：只有同一区的离开才清除落点与提示）。
    pub hover: Option<FileDropKey>,
}

impl FileDrag {
    /// 该行当前是否为被拒落点（返回原因）。
    pub fn reject_at(&self, rel: &str) -> Option<DropReject> {
        self.reject.as_ref().filter(|(r, _)| r == rel).map(|(_, why)| *why)
    }
}

/// 双链候选会话：`from` = 触发符（`[[` / `【【`）之后的正文偏移，查询词随编辑推进。
#[derive(Clone, Debug)]
pub struct WikiPicker {
    pub from: usize,
    pub query: String,
    pub active: usize,
    /// 用户按过 ↑↓：仅此时 Enter 选中候选，否则 Enter 换行（与属性面板候选同口径）。
    pub armed: bool,
    /// 归属窗口：浮层画在窗口层，别的窗口不得跟着画一份（候选可点击、会把链接插进正文）。
    pub window: iced::window::Id,
}

impl App {
    /// 容器身份键：本地 = 仓库根路径串，空间 = 服务器/空间 id；未就绪 = None。
    /// 最近文件与仓库历史都按它归属，切换容器即换键。
    pub(crate) fn container_key(&self) -> Option<String> {
        match &self.repo_kind {
            RepoKind::Local => self.vault.root().ok().map(|p| p.to_string_lossy().into_owned()),
            RepoKind::Space(_) => space_actions::space_key_of(self),
        }
    }

    /// 容器是否就绪（本地仓库根可用 / 空间会话在位）。
    pub(crate) fn container_ready(&self) -> bool {
        match &self.repo_kind {
            RepoKind::Local => self.vault.root().is_ok(),
            RepoKind::Space(_) => space_actions::space_key_of(self).is_some(),
        }
    }

    /// 指针在指定窗口内的逻辑坐标：系统文件拖入只有路径没有落点，按系统光标 + 窗口位置 / 缩放换算。
    /// 查询不到（非 Windows 平台 / 缩放或窗口位置未知）= None，调用方退回不做落点判定。
    pub(crate) fn pointer_local(&self, window: window::Id) -> Option<Point> {
        let screen = pointer::screen_cursor()?;
        let scale = self.window_scales.get(&window).copied()?;
        let wpos = self.os_positions.get(&window).copied()?;
        pointer::window_local(screen, wpos, scale)
    }

    /// 编辑面是否持键盘：属性槽位输入激活时键盘归属性面板，直到 Enter/Tab/Esc 退出。
    pub(crate) fn edit_surface_focused(&self) -> bool {
        self.edit.focused && self.props.editing.is_none()
    }

    fn boot() -> (Self, Task<Message>) {
        let (main_os, open) = window::open(Settings {
            size: DEFAULT_WINDOW_SIZE,
            min_size: Some(MIN_WINDOW_SIZE),
            exit_on_close_request: false,
            decorations: false,
            icon: app_icon::window_icon(),
            ..Settings::default()
        });
        ui::icon::init();
        // 插件运行时：根 = 应用数据目录下 `plugins/`（数据目录不可用时回落系统临时目录，功能降级不崩溃）。
        // 宿主版本取应用版本：插件 `minHostVersion` 校验与握手自报都以产品版本为准（core 包版本不参与）。
        let plugins_root = app_data_dir()
            .map(|d| d.join("plugins"))
            .unwrap_or_else(|| std::env::temp_dir().join("atelyx-plugins"));
        let plugins = PluginRuntime::with_host_version(plugins_root, env!("CARGO_PKG_VERSION"));
        let (global, global_notice) = load_global_boot();
        // 市场索引缓存落应用数据目录根（与 plugins/ 平级；目录不可用 = 不缓存）
        let market_cache_path = app_data_dir().map(|d| d.join("market-cache.json"));
        // 界面基准字号随配置（缺字段走默认档；越界钳回合法区间）
        ui::palette::set_ui_base(global.font_size.clamp(12, 20));
        // 界面主题档随配置（未知值回落深色）
        ui::palette::set_theme_mode(ui::palette::ThemeMode::parse(&global.theme));
        // 界面语言档随配置（未知值按跟随系统；auto 按系统语言判定）
        ui::i18n::set_preference(ui::i18n::LanguagePreference::parse(&global.language));
        // 界面字体族随配置（未安装或空值 = 跟随系统 UI 字体）
        ui::set_family(global.font_family.as_deref());
        // 启动自动进入：最后激活身份优先，缺省回落最近仓库首位（路径失效则停留未激活态）
        let auto_vault: Option<PathBuf> = match &global.last_active {
            Some(LastActive::Vault { root }) => Some(PathBuf::from(root)),
            Some(LastActive::Space { .. }) => None,
            None => global.recent_vaults.first().map(|v| PathBuf::from(&v.root)),
        };
        let mut boot = open
            .map(Message::WindowOpened)
            .chain(window::position(main_os).map(move |p| Message::PositionKnown(main_os, p)))
            .chain(window::scale_factor(main_os).map(move |sf| Message::ScaleKnown(main_os, sf)));
        if let Some(text) = global_notice {
            boot = boot.chain(Task::done(Message::StartupNotice(text)));
        }
        if let Some(root) = auto_vault.clone() {
            boot = boot.chain(Task::done(Message::SelectVault { path: root, from_boot: true }));
        }
        if let Some(LastActive::Space { server_url, space_id }) = &global.last_active {
            let name = global
                .recent_spaces
                .iter()
                .find(|s| s.server_url == *server_url && s.space_id == *space_id)
                .map(|s| s.name.clone())
                .unwrap_or_else(|| space_id.clone());
            boot = boot.chain(Task::done(Message::Space(SpaceMsg::SelectSpace {
                server_url: server_url.clone(),
                space_id: space_id.clone(),
                name,
                from_boot: true,
            })));
        }
        // 启动静默检查更新（开关与开发构建口径由更新处理器统一判定）
        if global.auto_update {
            boot = boot.chain(Task::done(Message::Update(update::UpdateMsg::Check {
                manual: false,
            })));
        }
        // 托盘常驻：图标建不起来先提示一次（托盘线程会按定时器继续重试）
        let tray_service = tray::Service::new();
        #[cfg(windows)]
        if let Some(reason) = tray_service.unavailable_reason() {
            boot = boot.chain(Task::done(Message::Tray(tray::TrayEvent::Unavailable(
                reason.to_string(),
            ))));
        }
        if tray_service.available() && !tray_service.icon_visible() {
            boot = boot.chain(Task::done(Message::Tray(tray::TrayEvent::Unavailable(
                "图标创建失败，稍后自动重试".to_string(),
            ))));
        }
        let mut app = Self {
                ui: load_ui_state(),
                open_files: OpenFiles::default(),
                notes: HashMap::new(),
                tables: HashMap::new(),
                canvases: HashMap::new(),
                registry: crate::registry::Registry::default(),
                vault: Arc::new(vault::VaultState::default()),
                theme: ui::palette::app_theme(),
                notifications: Vec::new(),
                notify_seq: 0,
                tooltip: None,
                tooltip_half: None,
                rename_notice: None,
                rename_origin_at_title: false,
                settings_collapsed: false,
                delete_confirm: None,
                expand_all: false,
                expand_pending: 0,
                cursors: HashMap::new(),
                last_cursor_window: None,
                popup: None,
                image_preview: None,
                popup_pane: 0,
                arm_commit: None,
                settings_open: false,
                settings_tab: "general".into(),
                shortcut_recording: None,
                plugins: plugins.clone(),
                tray: tray_service,
                plugins_state: settings_view::plugins::PluginsState::default(),
                plugin_contributions: Vec::new(),
                plugin_surfaces: HashSet::new(),
                plugin_settings_surfaces: HashSet::new(),
                plugin_table_surfaces: HashSet::new(),
                table_event_path: None,
                table_selection_event: None,
                plugin_frame_focus: None,
                plugin_frame_pumping: false,
                plugin_windows: HashMap::new(),
                doc_open: None,
                focused_window: None,
                market_cache_path,
                ai_sub_tab: "providers".into(),
                chat: chat_actions::ChatState::new(),
                repo_config: vault::VaultConfig::default(),
                agents: Vec::new(),
                ai: settings_view::ai::AiState::default(),
                global,
                font_size_draft: None,
                font_picker_query: String::new(),
                autostart_enabled: None,
                update: update::UpdateState::Idle,
                update_cancel: None,
                update_download_dir: update_download_dir(),
                update_progress: Arc::new(Mutex::new((0, 0))),
                update_manual_check: false,
                update_check_in_flight: false,
                update_skipped: None,
                update_manual_only_notice: None,
                update_notice_id: None,
                vault_switch_target: None,
                remove_vault_confirm: None,
                vault_root: None,
                file_count: None,
                main_id: None,
                detached_os: HashMap::new(),
                os_shown: HashMap::new(),
                children: HashMap::new(),
                note_text: String::new(),
                note_base: String::new(),
                ai_presence: None,
                remote_ai: Vec::new(),
                ai_pulse: false,
                source_editor: text_editor::Content::new(),
                edit: markdown_edit::EditorState::default(),
                edit_doc: None,
                edit_meta: Vec::new(),
                edit_opts: markdown_view::link_options(),
                props: PropsPanel::default(),
                dirty: false,
                save_error: None,
                save_error_discard_armed: None,
                autosave_deadline: None,
                autosave_retry_deadline: None,
                autosave_timer: false,
                save_retry: SaveFailureBook::new(),
                note_save_inflight: Vec::new(),
                note_save_flush_queued: Vec::new(),
                note_mode: NoteMode::Read,
                note_press_inside: false,
                note_selection: None,
                selection_menu_press: false,
                note_edit_caret_pending: false,
                preview_doc: None,
                note_code_expanded: HashSet::new(),
                note_load_error: None,
                note_row_metrics: Rc::new(RefCell::new(markdown_edit::RowMetrics::default())),
                note_block_metrics: Rc::new(RefCell::new(markdown_view::BlockMetrics::default())),
                note_cell_cache: RefCell::new(markdown_view::InlineSpanCache::default()),
                note_caret_probe: Rc::new(RefCell::new(markdown_edit::CaretProbe::default())),
                note_scroll_y: 0.0,
                note_viewport_h: 0.0,
                note_scroll_ready: false,
                note_images: markdown_view::ImageHandles::new(),
                note_image_sizes: HashMap::new(),
                note_image_stamps: HashMap::new(),
                note_image_epoch: 0,
                note_images_inflight: HashSet::new(),
                note_images_failed: HashMap::new(),
                image_loads: None,
                file_sort: "mtime-desc".to_string(),
                exclude_folders: Vec::new(),
                attachment_folder: None,
                entry_scene_id: None,
                content_width_draft: None,
                exclude_folders_draft: None,
                attachment_folder_draft: None,
                prompt_notes: Vec::new(),
                folder_colors: HashMap::new(),
                file_press: None,
                file_drag: None,
                file_drag_target: None,
                os_drag: None,
                window_scales: HashMap::new(),
                persist_dirty: false,
                main_size: DEFAULT_WINDOW_SIZE,
                os_positions: HashMap::new(),
                os_sizes: HashMap::new(),
                divider: None,
                last_divider: None,
                press: None,
                tab_press: None,
                rename_press_inside: false,
                drag: None,
                drag_hover: None,
                expanded_by_vault: HashMap::new(),
                rename: None,
                last_titlebar_press: None,
                layout_tab_last_press: None,
                titlebar_tab_scroll_x: 0.0,
                panel_tab_scroll_x: HashMap::new(),
                backlinks: Vec::new(),
                tag_vocab: Vec::new(),
                tag_vocab_at: None,
                backlinks_error: None,
                tag_vocab_error: None,
                notice_throttle: HashMap::new(),
                note_files: Vec::new(),
                wiki_picker: None,
                wiki_dismissed_from: None,
                search_query: String::new(),
                history: Vec::new(),
                history_gen: 0,
                history_restore_pending: false,
                pending_restore_note: None,
                history_loading: false,
                history_expanded: None,
                history_preview: None,
                history_confirm: None,
                repo_history: None,
                repo_history_loading: false,
                recent_checked_at: None,
                rebuild_links: settings_view::editor::RebuildLinksState::Idle,
                history_kind: atelyx_core::history::HistoryKind::Note,
                table: None,
                canvas: None,
                canvas_collab: None,
                calendar: calendar_actions::CalendarState::default(),
                flush_pending: None,
                mods: keyboard::Modifiers::default(),
                table_popup_draft: String::new(),
                repo_kind: RepoKind::Local,
                space_tree: None,
                space_list: Vec::new(),
                space_form: SpaceForm::default(),
                space_busy: false,
                space_pending: None,
                session_token: None,
                space_note_flushed: None,
                space_note_save_inflight: Vec::new(),
                space_note_save_flush_queued: Vec::new(),
                space_doc_save_inflight: Vec::new(),
                space_doc_save_flush_queued: Vec::new(),
                expanded_by_space: HashMap::new(),
                space_devices: Vec::new(),
                space_token: None,
                space_cmds: None,
                space_peers: Vec::new(),
                space_connected: false,
                space_members: None,
                space_members_loading: false,
                space_members_error: None,
                space_member_confirm: None,
                space_invites: None,
                space_invites_loading: false,
                space_invites_error: None,
                space_invite_form: space_actions::InviteForm::default(),
                space_invite_result: None,
                space_invite_copied: false,
                space_invite_confirm: None,
                space_own_peer_id: None,
                space_cursor_prune_at: None,
                space_pump_denied: false,
                space_tree_refresh_at: None,
                fs_tree_refresh_pending: false,
                note_collab: None,
                note_collab_file: None,
                note_collab_channel: None,
                remote_cursors: Vec::new(),
                table_collab: None,
        };
        // 启动自动进入的仓库：把持久化的展开集预置为该仓库的记忆（enter_vault 据此恢复子目录展开）；
        // 空集不种子（全新安装 / 上次全收起），走无记忆的根行保底
        if let Some(root) = &auto_vault {
            if !app.ui.file_explorer_expanded.is_empty() {
                app.expanded_by_vault
                    .insert(root.clone(), app.ui.file_explorer_expanded.clone());
            }
        }
        // 插件运行时：扫描已安装清单并启动已启用插件；布局里现存的插件面就绪即通知
        app.plugins.scan();
        app.plugins.start_enabled();
        plugin_actions::sync_surfaces(&mut app);
        plugin_actions::rebuild_registry(&mut app);
        boot = boot.chain(plugin_actions::refresh_projection(&mut app));
        (app, boot)
    }

    /// 追加一条通知（右下角；容量上限防堆积，溢出优先淘汰最旧的非常驻条）。
    pub(crate) fn notify(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.notify_seq += 1;
        self.notifications.push(Notification::new(self.notify_seq, level, text));
        if self.notifications.len() > 5 {
            let evict = self
                .notifications
                .iter()
                .position(|n| !n.persistent)
                .unwrap_or(0);
            self.notifications.remove(evict);
        }
    }

    /// 同一错误节流提示：同一个键在窗口内只出声一次（索引这类定时重扫的失败不刷屏）。
    pub(crate) fn notify_throttled(
        &mut self,
        key: &str,
        level: NoticeLevel,
        text: impl Into<String>,
    ) {
        let now = Instant::now();
        if self
            .notice_throttle
            .get(key)
            .is_some_and(|at| now.duration_since(*at) < NOTICE_THROTTLE)
        {
            return;
        }
        // 键数随失败面增长：顺手清掉已过窗口的旧键，表不会无限涨
        self.notice_throttle.retain(|_, at| now.duration_since(*at) < NOTICE_THROTTLE);
        self.notice_throttle.insert(key.to_string(), now);
        self.notify(level, text);
    }

    /// 世代内的光标位置（按下事件不带坐标，命中判定用最近位置）。
    pub(crate) fn cursor_for(&self, window: window::Id) -> Point {
        self.cursors.get(&window).copied().unwrap_or(Point::ORIGIN)
    }

    /// 编辑面正文（frontmatter 之后的部分）：编辑面全部坐标相对正文。
    fn edit_body(&self) -> &str {
        let n = atelyx_core::frontmatter::block_end(&self.note_text).unwrap_or(0);
        &self.note_text[n..]
    }

    /// 用编辑面新正文替换正文（保留 frontmatter 前缀）并置脏、排自动保存。
    fn set_edit_body(&mut self, body: String) {
        let n = atelyx_core::frontmatter::block_end(&self.note_text).unwrap_or(0);
        let mut next = String::with_capacity(n + body.len());
        next.push_str(&self.note_text[..n]);
        next.push_str(&body);
        self.note_text = next;
        self.dirty = true;
        self.note_content_changed();
    }

    /// 正文实际变化后的统一记账：清错误位、重置失败退避（不重置「这条错误已提示过」），按防抖重排期限。
    fn note_content_changed(&mut self) {
        self.save_error = None;
        if let Some(rel) = self.ui.last_note_file.clone() {
            reset_save_backoff(&mut self.save_retry, &rel);
        }
        self.debounce_tail();
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let task = self.handle(message);
        // 图片载入任务由 ensure_image_srcs 收集、此处统一链出（调用点无需穿 Task）
        let task = match self.image_loads.take() {
            Some(loads) => task.chain(loads),
            None => task,
        };
        // 表格视图面挂载差分：换视图 / 开合 / 切换表格后差额通知插件（面集变了才重投影）
        let task = if plugin_actions::sync_table_surfaces(self) {
            task.chain(plugin_actions::refresh_projection(self))
        } else {
            task
        };
        self.notify_table_switch();
        // 选区差分广播：任何消息处理后都可能移动了选区（本地操作 / 协作远端 / 开合切换表格）
        table_actions::broadcast_selection(self);
        self.chain_autosave_timer(task)
    }

    /// 表格身份变化（打开 / 切换 / 关闭表格）即广播 `table:changed`；
    /// 内容变更的广播在自动保存结算点与协作远端补丁落地处发出。
    fn notify_table_switch(&mut self) {
        let current = self.table.as_ref().map(|t| t.file.clone());
        if current == self.table_event_path {
            return;
        }
        self.plugins.on_table_changed(current.as_deref());
        self.table_event_path = current;
    }

    /// 内容变更后的防抖期限：覆盖成 now + 防抖时长（尾沿后推），停止输入该时长才写回。
    /// 只动防抖槽——重试退避另占一槽，待续的失败重试不会被输入顶掉。
    pub(crate) fn debounce_tail(&mut self) {
        self.autosave_deadline = Some(Instant::now() + AUTOSAVE_DEBOUNCE);
        self.autosave_timer = false;
    }

    /// 失败重试期限：取最早，后失败 / 后变更的链不得把已排好的更早期限往后推。
    pub(crate) fn schedule_retry_deadline(&mut self, at: Instant) {
        self.autosave_retry_deadline =
            Some(self.autosave_retry_deadline.map_or(at, |cur| cur.min(at)));
        self.autosave_timer = false;
    }

    /// 定时器该唤醒的时刻：两个槽取最早（内容防抖先到就先落盘，重试退避先到就先重试）。
    fn next_save_deadline(&self) -> Option<Instant> {
        match (self.autosave_deadline, self.autosave_retry_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// 排定下一次笔记保存期限：失败重试序列未结束时按退避间隔，否则按防抖尾沿。
    /// 已有期限时不动（在途保存顺延后补排，不能把已推进的退避拉回防抖）。
    fn arm_retry_or_debounce(&mut self) {
        if self.next_save_deadline().is_some() {
            return;
        }
        match self.retry_deadline(Instant::now()) {
            Some(at) => self.schedule_retry_deadline(at),
            None => self.debounce_tail(),
        }
    }

    /// 重试序列里下一次失败期限：当前笔记仍有未落盘输入、自己失败过、且那次失败可重试。
    /// 不可重试的失败（冲突 / 只读）不再补排退避——重试也写不进去。
    fn retry_deadline(&self, now: Instant) -> Option<Instant> {
        let rel = self.ui.last_note_file.as_deref()?;
        let failure = save_failure(&self.save_retry, rel)?;
        if !self.dirty || !failure.retryable {
            return None;
        }
        Some(now + next_retry_delay(failure.attempt))
    }

    /// 内容变更后补排自动保存定时器（单定时器链）：期限被输入推迟时按剩余时长续排，否则到期触发保存。
    fn chain_autosave_timer(&mut self, task: Task<Message>) -> Task<Message> {
        if let (Some(at), false) = (self.next_save_deadline(), self.autosave_timer) {
            self.autosave_timer = true;
            let delay = at.saturating_duration_since(Instant::now());
            return task.chain(Task::perform(
                async move { tokio::time::sleep(delay).await },
                |_| Message::AutosaveTick,
            ));
        }
        task
    }

    /// 文档保存回执的收尾（本地 / 空间的表格与画布共用）：在途期间排队的 Flush 与
    /// 「本笔就是 Flush」两种情形都只在内容就是刚落盘的那份时才放行挂起动作，
    /// 否则再收一轮 Flush——脏面放行会让关闭 / 切换丢掉未落盘内容。
    fn settle_doc_receipt_tail(
        &mut self,
        task: Task<Message>,
        queued_flush: bool,
        flush: bool,
        stable: bool,
        resubmit_flush: fn(&mut App) -> Task<Message>,
    ) -> Task<Message> {
        if (queued_flush || flush) && !stable {
            return task.chain(resubmit_flush(self));
        }
        if queued_flush || flush {
            return task.chain(self.after_any_flush());
        }
        task
    }

    /// 消息域路由：每个变体只在下方一处 `handle_*` 归属，组模式穷尽（无 `_` 兜底），新增变体即编译报错。
    /// 子方法末尾的 `_ => Task::none()` 只因 `Message` 是共享枚举：路由已保证只进本域变体。
    fn handle(&mut self, message: Message) -> Task<Message> {
        // 整面帧声明 keys 时连命令组合也归它：宿主的键盘派生消息与快捷键动作同样让位
        if plugin_actions::frame_takes_keyboard(self) && is_frame_keyboard_message(&message) {
            return Task::none();
        }
        match message {
            Message::WindowOpened(..)
            | Message::WindowCloseRequested(..)
            | Message::WindowClosed(..)
            | Message::DetachedFocusLost(..)
            | Message::PositionKnown(..)
            | Message::WindowMoved(..)
            | Message::ScaleKnown(..)
            | Message::WindowResized(..)
            | Message::TitleBarPress(..)
            | Message::WindowResizeStart(..)
            | Message::WindowMinimize(..)
            | Message::WindowMaximizeToggle(..)
            | Message::FullscreenToggle(..)
            | Message::ApplyFullscreen(..)
            | Message::WindowFocused(..) => self.handle_window(message),
            Message::Press(..)
            | Message::CursorMoved(..)
            | Message::CursorLeft
            | Message::Release
            | Message::OsFileHovered { .. }
            | Message::OsFilesLeft(..)
            | Message::OsFileDropped { .. }
            | Message::ModsChanged(..) => self.handle_input(message),
            Message::UiTick => self.handle_ui_tick(),
            Message::Edited(..)
            | Message::Save
            | Message::AutosaveTick
            | Message::Saved(..) => self.handle_save(message),
            Message::NoteMode(..)
            | Message::NoteEnterEdit
            | Message::NotePressInside
            | Message::NoteSelectStart(..)
            | Message::NoteSelectTo(..)
            | Message::NoteScrolled(..)
            | Message::Editor(..)
            | Message::BacklinksLoaded(..)
            | Message::TagVocabLoaded(..)
            | Message::NoteFilesLoaded(..)
            | Message::NavKey(..)
            | Message::EnterKey
            | Message::WikiPick(..)
            | Message::OpenLink(..)
            | Message::PromptToggle(..)
            | Message::PromptNotesLoaded(..)
            | Message::ToggleTask(..)
            | Message::ToggleCodeBlock(..)
            | Message::CopyCode(..)
            | Message::CopyText(..)
            | Message::NoteTitleRenameStart(..)
            | Message::SaveErrorDismiss
            | Message::DiscardLocalEdits => self.handle_note(message),
            Message::Props(m) => {
                // 画布前台（属性槽未在编辑）时 Tab = 建子卡并连线；其余情况 Tab 仍归属性槽移动
                if self.props.editing.is_none()
                    && self.rename.is_none()
                    && canvas_actions::key_ready(self)
                    && !self.canvas_keys_yield()
                {
                    if let properties_view::PropsMsg::CommitMove(_) = m {
                        return self.handle(Message::Canvas(crate::canvas_view::CanvasMsg::Key(
                            crate::canvas_view::CanvasKey::AddChild,
                        )));
                    }
                }
                self.handle_props(m)
            }
            Message::SearchInput(..)
            | Message::SearchClear => self.handle_search(message),
            Message::HistoryLoaded(..)
            | Message::History(..)
            | Message::CanvasHistoryRestored(..)
            | Message::HistoryRecorded(..)
            | Message::RecentPruned(..)
            | Message::RepoHistoryLoaded(..)
            | Message::RepoHistoryRefresh => self.handle_history(message),
            Message::ChatSelectStart { .. }
            | Message::ChatSelectTo { .. }
            | Message::CopyKey { .. }
            | Message::CopySelection(..)
            | Message::Chat(..) => self.handle_chat(message),
            Message::Table(..)
            | Message::TableImagesLoaded(..) => self.handle_table(message),
            Message::ImagePreview(msg) => image_preview::on_msg(self, msg),
            Message::LightboxMenu { preview, action } => {
                self.dismiss_popup();
                if preview {
                    image_preview::menu_action(self, action)
                } else {
                    table_actions::lightbox_menu_action(self, action)
                }
            }
            Message::Canvas(msg) => self.handle_canvas(msg),
            Message::Calendar(m) => self.handle_calendar(m),
            Message::PanelTab(..)
            | Message::PanelAddView { .. }
            | Message::SetTabView { .. }
            | Message::DetachedSetTabView { .. }
            | Message::PanelTabFileClose(..)
            | Message::DocInstanceActivate(..)
            | Message::DocInstanceClose(..)
            | Message::SlotFileSet { .. }
            | Message::PrimaryPanelSet(..)
            | Message::PrimaryPanelClear(..)
            | Message::DetachedTabFileClose(..)
            | Message::PanelTabPress { .. }
            | Message::DocTabPress { .. }
            | Message::DetachedTabPress { .. }
            | Message::LayoutTabPress { .. }
            | Message::PanelTabClose(..)
            | Message::PanelTabLock(..)
            | Message::PanelSplit(..)
            | Message::PanelClose(..)
            | Message::DetachedTab(..)
            | Message::DetachedTabClose(..)
            | Message::DetachedTabLock(..)
            | Message::DetachedDockBack(..)
            | Message::DetachedPin(..)
            | Message::LayoutActivate(..)
            | Message::LayoutNew
            | Message::LayoutRenameStart(..)
            | Message::LayoutRenameInput(..)
            | Message::LayoutRenameCommit
            | Message::LayoutDelete(..)
            | Message::TabStripScrolled(..)
            | Message::LayoutDropped(..)
            | Message::SceneActivate(..)
            | Message::SceneNew
            | Message::SceneRenameStart(..)
            | Message::SceneRenameInput(..)
            | Message::SceneDelete(..)
            | Message::PersistTick
            | Message::PersistDone(..)
            | Message::SceneDeleteAsk(..)
            | Message::DividerAdjust(..) => self.handle_layout(message),
            Message::PickVault
            | Message::VaultPicked(..)
            | Message::SelectVault { .. }
            | Message::OpenFile(..)
            | Message::FileLoaded(..)
            | Message::FileCount(..)
            | Message::FileTreeRefresh
            | Message::RemoveVaultAsk(..)
            | Message::RemoveVaultConfirm(..)
            | Message::RemoveVaultCancel
            | Message::OpDone(..) => self.handle_vault(message),
            Message::ToggleDir(..)
            | Message::ChildrenLoaded(..)
            | Message::SetSort(..)
            | Message::DuplicateEntry(..)
            | Message::FileRowPress { .. }
            | Message::FileDragEnter { .. }
            | Message::FileDragExit { .. }
            | Message::DraftStart(..)
            | Message::RenameStartFile(..)
            | Message::RenameStartFolder(..)
            | Message::DeleteAsk(..)
            | Message::FolderDeleteAsk(..)
            | Message::FolderCounted(..)
            | Message::DeleteCancel
            | Message::DeleteEntry(..)
            | Message::RevealVaultAt(..)
            | Message::RevealEntry { .. }
            | Message::LocateInFiles(..)
            | Message::CopyEntryPath { .. }
            | Message::ExpandAllToggle
            | Message::ExpandChildrenLoaded(..)
            | Message::RenamePressInside => self.handle_file_tree(message),
            Message::RebuildLinks(..)
            | Message::SettingsToggle
            | Message::SettingsOpen
            | Message::SettingsTab(..)
            | Message::Ai(..)
            | Message::Plugins(..)
            | Message::FontSizeInput(..)
            | Message::FontSizeCommit
            | Message::FontPickerQuery(..)
            | Message::InterfaceFontSet(..)
            | Message::ThemeSet(..)
            | Message::LanguageSet(..)
            | Message::AutoRestoreToggle
            | Message::AutoUpdateToggle
            | Message::AutostartToggle
            | Message::SoftWrapToggle
            | Message::InPageTitleToggle
            | Message::ContentWidthInput(..)
            | Message::ContentWidthCommit
            | Message::ExcludeFoldersInput(..)
            | Message::ExcludeFoldersCommit
            | Message::AttachmentFolderInput(..)
            | Message::AttachmentFolderCommit
            | Message::EntryScenePick(..)
            | Message::SettingsNavCollapse => self.handle_settings(message),
            Message::ConfigSaved(..)
            | Message::ColorPicker(..)
            | Message::CollabColorSet(..)
            | Message::FolderColorSet(..)
            | Message::FolderColorsLoaded(..)
            | Message::VaultMetaLoaded(..)
            | Message::AgentsLoaded(..)
            | Message::GlobalSaved(..)
            | Message::StartupNotice(..) => self.handle_config(message),
            Message::Tray(..)
            | Message::PluginEvent(..)
            | Message::PluginWindowOpen { .. }
            | Message::PluginWindowClose { .. }
            | Message::PluginWindowUpdate { .. }
            | Message::PluginWindowShow { .. }
            | Message::PluginWindowMinimize { .. }
            | Message::PluginWindowToggleMaximize { .. }
            | Message::PluginWindowBeginDrag { .. }
            | Message::PluginFrameFocus { .. }
            | Message::PluginFrameTick
            | Message::PluginFramePumped
            | Message::PluginFrameImages => self.handle_plugins(message),
            Message::Space(..)
            | Message::SpaceMenuOpen
            | Message::SpaceLoginToggle(..)
            | Message::RemoveSpaceAsk { .. } => self.handle_space(message),
            Message::AiEdit(..)
            | Message::AiFsDone(..)
            | Message::AiEditDone(..)
            | Message::DocSaved(..)
            | Message::AiDocDone(..)
            | Message::AiDocFailed(..) => self.handle_ai(message),
            Message::ImageLoaded(..)
            | Message::ImageRetryDue(..) => self.handle_image(message),
            Message::KeyCommand { .. }
            | Message::ShortcutRecord(..)
            | Message::ShortcutReset(..) => self.handle_commands(message),
            Message::Escape(..)
            | Message::PopupOpen(..) => self.handle_popup(message),
            Message::Noop
            | Message::NotImplemented(..)
            | Message::NoteNotice(..) => self.handle_misc(message),
            Message::Ui(msg) => self.handle_ui(msg),
            Message::Update(msg) => self.handle_update(msg),
        }
    }

    /// 应用一个布局操作：形状校验 + 变更 + 调度落盘 + 撕裂窗口调和
    /// （iced 单状态树天然全窗口可见，无广播层）。布局操作全部伴随弹层收起。
    pub(crate) fn apply(&mut self, op: LayoutOp) -> Task<Message> {
        self.apply_op(op).0
    }

    /// 同 [`Self::apply`]，返回 (调和任务, 操作结果)；SplitPanel 新面板 id 等后续操作需要结果，
    /// 调和任务（建窗/搬位）必须继续上报运行时，丢弃会丢撕裂窗口。
    fn apply_op(&mut self, op: LayoutOp) -> (Task<Message>, layout::LayoutOpResult) {
        if !op_passes_shape_check(&self.ui, &op) {
            return (Task::none(), layout::LayoutOpResult::default());
        }
        let result = apply_layout_op(&mut self.ui, &op);
        (self.after_layout_change(), result)
    }

    /// 布局模型已变更后的统一收尾：收弹层、置落盘脏、插件面差额通知与运行时调和。
    /// 经 `LayoutOp` 之外的模型入口（主要面板身份 / 补槽）改树的路径同样走这里。
    fn after_layout_change(&mut self) -> Task<Message> {
        self.dismiss_popup();
        self.schedule_persist();
        // 布局变化可能增减插件面：差额通知插件（attached / detached）；面集合确实变了才重投影
        // （改分割比例这类高频布局操作不触发重投影）
        let surfaces_changed = plugin_actions::sync_surfaces(self);
        let reconcile = self.reconcile();
        match surfaces_changed {
            true => reconcile.chain(plugin_actions::refresh_projection(self)),
            false => reconcile,
        }
    }

    /// 收起当前弹层（菜单动作完成后的统一收尾）。
    pub(crate) fn dismiss_popup(&mut self) {
        self.popup = None;
        self.popup_pane = 0;
        // 弹层收起即取消快捷键录制（录制态不得跨弹层存续吃键）
        self.shortcut_recording = None;
    }

    /// 撕裂窗口调和：模型条目 → OS 窗口。缺失即建（bounds/选项随条目）、
    /// hidden 态与 OS 可见性同步、模型已无条目的 OS 窗口（幽灵）回收。
    /// bounds 权威 = OS 窗口事件回写模型；恢复位置只读模型（show 时按模型搬位）。
    fn reconcile(&mut self) -> Task<Message> {
        let mut task = Task::none();
        for entry in self.ui.detached_windows.clone() {
            let known = self
                .detached_os
                .iter()
                .find(|(_, mid)| mid.as_str() == entry.id)
                .map(|(os, _)| *os);
            let Some(os_id) = known else {
                if entry.hidden {
                    continue;
                }
                let (os_id, open) = window::open(panel_settings(&entry));
                self.detached_os.insert(os_id, entry.id.clone());
                self.os_shown.insert(os_id, true);
                task = task
                    .chain(open.map(Message::WindowOpened))
                    .chain(window::position(os_id).map(move |p| Message::PositionKnown(os_id, p)))
                    .chain(window::set_level(
                        os_id,
                        if entry.options.always_on_top {
                            Level::AlwaysOnTop
                        } else {
                            Level::Normal
                        },
                    ))
                    .chain(window::scale_factor(os_id).map(move |sf| Message::ScaleKnown(os_id, sf)));
                continue;
            };
            let shown = self.os_shown.get(&os_id).copied().unwrap_or(true);
            if entry.hidden && shown {
                self.os_shown.insert(os_id, false);
                task = task.chain(window::set_mode(os_id, Mode::Hidden));
            } else if !entry.hidden && !shown {
                // 唤起：按模型 bounds 搬位（隐藏期间的位置变更以模型为准）
                self.os_shown.insert(os_id, true);
                task = task
                    .chain(window::set_mode(os_id, Mode::Windowed))
                    .chain(window::move_to(os_id, Point::new(entry.bounds.x as f32, entry.bounds.y as f32)))
                    .chain(window::resize(os_id, Size::new(entry.bounds.width as f32, entry.bounds.height as f32)))
                    .chain(window::set_level(
                        os_id,
                        if entry.options.always_on_top {
                            Level::AlwaysOnTop
                        } else {
                            Level::Normal
                        },
                    ))
                    .chain(window::gain_focus(os_id));
            }
        }
        let ghosts: Vec<window::Id> = self
            .detached_os
            .iter()
            .filter(|(_, mid)| !self.ui.detached_windows.iter().any(|w| w.id == mid.as_str()))
            .map(|(os, _)| *os)
            .collect();
        for os in ghosts {
            self.detached_os.remove(&os);
            self.os_shown.remove(&os);
            task = task.chain(window::close(os));
        }
        task
    }

    pub(crate) fn schedule_persist(&mut self) {
        self.persist_dirty = true;
    }

    /// 画布脏数据排自动保存：流式期间已有期限时不再后推，让 500ms 后落一次中间态。
    pub(crate) fn schedule_canvas_save(&mut self) {
        let Some(canvas) = self.canvas.as_ref() else { return };
        if !canvas.dirty || canvas.view.drag.is_some() {
            return;
        }
        let streaming = canvas.view.card_chat.values().any(|chat| chat.streaming);
        if !streaming || self.autosave_deadline.is_none() {
            self.debounce_tail();
        }
    }

    /// 会话世代：core 在每次切换仓库时自增；在途任务的回调据此判定是否过期。
    pub(crate) fn epoch(&self) -> u64 {
        self.vault
            .generation
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 笔记 / 表格 / 画布任一脏。
    fn any_dirty(&self) -> bool {
        self.dirty
            || self.table.as_ref().is_some_and(|t| t.dirty)
            || self.canvas.as_ref().is_some_and(|c| c.dirty)
    }

    /// 脏时先收尾挂起输入再放行动作；不脏直接执行。
    /// 笔记 / 表格 / 画布任一脏即挂起 pending，全部落盘后执行（after_any_flush）。
    fn gate(&mut self, pending: PendingAfterFlush) -> Task<Message> {
        // 在途单元格草稿先提交（提交即置脏，走下面的 flush；无改动 = 零成本直通）：
        // 打开/关闭/切仓库/改名/删除都会替换或丢弃表格会话，草稿不得随会话被静默丢弃
        if self.table.as_ref().is_some_and(|t| t.view.editing.is_some()) {
            table_actions::commit_edit(self);
        }
        // 在途的插件结构变更 / AI 文件操作将被更晚的 pending 取代：先回填可读错误并摘除挂起项，
        // 调用方不悬挂、旧动作也不会在之后某次 flush 回执里被放行执行
        match self.flush_pending.take() {
            Some(
                PendingAfterFlush::PluginVaultRemove { request_id, .. }
                | PendingAfterFlush::PluginVaultRename { request_id, .. },
            ) => {
                self.plugins
                    .resolve_shell_call(request_id, Err("被更晚的宿主操作取代，请重试".into()));
            }
            Some(PendingAfterFlush::AiFs { id, .. }) => {
                ai_fs_edit::settle(id, Err("被更晚的宿主操作取代，请重试".to_string()));
            }
            // 连点关闭造成的重复隐藏请求不算取代：静默换掉挂起位
            Some(PendingAfterFlush::HideMain(_))
                if matches!(&pending, PendingAfterFlush::HideMain(_)) => {}
            // 关窗 / 切换 / 删除这类没有回执可回填：被取代就等于放弃执行，必须让用户知道
            Some(_) => self.notify_throttled(
                "flush_pending:superseded",
                NoticeLevel::Warning,
                "上一个操作已被更晚的操作取代，未执行",
            ),
            // 挂起位本来就空
            None => {}
        }
        if self.any_dirty() {
            self.flush_pending = Some(pending);
            return self.flush_dirty_now();
        }
        self.proceed(pending)
    }

    /// 本地表格 / 画布链走这里：在途守卫由会话持有，处置后连同处置结果一起交回调用方。
    /// `own` 为假 = 失败面已不是当前文件：只记账与提示，不动当前面的期限。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_save_failure(
        &mut self,
        inflight: SaveInflight,
        gen: u64,
        file: &str,
        flush: bool,
        message: &str,
        reset_backoff: bool,
        hint: &str,
        own: bool,
    ) -> (FailedSave, SaveInflight) {
        let (keys, queued) = inflight.into_parts();
        let (plan, keys, queued) = self.settle_failure_owned(
            keys,
            queued,
            gen,
            file,
            flush,
            message,
            reset_backoff,
            hint,
            own,
        );
        (plan, SaveInflight::from_parts(keys, queued))
    }

    /// 两条入口共用的处置壳：把 App 侧状态借给统一处置，再把提示发出去。
    #[allow(clippy::too_many_arguments)]
    fn settle_failure_owned(
        &mut self,
        keys: Vec<(u64, String)>,
        queued: Vec<(u64, String)>,
        gen: u64,
        file: &str,
        flush: bool,
        message: &str,
        reset_backoff: bool,
        hint: &str,
        own: bool,
    ) -> (FailedSave, Vec<(u64, String)>, Vec<(u64, String)>) {
        let plugins = &self.plugins;
        let mut resolve = |request_id: u64, why: String| {
            plugins.resolve_shell_call(request_id, Err(why));
        };
        // 只碰重试槽与定时器标志：借位与上下两处状态（save_retry / flush_pending）互不相交。
        // 取最早与清定时器标志的规则只在 schedule_retry_deadline 一处
        let mut schedule = |delay: std::time::Duration| {
            let at = Instant::now() + delay;
            self.autosave_retry_deadline =
                Some(self.autosave_retry_deadline.map_or(at, |cur| cur.min(at)));
            self.autosave_timer = false;
        };
        let (plan, notice, keys, queued) = settle_failure_tables(
            &mut self.save_retry,
            &mut self.flush_pending,
            &mut resolve,
            keys,
            queued,
            gen,
            file,
            flush,
            message,
            reset_backoff,
            hint,
            own,
            &mut schedule,
        );
        if let Some(text) = notice {
            self.notify(NoticeLevel::Error, text);
        }
        (plan, keys, queued)
    }

    /// 提交当前所有脏面的保存（flush 语义；全部落地后由回执侧放行 flush_pending）。
    fn flush_dirty_now(&mut self) -> Task<Message> {
        let mut task = Task::none();
        if self.dirty {
            task = task.chain(self.submit_save(SaveReason::Flush));
        }
        if self.table.as_ref().is_some_and(|t| t.dirty) {
            task = task.chain(table_actions::submit_table_save(self, table_view::SaveReason::Flush));
        }
        if self.canvas.as_ref().is_some_and(|c| c.dirty) {
            task = task.chain(canvas_actions::submit_canvas_save(self, canvas_view::SaveReason::Flush));
        }
        task
    }

    /// 任一保存回执后的放行判定：全部干净且有待续动作 = 执行。
    pub(crate) fn after_any_flush(&mut self) -> Task<Message> {
        if self.flush_pending.is_some() && !self.any_dirty() {
            let pending = self.flush_pending.take().expect("flush_pending 已判存在");
            return self.proceed(pending);
        }
        Task::none()
    }

    /// flush 放行后的动作执行体（gate 保证挂起输入已落盘）。
    fn proceed(&mut self, pending: PendingAfterFlush) -> Task<Message> {
        match pending {
            PendingAfterFlush::OpenFile(rel) => self.open_file(&rel),
            PendingAfterFlush::PickVault => self.start_pick_vault(),
            PendingAfterFlush::SelectVault { path, from_boot } => {
                // 已被更晚的点选取代：丢弃挂起的这次切换（避免落到非最后点击的仓库）
                if self.vault_switch_target.as_ref() != Some(&path) {
                    return Task::none();
                }
                self.enter_vault(path, from_boot)
            }
            PendingAfterFlush::CloseMain(id) => {
                // 退出前取消在途下载（`.part` 保留为完整前缀，下次启动续传）
                if let Some(flag) = &self.update_cancel {
                    flag.store(true, Relaxed);
                }
                // 会话真源的最后一次落盘：写链防抖未到的变更不落盘即随进程丢失
                chat_actions::flush_sessions().chain(window::close(id))
            }
            PendingAfterFlush::CloseFileTab(kind) => self.close_slot_file(&kind),
            PendingAfterFlush::CloseFileInstance(id) => self.close_file_instance(&id),
            PendingAfterFlush::ActivateInstance(id) => self.activate_instance(&id),
            PendingAfterFlush::SlotFileSet { panel_id, tab_id, path } => {
                self.set_slot_file(&panel_id, &tab_id, &path)
            }
            PendingAfterFlush::SetPrimaryPanel(panel_id) => self.make_primary_panel(&panel_id),
            PendingAfterFlush::ClearPrimaryPanel(panel_id) => self.unset_primary_panel(&panel_id),
            // 隐藏到托盘：进程继续跑，不需要收尾会话侧车
            PendingAfterFlush::HideMain(id) => {
                self.dismiss_popup();
                main_window::hide(id)
            }
            PendingAfterFlush::CanvasRestore { rel, version } => {
                self.canvas_history_restore(rel, version)
            }
            PendingAfterFlush::OpenLink(href) => self.open_link_inner(href),
            PendingAfterFlush::Delete { rel, is_dir } => {
                self.dismiss_popup();
                self.delete_confirm = None;
                self.delete_entry(&rel, is_dir)
            }
            PendingAfterFlush::RenameFile(r) => self.commit_file_rename(r),
            PendingAfterFlush::MoveEntry { from, is_dir, to_dir } => self.move_entry(&from, is_dir, &to_dir),
            PendingAfterFlush::PluginVaultRemove { request_id, path } => {
                // 脏拦截已过：直接执行（不得再经 gate，否则空脏判定重复放行成环）
                settings_view::plugins::execute_vault_remove(self, request_id, path)
            }
            PendingAfterFlush::PluginVaultRename { request_id, from, to } => {
                settings_view::plugins::execute_vault_rename(self, request_id, from, to)
            }
            PendingAfterFlush::AiFs { op, id, gen } => ai_fs_edit::execute(self, op, id, gen),
            PendingAfterFlush::SelectSpace { server_url, space_id, name } => {
                // 脏拦截已过：直接进入（不得再经 gate，否则空脏判定重复放行成环）
                space_actions::handle(
                    self,
                    SpaceMsg::SelectSpace { server_url, space_id, name, from_boot: false },
                )
            }
            PendingAfterFlush::InstallUpdate => self.install_ready_update(),
        }
    }

    /// 提交一次笔记写盘：仓库根与内容在发起时冻结，写盘经 core 串行队列按提交序执行。
    /// 空间模式分派服务端（回读合流 + PUT + 服务端历史）。
    fn submit_save(&mut self, reason: SaveReason) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::space_submit_save(self, reason);
        }
        let Some(rel) = self.ui.last_note_file.clone() else {
            self.notify(NoticeLevel::Warning, i18n::t("没有打开的文件"));
            return Task::none();
        };
        let Ok(root) = self.vault.root() else {
            self.notify(NoticeLevel::Warning, i18n::t("仓库未打开"));
            return Task::none();
        };
        let gen = self.epoch();
        // 上一笔在途：同文件不并发提交。第二笔只能拿到上一笔落盘前的旧基线，
        // 会把本端上一笔刚写下的内容误判成「外部修改」而拒写（Flush 还会让关窗 / 切文件白等）
        self.note_save_inflight.retain(|(inflight_gen, _)| *inflight_gen == gen);
        self.note_save_flush_queued.retain(|(queued_gen, _)| *queued_gen == gen);
        let key = (gen, rel.clone());
        if self.note_save_inflight.contains(&key) {
            match reason {
                // Flush 必须最终收尾：记账留在回执后补发
                SaveReason::Flush => {
                    if !self.note_save_flush_queued.contains(&key) {
                        self.note_save_flush_queued.push(key);
                    }
                }
                SaveReason::Manual => {
                    self.notify(NoticeLevel::Info, i18n::t("正在写入，完成后自动保存新改动"));
                }
                SaveReason::AutoSave => {}
            }
            return Task::none();
        }
        self.note_save_inflight.push(key);
        let content = self.note_text.clone();
        let frozen = content.clone();
        // 上次确认落盘正文 = 三方合流祖先；磁盘已变则先合流，无法安全对齐即拒绝写入。
        let base = self.note_base.clone();
        let queue = self.vault.writes.clone();
        let rel_for_done = rel.clone();
        Task::perform(
            async move {
                queue
                    .bulk(move || {
                        let path = vault::safe_join(&root, &rel, false)?;
                        let raw = match std::fs::read_to_string(&path) {
                            Ok(text) => text,
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                            Err(e) => return Err(e.to_string()),
                        };
                        // BOM 是编码标记不是正文：合流比较用去 BOM 文本，写回按原文件还原
                        let (current, had_bom) = atelyx_core::frontmatter::split_bom(&raw);
                        let current = current.to_string();
                        let disk = match atelyx_core::merge3::plan_save(&base, &content, &current) {
                            atelyx_core::merge3::SavePlan::Write(text)
                            | atelyx_core::merge3::SavePlan::Merge(text) => text,
                            atelyx_core::merge3::SavePlan::Conflict => {
                                return Err(
                                    "文件已被外部修改，本次保存未写入；请撤销本地改动后重试".into()
                                );
                            }
                        };
                        vault::atomic_write(
                            &path,
                            &atelyx_core::frontmatter::with_bom(&disk, had_bom),
                        )?;
                        Ok(disk)
                    })
                    .await
            },
            move |result| Message::Saved(gen, rel_for_done, frozen, reason, result),
        )
    }

    /// 进入笔记载入：先把上一文件的会话态复位到「空正文、只读、无脏」，再发起读盘。
    /// 载入在途期间编辑面必须是空正文且属性面板不接受输入——否则 Ctrl+S / 属性提交会拿
    /// 上一文件的内容写进新路径。载入回执（FileLoaded 成功或失败）负责解除载入态。
    fn begin_note_load(&mut self, rel: &str) -> Task<Message> {
        self.history_kind = atelyx_core::history::HistoryKind::Note;
        // 换到另一篇笔记：先把当前会话整份停放（主面板布局的多实例，切回时装回）
        if self.ui.last_note_file.as_deref().is_some_and(|cur| cur != rel) {
            self.park_active_note();
        }
        self.ui.last_note_file = Some(rel.to_string());
        crate::open_route::doc_opened(self, rel, DocKind::Note);
        // 重开同一文件 = 以磁盘为准重载：残留的同实例停放快照作废，免得下次切回把旧正文装回来
        if let Some(d) = self.open_files.find_by_path(rel) {
            self.notes.remove(&d.id);
        }
        // 笔记视图按文件重新挂载：档位不跨文件延续
        self.note_mode = NoteMode::Read;
        self.note_text.clear();
        self.note_base.clear();
        self.source_editor = text_editor::Content::new();
        self.edit.reset(0);
        self.edit_doc = None;
        self.edit_meta.clear();
        self.preview_doc = None;
        // 代码块展开键是源偏移：换文件后属于上一份正文
        self.note_code_expanded.clear();
        self.note_load_error = None;
        // 选区偏移属于上一文件正文，换文件即失效（新正文到达后不会重新落选）
        self.note_selection = None;
        self.dirty = false;
        self.save_error = None;
        self.save_error_discard_armed = None;
        self.note_edit_caret_pending = false;
        // 回滚提示与待记版本属于上一文件：换文档后不得再挂到新文件上
        self.history_restore_pending = false;
        self.pending_restore_note = None;
        // 空间合流基线与协作绑定一并作废：新文件由载入回执重新建文档
        self.space_note_flushed = None;
        self.note_collab = None;
        self.note_collab_file = None;
        self.note_collab_channel = None;
        self.remote_cursors.clear();
        self.reset_note_rows();
        // 上一轮同文件在途保存在回执时不得改写新载入的基线（别的文件的在途项不在此列）
        let load_key = (self.epoch(), rel.to_string());
        self.note_save_inflight.retain(|entry| entry != &load_key);
        self.note_save_flush_queued.retain(|entry| entry != &load_key);
        // 载入期间属性面板只有「载入中」，旧块不得被编辑后回写到新文件
        self.props.loading = true;
        self.reset_props();
        self.schedule_persist();
        self.load_note(rel)
    }

    /// 打开文件（脏拦截已由 gate 处理）：按扩展名分流（.atlx → 画布、.atb → 表格、
    /// 图片附件 → 灯箱预览、插件注册的领域扩展名 → 插件文档面），笔记走 begin_note_load。
    /// 已在集合且不是当前正显示的文件 = 只切激活项（装回停放会话），不重新读盘。
    fn open_file(&mut self, rel: &str) -> Task<Message> {
        // 任何文件打开都盖住上一张预览：程序化打开笔记时不得被残留灯箱遮住
        self.image_preview = None;
        // 图片附件不看正文：进灯箱预览（同目录图片可左右翻页）
        if vault::image_ext_of(rel).is_some() {
            return image_preview::open(self, rel);
        }
        if let Some((id, kind)) = self
            .open_files
            .find_by_path(rel)
            .map(|d| (d.id.clone(), d.kind.clone()))
        {
            if !self.doc_is_live(&kind, rel) {
                open_route::doc_opened(self, rel, kind);
                return self.activate_instance(&id);
            }
        }
        if rel.ends_with(".atlx") {
            return canvas_actions::open_canvas(self, rel);
        }
        if rel.ends_with(".atb") {
            return table_actions::open_table(self, rel);
        }
        if let Some(extension) = rel.rsplit('.').next() {
            if self
                .registry
                .doc_types()
                .iter()
                .any(|info| info.registration.extension.eq_ignore_ascii_case(extension))
            {
                return plugin_actions::open_doc(self, rel);
            }
        }
        self.begin_note_load(rel)
    }

    /// 系统文件夹选择器（切仓库入口，脏拦截已由 gate 处理）。
    fn start_pick_vault(&mut self) -> Task<Message> {
        Task::perform(
            async {
                match rfd::AsyncFileDialog::new().pick_folder().await {
                    Some(handle) => Ok(handle.path().to_path_buf()),
                    None => Err("未选择文件夹".into()),
                }
            },
            Message::VaultPicked,
        )
    }

    /// 进入仓库：成功则清空旧仓库会话态、登记最近列表并落盘 global.json；失败提示并保持当前态。
    /// 来自协作空间时先摘掉空间身份（会话态清空与展开集记忆由 leave_space_identity 承担）。
    /// 启动自动进入（from_boot）按「自动恢复」设置载入上次打开的文件；
    /// 运行中切换在 gate 保存后关闭当前打开的文件，进入新仓库为未打开态。
    fn enter_vault(&mut self, path: PathBuf, from_boot: bool) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            space_actions::leave_space_identity(self);
        }
        // 展开集按仓库独立：切走时记忆当前仓库的集合，切回时恢复
        if let Some(old) = self.vault_root.clone() {
            self.expanded_by_vault.insert(old, self.ui.file_explorer_expanded.clone());
        }
        // 排除文件夹随仓库配置快照进会话（树过滤读取会话副本；改动需重开仓库生效）
        let exclude = vault::read_vault_config(&path)
            .map(|c| c.exclude_folders.unwrap_or_default())
            .unwrap_or_default();
        if let Err(e) = self.vault.set(path.clone(), exclude) {
            self.vault_switch_target = None;
            self.notify(NoticeLevel::Error, e);
            return Task::none();
        }
        // 换容器：上一仓库的图片预览不得留在新仓库上
        self.image_preview = None;
        let root = self.vault.root().ok();
        self.vault_root = root.clone();
        // 登记最近仓库：root 用归一化后的仓库根，与列表项、切仓比对同源
        if let Some(root) = &root {
            let name = vault::vault_display_name(root);
            self.global.bump_vault(&root.to_string_lossy(), &name, now_secs());
        }
        self.vault_switch_target = None;
        self.notify(NoticeLevel::Success, i18n::t("仓库已打开"));
        // 运行中切换：当前打开的笔记 / 表格 / 画布一并关闭（保存已由 gate 完成），
        // 「上次打开」记录随之清除，进入新仓库为未打开态
        if !from_boot {
            self.ui.last_note_file = None;
            self.ui.last_table_file = None;
            self.ui.last_canvas_file = None;
            // 打开中的插件文档实例随切仓库关闭（旧容器路径失效，实例面撤下；投影任务丢弃，后续刷新兜底）
            let _ = plugin_actions::close_doc(self);
            self.note_mode = NoteMode::Read;
            self.note_edit_caret_pending = false;
            self.note_press_inside = false;
            self.history.clear();
        }
        // 打开文件集合随容器切换清空（启动恢复的文件在下面逐个登记）
        open_route::clear_all(self);
        self.children.clear();
        self.note_text.clear();
        self.source_editor = text_editor::Content::new();
        self.edit.reset(0);
        self.edit_doc = None;
        self.edit_meta.clear();
        self.preview_doc = None;
        self.dirty = false;
        self.save_error = None;
        // 失败记账的键是裸相对路径：容器身份一换，同名文件的旧记录不得沿用
        self.save_retry.clear();
        // 提示节流同上：键含本次容器的失败面串，换了容器就是新的失败序列
        self.notice_throttle.clear();
        self.backlinks_error = None;
        self.tag_vocab_error = None;
        self.reset_props();
        self.file_count = None;
        self.expand_all = false;
        self.expand_pending = 0;
        self.rename_notice = None;
        // 表格会话随仓库切换清空（载入在途不留旧数据）
        self.table = None;
        // 画布会话随仓库切换清空（先停卡内 run，载入在途不留旧数据）
        canvas_chat::detach_canvas(self);
        self.canvas = None;
        // 仓库级配置会话态随切仓清空（VaultMetaLoaded 落地后回填）
        self.exclude_folders.clear();
        self.attachment_folder = None;
        self.entry_scene_id = None;
        self.exclude_folders_draft = None;
        self.attachment_folder_draft = None;
        // AI 配置基线与编辑态一并清空：残留会把上一仓库的供应商清单写进新仓库
        self.repo_config = vault::VaultConfig::default();
        self.agents.clear();
        self.ai = settings_view::ai::AiState::default();
        // 历史弹层交互态与重建链接会话态随切仓清空
        self.history_loading = false;
        self.history_expanded = None;
        self.history_preview = None;
        self.history_confirm = None;
        // 仓库历史面板缓存随切仓失效（进面板后重取）
        self.repo_history = None;
        self.repo_history_loading = false;
        // 日历会话态随容器切换重置
        self.calendar = calendar_actions::CalendarState::default();
        // 等聚合落地的按日查询随切仓作废：逐个回绝，插件调用不会悬着
        settings_view::plugins::fail_pending_history_day(self, "仓库已切换");
        self.rebuild_links = settings_view::editor::RebuildLinksState::Idle;
        // 展开集按仓库独立：切走时记忆当前仓库的集合，切回时恢复；全新进入（无记忆）保底展开根行
        self.ui.file_explorer_expanded = match self.expanded_by_vault.get(&path) {
            Some(set) => set.clone(),
            None => vec![String::new()],
        };
        // 容器已换：未声明保活的插件重载、声明的收到 vault:switch（旧仓库上下文此刻起失效）
        if let Some(root) = &root {
            self.plugins.on_vault_switch(
                atelyx_core::plugin_runtime::VaultSwitchPayload::Local {
                    root: root.to_string_lossy().into_owned(),
                },
            );
        }
        self.schedule_persist();
        let mut task = Task::none();
        // 展开集内的目录逐层补齐子项缓存（children 按目录缓存，进仓库后为空；根也在集合内）
        for dir in self.ui.file_explorer_expanded.clone() {
            task = task.chain(self.load_children(&dir));
        }
        task = task.chain(self.count_files());
        task = task.chain(self.refresh_tag_vocab()).chain(self.refresh_note_files());
        task = task.chain(self.load_vault_meta());
        task = task.chain(self.save_global());
        // 启动自动进入且「自动恢复」开启：恢复上次打开的文件；运行中切换不恢复（文件已随切仓关闭）
        if from_boot && self.global.auto_restore {
            if let Some(rel) = self.ui.last_note_file.clone() {
                open_route::doc_opened(self, &rel, DocKind::Note);
                task = task.chain(self.load_note(&rel));
            }
            if let Some(rel) = self.ui.last_table_file.clone() {
                open_route::doc_opened(self, &rel, DocKind::Table);
                task = task.chain(table_actions::load_table(self, &rel));
            }
            if let Some(rel) = self.ui.last_canvas_file.clone() {
                open_route::doc_opened(self, &rel, DocKind::Canvas);
                task = task.chain(canvas_actions::load_canvas(self, &rel));
            }
        } else if from_boot {
            // 启动不自动恢复：持久化种子一并作废，集合为空、槽走空态
            self.ui.last_note_file = None;
            self.ui.last_table_file = None;
            self.ui.last_canvas_file = None;
        }
        task
    }

    /// 落盘 global.json（小文件整写；失败提示，不回滚内存态）。
    fn save_global(&self) -> Task<Message> {
        let Some(path) = global_config_path() else {
            return Task::none();
        };
        let config = self.global.clone();
        Task::perform(
            async move { global_config::write_global_config(&path, &config) },
            Message::GlobalSaved,
        )
    }

    /// 同步落盘 global.json（设置项单值写：串行于 UI 线程，连续输入不会产生写回序错乱）。
    pub(crate) fn save_global_now(&mut self) {
        let Some(path) = global_config_path() else { return };
        if let Err(e) = global_config::write_global_config(&path, &self.global) {
            self.notify(NoticeLevel::Error, i18n::fmt("保存全局配置失败：{e}", &[("e", &e.to_string())]));
        }
    }

    /// 关闭打开的文件（×：摘下对应视图的文件、标签保留回未打开态；脏拦截已由 gate 处理）。
    fn close_file_tab(&mut self, kind: &str) -> Task<Message> {
        self.dismiss_popup();
        // 插件文档视图：关闭当前文档实例（标签保留回未打开态）
        if crate::plugin_actions::parse_view_kind(kind).is_some() {
            let is_doc_view = self
                .doc_open
                .as_ref()
                .is_some_and(|d| plugin_actions::doc_view_kind(&d.plugin_id, &d.contribution_id) == kind);
            return if is_doc_view {
                plugin_actions::close_doc(self)
            } else {
                Task::none()
            };
        }
        match kind {
            "table" => {
                self.ui.last_table_file = None;
                self.table = None;
                open_route::doc_closed(self, &DocKind::Table);
                // 与笔记关闭同规：历史面板不再有对应文件可查，清空防列表冻结在旧数据
                self.history.clear();
                // 空间模式回收在场（名册不再滞留「正在编辑该表格」）
                if matches!(self.repo_kind, RepoKind::Space(_)) {
                    space_actions::send_presence(self);
                }
            }
            "canvas" => {
                self.ui.last_canvas_file = None;
                canvas_chat::detach_canvas(self);
                self.canvas = None;
                open_route::doc_closed(self, &DocKind::Canvas);
                self.history.clear();
                if matches!(self.repo_kind, RepoKind::Space(_)) {
                    space_actions::send_presence(self);
                }
            }
            _ => {
                // 空间模式先摘协作绑定（离场帧 + presence 回收）再清编辑态
                if matches!(self.repo_kind, RepoKind::Space(_)) {
                    space_actions::collab_unbind_note(self);
                }
                self.ui.last_note_file = None;
                open_route::doc_closed(self, &DocKind::Note);
                self.note_text.clear();
                self.note_base.clear();
                self.source_editor = text_editor::Content::new();
                self.edit.reset(0);
                self.edit_doc = None;
                self.edit_meta.clear();
                self.preview_doc = None;
                self.dirty = false;
                self.save_error = None;
                self.reset_props();
                self.history.clear();
            }
        }
        self.schedule_persist();
        Task::none()
    }

    fn active_tree(&self) -> Option<layout::LayoutNode> {
        Some(layout::active_layout(&self.ui).tree)
    }

    // ===== 打开文件集合 / 主要面板 =====

    /// 激活打开文件实例：笔记 / 表格 / 画布换入活动会话（同类型其余实例停放在
    /// `notes` / `tables` / `canvases`），其余类型只改激活项与启动种子。
    fn activate_instance(&mut self, id: &str) -> Task<Message> {
        let Some((kind, path)) = self.open_files.get(id).map(|d| (d.kind.clone(), d.path.clone())) else {
            return Task::none();
        };
        match kind {
            DocKind::Note => return self.switch_note(id, &path),
            DocKind::Table => return table_actions::switch_table(self, id, &path),
            DocKind::Canvas => return canvas_actions::switch_canvas(self, id, &path),
            DocKind::Plugin(_) => {}
        }
        if !self.open_files.activate(id) {
            return Task::none();
        }
        self.stamp_seed(&kind, &path);
        self.schedule_persist();
        Task::none()
    }

    /// 笔记换入：已显示的文件只改激活项；否则先停放当前会话，再把目标从停放区装回或读盘载入。
    fn switch_note(&mut self, id: &str, path: &str) -> Task<Message> {
        let already_live = self.ui.last_note_file.as_deref() == Some(path);
        if already_live {
            self.open_files.activate(id);
            self.stamp_seed(&DocKind::Note, path);
            self.schedule_persist();
            return Task::none();
        }
        self.park_active_note();
        if !self.open_files.activate(id) {
            return Task::none();
        }
        self.ui.last_note_file = Some(path.to_string());
        self.stamp_seed(&DocKind::Note, path);
        self.schedule_persist();
        match self.notes.remove(id) {
            Some(session) => {
                // 属性 / 反链 / 历史跟随激活项，装回后按新会话刷新
                session.install(self);
                self.refresh_note_facets()
            }
            None => self.begin_note_load(path),
        }
    }

    /// 把当前活动笔记整份停放（本地仓库 + 有主面板的布局多实例用）；返回是否真的停放。
    fn park_active_note(&mut self) -> bool {
        if !matches!(self.repo_kind, RepoKind::Local) {
            return false;
        }
        let Some(cur) = self.ui.last_note_file.clone() else { return false };
        let Some(id) = self.open_files.find_by_path(&cur).map(|d| d.id.clone()) else {
            return false;
        };
        match note_session::NoteSession::take(self) {
            Some(session) => {
                self.notes.insert(id, session);
                true
            }
            None => false,
        }
    }

    /// 激活项旁路刷新：反链与属性、历史列表都随当前笔记重建。
    fn refresh_note_facets(&mut self) -> Task<Message> {
        self.history_kind = atelyx_core::history::HistoryKind::Note;
        self.reset_props();
        self.history.clear();
        self.refresh_backlinks()
    }

    /// 启动种子随激活项更新（渲染路径只读集合，种子仅作下次启动）。
    fn stamp_seed(&mut self, kind: &DocKind, path: &str) {
        match kind {
            DocKind::Note => self.ui.last_note_file = Some(path.to_string()),
            DocKind::Table => self.ui.last_table_file = Some(path.to_string()),
            DocKind::Canvas => self.ui.last_canvas_file = Some(path.to_string()),
            DocKind::Plugin(_) => {}
        }
    }

    /// 主要面板投影标签的 × / 类型槽 ×：关文件（停放实例直接移除；活动实例有同类型别的
    /// 打开项时换入最近激活项）。
    fn close_file_instance(&mut self, id: &str) -> Task<Message> {
        let Some((kind, path)) = self.open_files.get(id).map(|d| (d.kind.clone(), d.path.clone())) else {
            return Task::none();
        };
        match kind {
            DocKind::Note => self.close_note_instance(id),
            DocKind::Table => self.close_table_instance(id, &path),
            DocKind::Canvas => self.close_canvas_instance(id, &path),
            DocKind::Plugin(_) => self.close_file_tab(open_route::view_of_kind(&kind)),
        }
    }

    fn close_note_instance(&mut self, id: &str) -> Task<Message> {
        // 停放中的笔记：没有活动态要收，直接移出集合
        if self.notes.remove(id).is_some() {
            self.open_files.close(id);
            return Task::none();
        }
        let others = self.open_files.of_kind(&DocKind::Note).len();
        if others <= 1 {
            return self.close_file_tab("note");
        }
        // 活动笔记：先丢弃其编辑态，再把集合里剩下的最近激活项换入
        self.open_files.close(id);
        self.blank_note();
        self.ui.last_note_file = None;
        let Some((next_id, next_path)) = self
            .open_files
            .recent_of_kind(&DocKind::Note)
            .map(|d| (d.id.clone(), d.path.clone()))
        else {
            return Task::none();
        };
        self.switch_note(&next_id, &next_path)
    }

    fn close_table_instance(&mut self, id: &str, path: &str) -> Task<Message> {
        if self.tables.remove(id).is_some() || self.ui.last_table_file.as_deref() != Some(path) {
            self.open_files.close(id);
            return Task::none();
        }
        let others = self.open_files.of_kind(&DocKind::Table).len();
        if others <= 1 {
            return self.close_file_tab("table");
        }
        self.open_files.close(id);
        self.table = None;
        self.ui.last_table_file = None;
        let Some((next_id, next_path)) = self
            .open_files
            .recent_of_kind(&DocKind::Table)
            .map(|d| (d.id.clone(), d.path.clone()))
        else {
            return Task::none();
        };
        table_actions::switch_table(self, &next_id, &next_path)
    }

    fn close_canvas_instance(&mut self, id: &str, path: &str) -> Task<Message> {
        if self.canvases.remove(id).is_some() || self.ui.last_canvas_file.as_deref() != Some(path) {
            self.open_files.close(id);
            return Task::none();
        }
        let others = self.open_files.of_kind(&DocKind::Canvas).len();
        if others <= 1 {
            return self.close_file_tab("canvas");
        }
        self.open_files.close(id);
        canvas_chat::detach_canvas(self);
        self.canvas = None;
        self.ui.last_canvas_file = None;
        let Some((next_id, next_path)) = self
            .open_files
            .recent_of_kind(&DocKind::Canvas)
            .map(|d| (d.id.clone(), d.path.clone()))
        else {
            return Task::none();
        };
        canvas_actions::install_canvas(self, &next_id);
        canvas_actions::switch_canvas(self, &next_id, &next_path)
    }

    /// 类型槽「切换显示的文件」：槽记下手动选择，再把该文件换入活动笔记。
    fn set_slot_file(&mut self, panel_id: &str, tab_id: &str, path: &str) -> Task<Message> {
        if !layout::set_tab_file(&mut self.ui, panel_id, tab_id, path) {
            return Task::none();
        }
        self.schedule_persist();
        let Some(id) = self.open_files.find_by_path(path).map(|d| d.id.clone()) else {
            return Task::none();
        };
        self.activate_instance(&id)
    }

    /// 类型槽 ×：关当前显示的文件（同类有别的打开项时换入下一个，槽随集合回退显示）。
    fn close_slot_file(&mut self, kind: &str) -> Task<Message> {
        if crate::plugin_actions::parse_view_kind(kind).is_some() {
            return self.close_file_tab(kind);
        }
        let shown = match kind {
            "table" => self.ui.last_table_file.clone(),
            "canvas" => self.ui.last_canvas_file.clone(),
            _ => self.ui.last_note_file.clone(),
        };
        let Some(id) = shown.and_then(|cur| self.open_files.find_by_path(&cur).map(|d| d.id.clone())) else {
            return self.close_file_tab(kind);
        };
        self.close_file_instance(&id)
    }

    /// 该实例的会话是否正显示在活动字段里（是则打开同一路径按旧规以磁盘为准重载）。
    fn doc_is_live(&self, kind: &DocKind, path: &str) -> bool {
        match kind {
            DocKind::Note => self.ui.last_note_file.as_deref() == Some(path),
            DocKind::Table => self.ui.last_table_file.as_deref() == Some(path),
            DocKind::Canvas => self.ui.last_canvas_file.as_deref() == Some(path),
            // 插件文档单实例：打开路径恒为当前挂载实例
            DocKind::Plugin(_) => true,
        }
    }

    /// 该视图是否为插件注册的领域文档视图（主要面板只投影集合，插件文档标签进不了投影）。
    fn is_plugin_doc_view(&self, view: &str) -> bool {
        self.registry.doc_types().iter().any(|info| {
            plugin_actions::doc_view_kind(&info.plugin_id, &info.registration.surface) == view
        })
    }

    /// 设为主要面板：先把该布局的文档槽按有效文件并入集合，再把原主要面板塌缩成类型槽。
    fn make_primary_panel(&mut self, panel_id: &str) -> Task<Message> {
        // 面板里的插件文档标签不在投影里，设身份前先让用户移出（否则标签被投影隐藏）
        if layout::find_panel(&layout::active_layout(&self.ui).tree, panel_id)
            .is_some_and(|tabs| tabs.iter().any(|t| self.is_plugin_doc_view(&t.view)))
        {
            self.notify(NoticeLevel::Info, i18n::t("先把插件文档移出面板再设为主面板"));
            return Task::none();
        }
        let resolved = open_route::layout_doc_paths(self);
        match layout::set_primary_panel(&mut self.ui, panel_id, &layout::is_builtin_doc_view) {
            Ok(()) => {
                let mut first: Option<String> = None;
                for (view, path) in resolved {
                    let (Some(kind), Some(path)) = (open_route::doc_kind_of_view(&view), path) else {
                        continue;
                    };
                    let id = self.open_files.open(&path, kind);
                    first.get_or_insert(id);
                }
                let after = self.after_layout_change();
                // 迁入的第一个槽作为激活项，会话随之换入（标签与内容同源）
                match first {
                    Some(id) => after.chain(self.activate_instance(&id)),
                    None => after,
                }
            }
            Err(layout::PrimaryPanelError::ToolView(view)) => {
                self.notify(
                    NoticeLevel::Info,
                    format!(
                        "先把「{}」移出面板再设为主面板",
                        layout_view::view_label(self, &view)
                    ),
                );
                Task::none()
            }
            Err(layout::PrimaryPanelError::NotFound) => Task::none(),
        }
    }

    /// 取消主要面板：按集合每类型塌缩成一个槽（优先该类型最近激活的文件）。
    fn unset_primary_panel(&mut self, panel_id: &str) -> Task<Message> {
        let slots = open_route::collapse_slots(self);
        if layout::clear_primary_panel(&mut self.ui, panel_id, &slots) {
            self.after_layout_change()
        } else {
            Task::none()
        }
    }

    // ===== 反链 / 标签词汇表 / 双链候选 =====

    /// 关闭双链候选；`dismiss` = Esc 主动关闭（同触发位置不再自动重开）。
    fn close_wiki_picker(&mut self, dismiss: bool) {
        if let Some(p) = self.wiki_picker.take() {
            if dismiss {
                self.wiki_dismissed_from = Some(p.from);
            }
        }
    }

    /// 光标移出候选片段时收起（光标移入编辑面的导航路径调用）。
    fn close_wiki_picker_if_outside(&mut self) {
        if let Some(p) = &self.wiki_picker {
            let caret = self.edit.caret.min(self.edit_body().len());
            if caret < p.from {
                self.close_wiki_picker(false);
            }
        }
    }

    /// 读取当前上下文（笔记 / 表格 / 画布）的历史版本（尽力而为，读失败 = 空列表）。
    pub(crate) fn reload_history(&self) -> Task<Message> {
        let (kind, rel) = match self.history_kind {
            atelyx_core::history::HistoryKind::Note => {
                (atelyx_core::history::HistoryKind::Note, self.ui.last_note_file.clone())
            }
            atelyx_core::history::HistoryKind::Table => {
                (atelyx_core::history::HistoryKind::Table, self.ui.last_table_file.clone())
            }
            atelyx_core::history::HistoryKind::Canvas => {
                (atelyx_core::history::HistoryKind::Canvas, self.ui.last_canvas_file.clone())
            }
        };
        match rel {
            Some(rel) => self.load_history_for(kind, &rel),
            None => Task::none(),
        }
    }

    /// 按 kind+file 读取历史版本（本地 spawn_blocking / 空间模式走服务端端点）；
    /// 回执经 HistoryLoaded 落地（gen + kind/文件身份守卫）。
    pub(crate) fn load_history_for(&self, kind: atelyx_core::history::HistoryKind, rel: &str) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::space_history_task(self, kind, rel);
        }
        let gen = self.epoch();
        let state = self.vault.clone();
        let rel = rel.to_string();
        let rel_for_cb = rel.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let (root, _, _) = state.session_snapshot()?;
                    Ok::<_, String>(atelyx_core::history::load_history(&root, kind, &rel))
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
                .unwrap_or_default()
            },
            move |versions| Message::HistoryLoaded(gen, kind, rel_for_cb, versions),
        )
    }

    /// 回滚到指定版本：全文快照写回走各保存链（画布走 canvas_history_restore 快照直写）。
    pub(crate) fn history_restore(
        &mut self,
        kind: atelyx_core::history::HistoryKind,
        version: atelyx_core::history::HistoryVersion,
    ) -> Task<Message> {
        match kind {
            atelyx_core::history::HistoryKind::Table => {
                // 表格：快照 = TableFile JSON；解析失败静默放弃（历史尽力而为）
                let Ok(table) = serde_json::from_str::<atelyx_core::vault::TableFile>(&version.content)
                else {
                    self.notify(NoticeLevel::Error, i18n::t("历史版本无法解析"));
                    return Task::none();
                };
                if table_actions::apply_history_snapshot(self, table) {
                    self.debounce_tail();
                }
                // 回滚替换了可见内容：按当前视口补拉图片（不依赖之后是否还有指针事件）
                let images = table_actions::ensure_image_loads(self).unwrap_or_default();
                let Some(rel) = self.ui.last_table_file.clone() else { return images };
                if matches!(self.repo_kind, RepoKind::Space(_)) {
                    return space_actions::space_record_table_restore(self, rel, version.content)
                        .chain(images);
                }
                let gen = self.epoch();
                let state = self.vault.clone();
                let author = history_author(self);
                let content = version.content.clone();
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let (root, _, _) = state.session_snapshot()?;
                            atelyx_core::history::record_version(
                                &root,
                                atelyx_core::history::HistoryKind::Table,
                                &rel,
                                &atelyx_core::history::RecordOpts::restore(content, author),
                            )
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r)
                    },
                    move |r: Result<(), String>| Message::HistoryRecorded(gen, r.err()),
                )
                .chain(images)
            }
            atelyx_core::history::HistoryKind::Note => self.note_history_restore(version),
            // 画布回滚走 canvas_history_restore（快照直写仓库，无会话链）
            atelyx_core::history::HistoryKind::Canvas => Task::none(),
        }
    }

    /// 画布回滚：快照校验后写回仓库真源（本地经写盘队列批量作业，空间模式先写服务端再记历史）。
    pub(crate) fn canvas_history_restore(
        &mut self,
        rel: String,
        version: atelyx_core::history::HistoryVersion,
    ) -> Task<Message> {
        if let Err(e) = atelyx_core::history::validate_snapshot(
            atelyx_core::history::HistoryKind::Canvas,
            &version.content,
        ) {
            self.notify(NoticeLevel::Error, e);
            return Task::none();
        }
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::space_restore_canvas(self, rel, version.content);
        }
        let gen = self.epoch();
        // 根在入队前快照：作业排队期间切仓不改变执行目标（闭包内不重读会话）
        let root = self.vault.root();
        let queue = self.vault.writes.clone();
        let content = version.content.clone();
        Task::perform(
            async move {
                let rel_for_cb = rel.clone();
                let r = queue.bulk(move || {
                    atelyx_core::history::restore_snapshot(
                        &root?,
                        atelyx_core::history::HistoryKind::Canvas,
                        &rel,
                        &content,
                    )
                })
                .await;
                Message::CanvasHistoryRestored(gen, rel_for_cb, r)
            },
            |m| m,
        )
    }

    /// 笔记回滚：全文快照替换正文（撤销可回退），保存链写回并记 restore 版本。
    fn note_history_restore(&mut self, version: atelyx_core::history::HistoryVersion) -> Task<Message> {
        // 只读身份不得改正文：历史回滚会替换编辑面并把 Restore 记进历史，入口一律拦下
        if self.note_readonly() {
            self.notify(NoticeLevel::Warning, i18n::t("当前身份为只读，无法回滚"));
            return Task::none();
        }
        self.edit.snapshot(&self.note_text);
        self.note_text = version.content.clone();
        self.reset_note_metrics();
        // 回滚目标正文可能更短：偏移先收进正文（长度 + 字符边界），否则编辑面按
        // 越界光标取块会落空
        let body = self.edit_body().to_string();
        self.edit.clamp_caret(&body);
        // 源码档正文真源 = note_text 派生的编辑器内容：程序化替换须同步重建
        if self.note_mode == NoteMode::Source {
            self.source_editor = text_editor::Content::with_text(&self.note_text);
        }
        self.dirty = true;
        self.note_content_changed();
        self.refresh_preview();
        self.refresh_edit();
        self.refresh_props();
        let Some(rel) = self.ui.last_note_file.clone() else { return Task::none() };
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            // 空间真源在服务端：回滚内容随下一笔保存上行，服务端落盘后自带历史
            return space_actions::space_record_note_restore(self, rel, version.content);
        }
        // 本地：正文要等防抖保存才落盘，Restore 版本挂到那笔回执上（写失败即作废）。
        // 带上回滚正文：回滚前发出、此刻才回执的普通保存不能被误记成 Restore
        self.pending_restore_note = Some((rel, version.content));
        Task::none()
    }

    fn active_scene(&self) -> Option<&layout::Scene> {
        layout::active_scene(&self.ui).into()
    }

    /// 主窗口分割树几何区域（标题栏与状态栏之间的内容区，logical px）。
    fn content_area(&self) -> iced::Rectangle {
        layout_view::content_area_of(self)
    }

    /// 安装就绪的更新包（flush 放行后执行）：拉起安装器成功即退出进程让出 exe 占用；
    /// 失败提示且应用继续运行。
    fn install_ready_update(&mut self) -> Task<Message> {
        let update::UpdateState::Ready { path, .. } = &self.update else {
            return Task::none();
        };
        match update::launch_installer(path) {
            Ok(()) => iced::exit(),
            Err(e) => {
                self.notify(NoticeLevel::Error, e);
                Task::none()
            }
        }
    }

    /// 文件树 / 布局 / 场景的改名状态：输入框渲染在主窗口。
    fn rename_state(&self, target: RenameTarget, value: String) -> RenameState {
        RenameState {
            target,
            value,
            window: self.main_id.unwrap_or_else(iced::window::Id::unique),
            from_title: false,
        }
    }

    /// 文件树重命名/新建草稿提交：按目标种类分派到 core 的写入口；
    /// 新建与改名对同名做 `-2`/`-3` 加序号去重（以磁盘事实为准，改名排除自身），
    /// 文件操作落地（gen 守卫 + 结果通知 + 刷新子项 + 打开文件跟随）。
    /// 空间模式表单草稿提交分派 space_actions（服务端建条目）。
    fn commit_file_rename(&mut self, r: RenameState) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            if let RenameTarget::Draft { dir, kind } = &r.target {
                let Some(name) = draft_name(kind, &r.value) else { return Task::none() };
                return space_actions::space_create_entry(self, dir, kind.clone(), &name);
            }
            return space_actions::space_commit_rename(self, r);
        }
        let Some(root) = self.vault.root().ok() else { return Task::none() };
        let gen = self.epoch();
        match r.target {
            RenameTarget::Draft { dir, kind } => {
                let Some(name) = draft_name(&kind, &r.value) else { return Task::none() };
                        // 新条目落 dir 内部：完成后刷新 dir 本身的子项缓存
                        let parent = dir.clone();
                        Task::perform(
                            async move {
                                // 同名加序号：name、name-2、name-3 …（存在性以磁盘为准，目录同名同样让位）
                                let base = match &kind {
                                    DraftKind::Note => format!("{name}.md"),
                                    DraftKind::Folder => name.clone(),
                                    DraftKind::Table => format!("{name}.atb"),
                                    DraftKind::Canvas => format!("{name}.atlx"),
                                    DraftKind::Doc { extension, .. } => format!("{name}.{extension}"),
                                };
                                let mut candidate = base.clone();
                                let mut seq = 2;
                                loop {
                                    let path = vault::safe_join(&root, &full_rel(&dir, &candidate), false)?;
                                    if !path.exists() {
                                        break;
                                    }
                                    candidate = match &kind {
                                        DraftKind::Note => format!("{name}-{seq}.md"),
                                        DraftKind::Folder => format!("{name}-{seq}"),
                                        DraftKind::Table => format!("{name}-{seq}.atb"),
                                        DraftKind::Canvas => format!("{name}-{seq}.atlx"),
                                        DraftKind::Doc { extension, .. } => format!("{name}-{seq}.{extension}"),
                                    };
                                    seq += 1;
                                }
                                let rel = full_rel(&dir, &candidate);
                                match kind {
                                    DraftKind::Note => {
                                        let path = vault::safe_join(&root, &rel, true)?;
                                        vault::atomic_write(&path, "").map(|_| rel)
                                    }
                                    DraftKind::Folder => vault::create_folder(&root, &rel).map(|_| rel),
                                    DraftKind::Table => {
                                        // 初始 = 一个「名称」文本字段（空白表无字段难用）
                                        let table = atelyx_core::vault::TableFile::new_file(&name);
                                        let path = vault::safe_join(&root, &rel, true)?;
                                        vault::write_table_file(&path, &table).map(|_| rel)
                                    }
                                    DraftKind::Canvas => {
                                        let canvas = atelyx_core::vault::CanvasFile::new_file(&name);
                                        let path = vault::safe_join(&root, &rel, true)?;
                                        vault::write_canvas_file(&path, &canvas).map(|_| rel)
                                    }
                                    // 领域文档初始为空文件：骨架内容随插件打开时自定（协作空间同构，通用文件对待）
                                    DraftKind::Doc { .. } => {
                                        let path = vault::safe_join(&root, &rel, true)?;
                                        vault::atomic_write(&path, "").map(|_| rel)
                                    }
                                }
                            },
                            move |result| {
                                let follow = match &result {
                                    Ok(rel) => FollowUp::Created { rel: rel.clone() },
                                    Err(_) => FollowUp::None,
                                };
                                Message::OpDone(gen, parent, result, follow)
                            },
                        )
            }
            RenameTarget::File(old) => {
                // 输入框只给主名：扩展名恒取原名（重命名不改类型），手打的同名后缀先剥掉
                let old_name = old.rsplit('/').next().unwrap_or(&old);
                let Some(new_name) = vault::rename_file_name(&r.value, old_name) else { return Task::none() };
                let parent = atelyx_core::vault::parent_rel(&old);
                let new = full_rel(&parent, &new_name);
                let parent_for_task = parent.clone();
                let old_for_task = old.clone();
                let new_for_task = new.clone();
                let Ok(exclude) = self.vault.exclude_folders() else { return Task::none() };
                let queue = self.vault.writes.clone();
                Task::perform(
                    async move {
                        // 目标已存在（排除自身）= 加序号静默落位，实际落点经 OpDone 回传
                        // （case-only 改名跳过：Windows exists() 大小写不敏感，会误判同名冲突）
                        let mut target = new_for_task.clone();
                        if target != old_for_task && !target.eq_ignore_ascii_case(&old_for_task) {
                            let path = vault::safe_join(&root, &full_rel(&parent_for_task, &target), false)?;
                            if path.exists() {
                                let (stem, ext) = match target.rfind('.') {
                                    Some(i) if i > 0 => (target[..i].to_string(), target[i..].to_string()),
                                    _ => (target.clone(), String::new()),
                                };
                                let mut seq = 2;
                                loop {
                                    target = format!("{stem}-{seq}{ext}");
                                    let p = vault::safe_join(&root, &full_rel(&parent_for_task, &target), false)?;
                                    if !p.exists() {
                                        break;
                                    }
                                    seq += 1;
                                }
                            }
                        }
                        // 请求名与原名落点全等 = 纯 no-op（case-only 改名字符串不等，
                        // 走下方事务由 same_physical_file 豁免真正 rename 生效）
                        let full = full_rel(&parent_for_task, &target);
                        if full == old_for_task {
                            return Ok((old_for_task.clone(), Vec::new()));
                        }
                        let result =
                            vault_refs::rename_note_synced(&queue, &root, &exclude, &old_for_task, &full).await?;
                        Ok((full, result.rewritten))
                    },
                    move |result| match result {
                        Ok((full, rewritten)) => Message::OpDone(
                            gen,
                            parent,
                            Ok(full.clone()),
                            FollowUp::Renamed { from: old, to: full, rewritten, announce: false },
                        ),
                        Err(e) => Message::OpDone(gen, parent, Err(e), FollowUp::None),
                    },
                )
            }
            RenameTarget::Folder(old_dir) => {
                let name = vault::sanitize_filename(r.value.trim());
                if name.is_empty() {
                    return Task::none();
                }
                let parent = atelyx_core::vault::parent_rel(&old_dir);
                let new_for_task = match old_dir.rfind('/') {
                    Some(i) => format!("{}/{name}", &old_dir[..i]),
                    None => name,
                };
                let old_for_task = old_dir.clone();
                let Ok(exclude) = self.vault.exclude_folders() else { return Task::none() };
                let queue = self.vault.writes.clone();
                Task::perform(
                    async move {
                        // 目标已存在（排除自身）= 加序号静默落位；case-only 改名跳过查重
                        // （Windows exists() 大小写不敏感，会误判同名冲突）
                        let mut target = new_for_task.clone();
                        if target != old_for_task && !target.eq_ignore_ascii_case(&old_for_task) {
                            let path = vault::safe_join(&root, &target, false)?;
                            if path.exists() {
                                let mut seq = 2;
                                loop {
                                    target = match new_for_task.rfind('/') {
                                        Some(i) => format!("{}/{}-{seq}", &new_for_task[..i], &new_for_task[i + 1..]),
                                        None => format!("{new_for_task}-{seq}"),
                                    };
                                    let p = vault::safe_join(&root, &target, false)?;
                                    if !p.exists() {
                                        break;
                                    }
                                    seq += 1;
                                }
                            }
                        }
                        if target == old_for_task {
                            return Ok((target, Vec::new()));
                        }
                        let result =
                            vault_refs::rename_folder_synced(&queue, &root, &exclude, &old_for_task, &target).await?;
                        Ok((target, result.rewritten))
                    },
                    move |result| match result {
                        Ok((full, rewritten)) => Message::OpDone(
                            gen,
                            parent,
                            Ok(full.clone()),
                            FollowUp::Renamed { from: old_dir, to: full, rewritten, announce: false },
                        ),
                        Err(e) => Message::OpDone(gen, parent, Err(e), FollowUp::None),
                    },
                )
            }
            RenameTarget::Layout(_) | RenameTarget::Scene(_) => Task::none(),
        }
    }

    /// 读目录子项（core 的统一过滤语义：隐藏项 / 排除夹 / .tmp 副产物）。
    /// 空间模式 = 整树切片（树未就绪先拉树）。
    fn load_children(&mut self, rel: &str) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::space_load_children(self, rel);
        }
        let Ok(root) = self.vault.root() else {
            return Task::none();
        };
        let Ok(exclude) = self.vault.exclude_folders() else {
            self.notify(NoticeLevel::Error, i18n::t("仓库配置读取失败"));
            return Task::none();
        };
        let gen = self.epoch();
        let rel = rel.to_string();
        let rel_for_cb = rel.clone();
        Task::perform(
            async move { vault::read_dir_entries(&root, &rel, &exclude) },
            move |result| Message::ChildrenLoaded(rel_for_cb, gen, result),
        )
    }

    /// 笔记正文换文件：行高缓存与滚动回执一起作废，下一帧整篇测量。
    pub(crate) fn reset_note_rows(&mut self) {
        self.reset_note_metrics();
        self.note_scroll_ready = false;
    }

    /// 图片缓存随文件清空：同 src 不同仓库指向不同文件，过期句柄不得复用。
    pub(crate) fn reset_note_media(&mut self) {
        self.note_images.clear();
        self.note_image_sizes.clear();
        self.note_image_stamps.clear();
        self.note_image_epoch = self.note_image_epoch.wrapping_add(1);
        self.note_images_inflight.clear();
        self.note_images_failed.clear();
    }

    /// 活动笔记整份清空（关文件 / 换入下一个实例前调用）：正文、编辑态、派生缓存一并复位。
    pub(crate) fn blank_note(&mut self) {
        self.note_text.clear();
        self.note_base.clear();
        self.source_editor = text_editor::Content::new();
        self.edit = markdown_edit::EditorState::default();
        self.note_mode = NoteMode::Read;
        self.edit_doc = None;
        self.edit_meta.clear();
        self.preview_doc = None;
        self.note_code_expanded.clear();
        self.note_selection = None;
        self.note_edit_caret_pending = false;
        self.dirty = false;
        self.save_error = None;
        self.note_load_error = None;
        self.history_restore_pending = false;
        self.pending_restore_note = None;
        self.space_note_flushed = None;
        self.autosave_deadline = None;
        self.note_scroll_y = 0.0;
        self.reset_note_rows();
        self.reset_note_media();
        self.props.loading = false;
        self.reset_props();
        self.backlinks.clear();
        self.backlinks_error = None;
        self.history.clear();
    }

    /// 换档 / 远端正文替换：滚动容器与偏移沿用（同型同位），只作废行高。
    pub(crate) fn reset_note_metrics(&mut self) {
        self.note_row_metrics.borrow_mut().reset();
    }

    /// 只读面块窗口的输入（滚动偏移, 视口高）：滚动回执未到或视口未知时整篇构建。
    pub(crate) fn note_read_window(&self) -> Option<(f32, f32)> {
        (self.note_scroll_ready && self.note_viewport_h > 0.0)
            .then_some((self.note_scroll_y, self.note_viewport_h))
    }

    /// 该文件是否有本世代在途的空间保存（AI 整文写与人工保存互斥用）。
    pub(crate) fn space_note_saving(&self, rel: &str) -> bool {
        let gen = self.epoch();
        self.space_note_save_inflight
            .iter()
            .any(|(flight_gen, flight_rel)| *flight_gen == gen && flight_rel == rel)
    }

    /// 当前身份对笔记是否只读：协作空间 Viewer 只能查看（编辑入口与属性写入口一律拦截）。
    pub(crate) fn note_readonly(&self) -> bool {
        matches!(&self.repo_kind, RepoKind::Space(s) if !s.role.can_write())
    }

    /// 进入只读档：清编辑态解析产物并重建只读渲染。
    fn enter_read_mode(&mut self) {
        self.note_mode = NoteMode::Read;
        self.reset_note_metrics();
        self.edit_doc = None;
        self.edit_meta.clear();
        self.edit.focused = false;
        self.note_edit_caret_pending = false;
        self.refresh_preview();
    }

    /// 只读档的解析产物：进入只读档或文件载入时重建（渲染面不逐帧解析）。
    pub(crate) fn refresh_preview(&mut self) {
        // 选区按旧正文的源偏移持有：解析产物重建即作废
        self.note_selection = None;
        // 块高与单元格解析产物都按旧正文持有：重建前丢弃，下一帧整篇测量
        self.note_block_metrics.borrow_mut().reset();
        self.note_cell_cache.borrow_mut().clear();
        if self.note_mode != NoteMode::Read {
            self.preview_doc = None;
            return;
        }
        let mut body = strip_frontmatter(&self.note_text).to_string();
        // 渲染与拖选共用这份源：`\r` 不占位、不计字符位，行尾风格先归一
        if body.contains('\r') {
            body = body.replace("\r\n", "\n").replace('\r', "");
        }
        let doc = markdown_view::parse_document(&body);
        self.ensure_note_images(&doc);
        self.preview_doc = Some(doc);
    }

    /// 编辑档解析产物与块元数据重建（frontmatter 剥离：编辑面只处理正文，坐标相对正文）。
    pub(crate) fn refresh_edit(&mut self) {
        if self.note_mode != NoteMode::Edit {
            self.edit_doc = None;
            self.edit_meta.clear();
            return;
        }
        let body = strip_frontmatter(&self.note_text);
        let doc = markdown_view::parse_document(body);
        self.edit_meta = markdown_view::block_meta(&doc.blocks);
        // 空文档（无块）也要有光标宿主：补一个空块
        if self.edit_meta.is_empty() {
            self.edit_meta.push(markdown_view::empty_block_meta());
        }
        self.ensure_note_images(&doc);
        self.edit_doc = Some(doc);
    }

    /// 文档内块级图片的按需载入（src 取自 `markdown_view::collect_image_srcs`）。
    fn ensure_note_images(&mut self, doc: &MarkdownDocument) {
        let srcs = markdown_view::collect_image_srcs(&doc.source, &doc.blocks);
        self.ensure_image_srcs(srcs);
    }

    /// 图片句柄、尺寸与指纹一并作废（下次按需重新载入）。
    pub(crate) fn forget_image(&mut self, key: &str) {
        self.note_images.remove(key);
        self.note_image_sizes.remove(key);
        self.note_image_stamps.remove(key);
        self.note_images_failed.remove(key);
        self.note_image_epoch = self.note_image_epoch.wrapping_add(1);
    }

    /// 本地文件图片已被换掉（替换或消失）：丢弃句柄，交给可见面重新发起载入。
    /// `include_space` = 空间来源也按服务端重取（刷新钮；空间覆盖写不广播，没有别的信号）。
    fn drop_stale_images(&mut self, include_space: bool) {
        let root = self.vault.root().ok();
        let mut stale: Vec<String> = self
            .note_image_stamps
            .iter()
            .filter(|(key, stamp)| image_cache::stamp_for(root.as_deref(), key) != Some(**stamp))
            .map(|(key, _)| key.clone())
            .collect();
        if include_space && matches!(self.repo_kind, RepoKind::Space(_)) {
            stale.extend(
                self.note_images
                    .keys()
                    .filter(|key| {
                        !self.note_image_stamps.contains_key(*key) && !image_cache::is_remote(key)
                    })
                    .cloned(),
            );
        }
        for key in stale {
            self.forget_image(&key);
        }
    }

    /// 展开指定目录（定位文件用）：已在展开集 = 无任务；缓存已有 = 直接可见，否则补子项。
    fn expand_dir(&mut self, dir: &str) -> Task<Message> {
        if self.ui.file_explorer_expanded.iter().any(|e| e == dir) {
            return Task::none();
        }
        self.ui.file_explorer_expanded.push(dir.to_string());
        self.schedule_persist();
        if self.children.contains_key(dir) {
            Task::none()
        } else {
            self.load_children(dir)
        }
    }

    /// 移动文件/文件夹到目标目录（保持文件名，同名自动加序号；引用同步事务）。
    /// 空间模式 = 服务端 rename（重名 409 提示）。
    fn move_entry(&mut self, from: &str, is_dir: bool, to_dir: &str) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            let _ = is_dir;
            return space_actions::space_move_entry(self, from, to_dir);
        }
        let Some(root) = self.vault.root().ok() else { return Task::none() };
        let Ok(exclude) = self.vault.exclude_folders() else { return Task::none() };
        let gen = self.epoch();
        let name = from.rsplit('/').next().unwrap_or(from).to_string();
        let from = from.to_string();
        let from_for_task = from.clone();
        let to_dir = to_dir.to_string();
        let to_dir_for_task = to_dir.clone();
        let is_dir_for_task = is_dir;
        let queue = self.vault.writes.clone();
        Task::perform(
            async move {
                let to_dir = to_dir_for_task;
                let from = from_for_task;
                let target = if is_dir_for_task {
                    dedupe_sibling(&root, &to_dir, &name, None, &from)?
                } else {
                    let (stem, ext) = match name.rfind('.') {
                        Some(0) | None => (name.clone(), String::new()),
                        Some(i) => (name[..i].to_string(), name[i..].to_string()),
                    };
                    dedupe_sibling(&root, &to_dir, &stem, Some(&ext), &from)?
                };
                let new_rel = full_rel(&to_dir, &target);
                if new_rel == from {
                    return Ok((new_rel, Vec::new()));
                }
                let rewritten = if is_dir_for_task {
                    vault_refs::rename_folder_synced(&queue, &root, &exclude, &from, &new_rel)
                        .await?
                        .rewritten
                } else {
                    vault_refs::rename_note_synced(&queue, &root, &exclude, &from, &new_rel)
                        .await?
                        .rewritten
                };
                Ok((new_rel, rewritten))
            },
            move |result| match result {
                Ok((full, rewritten)) => Message::OpDone(
                    gen,
                    to_dir,
                    Ok(full.clone()),
                    FollowUp::Renamed { from, to: full, rewritten, announce: true },
                ),
                Err(e) => Message::OpDone(gen, to_dir, Err(e), FollowUp::None),
            },
        )
    }

    /// 选区锚点所在块。
    fn anchor_block(&self) -> Option<usize> {
        self.block_at(self.edit.anchor.min(self.edit_body().len()))
    }

    /// 需要回显源码的块：光标所在块 + 选区锚点所在块（无选区时不揭示锚点块）。
    pub fn editable_blocks(&self) -> Vec<usize> {
        let mut out = Vec::new();
        if let Some(i) = self.edit.active {
            out.push(i);
        }
        let (a, b) = self.edit.selection();
        if b > a {
            if let Some(i) = self.anchor_block() {
                if !out.contains(&i) {
                    out.push(i);
                }
            }
        }
        out
    }

    /// 插件视角的当前选区：偏移相对正文（frontmatter 之后）。阅读态与未打开笔记都回空选区。
    pub(crate) fn editor_selection(&self) -> EditorSelection {
        let path = self.ui.last_note_file.clone();
        if self.note_mode != NoteMode::Edit {
            return EditorSelection::empty(path);
        }
        let body = self.edit_body();
        let (from, to) = self.edit.selection_within(body);
        EditorSelection { path, text: body[from..to].to_string(), from, to }
    }

    /// 插件替换当前选区（空串 = 删除选区）。走与键入同一出口：撤销栈、置脏与自动保存期限一致。
    pub(crate) fn editor_replace_selection(&mut self, text: String) -> Result<(), String> {
        if self.ui.last_note_file.is_none() {
            return Err("未打开笔记".to_string());
        }
        if self.note_mode != NoteMode::Edit {
            return Err("笔记不在编辑状态".to_string());
        }
        if text.is_empty() {
            self.delete_selection();
        } else {
            self.edit_insert(text);
        }
        Ok(())
    }

    /// 画布命令让位给已聚焦的文本输入面（面板输入 / 笔记编辑面 / 表格单元格）。
    /// 画布卡输入由 `canvas_actions::key_ready` 自判，此处覆盖其余输入面。
    fn canvas_keys_yield(&self) -> bool {
        self.edit.focused
            || self.chat.input.focused
            || self.table.as_ref().is_some_and(|t| t.view.focused)
    }

    /// 命令候选键分派：录制态先吃按键；注册表按序先到先得——Note 域让位给
    /// 编辑面部件内的绑定表（部件持焦点即已消费本键，未持焦点则放行后命者），
    /// Table 域在表格持焦点时转发既有 TableMsg。注册表外的 Ctrl+S（保存）与
    /// Ctrl+A（表格全选）保持硬编码，下游按焦点自守卫。
    fn on_key_command(&mut self, key: keyboard::Key, mods: keyboard::Modifiers) -> Task<Message> {
        if self.shortcut_recording.is_some() {
            return self.on_shortcut_key(key, mods);
        }
        let resolved = commands::resolve(&self.global.command_shortcuts);
        for (id, binding) in &resolved {
            if !commands::matches(binding, mods, &key) {
                continue;
            }
            match id.scope() {
                commands::Scope::Note => {
                    if self.edit.focused {
                        return Task::none();
                    }
                }
                commands::Scope::Table => {
                    if self.table.as_ref().is_some_and(|t| t.view.focused) {
                        if let Some(msg) = table_msg_of(*id) {
                            return self.handle(Message::Table(msg));
                        }
                    }
                }
                commands::Scope::Canvas => {
                    if canvas_actions::key_ready(self) && !self.canvas_keys_yield() {
                        if let Some(msg) = canvas_actions::canvas_key_msg(*id) {
                            return self.handle(Message::Canvas(msg));
                        }
                    }
                }
            }
        }
        // 重做别名：redo 未被重定义时 mod+shift+z 沿用（编辑面聚焦走部件内注入，表格 / 画布直接分派）
        if (mods.control() || mods.logo())
            && mods.shift()
            && !mods.alt()
            && matches!(&key, keyboard::Key::Character(c) if c.to_lowercase() == "z")
        {
            if self.edit.focused {
                return Task::none();
            }
            if self.table.as_ref().is_some_and(|t| t.view.focused)
                && commands::redo_alias_active(&self.global.command_shortcuts, commands::Scope::Table)
            {
                return self.handle(Message::Table(tv::TableMsg::Redo));
            }
            if canvas_actions::key_ready(self)
                && !self.canvas_keys_yield()
                && commands::redo_alias_active(&self.global.command_shortcuts, commands::Scope::Canvas)
            {
                return self.handle(Message::Canvas(crate::canvas_view::CanvasMsg::Key(
                    crate::canvas_view::CanvasKey::Redo,
                )));
            }
        }
        // 退格 = 删除选中的既有别名（清空 / 删除键位保持默认 delete 时沿用）
        let clear_binding = |id: commands::CommandId| {
            resolved
                .iter()
                .find(|(c, _)| *c == id)
                .map(|(_, b)| b.clone())
        };
        if mods.is_empty()
            && matches!(key, keyboard::Key::Named(keyboard::key::Named::Backspace))
        {
            if clear_binding(commands::CommandId::TableClear).as_deref() == Some("delete")
                && self.table.as_ref().is_some_and(|t| t.view.focused)
            {
                return self.handle(Message::Table(tv::TableMsg::ClearSelection));
            }
            if clear_binding(commands::CommandId::CanvasClear).as_deref() == Some("delete")
                && canvas_actions::key_ready(self)
                && !self.canvas_keys_yield()
            {
                return self.handle(Message::Canvas(crate::canvas_view::CanvasMsg::Key(
                    crate::canvas_view::CanvasKey::DeleteSelection,
                )));
            }
        }
        if (mods.control() || mods.logo()) && !mods.alt() {
            if let keyboard::Key::Character(c) = &key {
                return match c.to_lowercase().as_str() {
                    "s" => self.handle(Message::Save),
                    "a" => self.handle(Message::Table(tv::TableMsg::SelectAll)),
                    _ => Task::none(),
                };
            }
        }
        Task::none()
    }

    /// 录制态按键：捕获 → 校验 → 写覆盖并落盘收尾。校验失败提示后保持录制态；
    /// 纯修饰键 / 未注册键名忽略（继续等待）；Esc 取消由 Escape 处理器先行。
    fn on_shortcut_key(&mut self, key: keyboard::Key, mods: keyboard::Modifiers) -> Task<Message> {
        let Some(id) = self.shortcut_recording else { return Task::none() };
        let Some(binding) = commands::capture(mods, &key) else {
            return Task::none();
        };
        if let Err(reason) = commands::validate(id, &binding) {
            self.notify(NoticeLevel::Warning, reason);
            return Task::none();
        }
        // 首个通过校验的组合键即写入覆盖并退出录制态
        self.global
            .command_shortcuts
            .insert(id.key().to_string(), binding);
        self.shortcut_recording = None;
        self.save_global_now();
        Task::none()
    }

    /// 打开链接：外链走系统浏览器，仓库路径/wiki 命中即打开笔记。
    fn open_link(&mut self, href: &str, form: LinkForm) -> Task<Message> {
        let decoded = atelyx_core::vault::percent_decode(href);
        match form {
            LinkForm::External => {
                open_external(&decoded);
                Task::none()
            }
            LinkForm::Path | LinkForm::Wiki | LinkForm::Create => {
                self.gate(PendingAfterFlush::OpenLink(decoded))
            }
            LinkForm::Plain => Task::none(),
        }
    }

    /// 打开仓库内笔记链接（flush 放行后执行；落点以磁盘事实为准）。
    fn open_link_inner(&mut self, decoded: String) -> Task<Message> {
        let path = decoded.split('#').next().unwrap_or("").trim().to_string();
        // 纯片段锚点（#标题）没有文件部分：不当作「文件没找到」
        if path.is_empty() {
            return Task::none();
        }
        match self.resolve_note_path(&path) {
            Some(rel) => {
                // 与文件树点击同口径：先复位上一文件会话态再载入
                self.notify(NoticeLevel::Success, i18n::t("打开链接"));
                self.begin_note_load(&rel)
            }
            None => {
                self.notify(NoticeLevel::Error, i18n::fmt("未找到笔记：{path}", &[("path", &path.to_string())]));
                Task::none()
            }
        }
    }

    /// 链接路径 → 仓库内相对路径（不做 wiki 标题级检索）。
    fn resolve_note_path(&self, href: &str) -> Option<String> {
        let root = self.vault.root().ok()?;
        let rel = href.trim_start_matches('/');
        if rel.is_empty() {
            return None;
        }
        for candidate in [rel.to_string(), format!("{rel}.md")] {
            if let Ok(path) = vault::safe_join(&root, &candidate, false) {
                if path.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    fn title(&self, id: window::Id) -> String {
        if self.main_id == Some(id) {
            return "Atelyx".into();
        }
        // 插件窗口标题 = 插件在 window.open 声明的 title
        if let Some(entry) = self.plugin_windows.get(&id) {
            return entry.title.clone();
        }
        // 撕裂窗口标题 = 激活视图名
        let Some(model_id) = self.detached_os.get(&id) else { return "Atelyx".into() };
        self.ui
            .detached_windows
            .iter()
            .find(|w| w.id == *model_id)
            .and_then(|w| {
                w.active_tab_id.as_deref().and_then(|tid| {
                    w.tabs.iter().find(|t| t.id == tid).map(|t| {
                        format!("Atelyx — {}", layout_view::view_label(self, &t.view))
                    })
                })
            })
            .unwrap_or_else(|| "Atelyx".into())
    }

    fn view(&self, id: window::Id) -> Element<'_, Message> {
        if self.main_id == Some(id) {
            layout_view::main_view(self, id)
        } else if let Some(model_id) = self.detached_os.get(&id) {
            layout_view::detached_view(self, id, model_id)
        } else if self.plugin_windows.contains_key(&id) {
            layout_view::plugin_window_view(self, id)
        } else {
            space().into()
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        // 心跳仅在有待过期通知、提醒条在途、悬停提示在途（距离收起判定）、编辑面聚焦、
        // 文件拖拽悬停折叠目录（自动展开判定）、笔记 / 表格在场有待发状态或有对端
        // （补发 / 保活 / 远端剔除搭载）、表格图片长按候选或快捷键页展示中（冲突警示两态闪烁）时挂载
        let need_tick = !self.notifications.is_empty()
            || self.rename_notice.is_some()
            || self.tooltip.is_some()
            || self.edit.focused
            // 文件拖拽悬停折叠目录：自动展开挂起需心跳到点判定
            || self.file_drag.as_ref().is_some_and(|d| d.spring.is_some())
            // 系统文件拖入悬停：拖拽期间无指针消息，落点按心跳重算
            || self.os_drag.is_some()
            // 笔记在场：有待发状态或有对端时需要周期拍；单人无对端不挂拍，避免空闲被 10Hz 重绘
            || self
                .note_collab_channel
                .as_ref()
                .is_some_and(|ch| ch.has_pending() || ch.has_peers())
            // 表格在场：同笔记口径（补发 / 保活 / 远端剔除）
            || self
                .table_collab
                .as_ref()
                .is_some_and(|tc| tc.has_pending() || tc.has_peers())
            || !self.chat.renaming.is_empty()
            // 请求重试等待态：倒计时与已等时长按心跳刷新
            || !self.chat.retrying.is_empty()
            // AI 协作者在场：远端条目过期剔除与胶囊脉冲
            || !self.remote_ai.is_empty()
            || self
                .ai_presence
                .as_ref()
                .is_some_and(|presence| presence.has_pending() || presence.is_editing())
            || (self.settings_open && self.settings_tab == "shortcuts")
            || self.table.as_ref().is_some_and(|t| {
                t.view.press.as_ref().is_some_and(|p| p.img.is_some() && !p.active)
            });
        Subscription::batch([
            iced::time::every(PERSIST_TICK).map(|_| Message::PersistTick),
            // 运行期轮询：开着自动检查且非开发构建时按固定间隔静默检查
            if self.global.auto_update && !cfg!(debug_assertions) {
                iced::time::every(update::POLL_INTERVAL)
                    .map(|_| Message::Update(update::UpdateMsg::Check { manual: false }))
            } else {
                Subscription::none()
            },
            if need_tick {
                iced::time::every(std::time::Duration::from_millis(100)).map(|_| Message::UiTick)
            } else {
                Subscription::none()
            },
            // 帧拍：只有存在声明了帧率的画布或整面帧时才挂（静态面不产生周期唤醒）
            if self.plugins.has_frame_ticks() {
                iced::time::every(FRAME_TICK).map(|_| Message::PluginFrameTick)
            } else {
                Subscription::none()
            },
            // 方向键：双链候选开启时导航候选，否则调整分割把手（语义在 NavKey 处理器分派）
            // 表格专属键在弹层打开时也照发，由 on_msg 处理器按弹层态自守卫。
            // 已被控件捕获的左右键（文本输入 / 编辑器光标）不再全局派发：输入框里的光标
            // 移动不得连带调布局。上下键照发——候选高亮由本路径驱动，而编辑面同时吃掉
            // 光标移动，捕获状态分不开这两种意图，改由 NavKey 处理器按输入态门控。
            iced::event::listen_with(|event, status, window| match event {
                Event::Keyboard(keyboard::Event::ModifiersChanged(m)) => {
                    Some(Message::ModsChanged(m))
                }
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::ArrowLeft),
                    modifiers,
                    ..
                }) if modifiers.is_empty() && status == iced::event::Status::Ignored => {
                    Some(Message::NavKey(true, false))
                }
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::ArrowRight),
                    modifiers,
                    ..
                }) if modifiers.is_empty() && status == iced::event::Status::Ignored => {
                    Some(Message::NavKey(true, true))
                }
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::ArrowUp),
                    modifiers,
                    ..
                }) if modifiers.is_empty() => Some(Message::NavKey(false, false)),
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::ArrowDown),
                    modifiers,
                    ..
                }) if modifiers.is_empty() => Some(Message::NavKey(false, true)),
                // 已被组件捕获的 Enter（文本编辑器发送 / 表格编辑提交等）不再全局派发
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Enter),
                    modifiers,
                    ..
                }) if modifiers.is_empty() && status == iced::event::Status::Ignored => {
                    Some(Message::EnterKey)
                }
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Home),
                    modifiers,
                    ..
                }) if modifiers.is_empty() => {
                    Some(Message::Table(table_view::TableMsg::NavKey(table_view::NavDir::Home)))
                }
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::End),
                    modifiers,
                    ..
                }) if modifiers.is_empty() => {
                    Some(Message::Table(table_view::TableMsg::NavKey(table_view::NavDir::End)))
                }
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Character(_),
                    modifiers,
                    text,
                    ..
                }) if modifiers.is_empty() => {
                    // 打印字符（无修饰）：选区态覆盖输入（编辑态由编辑器部件接管，处理器自守卫）
                    text.and_then(|t| t.chars().next())
                        .filter(|ch| !ch.is_control())
                        .map(|ch| Message::Table(table_view::TableMsg::CharKey(ch)))
                }
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Tab),
                    modifiers,
                    ..
                }) => Some(Message::Props(PropsMsg::CommitMove(if modifiers.shift() { -1 } else { 1 }))),
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                }) => Some(Message::Escape(window)),
                // 正文选区复制：输入部件已捕获的 Ctrl/Cmd+C 走其原生复制；未命中笔记 /
                // 对话选区时在处理器里回落命令路由（表格复制等）
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Character(c),
                    modifiers,
                    ..
                }) if c.eq_ignore_ascii_case("c")
                    && (modifiers.control() || modifiers.logo())
                    && status == iced::event::Status::Ignored =>
                {
                    Some(Message::CopyKey { key: keyboard::Key::Character(c), mods: modifiers })
                }
                // 命令候选键（撤销/重做/剪贴板/清空 + Ctrl+S/A 兜底）：置于具名键臂之后，
                // 不抢占 NavKey / CharKey / Tab / Escape 既有路径
                Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
                    if command_key_candidate(&key, modifiers) =>
                {
                    Some(Message::KeyCommand { key, mods: modifiers })
                }
                Event::Window(window::Event::CloseRequested) => {
                    Some(Message::WindowCloseRequested(window))
                }
                Event::Window(window::Event::Closed) => Some(Message::WindowClosed(window)),
                Event::Window(window::Event::Resized(size)) => {
                    Some(Message::WindowResized(window, size))
                }
                Event::Window(window::Event::Moved(pos)) => {
                    Some(Message::WindowMoved(window, pos))
                }
                Event::Window(window::Event::Unfocused) => Some(Message::DetachedFocusLost(window)),
                Event::Window(window::Event::Focused) => Some(Message::WindowFocused(window)),
                Event::Window(window::Event::Rescaled(sf)) => {
                    Some(Message::ScaleKnown(window, sf))
                }
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                    Some(Message::Press(window))
                }
                Event::Mouse(mouse::Event::CursorMoved { position }) => {
                    Some(Message::CursorMoved(window, position))
                }
                Event::Mouse(mouse::Event::CursorLeft) => Some(Message::CursorLeft),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                    Some(Message::Release)
                }
                Event::Window(window::Event::FileHovered(path)) => {
                    Some(Message::OsFileHovered { window, path })
                }
                Event::Window(window::Event::FilesHoveredLeft) => Some(Message::OsFilesLeft(window)),
                Event::Window(window::Event::FileDropped(path)) => {
                    // 外部文件拖入：先看是否落在表格图片格，其余路由到对话面板
                    Some(Message::OsFileDropped { window, path })
                }
                _ => None,
            }),
            self.space_pump_subscription(),
            self.plugin_events_subscription(),
            self.plugin_host_requests_subscription(),
            Subscription::run_with(self.tray.spec(), tray::events_stream).map(Message::Tray),
            chat_actions::run_events_subscription(),
            chat_actions::control_subscription(),
            // AI 编辑请求：工具线程投递 → update 内串行执行
            ai_edit::subscription(),
        ])
    }

    /// 插件运行时事件订阅：单一广播通道接进 update（同一运行时不重建流）。
    fn plugin_events_subscription(&self) -> Subscription<Message> {
        Subscription::run_with(
            settings_view::plugins::RuntimeSpec(self.plugins.clone()),
            settings_view::plugins::runtime_stream,
        )
    }

    /// 壳侧服务请求订阅：对话框请求走无界通道（不丢帧），与事件广播分属两条流。
    fn plugin_host_requests_subscription(&self) -> Subscription<Message> {
        Subscription::run_with(
            settings_view::plugins::RuntimeSpec(self.plugins.clone()),
            settings_view::plugins::host_requests_stream,
        )
    }

    /// 协作帧泵订阅：空间会话激活期间保持一条 WS 长连接（心跳 / 断线重连在泵内建）。
    /// 泵实例经 spec 固定身份（重连不发新 spec）；命令入口由 PumpReady 消息回填，
    /// 事件流转发为 Event 消息。
    fn space_pump_subscription(&self) -> Subscription<Message> {
        if self.space_pump_denied {
            // 服务端已拒绝（令牌失效 / 被移出）：重连无意义，停闸防订阅重算重生泵
            return Subscription::none();
        }
        let crate::RepoKind::Space(session) = &self.repo_kind else {
            return Subscription::none();
        };
        let Some(token) = self.space_token.clone() else {
            return Subscription::none();
        };
        let nickname = self
            .global
            .last_identity
            .as_ref()
            .map(|i| i.display_name.clone())
            .unwrap_or_else(|| "用户".into());
        let color = self
            .global
            .collab_color
            .clone()
            .unwrap_or_else(|| space_actions::DEFAULT_COLLAB_COLOR.into());
        // 泵身份 = 连接五元组（哈希作为订阅标识；换空间/换号自动换泵）
        let spec = serde_json::json!([
            session.server_url,
            session.space_id,
            token,
            nickname,
            color,
            space_actions::DEFAULT_DEVICE_NAME,
        ])
        .to_string();
        Subscription::run_with(spec, |spec: &String| space_pump_stream(spec.as_str()))
    }
}

/// 帧泵订阅流构建器（`run_with` 经闭包适配调用）：建泵 → 回填命令入口 → 转发事件。
fn space_pump_stream(
    spec: &str,
) -> impl iced::futures::Stream<Item = Message> + use<> {
    let spec = spec.to_owned();
    iced::stream::channel(64, async move |mut output| {
        // spec = [url, spaceId, token, nickname, color, deviceName]
        let Ok(parts) = serde_json::from_str::<Vec<String>>(&spec) else {
            return;
        };
        if parts.len() < 6 {
            return;
        }
        let hello = atelyx_core::collab::HelloFrame {
            space_id: parts[1].clone(),
            token: parts[2].clone(),
            nickname: parts[3].clone(),
            color: parts[4].clone(),
            device_name: parts[5].clone(),
            platform: Some(space_actions::client_platform().to_string()),
            version: Some(space_actions::CLIENT_VERSION.to_string()),
        };
        let (cmds, mut events) = atelyx_core::collab::spawn_pump(&parts[0], hello);
        let _ = iced::futures::SinkExt::send(
            &mut output,
            Message::Space(SpaceMsg::PumpReady {
                server_url: parts[0].clone(),
                space_id: parts[1].clone(),
                cmds,
            }),
        )
        .await;
        while let Some(event) = events.recv().await {
            let _ = iced::futures::SinkExt::send(
                &mut output,
                Message::Space(SpaceMsg::Event {
                    server_url: parts[0].clone(),
                    space_id: parts[1].clone(),
                    event: Box::new(event),
                }),
            )
            .await;
        }
    })
}

#[cfg(test)]
mod file_drop_tests {
    use super::{file_drop_check, DropReject};
    use crate::markdown_edit;

    #[test]
    fn accepts_other_folders_and_root() {
        // 文件 → 别的文件夹 / 根
        assert_eq!(file_drop_check("a.md", false, "docs", true), Ok(()));
        assert_eq!(file_drop_check("docs/a.md", false, "", true), Ok(()));
        // 文件夹 → 别的文件夹 / 根
        assert_eq!(file_drop_check("docs", true, "notes", true), Ok(()));
        assert_eq!(file_drop_check("docs/a", true, "", true), Ok(()));
        // 名称前缀相同但不是子树：仍可放
        assert_eq!(file_drop_check("docs", true, "docs2", true), Ok(()));
    }

    #[test]
    fn rejects_file_rows() {
        assert_eq!(
            file_drop_check("a.md", false, "b.md", false),
            Err(DropReject::NotADir)
        );
        assert_eq!(
            file_drop_check("docs", true, "docs/b.md", false),
            Err(DropReject::NotADir)
        );
    }

    #[test]
    fn rejects_self_subtree_and_ancestor() {
        assert_eq!(
            file_drop_check("docs", true, "docs", true),
            Err(DropReject::SelfTree)
        );
        assert_eq!(
            file_drop_check("docs", true, "docs/sub", true),
            Err(DropReject::SelfTree)
        );
        assert_eq!(
            file_drop_check("docs/sub", true, "docs", true),
            Err(DropReject::SameDir)
        );
    }

    #[test]
    fn wiki_splice_keeps_text_after_caret() {
        // 光标停在查询词末尾：触发符到光标被替换，光标后的正文原样保留
        let body = "见 [[甲 之后";
        let (out, caret) = super::wiki_splice(body, 4, 9, "甲.md", "n/甲.md");
        assert_eq!(out, "见 [甲](n/甲.md) 之后");
        assert_eq!(caret, "见 [甲](n/甲.md)".len());
    }

    #[test]
    fn wiki_splice_eats_written_closer() {
        // 已写闭合符 `]]`：连闭合符一起替换，不留半截括号
        let (out, caret) = super::wiki_splice("[[甲]]尾", 0, 5, "甲.md", "甲.md");
        assert_eq!(out, "[甲](甲.md)尾");
        assert_eq!(caret, "[甲](甲.md)".len());
    }

    #[test]
    fn wiki_splice_keeps_wide_trigger_tail() {
        // 全角触发符与中文标签：按字节算区间，不切碎多字节字符
        let body = "【【乙";
        let (out, _) = super::wiki_splice(body, 0, body.len(), "乙.md", "a b.md");
        assert_eq!(out, "[乙](a%20b.md)");
    }

    /// 退避策略：1s 起翻倍、封顶 30s。失败分支必须自己排出下一次期限——用户停手后
    /// 没有新的输入事件，只靠内容变更排期限等于永不重试。
    #[test]
    fn retry_delay_backs_off_and_stays_scheduled() {
        use std::time::Duration;
        assert_eq!(super::next_retry_delay(1), Duration::from_secs(1));
        assert_eq!(super::next_retry_delay(2), Duration::from_secs(2));
        assert_eq!(super::next_retry_delay(3), Duration::from_secs(4));
        assert_eq!(super::next_retry_delay(4), Duration::from_secs(8));
        assert_eq!(super::next_retry_delay(5), Duration::from_secs(16));
        assert_eq!(super::next_retry_delay(6), Duration::from_secs(30));
        assert_eq!(super::next_retry_delay(99), Duration::from_secs(30), "退避有上限");

        // 连续失败按同一文件累加：换文件从 1 起算（分键表的递进与复位见
        // save_failure_book_is_per_file）
        let mut book = super::SaveFailureBook::new();
        let plan = super::plan_save_failure(&mut book, "a.md", "网络错误：超时", false);
        assert_eq!(plan.retry_in, Some(Duration::from_secs(1)));
        let plan = super::plan_save_failure(&mut book, "a.md", "网络错误：超时", false);
        assert_eq!(plan.retry_in, Some(Duration::from_secs(2)));
        assert!(!plan.notify, "同一性质的重试轮次不再出声");
    }

    /// 退格 / 删除的光标落在字符中间（远端合流或程序化偏移留下的非法值）时，
    /// 光标收到字符起点后按整字符删，不能按半字符切正文 panic。
    #[test]
    fn backspace_and_delete_snap_caret_to_char_boundary() {
        let body = "a中😀b";
        assert_eq!(body.len(), 9, "a=1 中=3 emoji=4 b=1");
        // 退格：光标在「中」中间（2）→ 收到 1 → 删掉前面的 a
        let (next, caret) = super::backspace_at(body, 2).expect("非文首可退格");
        assert_eq!(next, "中😀b");
        assert_eq!(caret, 0);
        // 删除：光标在 emoji 中间（6）→ 收到 4 → 删掉整个 emoji
        assert_eq!(super::delete_at(body, 6).expect("非文末可删除"), "a中b");
        // 边界：文首退格与文末删除都不产生空差
        assert!(super::backspace_at(body, 0).is_none());
        assert!(super::delete_at(body, body.len()).is_none());
        // 越界同样只落到文末
        assert_eq!(markdown_edit::floor_char_boundary(body, body.len() + 5), body.len());
        assert!(super::delete_at(body, body.len() + 5).is_none());
    }

    /// 阅读态期间远端合流把正文改短：切回编辑态时光标 / 锚点按字符边界收敛，
    /// 非法偏移不得带进编辑面。
    #[test]
    fn clamp_caret_snaps_to_char_boundary() {
        let mut edit = markdown_edit::EditorState::default();
        let body = "a中😀";
        edit.caret = 20;
        edit.anchor = 6;
        edit.clamp_caret(body);
        assert_eq!(edit.caret, body.len(), "长度夹到正文末尾");
        assert!(body.is_char_boundary(edit.anchor), "锚点吸附到字符边界");
        assert_eq!(edit.anchor, 4, "emoji 中间的偏移收到字符起点");
    }

    /// 待续 Flush 的去留：非 Flush 失败必须放回（重试成功后的回执靠它放行挂起动作），
    /// 本笔就是 Flush 且失败则丢弃（挂起动作已 abort，补发会重复执行关闭 / 切换）。
    #[test]
    fn queued_flush_survives_non_flush_failure() {
        let mut book = super::SaveFailureBook::new();
        let mut inflight = Vec::new();
        let mut queued = vec![(1u64, "a.md".to_string())];
        super::apply_failed_save(
            &mut book,
            &mut inflight,
            &mut queued,
            1,
            "a.md",
            false,
            "网络错误：超时",
            false,
            true,
        );
        assert_eq!(queued, vec![(1u64, "a.md".to_string())], "非 Flush 失败放回待续项");
    }
    /// 自动保存一拍之后期限的去留：只有「笔记脏且本笔被判在途顺延」才重排，
    /// 其余（表格 / 画布单独排的期限、笔记未打开、笔记已提交）一律清空。
    /// 留着已到期的期限会让 chain_autosave_timer 算出 0 延迟，每拍空转打满一个核。
    #[test]
    fn autosave_tick_clears_deadline_unless_note_deferred() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        // 表格单独排下的期限到点、笔记不脏：本拍必须清空，下一拍不再排定时器
        assert_eq!(super::tick_deadline(false, now, 1), None);
        // 笔记脏但提交被判在途顺延：按退避重排（保留重试，且不留在过去时刻上空转）
        assert_eq!(super::tick_deadline(true, now, 1), Some(now + Duration::from_secs(1)));
        assert_eq!(super::tick_deadline(true, now, 3), Some(now + Duration::from_secs(4)));
        // 判定「是否顺延」只看本键是否仍在在途表：别的文件键进出不影响结论
        let keys = vec![(7u64, "a.md".to_string())];
        assert!(super::note_submit_deferred(&keys, 7, "a.md"), "本键仍在在途 = 顺延");
        assert!(!super::note_submit_deferred(&keys, 7, "b.md"), "别的文件不算顺延");
        assert!(!super::note_submit_deferred(&keys, 8, "a.md"), "别的世代不算顺延");
        assert!(!super::note_submit_deferred(&[], 7, "a.md"), "本笔登记上了就真的下发了");
    }

    /// 失败后的重试记账按文件分键：两条链同时失败各自递进，互不重置（退避按次数升档）。
    #[test]
    fn save_failure_book_is_per_file() {
        use std::time::Duration;
        let mut book = super::SaveFailureBook::new();
        let msg = "网络错误：超时";
        let delay = |book: &mut super::SaveFailureBook, file: &str| {
            super::plan_save_failure(book, file, msg, false).retry_in
        };
        assert_eq!(delay(&mut book, "a.md"), Some(Duration::from_secs(1)));
        assert_eq!(delay(&mut book, "a.md"), Some(Duration::from_secs(2)));
        assert_eq!(delay(&mut book, "t.atb"), Some(Duration::from_secs(1)), "另一条链从首档起");
        assert_eq!(delay(&mut book, "a.md"), Some(Duration::from_secs(4)), "互不影响");
        super::clear_save_failure(&mut book, "a.md");
        assert_eq!(delay(&mut book, "a.md"), Some(Duration::from_secs(1)), "成功后复位");
        assert_eq!(delay(&mut book, "t.atb"), Some(Duration::from_secs(2)), "其它文件不受影响");
    }

    /// 内容变更只把退避拉回首档：同一条错误在「改内容 → 再失败」后不再重复提示。
    #[test]
    fn content_change_resets_backoff_but_not_notice_gate() {
        use std::time::Duration;
        let mut book = super::SaveFailureBook::new();
        let msg = "磁盘忙：设备未就绪";
        assert!(super::plan_save_failure(&mut book, "a.md", msg, false).notify, "首轮要提示");
        for _ in 0..2 {
            assert!(!super::plan_save_failure(&mut book, "a.md", msg, false).notify, "重试轮静默");
        }
        // 用户继续编辑：退避回到首档
        super::reset_save_backoff(&mut book, "a.md");
        let plan = super::plan_save_failure(&mut book, "a.md", msg, true);
        assert_eq!(plan.retry_in, Some(Duration::from_secs(1)), "退避从首档重排");
        assert!(!plan.notify, "同一条错误已提示过，改内容不再重弹");
        // 错误性质变了才重新出声
        assert!(
            super::plan_save_failure(&mut book, "a.md", "文件已被外部修改", true).notify,
            "错误性质变化要再提示一次"
        );
    }

    /// 失败序列中途错误性质变化要重新出声：网络抖动转成并发冲突，用户必须看到新原因。
    #[test]
    fn changed_failure_kind_notifies_again() {
        let mut book = super::SaveFailureBook::new();
        assert!(super::plan_save_failure(&mut book, "a.md", "网络错误：超时", false).notify);
        assert!(!super::plan_save_failure(&mut book, "a.md", "网络错误：超时", false).notify);
        let plan =
            super::plan_save_failure(&mut book, "a.md", "文件已被外部修改，本次保存未写入", false);
        assert!(plan.notify, "性质变了要再出声一次");
        assert_eq!(plan.retry_in, None, "不可重试不排期限");
        assert!(!plan.retryable, "不可重试");
        let notice =
            super::failed_save_notice(plan, "文件已被外部修改", false, "保存失败", true);
        assert!(
            notice.is_some_and(|n| n.contains("操作已暂停")),
            "不可重试要收口挂起动作并交代操作已暂停"
        );
    }

    /// 空间冲突的真实文案不含「冲突」二字，也必须判成不可重试（否则每 30s 打一次）。
    #[test]
    fn space_conflict_wording_is_not_retried() {
        assert!(!super::save_failure_retryable("表格已被他人修改，请刷新后重试"));
        assert!(!super::save_failure_retryable("画布已被他人修改，请刷新后重试"));
        assert!(super::save_failure_retryable("网络错误：超时"));
    }

    /// 接线：AutoSave 在途 + 关窗入队 Flush + 失败回执 → 待续项必须放回，
    /// 重试成功后才放行；本笔即 Flush 的失败则丢弃（不能重复执行挂起动作）。
    #[test]
    fn failed_receipt_keeps_queued_flush_for_retry() {
        let mut book = super::SaveFailureBook::new();
        let mut inflight = vec![(3u64, "a.md".to_string())];
        let mut queued = vec![(3u64, "a.md".to_string())];
        let plan = super::apply_failed_save(
            &mut book,
            &mut inflight,
            &mut queued,
            3,
            "a.md",
            false,
            "网络错误：超时",
            false,
            true,
        );
        assert!(inflight.is_empty(), "回执必须结清在途键");
        assert_eq!(queued, vec![(3u64, "a.md".to_string())], "非 Flush 失败要放回待续项");
        assert!(plan.retry_in.is_some(), "可重试失败要排下一次期限");
        assert!(plan.notify);

        // 本笔即 Flush 失败：待续项丢弃
        let mut inflight = vec![(3u64, "a.md".to_string())];
        let mut queued = vec![(3u64, "a.md".to_string())];
        let plan = super::apply_failed_save(
            &mut book,
            &mut inflight,
            &mut queued,
            3,
            "a.md",
            true,
            "网络错误：超时",
            false,
            true,
        );
        assert!(queued.is_empty(), "Flush 失败不得补发");
        assert!(plan.retry_in.is_some());
    }

    /// 真实入口（AutoSave 在途 + 关窗排队 Flush + 冲突回执）：挂起的关窗必须就地收口、
    /// 待续 Flush 不得悬挂、冲突不排重试；同一冲突再来一笔不再重复提示。
    #[test]
    fn conflict_failure_aborts_pending_flush_without_scheduling_retry() {
        let (mut app, _boot) = super::App::boot();
        let gen = app.epoch();
        app.notifications.clear();
        app.notice_throttle.clear();
        app.autosave_retry_deadline = None;
        app.flush_pending = Some(super::PendingAfterFlush::CloseMain(iced::window::Id::unique()));
        app.note_save_inflight.push((gen, "a.md".to_string()));
        app.note_save_flush_queued.push((gen, "a.md".to_string()));
        let message = "文件已被外部修改，本次保存未写入";

        let plan = app.settle_slot_save_failure(
            super::SaveSlot::NoteLocal,
            gen,
            "a.md",
            false,
            message,
            false,
            "保存失败",
            true,
        );

        assert!(app.flush_pending.is_none(), "冲突失败必须收口挂起的关窗，不能让它静默悬挂");
        assert!(app.note_save_inflight.is_empty(), "回执结清在途键");
        assert!(app.note_save_flush_queued.is_empty(), "不再重试就没人收尾，待续 Flush 不得悬挂");
        assert!(!plan.retryable, "冲突不可重试");
        assert_eq!(plan.retry_in, None, "冲突不排重试");
        assert!(app.autosave_retry_deadline.is_none(), "不可重试的失败不排期限");
        assert!(crate::save_failure(&app.save_retry, "a.md").is_some(), "失败要记账");
        let notice = app
            .notifications
            .iter()
            .find(|n| n.text.contains(message))
            .map(|n| n.text.clone())
            .expect("首轮要有提示");
        assert!(notice.contains("操作已暂停"), "提示要交代操作已暂停：{notice}");

        // 同一冲突再来一笔（用户重试）：不再重复弹提示，也仍然不排重试
        app.notifications.clear();
        let again = app.settle_slot_save_failure(
            super::SaveSlot::NoteLocal,
            gen,
            "a.md",
            false,
            message,
            false,
            "保存失败",
            true,
        );
        assert!(app.notifications.is_empty(), "同一条错误不再重复提示");
        assert!(again.retry_in.is_none(), "冲突始终不排重试");
    }

    /// 保存失败徽标「放弃改动」：首击只转确认态，再击才丢草稿；失败记账与待续 Flush
    /// 一并作废，协作文档与合流基线交给重载回执按最新正文重建。
    #[test]
    fn discard_edits_needs_confirm_and_clears_save_state() {
        let (mut app, _boot) = super::App::boot();
        let gen = app.epoch();
        let message = "文档有并发冲突，本次保存未写入，请稍后重试";
        app.ui.last_note_file = Some("a.md".to_string());
        app.note_text = "本端草稿\n".to_string();
        app.dirty = true;
        app.save_error = Some(message.to_string());
        app.note_save_flush_queued.push((gen, "a.md".to_string()));
        app.space_note_save_flush_queued.push((gen, "a.md".to_string()));
        super::plan_save_failure(&mut app.save_retry, "a.md", message, false);

        let _ = app.handle_note(super::Message::DiscardLocalEdits);
        assert!(app.save_error_discard_armed.is_some(), "首击只进入确认");
        assert!(app.dirty, "确认前不得丢正文");
        assert!(app.note_text.contains("草稿"));

        let _ = app.handle_note(super::Message::DiscardLocalEdits);
        assert!(!app.dirty, "确认后草稿作废");
        assert!(app.save_error.is_none(), "错误位随放弃清除");
        assert!(app.note_save_flush_queued.is_empty());
        assert!(app.space_note_save_flush_queued.is_empty());
        assert!(crate::save_failure(&app.save_retry, "a.md").is_none(), "失败记账作废");
        assert!(
            app.note_collab.is_none() && app.note_collab_file.is_none(),
            "协作文档交给重载回执按最新正文重建"
        );
    }

    /// 确认态绑定当时那条错误：错误换掉后一次点击只重新确认，不得丢草稿。
    #[test]
    fn discard_confirmation_does_not_carry_over_to_another_error() {
        let (mut app, _boot) = super::App::boot();
        app.ui.last_note_file = Some("a.md".to_string());
        app.dirty = true;
        app.save_error = Some("第一条错误".to_string());
        let _ = app.handle_note(super::Message::DiscardLocalEdits);
        app.save_error = Some("第二条错误".to_string());
        let _ = app.handle_note(super::Message::DiscardLocalEdits);
        assert!(app.dirty, "换了错误必须重新确认");
        assert_eq!(app.save_error_discard_armed.as_deref(), Some("第二条错误"));
    }

    /// 放弃改动后重载落地即放行此前因脏挂起的关窗（不能既不能保存也不能退出）；
    /// 有保存在途时拒绝放弃——回执会把被放弃的草稿写回编辑面。
    #[test]
    fn discard_releases_pending_close_but_not_while_saving() {
        let (mut app, _boot) = super::App::boot();
        let gen = app.epoch();
        app.ui.last_note_file = Some("a.md".to_string());
        app.note_text = "草稿\n".to_string();
        app.dirty = true;
        app.save_error = Some("文档有并发冲突，本次保存未写入，请稍后重试".to_string());
        app.flush_pending = Some(super::PendingAfterFlush::CloseMain(iced::window::Id::unique()));
        app.space_note_save_inflight.push((gen, "a.md".to_string()));

        let _ = app.handle_note(super::Message::DiscardLocalEdits);
        let _ = app.handle_note(super::Message::DiscardLocalEdits);
        assert!(app.dirty, "在途保存未回执时不得放弃");
        assert!(app.flush_pending.is_some());

        // 回执结清后再放弃：草稿作废，载入回执放行挂起的关窗
        app.space_note_save_inflight.clear();
        let _ = app.handle_note(super::Message::DiscardLocalEdits);
        let _ = app.handle_note(super::Message::DiscardLocalEdits);
        assert!(!app.dirty);
        let _ = app.after_any_flush();
        assert!(app.flush_pending.is_none(), "放弃后挂起的关窗必须放行");
    }

    /// 真实入口：本地画布成功回执必须清掉全局失败记账——失败 → 重试成功 → 再同型失败，
    /// 提示要重新出现（只清会话内的退避基线会让提示闸门永远闭嘴）。
    #[test]
    fn canvas_success_receipt_clears_failure_book_so_next_failure_notifies() {
        let (mut app, _boot) = super::App::boot();
        let canvas = atelyx_core::vault::CanvasFile {
            schema: atelyx_core::vault::CANVAS_SCHEMA.into(),
            id: "c1".into(),
            title: "t".into(),
            nodes: vec![],
            edges: vec![],
            created_at: 0,
            updated_at: 0,
        };
        app.canvas = Some(crate::canvas_view::CanvasSession::new("c.atlx".into(), canvas));
        let gen = app.epoch();
        let msg = "磁盘忙：设备未就绪";
        app.save_retry.clear();
        app.notifications.clear();
        app.notice_throttle.clear();

        // ① 自动保存失败（真实失败回执入口）：首轮必须提示
        let frozen = app.canvas.as_ref().expect("画布会话在").data.clone();
        let task = crate::canvas_actions::on_saved(
            &mut app,
            gen,
            "c.atlx".into(),
            false,
            Err(msg.to_string()),
            frozen.clone(),
        );
        drop(task);
        assert!(crate::save_failure(&app.save_retry, "c.atlx").is_some(), "失败要记账");
        assert!(
            app.notifications.iter().any(|n| n.text.contains(msg)),
            "首轮失败要给提示"
        );

        // ② 重试成功（真实成功回执入口）：失败序列结束
        app.notifications.clear();
        let task = crate::canvas_actions::on_saved(
            &mut app,
            gen,
            "c.atlx".into(),
            false,
            Ok(()),
            frozen,
        );
        drop(task);
        assert!(
            crate::save_failure(&app.save_retry, "c.atlx").is_none(),
            "成功回执必须清掉全局失败记账"
        );

        // ③ 再同型失败：提示必须重新出现
        let frozen = app.canvas.as_ref().expect("画布会话在").data.clone();
        let task = crate::canvas_actions::on_saved(
            &mut app,
            gen,
            "c.atlx".into(),
            false,
            Err(msg.to_string()),
            frozen,
        );
        drop(task);
        assert!(
            app.notifications.iter().any(|n| n.text.contains(msg)),
            "成功之后同一条错误再失败必须重新提示"
        );
    }

    /// 真实入口：本笔就是 Flush 且错误可重试（磁盘忙 / 网络超时）时，
    /// 待续键丢弃与挂起动作收口必须同进同退——重试走 AutoSave，不会再有回执放行挂起动作。
    #[test]
    fn retryable_flush_failure_aborts_pending_and_drops_queued_key() {
        let (mut app, _boot) = super::App::boot();
        let gen = app.epoch();
        app.notifications.clear();
        app.notice_throttle.clear();
        // AutoSave 在途时关窗入队：gate 挂起关闭 + 待续 Flush 已登记
        app.flush_pending = Some(super::PendingAfterFlush::CloseMain(iced::window::Id::unique()));
        app.note_save_flush_queued.push((gen, "a.md".to_string()));
        app.note_save_inflight.push((gen, "a.md".to_string()));
        let msg = "磁盘忙：设备未就绪";

        let plan = app.settle_slot_save_failure(
            super::SaveSlot::NoteLocal,
            gen,
            "a.md",
            true,
            msg,
            false,
            "保存失败",
            true,
        );

        assert!(plan.retryable, "磁盘忙是可重试错误");
        assert!(plan.retry_in.is_some(), "可重试失败仍要排下一次期限");
        assert!(
            app.flush_pending.is_none(),
            "Flush 失败必须收口挂起动作：重试走 AutoSave 不会调 after_any_flush"
        );
        assert!(app.note_save_flush_queued.is_empty(), "待续键同进同退，不得留悬空 Flush");
        assert!(app.note_save_inflight.is_empty(), "回执结清在途键");
        assert!(crate::save_failure(&app.save_retry, "a.md").is_some(), "失败要记账");
        let notice = app
            .notifications
            .iter()
            .find(|n| n.text.contains(msg))
            .map(|n| n.text.clone())
            .expect("可重试的 Flush 失败也要有一条提示");
        assert!(notice.contains("操作未执行"), "提示要交代挂起动作未执行：{notice}");
        assert!(app.autosave_retry_deadline.is_some(), "失败处置要排下一次期限");
    }

    /// 同一错误提示过之后再失败时闸门静默；但用户动作若被 Flush 失败收口，
    /// 「关窗 / 切文件被取消」必须补一条提示——否则窗口不关、仓库不切，用户零反馈。
    #[test]
    fn silenced_flush_failure_still_reports_cancelled_action() {
        let (mut app, _boot) = super::App::boot();
        let gen = app.epoch();
        app.notifications.clear();
        app.notice_throttle.clear();
        app.flush_pending = None;
        app.autosave_retry_deadline = None;
        let msg = "磁盘忙：设备未就绪";
        // 自动重试的这一轮：首轮失败已出声，此后再失败闸门不再提示
        app.settle_slot_save_failure(
            super::SaveSlot::NoteLocal,
            gen,
            "a.md",
            false,
            msg,
            false,
            "保存失败",
            true,
        );
        assert!(
            app.notifications.iter().any(|n| n.text.contains(msg)),
            "首轮失败要出声"
        );
        app.notifications.clear();
        // 用户点关闭 → Flush 失败：挂起动作被收口
        let window = iced::window::Id::unique();
        app.flush_pending = Some(super::PendingAfterFlush::CloseMain(window));
        let plan = app.settle_slot_save_failure(
            super::SaveSlot::NoteLocal,
            gen,
            "a.md",
            true,
            msg,
            false,
            "保存失败",
            true,
        );
        assert!(!plan.notify, "同一条错误的提示闸门仍然静默");
        assert!(app.flush_pending.is_none(), "Flush 失败必须收口挂起的关窗");
        let notice = app
            .notifications
            .iter()
            .find(|n| n.text.contains(msg))
            .map(|n| n.text.clone())
            .expect("动作被取消必须让用户看到");
        assert!(notice.contains("操作未执行"), "提示要交代关窗未执行：{notice}");
    }

    /// 失败面已不是当前文件（own=false）时 Flush 失败同样要回填挂起项：
    /// 插件结构变更 / AI 文件操作在等回执，留着它会空等到下一道闸门。
    #[test]
    fn non_own_flush_failure_still_settles_plugin_pending() {
        let (mut app, _boot) = super::App::boot();
        let gen = app.epoch();
        app.notifications.clear();
        app.notice_throttle.clear();
        app.flush_pending = Some(super::PendingAfterFlush::PluginVaultRemove {
            request_id: u64::MAX,
            path: "a.md".into(),
        });
        app.settle_slot_save_failure(
            super::SaveSlot::NoteSpace,
            gen,
            "a.md",
            true,
            "网络错误：超时",
            false,
            "「a.md」保存失败",
            false,
        );
        assert!(
            app.flush_pending.is_none(),
            "own=false 也要回填挂起项，不能留到下一次 gate"
        );
    }

    /// 五条链共用一个期限位：排期取最早，后失败 / 后变更的链不得把已排好的更早期限往后推。
    #[test]
    fn save_retry_deadline_merges_to_earliest() {
        use std::time::Duration;
        let (mut app, _boot) = super::App::boot();
        let gen = app.epoch();
        let msg = "磁盘忙：设备未就绪";
        app.notifications.clear();
        app.notice_throttle.clear();
        // ① 表格链首轮失败排 1s
        app.autosave_retry_deadline = None;
        app.save_retry.clear();
        app.settle_slot_save_failure(
            super::SaveSlot::DocSpace,
            gen,
            "t.atb",
            false,
            msg,
            false,
            "保存失败",
            true,
        );
        let doc_at = app.autosave_retry_deadline.expect("表格链排了期限");
        assert!(doc_at <= std::time::Instant::now() + Duration::from_secs(2), "首轮退避 1s");
        // ② 笔记链连败到第 5 轮要排 16s：不得把表格已排好的 1s 顶掉
        for _ in 0..5 {
            app.settle_slot_save_failure(
                super::SaveSlot::NoteLocal,
                gen,
                "a.md",
                false,
                msg,
                false,
                "保存失败",
                true,
            );
        }
        assert_eq!(app.autosave_retry_deadline, Some(doc_at), "更早的表格期限不被笔记顶掉");
        // ③ 反向：已排 16s 的链不拦后到的 1s —— 取最早者，谁先到期谁先重试
        let far = std::time::Instant::now() + Duration::from_secs(16);
        app.autosave_retry_deadline = Some(far);
        app.save_retry.clear();
        app.settle_slot_save_failure(
            super::SaveSlot::DocSpace,
            gen,
            "t.atb",
            false,
            msg,
            false,
            "保存失败",
            true,
        );
        assert!(
            app.autosave_retry_deadline.is_some_and(|at| at < far),
            "更早的失败链把期限往前收，而不是被 16s 拖住"
        );
    }

    /// 尾沿防抖：连续输入每次都要把落盘期限往后推（内容防抖互相覆盖），不能由首次按键
    /// 定死一个固定触发点——那样持续打字期间每 500ms 就落一次盘。
    #[test]
    fn debounce_keeps_pushing_the_tail_while_typing() {
        use std::time::{Duration, Instant};
        let (mut app, _boot) = super::App::boot();
        app.autosave_deadline = None;
        let mut seen = Vec::new();
        for _ in 0..3 {
            app.debounce_tail();
            seen.push(app.autosave_deadline.expect("内容变更要排防抖期限"));
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(seen[1] > seen[0] && seen[2] > seen[1], "每次输入后期限单调后推：{seen:?}");
        let left = seen[2].saturating_duration_since(Instant::now());
        assert!(left <= super::AUTOSAVE_DEBOUNCE, "尾沿 = 最后一次输入再等一个防抖窗口");
    }

    /// 内容防抖与失败退避分槽：重试期限仍取最早（后失败 / 后变更的链不得把它往后推），
    /// 内容输入只后推防抖槽，不动重试槽。
    #[test]
    fn content_debounce_and_retry_backoff_use_separate_slots() {
        use std::time::{Duration, Instant};
        let (mut app, _boot) = super::App::boot();
        let gen = app.epoch();
        let msg = "磁盘忙：设备未就绪";
        app.save_retry.clear();
        app.autosave_deadline = None;
        app.autosave_retry_deadline = None;
        // ① 表格链首轮失败排 1s
        app.settle_slot_save_failure(
            super::SaveSlot::DocSpace,
            gen,
            "t.atb",
            false,
            msg,
            false,
            "保存失败",
            true,
        );
        let doc_at = app.autosave_retry_deadline.expect("表格链排了重试期限");
        assert!(doc_at <= Instant::now() + Duration::from_secs(2), "首轮退避 1s");
        // ② 笔记链连败五轮要排 16s：不得把表格已排好的 1s 顶掉
        for _ in 0..5 {
            app.settle_slot_save_failure(
                super::SaveSlot::NoteLocal,
                gen,
                "a.md",
                false,
                msg,
                false,
                "保存失败",
                true,
            );
        }
        assert_eq!(app.autosave_retry_deadline, Some(doc_at), "更早的表格期限不被笔记顶掉");
        // ③ 用户继续输入：只后推内容防抖，重试期限保持不动
        app.debounce_tail();
        assert_eq!(app.autosave_retry_deadline, Some(doc_at), "输入不得推迟已排的重试");
        assert!(app.autosave_deadline.is_some(), "输入要排防抖期限");
        // ④ 两条链的重试退避取最早：后到更早者把槽往前收
        let far = Instant::now() + Duration::from_secs(16);
        app.autosave_retry_deadline = Some(far);
        app.save_retry.clear();
        app.settle_slot_save_failure(
            super::SaveSlot::DocSpace,
            gen,
            "t.atb",
            false,
            msg,
            false,
            "保存失败",
            true,
        );
        assert!(
            app.autosave_retry_deadline.is_some_and(|at| at < far),
            "更早的失败链把重试期限往前收，而不是被 16s 拖住"
        );
    }

    /// 两槽测试的夹具：临时仓库 + 空计时器与在途表。
    /// 目录按单调序号命名：同进程并行跑的用例若按秒取名会撞到同一个仓库目录互删。
    fn autosave_slot_fixture() -> (super::App, std::path::PathBuf, u64) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "atelyx-autosave-slot-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("建临时仓库");
        let (mut app, _boot) = super::App::boot();
        let _ = app.enter_vault(dir.clone(), false);
        let gen = app.epoch();
        app.save_retry.clear();
        app.notifications.clear();
        app.notice_throttle.clear();
        app.autosave_retry_deadline = None;
        app.autosave_deadline = None;
        app.note_save_inflight.clear();
        (app, dir, gen)
    }
    /// 两槽各按自己到期出手：只有重试槽到期时笔记不落盘（防抖尾沿未到），重试槽清空、
    /// 防抖槽原样保留。走真实入口 Message::AutosaveTick，判据用在途表而不是真写盘；
    /// 仓库是临时目录——没有仓库时提交会在登记在途键之前就返回，测不出「有没有提交」。
    #[test]
    fn retry_tick_keeps_content_debounce_slot() {
        use std::time::{Duration, Instant};
        let (mut app, dir, gen) = autosave_slot_fixture();
        // 表格链失败排下重试；笔记侧同时有持续输入但防抖尾沿还没到
        app.settle_slot_save_failure(
            super::SaveSlot::DocSpace,
            gen,
            "t.atb",
            false,
            "磁盘忙：设备未就绪",
            false,
            "保存失败",
            true,
        );
        app.ui.last_note_file = Some("a.md".into());
        app.dirty = true;
        app.autosave_deadline = Some(Instant::now() + Duration::from_millis(400));
        let debounce_at = app.autosave_deadline;
        // 重试槽到期
        app.autosave_retry_deadline = Some(Instant::now() - Duration::from_millis(1));
        let _ = app.update(super::Message::AutosaveTick);

        assert_eq!(app.autosave_deadline, debounce_at, "重试拍不得动内容防抖槽");
        assert!(
            !app.note_save_inflight.iter().any(|(g, rel)| *g == gen && rel == "a.md"),
            "防抖没到点，笔记不得被别链的重试拍提交"
        );
        assert!(app.autosave_retry_deadline.is_none(), "到期的重试槽必须先清空");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 只有内容防抖槽到期时提交笔记，重试槽原样保留（别的链排下的重试不会被打断）。
    #[test]
    fn debounce_tick_keeps_retry_slot() {
        use std::time::{Duration, Instant};
        let (mut app, dir, gen) = autosave_slot_fixture();
        app.settle_slot_save_failure(
            super::SaveSlot::DocSpace,
            gen,
            "t.atb",
            false,
            "磁盘忙：设备未就绪",
            false,
            "保存失败",
            true,
        );
        let retry_at = app.autosave_retry_deadline.expect("表格链排了重试期限");
        app.ui.last_note_file = Some("a.md".into());
        app.dirty = true;
        app.autosave_deadline = Some(Instant::now() - Duration::from_millis(1));
        let _ = app.update(super::Message::AutosaveTick);

        assert_eq!(app.autosave_retry_deadline, Some(retry_at), "防抖拍不得动重试槽");
        assert!(app.autosave_deadline.is_none(), "到期的防抖槽必须清空");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 重试拍只对「本面确实失败过」生效：表格失败排下重试、笔记正在输入时，
    /// 笔记不得被这一拍提交（它自己的防抖尾沿还没到）。
    #[test]
    fn retry_tick_does_not_submit_note_that_never_failed() {
        use std::time::{Duration, Instant};
        let (mut app, dir, gen) = autosave_slot_fixture();
        app.settle_slot_save_failure(
            super::SaveSlot::DocSpace,
            gen,
            "t.atb",
            false,
            "磁盘忙：设备未就绪",
            false,
            "保存失败",
            true,
        );
        app.ui.last_note_file = Some("a.md".into());
        app.dirty = true;
        app.autosave_deadline = Some(Instant::now() + Duration::from_millis(400));
        let debounce_at = app.autosave_deadline;
        app.autosave_retry_deadline = Some(Instant::now() - Duration::from_millis(1));
        let _ = app.update(super::Message::AutosaveTick);

        assert!(
            !app.note_save_inflight.iter().any(|(g, rel)| *g == gen && rel == "a.md"),
            "笔记没有失败过，别链的重试拍不得替它提前落盘"
        );
        assert_eq!(app.autosave_deadline, debounce_at, "防抖槽仍等尾沿");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 真实入口：索引读不出来不等于「没有反链」。失败回执要留可定位的不可用状态并出声，
    /// 同一错误在节流窗口内只提示一次；成功回执再把状态位清掉。
    #[test]
    fn index_load_failure_is_not_silent_and_is_throttled() {
        let (mut app, _boot) = super::App::boot();
        let gen = app.epoch();
        app.ui.last_note_file = Some("a.md".into());
        app.notifications.clear();
        app.notice_throttle.clear();
        app.backlinks_error = None;
        app.tag_vocab_error = None;

        let _ = app.update(super::Message::BacklinksLoaded(
            gen,
            "a.md".into(),
            Err("读取索引失败：权限不足".into()),
        ));
        assert_eq!(
            app.backlinks_error.as_deref(),
            Some("读取索引失败：权限不足"),
            "面板要能区分「索引不可用」与「没有反链」"
        );
        assert_eq!(
            app.notifications.iter().filter(|n| n.text.contains("反链索引不可用")).count(),
            1,
            "失败必须出声"
        );

        // 同一文件同一条错误再来一次：节流窗口内不重复提示
        let _ = app.update(super::Message::BacklinksLoaded(
            gen,
            "a.md".into(),
            Err("读取索引失败：权限不足".into()),
        ));
        assert_eq!(
            app.notifications.iter().filter(|n| n.text.contains("反链索引不可用")).count(),
            1,
            "同一条错误节流后不再刷屏"
        );

        // 标签索引同理
        let _ = app.update(super::Message::TagVocabLoaded(gen, Err("标签索引超时".into())));
        assert_eq!(app.tag_vocab_error.as_deref(), Some("标签索引超时"));
        assert!(app.notifications.iter().any(|n| n.text.contains("标签索引不可用")));

        // 成功回执清掉不可用状态
        let _ = app.update(super::Message::BacklinksLoaded(gen, "a.md".into(), Ok(Vec::new())));
        assert!(app.backlinks_error.is_none(), "成功回执要清掉不可用位");
        let _ = app.update(super::Message::TagVocabLoaded(gen, Ok(Vec::new())));
        assert!(app.tag_vocab_error.is_none());
    }

    /// 失败记账的键是裸相对路径：换容器（本地仓库 / 协作空间）后不得沿用上一个容器的记录。
    #[test]
    fn container_switch_drops_save_failure_book() {
        let dir = std::env::temp_dir().join(format!(
            "atelyx-vault-switch-{}-{}",
            std::process::id(),
            super::now_secs()
        ));
        std::fs::create_dir_all(&dir).expect("建临时仓库");
        let (mut app, _boot) = super::App::boot();
        let gen = app.epoch();
        super::apply_failed_save(
            &mut app.save_retry,
            &mut Vec::new(),
            &mut Vec::new(),
            gen,
            "a.md",
            false,
            "磁盘忙：设备未就绪",
            false,
            true,
        );
        assert!(crate::save_failure(&app.save_retry, "a.md").is_some(), "先要有一笔失败记录");

        let _ = app.enter_vault(dir.clone(), false);
        assert!(
            crate::save_failure(&app.save_retry, "a.md").is_none(),
            "换仓库后同名文件的旧失败记录不得沿用"
        );

        // 空间身份切换同样要清（否则 A 空间失败过的同名文件让 B 空间同型失败不再提示）
        super::apply_failed_save(
            &mut app.save_retry,
            &mut Vec::new(),
            &mut Vec::new(),
            gen,
            "b.md",
            false,
            "磁盘忙：设备未就绪",
            false,
            true,
        );
        assert!(crate::save_failure(&app.save_retry, "b.md").is_some(), "先要有一笔空间失败记录");
        crate::space_actions::leave_space_identity(&mut app);
        assert!(
            crate::save_failure(&app.save_retry, "b.md").is_none(),
            "离开空间后旧失败记录不得沿用"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 冲突这类不可重试的失败必须收口挂起动作并给出可执行提示，
    /// 不能让关闭 / 切换静默悬挂；非 Flush 的待续项也不再放回（重试不会再发生）。
    #[test]
    fn failed_receipt_aborts_pending_on_conflict() {
        let mut book = super::SaveFailureBook::new();
        let mut inflight = vec![(3u64, "a.md".to_string())];
        let mut queued = vec![(3u64, "a.md".to_string())];
        let message = "文件已被外部修改，本次保存未写入";
        let plan = super::apply_failed_save(
            &mut book,
            &mut inflight,
            &mut queued,
            3,
            "a.md",
            false,
            message,
            false,
            true,
        );
        assert!(!plan.retryable, "不可重试");
        assert_eq!(plan.retry_in, None, "不可重试不排期限");
        assert!(plan.notify, "要有一条可执行提示");
        assert!(queued.is_empty(), "不再重试就没人收尾，待续项不得悬挂");
        // 不可重试：挂起动作必被取走（收口判定与提示同源），文案要能带出具体错误
        let notice =
            super::failed_save_notice(plan, message, false, "保存失败", true).expect("要出声");
        assert!(notice.contains(message), "提示要带出具体错误：{notice}");
    }

    /// 不可恢复的失败不排自动重试：冲突要用户裁决、只读身份写不进去，重试只会刷屏。
    #[test]
    fn unrecoverable_save_failures_are_not_retried() {
        assert!(!super::save_failure_retryable(
            "文件已被外部修改，本次保存未写入；请撤销本地改动后重试"
        ));
        assert!(!super::save_failure_retryable("只读身份，无法保存"));
        assert!(!super::save_failure_retryable("请求失败（403）：权限不足"));
        assert!(super::save_failure_retryable("设备未就绪 (os error 21)"));
        assert!(super::save_failure_retryable("网络超时"));
    }
    /// 同一路径的慢作业提示按 60s 节流：首次必提示，间隔内不再提示，满窗后再次提示。
    #[test]
    fn slow_write_notice_is_throttled_per_path() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        assert!(super::slow_write_should_notice(None, now), "首次必提示");
        assert!(!super::slow_write_should_notice(Some(now), now + Duration::from_secs(59)));
        assert!(super::slow_write_should_notice(Some(now), now + Duration::from_secs(60)));
        assert!(super::slow_write_should_notice(Some(now), now + Duration::from_secs(600)));
    }

    /// 慢作业日志写满上限即滚动：当前文件 + 至多 KEEP - 1 份历史，最旧的丢弃。
    #[test]
    fn slow_job_log_rolls_at_size_cap() {
        let dir = std::env::temp_dir().join(format!(
            "atelyx-slow-log-test-{}-{}",
            std::process::id(),
            super::now_secs()
        ));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let path = dir.join(super::SLOW_WRITE_LOG);
        // 先写满一份超上限的日志，再追加一行触发滚动
        std::fs::write(&path, vec![b'x'; super::SLOW_WRITE_LOG_MAX_BYTES as usize])
            .expect("写满日志");
        super::append_slow_job_log(&dir, "第二份");
        assert!(dir.join("slow-write.log.1").exists(), "超限后旧文件滚动为 .1");
        assert_eq!(
            std::fs::read_to_string(&path).expect("读新文件").trim(),
            "第二份",
            "滚动后新文件从本次这一行开始"
        );
        // 再滚一次：.1 让位给 .2，份数仍不超过 KEEP
        std::fs::write(&path, vec![b'y'; super::SLOW_WRITE_LOG_MAX_BYTES as usize])
            .expect("再写满");
        super::append_slow_job_log(&dir, "第三份");
        assert!(dir.join("slow-write.log.2").exists(), "第二次滚动产生 .2");
        assert!(
            !dir.join(format!("slow-write.log.{}", super::SLOW_WRITE_LOG_KEEP)).exists(),
            "不超过保留份数"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 裁剪崩溃日志只按文件名时间戳取舍：同秒多份与无关文件并存时，只删最旧的那几份
    /// 崩溃日志（用临时目录，不碰真实应用数据目录）。
    #[test]
    fn prune_crash_logs_keeps_newest() {
        let dir = std::env::temp_dir().join(format!(
            "atelyx-crash-test-{}-{}",
            std::process::id(),
            super::now_secs()
        ));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        for stamp in [100u64, 200, 300, 400] {
            std::fs::write(super::crash_log_path(&dir, stamp), b"x").expect("写日志");
        }
        // 同秒的第二份参与计数，无关文件不参与也不被删
        std::fs::write(super::crash_log_path(&dir, 400), b"x").expect("写同秒日志");
        std::fs::write(dir.join("global.json"), b"{}").expect("写无关文件");

        super::prune_crash_logs(&dir, 3);

        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .expect("读目录")
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|n| n.starts_with(super::CRASH_LOG_PREFIX))
            .collect();
        left.sort();
        // 同秒两份按序号排：`-2` 是后来者
        assert_eq!(left, vec!["crash-300.log", "crash-400-2.log", "crash-400.log"]);
        assert!(dir.join("global.json").exists(), "无关文件不得被裁掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_source_dir_itself() {
        assert_eq!(
            file_drop_check("a.md", false, "", true),
            Err(DropReject::SameDir)
        );
        assert_eq!(
            file_drop_check("docs/a.md", false, "docs", true),
            Err(DropReject::SameDir)
        );
        assert_eq!(
            file_drop_check("docs", true, "", true),
            Err(DropReject::SameDir)
        );
    }
}

/// 文件路径的祖先目录（含根 ""，不含自身）：定位文件时逐级展开用。
fn ancestor_dirs(rel: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let parts: Vec<&str> = rel.split('/').collect();
    let mut acc = String::new();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(part);
        out.push(acc.clone());
    }
    out
}

#[cfg(test)]
mod ui_state_tests {
    use super::parse_ui_state;
    use atelyx_core::layout::{normalize, LEGACY_UI_STATE_SCHEMA, UI_STATE_SCHEMA};

    const LEGACY: &str = r#"{"schema":"atelyx-ui-state/v3","scenes":[{"id":"default","name":"默认","activeLayoutId":"l1","homeLayout":{"id":"home","name":"主页","tree":{"kind":"panel","id":"hp","tabs":[],"activeTabId":null}},"layouts":[{"id":"l1","name":"我的布局","tree":{"kind":"panel","id":"p1","tabs":[{"id":"t1","view":"files","locked":false}],"activeTabId":"t1"}}]}]}"#;

    #[test]
    fn legacy_schema_upgrades_without_losing_layouts() {
        let mut ui = parse_ui_state(LEGACY);
        assert_eq!(ui.schema, LEGACY_UI_STATE_SCHEMA);
        normalize(&mut ui);
        assert_eq!(ui.schema, UI_STATE_SCHEMA);
        let scene = &ui.scenes[0];
        assert_eq!(scene.layouts[0].name, "我的布局");
        assert_eq!(scene.layouts[0].primary_panel_id, None);
        assert_eq!(scene.layouts[0].tree.node_id(), "p1");
    }

    #[test]
    fn corrupted_or_unknown_schema_falls_back_to_default() {
        assert!(parse_ui_state("{not json").scenes.is_empty());
        let unknown = r#"{"schema":"atelyx-ui-state/v1","scenes":[]}"#;
        assert!(parse_ui_state(unknown).scenes.is_empty());
    }
}

#[cfg(test)]
mod open_route_tests {
    use super::*;
    use atelyx_core::layout::TabItem;

    fn app() -> App {
        let (app, _boot) = App::boot();
        app
    }

    #[test]
    fn no_primary_layout_switches_same_kind_docs() {
        let mut app = app();
        let _ = two_panel_layout(&mut app);
        open_route::doc_opened(&mut app, "a.md", DocKind::Note);
        open_route::doc_opened(&mut app, "b.md", DocKind::Note);
        let notes = app.open_files.of_kind(&DocKind::Note);
        assert_eq!(notes.len(), 1, "无主面板布局只有类型槽：同类再打开是切换，旧实例关闭");
        assert_eq!(notes[0].path, "b.md");
        assert_eq!(app.open_files.active_id(), Some(notes[0].id.as_str()));
        // 重复打开同一路径 = 激活既有实例，不新增
        let id = app.open_files.find_by_path("b.md").unwrap().id.clone();
        open_route::doc_opened(&mut app, "b.md", DocKind::Note);
        assert_eq!(app.open_files.len(), 1);
        assert_eq!(app.open_files.active_id(), Some(id.as_str()));
        // 表格 / 画布同规：切换而非累积
        open_route::doc_opened(&mut app, "t1.atb", DocKind::Table);
        open_route::doc_opened(&mut app, "t2.atb", DocKind::Table);
        open_route::doc_opened(&mut app, "c1.atlx", DocKind::Canvas);
        open_route::doc_opened(&mut app, "c2.atlx", DocKind::Canvas);
        assert_eq!(app.open_files.of_kind(&DocKind::Table).len(), 1);
        assert_eq!(app.open_files.of_kind(&DocKind::Canvas).len(), 1);
    }

    #[test]
    fn primary_layout_keeps_same_kind_instances() {
        let mut app = app();
        let p = primary_layout(&mut app);
        open_route::doc_opened(&mut app, "a.md", DocKind::Note);
        open_route::doc_opened(&mut app, "b.md", DocKind::Note);
        let notes = app.open_files.of_kind(&DocKind::Note);
        assert_eq!(notes.len(), 2, "有主面板的布局：同类多实例各占一个投影标签");
        assert_eq!(notes[0].path, "a.md");
        assert_eq!(notes[1].path, "b.md");
        let b = app.open_files.find_by_path("b.md").unwrap().id.clone();
        open_route::doc_opened(&mut app, "b.md", DocKind::Note);
        assert_eq!(app.open_files.len(), 2);
        assert_eq!(app.open_files.active_id(), Some(b.as_str()));
        assert_eq!(layout::primary_panel_of_active(&app.ui), Some(p.as_str()));
    }

    #[test]
    fn projection_gives_each_same_kind_instance_its_own_tab() {
        let mut app = app();
        let _ = primary_layout(&mut app);
        open_route::doc_opened(&mut app, "a.md", DocKind::Note);
        open_route::doc_opened(&mut app, "b.md", DocKind::Note);
        open_route::doc_opened(&mut app, "t.atb", DocKind::Table);
        let tabs = open_route::primary_tabs(&app);
        assert_eq!(
            tabs.iter().map(|t| t.view.as_str()).collect::<Vec<_>>(),
            vec!["note", "note", "table"],
            "同类多实例各占一个标签"
        );
        assert_eq!(
            tabs.iter().map(|t| t.file.as_deref().unwrap()).collect::<Vec<_>>(),
            vec!["a.md", "b.md", "t.atb"],
            "标签顺序 = 集合顺序"
        );
        assert_eq!(
            tabs.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            app.open_files.items().iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            "标签 id = 实例 id"
        );
    }

    #[test]
    fn primary_projection_and_slot_fallback() {
        let mut app = app();
        open_route::doc_opened(&mut app, "a.md", DocKind::Note);
        open_route::doc_opened(&mut app, "t.atb", DocKind::Table);
        let tabs = open_route::primary_tabs(&app);
        assert_eq!(
            tabs.iter().map(|t| t.view.as_str()).collect::<Vec<_>>(),
            vec!["note", "table"]
        );
        assert_eq!(tabs[0].file.as_deref(), Some("a.md"));
        assert_eq!(open_route::primary_active(&app), tabs.last().map(|t| t.id.clone()));
        // 槽内手动选择失效（集合里没有该路径）→ 回落该类型最近激活
        let tab = TabItem {
            id: "x".into(),
            view: "note".into(),
            locked: false,
            file: Some("gone.md".into()),
        };
        assert_eq!(open_route::slot_path(&app, &tab).as_deref(), Some("a.md"));
        assert!(open_route::tab_has_file(&app, &tab));
        // 取消主要面板的塌缩槽：每类型一个，优先激活项
        assert_eq!(
            open_route::collapse_slots(&app),
            vec![
                ("note".to_string(), Some("a.md".to_string())),
                ("table".to_string(), Some("t.atb".to_string())),
            ]
        );
    }

    #[test]
    fn closed_doc_leaves_slot_empty() {
        let mut app = app();
        open_route::doc_opened(&mut app, "a.md", DocKind::Note);
        open_route::doc_closed(&mut app, &DocKind::Note);
        let tab = TabItem { id: "x".into(), view: "note".into(), locked: false, file: None };
        assert_eq!(open_route::slot_path(&app, &tab), None);
        assert!(!open_route::tab_has_file(&app, &tab));
    }

    /// 两面板布局：p1 = 工具视图，p2 = 笔记槽（槽内文件走集合回落）；无主面板。
    pub(crate) fn two_panel_layout(app: &mut App) -> (String, String) {
        let files = atelyx_core::layout::create_tab("files");
        let note = atelyx_core::layout::create_tab("note");
        let tree = layout::LayoutNode::Split {
            id: "s1".into(),
            direction: "horizontal".into(),
            children: vec![
                layout::LayoutNode::Panel {
                    id: "p1".into(),
                    tabs: vec![files.clone()],
                    active_tab_id: Some(files.id),
                },
                layout::LayoutNode::Panel {
                    id: "p2".into(),
                    tabs: vec![note.clone()],
                    active_tab_id: Some(note.id),
                },
            ],
            sizes: vec![50.0, 50.0],
        };
        let idx = app
            .ui
            .active_scene_id
            .as_ref()
            .and_then(|id| app.ui.scenes.iter().position(|s| &s.id == id))
            .unwrap_or(0);
        app.ui.active_scene_id = Some(app.ui.scenes[idx].id.clone());
        let layout_id = app.ui.scenes[idx].layouts[0].id.clone();
        app.ui.scenes[idx].layouts[0].tree = tree;
        // 环境里的 ui-state 可能带主面板：这里显式清掉，测试的布局身份不取决于本机状态
        app.ui.scenes[idx].layouts[0].primary_panel_id = None;
        app.ui.scenes[idx].active_layout_id = Some(layout_id.clone());
        app.ui.active_layout_id = Some(layout_id);
        ("p1".into(), "p2".into())
    }

    /// 把激活布局的文档槽面板设为主面板（同类多实例只在这种布局成立）。
    pub(crate) fn primary_layout(app: &mut App) -> String {
        let (_, p2) = two_panel_layout(app);
        let _ = app.make_primary_panel(&p2);
        p2
    }

    #[test]
    fn doc_opened_clears_manual_slot_choice() {
        let mut app = app();
        let (_, p2) = two_panel_layout(&mut app);
        let tab_id = layout::find_panel(&layout::active_layout(&app.ui).tree, &p2).unwrap()[0].id.clone();
        assert!(layout::set_tab_file(&mut app.ui, &p2, &tab_id, "a.md"));
        open_route::doc_opened(&mut app, "b.md", DocKind::Note);
        let tab = layout::find_panel(&layout::active_layout(&app.ui).tree, &p2).unwrap()[0].clone();
        assert_eq!(tab.file, None, "打开新文件后槽的手动选择作废，槽随集合切到新文件");
        assert_eq!(open_route::tab_label(&app, &tab), "b");
    }

    #[test]
    fn primary_set_activates_migrated_slot() {
        let mut app = app();
        let (_, p2) = two_panel_layout(&mut app);
        // 无主面板布局只有一份笔记：槽的手动选择与活动会话同源
        open_route::doc_opened(&mut app, "a.md", DocKind::Note);
        app.ui.last_note_file = Some("a.md".into());
        app.note_text = "A".into();
        app.note_base = "A".into();
        let tab_id = layout::find_panel(&layout::active_layout(&app.ui).tree, &p2).unwrap()[0].id.clone();
        assert!(layout::set_tab_file(&mut app.ui, &p2, &tab_id, "a.md"));

        let _ = app.make_primary_panel(&p2);
        assert_eq!(layout::primary_panel_of_active(&app.ui), Some(p2.as_str()));
        assert_eq!(app.ui.last_note_file.as_deref(), Some("a.md"), "迁入的槽成为激活项");
        assert_eq!(app.note_text, "A", "会话随激活项换入（投影标签与内容同源）");
        assert_eq!(
            open_route::primary_active(&app).as_deref(),
            app.open_files.find_by_path("a.md").map(|d| d.id.as_str())
        );
    }

    #[test]
    fn make_and_unset_primary_migrates_slots_into_collection() {
        let mut app = app();
        let (p1, p2) = two_panel_layout(&mut app);
        open_route::doc_opened(&mut app, "a.md", DocKind::Note);
        // 工具视图面板不能设为主要面板（提示拒绝，模型不动）
        let _ = app.make_primary_panel(&p1);
        assert_eq!(layout::primary_panel_of_active(&app.ui), None);
        // 文档槽面板可设：槽迁入集合，模型里标签清空
        let _ = app.make_primary_panel(&p2);
        assert_eq!(layout::primary_panel_of_active(&app.ui), Some(p2.as_str()));
        let tabs = open_route::primary_tabs(&app);
        assert_eq!(tabs.len(), 1, "槽里的笔记迁入集合");
        assert_eq!(tabs[0].file.as_deref(), Some("a.md"));
        assert!(layout::find_panel(&layout::active_layout(&app.ui).tree, &p2).unwrap().is_empty());
        // 取消：按集合塌缩回类型槽
        let _ = app.unset_primary_panel(&p2);
        assert_eq!(layout::primary_panel_of_active(&app.ui), None);
        let panel = layout::find_panel(&layout::active_layout(&app.ui).tree, &p2).unwrap();
        assert_eq!(panel.iter().map(|t| t.view.as_str()).collect::<Vec<_>>(), vec!["note"]);
        assert_eq!(panel[0].file.as_deref(), Some("a.md"));
    }
}

#[cfg(test)]
mod doc_multi_tests {
    use super::*;
    use super::open_route_tests::{primary_layout, two_panel_layout};
    use atelyx_core::vault::{CanvasFile, TableFile};

    fn app() -> App {
        App::boot().0
    }

    fn table_file(id: &str) -> TableFile {
        TableFile {
            schema: "atelyx-table/v1".into(),
            id: id.into(),
            title: id.into(),
            fields: Vec::new(),
            rows: Vec::new(),
            created_at: 0,
            updated_at: 0,
        }
    }

    fn canvas_file(id: &str) -> CanvasFile {
        CanvasFile {
            schema: "atelyx-canvas/v1".into(),
            id: id.into(),
            title: id.into(),
            nodes: Vec::new(),
            edges: Vec::new(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn table_instances_park_and_install() {
        let mut app = app();
        let _ = primary_layout(&mut app);
        open_route::doc_opened(&mut app, "a.atb", DocKind::Table);
        app.ui.last_table_file = Some("a.atb".into());
        app.table = Some(table_view::TableSession::new("a.atb".into(), table_file("a")));
        open_route::doc_opened(&mut app, "b.atb", DocKind::Table);
        let b = app.open_files.find_by_path("b.atb").unwrap().id.clone();

        assert!(table_actions::park_table(&mut app));
        assert!(app.table.is_none(), "停放后活动槽清空");
        assert_eq!(app.tables.len(), 1);
        app.tables.insert(b.clone(), table_view::TableSession::new("b.atb".into(), table_file("b")));
        assert!(table_actions::install_table(&mut app, &b));
        assert_eq!(app.table.as_ref().map(|s| s.file.as_str()), Some("b.atb"));
        assert_eq!(app.ui.last_table_file.as_deref(), Some("b.atb"));
        assert_eq!(app.history_kind, atelyx_core::history::HistoryKind::Table);
    }

    #[test]
    fn closing_live_table_promotes_parked_sibling() {
        let mut app = app();
        let _ = primary_layout(&mut app);
        open_route::doc_opened(&mut app, "a.atb", DocKind::Table);
        app.ui.last_table_file = Some("a.atb".into());
        app.table = Some(table_view::TableSession::new("a.atb".into(), table_file("a")));
        open_route::doc_opened(&mut app, "b.atb", DocKind::Table);
        let a = app.open_files.find_by_path("a.atb").unwrap().id.clone();
        let b = app.open_files.find_by_path("b.atb").unwrap().id.clone();
        app.tables.insert(b, table_view::TableSession::new("b.atb".into(), table_file("b")));

        let _ = app.close_file_instance(&a);
        assert_eq!(app.open_files.of_kind(&DocKind::Table).len(), 1);
        assert_eq!(app.table.as_ref().map(|s| s.file.as_str()), Some("b.atb"));
        assert!(app.tables.is_empty());
    }

    #[test]
    fn canvas_instances_park_and_install() {
        let mut app = app();
        let _ = primary_layout(&mut app);
        open_route::doc_opened(&mut app, "a.atlx", DocKind::Canvas);
        app.ui.last_canvas_file = Some("a.atlx".into());
        app.canvas = Some(canvas_view::CanvasSession::new("a.atlx".into(), canvas_file("a")));
        open_route::doc_opened(&mut app, "b.atlx", DocKind::Canvas);
        let b = app.open_files.find_by_path("b.atlx").unwrap().id.clone();

        assert!(canvas_actions::park_canvas(&mut app));
        assert!(app.canvas.is_none());
        app.canvases.insert(b.clone(), canvas_view::CanvasSession::new("b.atlx".into(), canvas_file("b")));
        assert!(canvas_actions::install_canvas(&mut app, &b));
        assert_eq!(app.canvas.as_ref().map(|s| s.file.as_str()), Some("b.atlx"));
        assert_eq!(app.history_kind, atelyx_core::history::HistoryKind::Canvas);
    }

    /// 协作空间会话身份（内容面在服务端；测试只借它走空间分派）。
    fn space_app() -> App {
        let mut app = app();
        app.repo_kind = RepoKind::Space(space_actions::SpaceSession {
            client: std::sync::Arc::new(
                atelyx_core::space_client::SpaceClient::new("http://127.0.0.1:9", "t".into())
                    .expect("本地服务 HTTP 地址可构造客户端"),
            ),
            server_url: "http://127.0.0.1:9".into(),
            space_id: "s1".into(),
            name: "空间".into(),
            role: atelyx_core::space_client::SpaceRole::Editor,
        });
        app
    }

    /// 空间模式没有停放语义：换文件只替换会话，不得被「换不出」挡下。
    #[test]
    fn space_switch_replaces_live_doc_sessions() {
        let mut app = space_app();
        open_route::doc_opened(&mut app, "a.atb", DocKind::Table);
        app.ui.last_table_file = Some("a.atb".into());
        app.table = Some(table_view::TableSession::new("a.atb".into(), table_file("a")));
        open_route::doc_opened(&mut app, "a.atlx", DocKind::Canvas);
        app.ui.last_canvas_file = Some("a.atlx".into());
        app.canvas = Some(canvas_view::CanvasSession::new("a.atlx".into(), canvas_file("a")));

        let _ = table_actions::open_table(&mut app, "b.atb");
        assert_eq!(app.ui.last_table_file.as_deref(), Some("b.atb"), "表格直接换文件");
        assert!(app.table.is_none(), "载入在途期间不留旧表格会话");

        let _ = canvas_actions::open_canvas(&mut app, "b.atlx");
        assert_eq!(app.ui.last_canvas_file.as_deref(), Some("b.atlx"), "画布直接换文件");
        assert!(app.canvas.is_none(), "载入在途期间不留旧画布会话");
    }

    /// 两仓库同一行为：无主面板的布局里点同类文件都是切换（不累积、不留隐形实例）。
    #[test]
    fn no_primary_layout_switches_same_kind_in_both_repos() {
        let mut local = app();
        let _ = two_panel_layout(&mut local);
        open_route::doc_opened(&mut local, "a.md", DocKind::Note);
        open_route::doc_opened(&mut local, "b.md", DocKind::Note);
        let mut space = space_app();
        let _ = two_panel_layout(&mut space);
        open_route::doc_opened(&mut space, "a.md", DocKind::Note);
        open_route::doc_opened(&mut space, "b.md", DocKind::Note);
        for (repo, app) in [("本地仓库", &local), ("协作空间", &space)] {
            let notes = app.open_files.of_kind(&DocKind::Note);
            assert_eq!(notes.len(), 1, "{repo}：无主面板布局同类再打开是切换");
            assert_eq!(notes[0].path, "b.md", "{repo}：槽停在最后打开的文件");
            assert_eq!(app.open_files.active_id(), Some(notes[0].id.as_str()), "{repo}：激活项跟随");
        }
    }

    /// 本地仓库在途回执未归时仍拒绝换出：回执按活动会话结算，搬走会丢在途键。
    #[test]
    fn local_switch_refused_while_save_inflight() {
        let mut app = app();
        open_route::doc_opened(&mut app, "a.atb", DocKind::Table);
        app.ui.last_table_file = Some("a.atb".into());
        let mut session = table_view::TableSession::new("a.atb".into(), table_file("a"));
        let gen = app.epoch();
        assert_eq!(
            session.save_inflight.begin(gen, "a.atb", false),
            table_view::SaveAdmission::Start
        );
        app.table = Some(session);

        let _ = table_actions::open_table(&mut app, "b.atb");
        assert_eq!(app.ui.last_table_file.as_deref(), Some("a.atb"), "在途未归拒绝切换");
        assert!(app.table.is_some(), "活动会话不被覆盖");
    }
}

#[cfg(test)]
mod note_session_tests {
    use super::*;
    use super::open_route_tests::{primary_layout, two_panel_layout};

    fn app() -> App {
        App::boot().0
    }

    /// 模拟一次已完成的打开：集合登记 + 活动字段落位。
    fn open_note(app: &mut App, path: &str, text: &str) {
        open_route::doc_opened(app, path, DocKind::Note);
        app.ui.last_note_file = Some(path.to_string());
        app.note_text = text.to_string();
        app.note_base = text.to_string();
    }

    #[test]
    fn parked_note_keeps_text_dirty_and_mode() {
        let mut app = app();
        open_note(&mut app, "a.md", "A");
        app.dirty = true;
        app.note_mode = NoteMode::Edit;
        assert!(app.park_active_note());
        let id = app.open_files.find_by_path("a.md").unwrap().id.clone();
        assert!(app.notes.contains_key(&id), "切走的笔记整份停放");
        assert!(app.note_text.is_empty(), "活动字段已清空");
        assert!(!app.dirty);
        let session = app.notes.remove(&id).unwrap();
        session.install(&mut app);
        assert_eq!(app.note_text, "A");
        assert!(app.dirty);
        assert_eq!(app.note_mode, NoteMode::Edit);
        assert!(app.autosave_deadline.is_some(), "脏会话装回即重排防抖");
    }

    #[test]
    fn closing_parked_note_leaves_active_one() {
        let mut app = app();
        let _ = primary_layout(&mut app);
        open_note(&mut app, "a.md", "A");
        assert!(app.park_active_note());
        open_note(&mut app, "b.md", "B");
        let a = app.open_files.find_by_path("a.md").unwrap().id.clone();
        let _ = app.close_file_instance(&a);
        assert_eq!(app.open_files.of_kind(&DocKind::Note).len(), 1);
        assert_eq!(app.ui.last_note_file.as_deref(), Some("b.md"));
        assert_eq!(app.note_text, "B");
        assert!(app.notes.is_empty());
    }

    #[test]
    fn closing_active_note_promotes_remaining() {
        let mut app = app();
        let _ = primary_layout(&mut app);
        open_note(&mut app, "a.md", "A");
        assert!(app.park_active_note());
        open_note(&mut app, "b.md", "B");
        let b = app.open_files.find_by_path("b.md").unwrap().id.clone();
        let _ = app.close_file_instance(&b);
        assert_eq!(app.open_files.of_kind(&DocKind::Note).len(), 1);
        assert_eq!(app.ui.last_note_file.as_deref(), Some("a.md"), "关掉活动笔记后换入剩下的最近激活项");
        assert_eq!(app.note_text, "A");
        assert!(app.notes.is_empty());
    }

    #[test]
    fn reopening_parked_note_installs_session_instead_of_reloading() {
        let mut app = app();
        let _ = primary_layout(&mut app);
        open_note(&mut app, "a.md", "A");
        assert!(app.park_active_note());
        open_note(&mut app, "b.md", "B");
        // 从文件树再打开已停放的 a.md：走激活通道装回，不重新读盘
        let _ = app.open_file("a.md");
        assert_eq!(app.ui.last_note_file.as_deref(), Some("a.md"));
        assert_eq!(app.note_text, "A");
        let parked_id = app.open_files.find_by_path("b.md").unwrap().id.clone();
        assert_eq!(app.notes.len(), 1, "换出的 b 会话整份停放");
        assert!(app.notes.contains_key(&parked_id));
        assert_eq!(app.open_files.of_kind(&DocKind::Note).len(), 2);
    }

    #[test]
    fn deleting_active_note_promotes_parked_sibling() {
        let mut app = app();
        let _ = primary_layout(&mut app);
        open_note(&mut app, "a.md", "A");
        assert!(app.park_active_note());
        open_note(&mut app, "b.md", "B");
        let _ = app.apply_follow(&FollowUp::Deleted { rel: "b.md".into(), is_dir: false });
        assert_eq!(app.ui.last_note_file.as_deref(), Some("a.md"), "活动项被删后换入剩下的打开项");
        assert_eq!(app.note_text, "A");
        assert_eq!(app.open_files.of_kind(&DocKind::Note).len(), 1);
    }

    #[test]
    fn projection_reorder_moves_item_to_strip_slot() {
        let mut app = app();
        let a = app.open_files.open("a.md", DocKind::Note);
        app.open_files.open("b.atb", DocKind::Table);
        let c = app.open_files.open("c.atlx", DocKind::Canvas);
        // 拖到标签条最前 / 原位两侧 / 中间 / 末尾
        let _ = app.reorder_projection(&c, 0);
        assert_eq!(paths(&app), vec!["c.atlx", "a.md", "b.atb"]);
        let _ = app.reorder_projection(&c, 1);
        assert_eq!(paths(&app), vec!["c.atlx", "a.md", "b.atb"], "落回自己右侧原位不动");
        let _ = app.reorder_projection(&c, 2);
        assert_eq!(paths(&app), vec!["a.md", "c.atlx", "b.atb"], "插到第 2 位之前");
        let _ = app.reorder_projection(&a, 3);
        assert_eq!(paths(&app), vec!["c.atlx", "b.atb", "a.md"], "拖到末尾");
        let _ = app.reorder_projection(&a, 0);
        assert_eq!(paths(&app), vec!["a.md", "c.atlx", "b.atb"]);
        let _ = a;
    }

    fn paths(app: &App) -> Vec<&str> {
        app.open_files.items().iter().map(|d| d.path.as_str()).collect()
    }

    /// 无主面板布局顺手点同类文件 = 切换；关当前文件回空态，不会顺延出已关掉的旧文件。
    #[test]
    fn closing_switched_slot_file_leaves_empty_in_no_primary_layout() {
        let mut app = app();
        let _ = two_panel_layout(&mut app);
        open_note(&mut app, "a.md", "A");
        open_note(&mut app, "b.md", "B");
        assert_eq!(app.open_files.of_kind(&DocKind::Note).len(), 1, "同类再打开即切换");
        let _ = app.close_slot_file("note");
        assert_eq!(app.ui.last_note_file, None, "关掉唯一打开的笔记回空态");
        assert!(app.open_files.of_kind(&DocKind::Note).is_empty());
    }

    #[test]
    fn slot_switch_activates_and_preserves_both_sessions() {
        let mut app = app();
        // 多实例只在主面板布局成立：先开两篇笔记，再取消主面板塌缩成类型槽
        let p2 = primary_layout(&mut app);
        open_note(&mut app, "a.md", "A");
        assert!(app.park_active_note());
        open_note(&mut app, "b.md", "B");
        let _ = app.unset_primary_panel(&p2);

        // 槽显示最近激活的 b；切到 a.md：槽记下手动选择，a 的会话装回活动字段
        let tab = layout::find_panel(&layout::active_layout(&app.ui).tree, &p2).unwrap()[0].clone();
        assert_eq!(tab.view, "note");
        assert_eq!(open_route::slot_path(&app, &tab).as_deref(), Some("b.md"));
        let _ = app.set_slot_file(&p2, &tab.id, "a.md");
        let tab = layout::find_panel(&layout::active_layout(&app.ui).tree, &p2).unwrap()[0].clone();
        assert_eq!(tab.file.as_deref(), Some("a.md"));
        assert_eq!(app.ui.last_note_file.as_deref(), Some("a.md"));
        assert_eq!(app.note_text, "A");

        // 槽 ×：关 a 后顺延回 b
        let _ = app.close_slot_file("note");
        assert_eq!(app.open_files.of_kind(&DocKind::Note).len(), 1);
        assert_eq!(app.ui.last_note_file.as_deref(), Some("b.md"));
        assert_eq!(app.note_text, "B");
    }
}
