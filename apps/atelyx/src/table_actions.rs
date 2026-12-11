//! 表格消息处理：交互状态机（按压/拖拽/框选/手势）、编辑会话与撤销、剪贴板 TSV、
//! 图片管线（选图入库 / 句柄缓存 / 灯箱下载）、xlsx 导出与防抖保存链。
//! 模型变更一律经 `table_ops` 纯函数 + `TableSession::touch()`；落盘与磁盘真源
//! 按补丁合并（只写变化实体，外部改动未触及的行/字段不被冲掉）。

use std::time::Instant;

use iced::Task;
use iced::{Point, Rectangle, Size};

use crate::table_view as tv;
use crate::{space_actions, App, ImageLoadBatch, Message, RepoKind};
use atelyx_core::ai::doc_edit::DocModel;
use atelyx_core::image_thumb;
use atelyx_core::table_ops as ops;
use atelyx_core::vault;
use atelyx_core::vault::TableFile;

use iced::widget::text_editor;

use crate::ui::notify::Level as NoticeLevel;
use crate::ui::i18n;

/// 选区变更广播：无订阅者时不做差分（载荷要克隆路径与协作者名单）。
/// 调用点在壳的 update 收口，每条消息处理后比较一次（本地操作、协作远端变化、远端超时剔除、
/// 开合切换表格都经这里）；内容不变、只有选区移动也发。
pub(crate) fn broadcast_selection(app: &mut App) {
    if app.table.is_none() && app.table_selection_event.is_none() {
        return;
    }
    if !app.plugins.wants_table_selection_events() {
        return;
    }
    let current = match app.table.as_ref() {
        Some(session) => atelyx_core::plugin_runtime::TableSelectionChangedPayload {
            path: Some(session.file.clone()),
            selection: session.view.selection.as_ref().map(atelyx_core::plugin_runtime::table::selection_of),
            remote_selections: app
                .table_collab
                .as_ref()
                .map(|collab| {
                    collab
                        .remote()
                        .iter()
                        .map(|remote| atelyx_core::plugin_runtime::TableRemoteSelection {
                            name: remote.name.clone(),
                            color: remote.color_hex.clone(),
                            selection: atelyx_core::plugin_runtime::table::selection_of(&remote.selection),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        },
        None => atelyx_core::plugin_runtime::TableSelectionChangedPayload::default(),
    };
    if app.table_selection_event.as_ref() == Some(&current) {
        return;
    }
    app.plugins.on_table_selection_changed(current.clone());
    app.table_selection_event = Some(current);
}

pub fn on_msg(app: &mut App, msg: tv::TableMsg) -> Task<Message> {
    // 布局缓存缺失只可能来自重建 / 拖拽换出窗口内的 panic：消息入口就地重建，恢复实测口径
    if let Some(s) = app.table.as_mut() {
        if s.view.layout.is_none() {
            s.rebuild_layout();
        }
    }
    let task = dispatch(app, msg);
    // 选区可能已变（点选 / 拖选 / 键盘 / 行头列头 / 回滚清空）：全部消息的唯一收口
    space_actions::table_collab_sync(app);
    // 自动生成队列在消息收口统一续跑（新增行 / 引用列变化只登记，不在这里直接发请求）
    task.chain(crate::table_ai::drain_auto(app))
}

fn dispatch(app: &mut App, msg: tv::TableMsg) -> Task<Message> {
    if let tv::TableMsg::Menu(inner) = msg {
        // 菜单条目来源：先关弹层再执行。菜单按压非画布按压，同批全局 Press 会按失焦处理——
        // 置 press_seen 抵消（表格保持聚焦），并回置 focused 供 table_active 守卫通过：
        // 异步二段动作（粘贴回执 / 剪切后清空）晚于本批到达，瞬时聚焦不够用
        app.dismiss_popup();
        if let Some(s) = app.table.as_mut() {
            s.view.focused = true;
            s.view.press_seen = true;
        }
        return on_msg_open(app, *inner);
    }
    // 键盘来源的消息在弹层 / 模态浮层（灯箱、SRT 字幕弹窗）打开时一律不接：
    // 前者自管输入，后者的遮罩挡住了鼠标但键盘事件仍会广播到这里；表中各分支为键盘唯一入口，
    // 画布 / 菜单 / 回执来源不受限
    let modal_open = app.table.as_ref().is_some_and(|t| {
        t.view.lightbox.is_some() || t.view.srt_export.is_some() || t.view.srt_import.is_some()
    });
    if app.popup.is_some() || modal_open {
        match msg {
            tv::TableMsg::CharKey(_)
            | tv::TableMsg::NavKey(_)
            | tv::TableMsg::Copy
            | tv::TableMsg::Cut
            | tv::TableMsg::Paste
            | tv::TableMsg::ClearSelection
            | tv::TableMsg::SelectAll
            | tv::TableMsg::Undo
            | tv::TableMsg::Redo => return Task::none(),
            _ => {}
        }
    }
    on_msg_open(app, msg)
}

fn on_msg_open(app: &mut App, msg: tv::TableMsg) -> Task<Message> {
    match msg {
        m @ (tv::TableMsg::Loaded(..)
            | tv::TableMsg::TableSaved(..)
            | tv::TableMsg::ImageImportPick { .. }
            | tv::TableMsg::ImagesPicked { .. }
            | tv::TableMsg::ImagesWritten { .. }
            | tv::TableMsg::ImageDropFailed(..)
            | tv::TableMsg::ImageLoaded { .. }
            | tv::TableMsg::LightboxImageLoaded { .. }
            | tv::TableMsg::RetryImages
            | tv::TableMsg::LightboxRetry
            | tv::TableMsg::Downloaded(..)
            | tv::TableMsg::ExportXlsxPick
            | tv::TableMsg::ExportPathPicked(..)
            | tv::TableMsg::Exported(..)
            | tv::TableMsg::SrtExportPick
            | tv::TableMsg::SrtPathPicked(..)
            | tv::TableMsg::SrtExported(..)
            | tv::TableMsg::SrtImportPick
            | tv::TableMsg::SrtImportPathPicked(..)
            | tv::TableMsg::SrtImportRead(..)) => on_load(app, m),
        m @ (tv::TableMsg::Press { .. }
            | tv::TableMsg::PanPress { .. }
            | tv::TableMsg::PanRelease(..)
            | tv::TableMsg::Context { .. }
            | tv::TableMsg::Move { .. }
            | tv::TableMsg::Viewport { .. }
            | tv::TableMsg::Release(..)
            | tv::TableMsg::Wheel { .. }
            | tv::TableMsg::ShowStyleBar
            | tv::TableMsg::NavKey(..)
            | tv::TableMsg::ClearSelection
            | tv::TableMsg::SelectAll
            | tv::TableMsg::ShowBar { .. }
            | tv::TableMsg::LightboxClose
            | tv::TableMsg::LightboxNav(..)
            | tv::TableMsg::LightboxZoom { .. }
            | tv::TableMsg::LightboxPress(..)
            | tv::TableMsg::LightboxPan { .. }
            | tv::TableMsg::Copied(..)
            | tv::TableMsg::CutVerified { .. }
            | tv::TableMsg::RetrySave(..)
            | tv::TableMsg::OpenLightboxMenu(..)
            | tv::TableMsg::OpenViewMenu(..)
            | tv::TableMsg::SetView(..)
            | tv::TableMsg::OpenMoreMenu(..)
            | tv::TableMsg::OpenFontMenu(..)
            | tv::TableMsg::OpenSizeMenu(..)
            | tv::TableMsg::OpenColorMenu { .. }
            | tv::TableMsg::SrtDialogOpen
            | tv::TableMsg::SrtDialogClose
            | tv::TableMsg::SrtPickTextField(..)
            | tv::TableMsg::SrtPickDurationField(..)
            | tv::TableMsg::SrtOffsetInput(..)
            | tv::TableMsg::SrtImportClose
            | tv::TableMsg::SrtImportPickTextField(..)
            | tv::TableMsg::SrtImportPickDurationField(..)
            | tv::TableMsg::SrtImportToggleClear(..)
            | tv::TableMsg::SrtImportConfirm
            | tv::TableMsg::Noop) => on_gesture(app, m),
        m @ (tv::TableMsg::Edited(..)
            | tv::TableMsg::CommitEnter
            | tv::TableMsg::CancelEdit
            | tv::TableMsg::CharKey(..)
            | tv::TableMsg::Copy
            | tv::TableMsg::Cut
            | tv::TableMsg::Paste
            | tv::TableMsg::PasteText(..)
            | tv::TableMsg::Undo
            | tv::TableMsg::Redo
            | tv::TableMsg::StyleToggle(..)
            | tv::TableMsg::SetFont(..)
            | tv::TableMsg::SetSize(..)
            | tv::TableMsg::SetColor { .. }
            | tv::TableMsg::ClearFormat
            | tv::TableMsg::SelectOption { .. }
            | tv::TableMsg::PopupDraft(..)) => on_edit(app, m),
        m @ (tv::TableMsg::DuplicateRow(..)
            | tv::TableMsg::InsertRow { .. }
            | tv::TableMsg::MoveRow { .. }
            | tv::TableMsg::DeleteRows(..)
            | tv::TableMsg::AddField { .. }
            | tv::TableMsg::InsertField { .. }
            | tv::TableMsg::DeleteField(..)
            | tv::TableMsg::RenameField { .. }
            | tv::TableMsg::RetypeField { .. }
            | tv::TableMsg::OptionsAdd { .. }
            | tv::TableMsg::OptionsRemove { .. }
            | tv::TableMsg::ColumnAutoWidth(..)
            | tv::TableMsg::RowHeightAuto(..)
            | tv::TableMsg::SetCalc { .. }) => on_structure(app, m),
        m @ (tv::TableMsg::AiStart { .. }
            | tv::TableMsg::AiStartRows { .. }
            | tv::TableMsg::AiStop
            | tv::TableMsg::AiOpenConfig { .. }
            | tv::TableMsg::AiCreateField { .. }
            | tv::TableMsg::AiCellDone { .. }
            | tv::TableMsg::AiSystemReady { .. }
            | tv::TableMsg::AiDraftSystemMode(..)
            | tv::TableMsg::AiDraftSystemEdited(..)
            | tv::TableMsg::AiDraftInput(..)
            | tv::TableMsg::AiDraftNote(..)
            | tv::TableMsg::AiDraftAutoNew(..)
            | tv::TableMsg::AiDraftAutoSource(..)
            | tv::TableMsg::AiDraftInsert(..)
            | tv::TableMsg::AiDraftToggleFields
            | tv::TableMsg::AiDraftModelPick { .. }
            | tv::TableMsg::AiDraftToggleModels
            | tv::TableMsg::AiSaveConfig) => on_ai(app, m),
        m @ (tv::TableMsg::PluginSetCell { .. }
            | tv::TableMsg::PluginAddRow { .. }
            | tv::TableMsg::PluginRemoveRow { .. }
            | tv::TableMsg::PluginSelectRow { .. }
            | tv::TableMsg::PluginSetCellImage { .. }) => on_plugin(app, m),
        // Menu 已由 dispatch 入口解包（构造点只包 Copy/Cut/Paste），这里列出来只为保住穷尽性检查
        tv::TableMsg::Menu(_) => Task::none(),
    }
}

fn on_load(app: &mut App, msg: tv::TableMsg) -> Task<Message> {
    match msg {
        tv::TableMsg::Loaded(gen, file, result) => on_loaded(app, gen, file, result),
        tv::TableMsg::TableSaved(gen, file, reason, result, frozen) => {
            on_saved(app, gen, file, matches!(reason, tv::SaveReason::Flush), result, frozen)
        }
        tv::TableMsg::ImageImportPick { row_id, field_id } => pick_images(row_id, field_id),
        tv::TableMsg::ImagesPicked { row_id, field_id, files } => import_images(app, row_id, field_id, files),
        tv::TableMsg::ImagesWritten { row_id, field_id, rels, failed } => {
            if failed > 0 {
                app.notify(NoticeLevel::Warning, i18n::fmt("有 {failed} 张图片写入失败", &[("failed", &failed.to_string())]));
            }
            if rels.is_empty() {
                return Task::none();
            }
            mutate_table(app, |s| {
                let Some(row) = s.data.rows.iter_mut().find(|r| r.id == row_id) else {
                    return false;
                };
                // 旧形态（string[]/标量）不携带 display，一律换新对象；对象形态保留 display
                let mut value = match row.values.get(&field_id) {
                    Some(v) if v.is_object() => v.clone(),
                    _ => serde_json::json!({ "images": [] }),
                };
                let mut images: Vec<serde_json::Value> = value
                    .get("images")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                images.extend(rels.iter().map(|r| serde_json::Value::String(r.clone())));
                value["images"] = serde_json::Value::Array(images);
                row.values.insert(field_id, value);
                true
            });
            Task::none()
        }
        tv::TableMsg::ImageDropFailed(reason) => {
            app.notify(NoticeLevel::Warning, i18n::fmt("图片未添加：{reason}", &[("reason", &reason.to_string())]));
            Task::none()
        }
        tv::TableMsg::ImageLoaded { rel, fp, result } => {
            let Some(s) = app.table.as_mut() else { return Task::none() };
            s.view.image_inflight.remove(&rel);
            match result {
                Ok(loaded) => {
                    // 同一路径换了新字节：旧缩略图的常驻登记作废（新句柄另行登记）
                    s.view.pins.borrow_mut().unpin(&rel);
                    s.view.images.insert(rel.clone(), tv::CachedImage::new(fp, loaded));
                    s.view.image_failed.remove(&rel);
                    Task::none()
                }
                Err(_) => {
                    s.view.image_failed.insert(rel, Instant::now());
                    retry_after(tv::IMAGE_RETRY_INTERVAL, tv::TableMsg::RetryImages)
                }
            }
        }
        tv::TableMsg::LightboxImageLoaded { rel, result } => {
            let Some(s) = app.table.as_mut() else { return Task::none() };
            // 用户已翻页 / 关灯箱：旧图回执作废（同一 rel 才落地）
            let current = s.view.lightbox.as_ref().and_then(|lb| tv::lightbox_rel(s, lb));
            if current.as_deref() != Some(rel.as_str()) {
                return Task::none();
            }
            let Some(lb) = s.view.lightbox.as_mut() else { return Task::none() };
            match result {
                Ok(bytes) => {
                    lb.original = Some(iced::widget::image::Handle::from_bytes(bytes));
                    lb.original_rel = Some(rel);
                    lb.original_error = None;
                    Task::none()
                }
                Err(e) => {
                    lb.original = None;
                    lb.original_rel = Some(rel);
                    lb.original_error = Some(e);
                    lb.original_attempts = lb.original_attempts.saturating_add(1);
                    match lb.original_retry_delay() {
                        Some(delay) => retry_after(delay, tv::TableMsg::LightboxRetry),
                        // 用尽即停：缩略图仍在屏上，不再对同一张图无限重试
                        None => Task::none(),
                    }
                }
            }
        }
        tv::TableMsg::RetryImages => retry_failed_images(app).unwrap_or_default(),
        tv::TableMsg::LightboxRetry => retry_lightbox_original(app),
        tv::TableMsg::Downloaded(result) => {
            match result {
                Ok(path) => app.notify(NoticeLevel::Success, format!("已保存到 {}", path.display())),
                Err(e) => app.notify(NoticeLevel::Error, e),
            }
            Task::none()
        }
        tv::TableMsg::ExportXlsxPick => {
            app.dismiss_popup();
            // 导出默认名取文件名主名：文件名是唯一真源，会话内嵌标题可能落后于改名
            let title = app
                .table
                .as_ref()
                .map(|s| crate::layout_view::file_label(&s.file))
                .unwrap_or_default();
            Task::perform(
                async move {
                    rfd::AsyncFileDialog::new()
                        .add_filter("Excel 工作簿", &["xlsx"])
                        .set_file_name(format!("{title}.xlsx"))
                        .save_file()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                |path| Message::Table(tv::TableMsg::ExportPathPicked(path)),
            )
        }
        tv::TableMsg::ExportPathPicked(path) => export_xlsx(app, path),
        tv::TableMsg::Exported(result) => {
            match result {
                Ok(0) => app.notify(NoticeLevel::Success, i18n::t("已导出 xlsx")),
                Ok(n) => app.notify(
                    NoticeLevel::Warning,
                    if matches!(app.repo_kind, crate::RepoKind::Space(_)) {
                        i18n::fmt("已导出 xlsx（{n} 张图片附件在服务端，未嵌入）", &[("n", &n.to_string())])
                    } else {
                        i18n::fmt("已导出 xlsx（{n} 张图片无法嵌入）", &[("n", &n.to_string())])
                    },
                ),
                Err(e) => app.notify(NoticeLevel::Error, e),
            }
            Task::none()
        }
        tv::TableMsg::SrtExportPick => {
            let Some(s) = app.table.as_ref() else { return Task::none() };
            // 默认名同 xlsx：取文件名主名（文件名是唯一真源）
            let title = crate::layout_view::file_label(&s.file);
            Task::perform(
                async move {
                    rfd::AsyncFileDialog::new()
                        .add_filter("SRT 字幕", &["srt"])
                        .set_file_name(format!("{title}.srt"))
                        .save_file()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                |path| Message::Table(tv::TableMsg::SrtPathPicked(path)),
            )
        }
        tv::TableMsg::SrtPathPicked(path) => export_srt(app, path),
        tv::TableMsg::SrtExported(result) => {
            match result {
                Ok(out) => {
                    let (level, text) = if out.skipped == 0 {
                        (
                            NoticeLevel::Success,
                            i18n::fmt("已导出 {n} 条字幕", &[("n", &out.cues.to_string())]),
                        )
                    } else {
                        (
                            NoticeLevel::Warning,
                            i18n::fmt(
                                "已导出 {n} 条字幕（跳过 {m} 行有文案无时长）",
                                &[("n", &out.cues.to_string()), ("m", &out.skipped.to_string())],
                            ),
                        )
                    };
                    app.notify(level, text);
                    if let Some(s) = app.table.as_mut() {
                        s.view.srt_export = None;
                    }
                }
                Err(e) => app.notify(NoticeLevel::Error, e),
            }
            Task::none()
        }
        tv::TableMsg::SrtImportPick => Task::perform(
            async move {
                rfd::AsyncFileDialog::new()
                    .add_filter("SRT 字幕", &["srt"])
                    .pick_file()
                    .await
                    .map(|h| h.path().to_path_buf())
            },
            |path| Message::Table(tv::TableMsg::SrtImportPathPicked(path)),
        ),
        tv::TableMsg::SrtImportPathPicked(path) => {
            let Some(path) = path else { return Task::none() };
            Task::perform(
                async move {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.display().to_string());
                    let bytes = tokio::fs::read(&path)
                        .await
                        .map_err(|e| i18n::fmt("读取失败：{e}", &[("e", &e.to_string())]))?;
                    let raw = String::from_utf8(bytes)
                        .map_err(|_| i18n::t("字幕文件不是 UTF-8 编码，请转存后重试").to_string())?;
                    atelyx_core::table_srt::parse_srt(&raw).map(|parsed| (name, parsed))
                },
                |r| Message::Table(tv::TableMsg::SrtImportRead(r)),
            )
        }
        tv::TableMsg::SrtImportRead(result) => {
            match result {
                Ok((name, parsed)) => {
                    if let Some(s) = app.table.as_mut() {
                        let dialog = tv::SrtImportDialog::new(name, parsed, &s.data);
                        s.view.srt_import = Some(dialog);
                    }
                }
                Err(e) => app.notify(NoticeLevel::Error, e),
            }
            Task::none()
        }
        _ => Task::none(),
    }
}

fn on_gesture(app: &mut App, msg: tv::TableMsg) -> Task<Message> {
    match msg {
        tv::TableMsg::Press { window, pos, size, origin } => on_press(app, window, pos, size, origin),
        tv::TableMsg::PanPress { pos } => on_pan_press(app, pos),
        tv::TableMsg::PanRelease(pos) => {
            if let Some(s) = app.table.as_mut() {
                s.view.pan_drag = None;
                s.view.hover = pos;
            }
            Task::none()
        }
        tv::TableMsg::Context { window, pos, size } => on_context(app, window, pos, size),
        tv::TableMsg::Move { window, pos, size, origin } => on_move(app, window, pos, size, origin),
        tv::TableMsg::Viewport { window, size, origin } => on_viewport(app, window, size, origin),
        tv::TableMsg::Release(pos) => on_release(app, pos),
        tv::TableMsg::Wheel { delta_y, delta_x } => on_wheel(app, delta_y, delta_x),
        tv::TableMsg::ShowStyleBar => {
            app.dismiss_popup();
            if let Some(s) = app.table.as_mut() {
                if s.view.editing.is_none() && s.view.selection.is_some() {
                    s.view.bar_shown = true;
                }
            }
            Task::none()
        }
        tv::TableMsg::NavKey(dir) => on_nav_key(app, dir),
        tv::TableMsg::ClearSelection => on_clear_selection(app),
        tv::TableMsg::SelectAll => {
            if let Some(s) = app.table.as_mut() {
                if table_active(s) {
                    s.view.selection = Some(ops::TableSelection::All);
                }
            }
            Task::none()
        }
        tv::TableMsg::ShowBar { row_id, field_id } => {
            if let Some(s) = app.table.as_mut() {
                let selected = matches!(
                    &s.view.selection,
                    Some(ops::TableSelection::Cell { row_id: r, field_id: f }) if *r == row_id && *f == field_id
                );
                if table_active(s) && selected {
                    s.view.bar_shown = true;
                }
            }
            Task::none()
        }
        tv::TableMsg::LightboxClose => {
            if let Some(s) = app.table.as_mut() {
                s.view.lightbox = None;
            }
            Task::none()
        }
        tv::TableMsg::LightboxNav(delta) => {
            {
                let Some(s) = app.table.as_mut() else { return Task::none() };
                let Some(lb) = s.view.lightbox.as_mut() else { return Task::none() };
                let count = s
                    .data
                    .rows
                    .iter()
                    .find(|r| r.id == lb.row_id)
                    .and_then(|r| r.values.get(&lb.field_id))
                    .map(|v| ops::image_entries(v).len())
                    .unwrap_or(0);
                if count == 0 {
                    return Task::none();
                }
                lb.index = (lb.index as i32 + delta).rem_euclid(count as i32) as usize;
                lb.reset_view();
                lb.original = None;
                lb.original_rel = None;
                lb.original_error = None;
                lb.reset_original_attempts();
            }
            load_lightbox_original(app)
        }
        tv::TableMsg::LightboxZoom { pos, view, delta_y } => on_lightbox_zoom(app, pos, view, delta_y),
        tv::TableMsg::LightboxPress(pos) => on_lightbox_press(app, pos),
        tv::TableMsg::LightboxPan { pos, view } => on_lightbox_pan(app, pos, view),
        tv::TableMsg::CutVerified { landed, selection } => on_cut_verified(app, landed, selection),
        tv::TableMsg::RetrySave(gen, file) => on_retry_save(app, gen, &file),
        tv::TableMsg::Copied(result) => {
            match result {
                Ok(()) => app.notify(NoticeLevel::Success, i18n::t("已复制图片到剪贴板")),
                Err(e) => app.notify(NoticeLevel::Error, e),
            }
            Task::none()
        }
        tv::TableMsg::OpenLightboxMenu(window) => {
            open_table_popup(app, window, crate::layout_view::PopupState::LightboxMenu { preview: false }, None);
            Task::none()
        }
        tv::TableMsg::OpenViewMenu(window) => {
            open_table_popup(app, window, crate::layout_view::PopupState::TableViewMenu, None);
            Task::none()
        }
        tv::TableMsg::SetView(kind) => {
            if let Some(session) = app.table.as_mut() {
                session.view.active_view = kind;
            }
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::OpenMoreMenu(window) => {
            open_table_popup(app, window, crate::layout_view::PopupState::TableMoreMenu, None);
            Task::none()
        }
        tv::TableMsg::OpenFontMenu(window) => {
            app.font_picker_query.clear();
            open_table_popup(
                app,
                window,
                crate::layout_view::PopupState::FontPicker { for_table: true },
                None,
            );
            Task::none()
        }
        tv::TableMsg::OpenSizeMenu(window) => {
            open_table_popup(app, window, crate::layout_view::PopupState::TableSizeMenu, None);
            Task::none()
        }
        tv::TableMsg::OpenColorMenu { window, bg } => {
            crate::color_picker_actions::open_table(app, window, bg);
            Task::none()
        }
        tv::TableMsg::SrtDialogOpen => {
            app.dismiss_popup();
            if let Some(s) = app.table.as_mut() {
                let dialog = tv::SrtExportDialog::new(&s.data);
                s.view.srt_export = Some(dialog);
            }
            Task::none()
        }
        tv::TableMsg::SrtDialogClose => {
            if let Some(s) = app.table.as_mut() {
                s.view.srt_export = None;
            }
            Task::none()
        }
        tv::TableMsg::SrtPickTextField(id) => {
            if let Some(s) = app.table.as_mut() {
                if let Some(d) = s.view.srt_export.as_mut() {
                    d.text_field = Some(id);
                    d.refresh(&s.data);
                }
            }
            Task::none()
        }
        tv::TableMsg::SrtPickDurationField(id) => {
            if let Some(s) = app.table.as_mut() {
                if let Some(d) = s.view.srt_export.as_mut() {
                    d.duration_field = Some(id);
                    d.refresh(&s.data);
                }
            }
            Task::none()
        }
        tv::TableMsg::SrtOffsetInput(text) => {
            if let Some(s) = app.table.as_mut() {
                if let Some(d) = s.view.srt_export.as_mut() {
                    d.offset_text = text;
                    d.refresh(&s.data);
                }
            }
            Task::none()
        }
        tv::TableMsg::SrtImportClose => {
            if let Some(s) = app.table.as_mut() {
                s.view.srt_import = None;
            }
            Task::none()
        }
        tv::TableMsg::SrtImportPickTextField(id) => {
            if let Some(s) = app.table.as_mut() {
                if let Some(d) = s.view.srt_import.as_mut() {
                    d.text_field = Some(id);
                }
            }
            Task::none()
        }
        tv::TableMsg::SrtImportPickDurationField(id) => {
            if let Some(s) = app.table.as_mut() {
                if let Some(d) = s.view.srt_import.as_mut() {
                    d.duration_field = Some(id);
                }
            }
            Task::none()
        }
        tv::TableMsg::SrtImportToggleClear(clear) => {
            if let Some(s) = app.table.as_mut() {
                if let Some(d) = s.view.srt_import.as_mut() {
                    d.clear_rows = clear;
                }
            }
            Task::none()
        }
        tv::TableMsg::SrtImportConfirm => import_srt(app),
        tv::TableMsg::Noop => Task::none(),
        _ => Task::none(),
    }
}

/// 单选格改值（弹层条目）：行已失效 = 无变更，不留空撤销步。
fn select_option(
    s: &mut tv::TableSession,
    row_id: &str,
    field_id: &str,
    value: Option<String>,
) -> bool {
    mutate_session(s, |s| {
        let Some(row) = s.data.rows.iter_mut().find(|r| r.id == row_id) else { return false };
        ops::set_cell_value(row, field_id, value.map(serde_json::Value::String))
    })
}

fn on_edit(app: &mut App, msg: tv::TableMsg) -> Task<Message> {
    match msg {
        tv::TableMsg::Edited(action) => {
            let Some(s) = app.table.as_mut() else { return Task::none() };
            let mut live = None;
            {
                let Some(edit) = s.view.editing.as_mut() else { return Task::none() };
                // 仅内容编辑动作视为「已输入」（光标移动/选择不算），区分未输入与输入后删空
                let edited = action.is_edit();
                if edited {
                    edit.touched = true;
                }
                // 编辑器内按压必被 text_editor 捕获（外层观察不到），本消息即「按压在编辑器内」
                // 的确定性信号：同批全局 Press 靠 editor_inside/press_seen 放行
                if matches!(
                    action,
                    text_editor::Action::Click(_)
                        | text_editor::Action::Drag(_)
                        | text_editor::Action::SelectWord
                        | text_editor::Action::SelectLine
                ) {
                    s.view.editor_inside = true;
                    s.view.press_seen = true;
                }
                edit.content.perform(action);
                if edited {
                    live = Some((edit.row_id.clone(), edit.field_id.clone(), edit.content.text()));
                }
            }
            if let Some((row_id, field_id, draft)) = live {
                s.reflow_edit_row(&row_id, &field_id, &draft);
            }
            Task::none()
        }
        tv::TableMsg::CommitEnter => on_commit_enter(app),
        tv::TableMsg::CancelEdit => {
            cancel_edit(app);
            Task::none()
        }
        tv::TableMsg::CharKey(c) => {
            // 选区态打印字符 = 覆盖输入；仅文本类字段可编辑（image/单选各有专用交互）
            let hit = app.table.as_ref().and_then(|s| {
                if !table_active(s) {
                    return None;
                }
                let (r, ci) = selection_cell(s)?;
                let type_ok = match s.data.fields[ci].field_type.as_str() {
                    // AI 字段的已生成值可像文本一样直接改写
                    "text" | "ai" => true,
                    "number" | "duration" => c.is_ascii_digit() || matches!(c, '-' | '.' | '+'),
                    _ => false,
                };
                type_ok.then_some((r, ci))
            });
            if let Some((r, ci)) = hit {
                // 初值即用户敲下的字符：会话已属「输入」，提交必须落值
                return begin_edit_with(app, r, ci, c.to_string(), false, true);
            }
            Task::none()
        }
        tv::TableMsg::Copy => on_copy(app, false),
        tv::TableMsg::Cut => on_copy(app, true),
        tv::TableMsg::Paste => {
            iced::clipboard::read().map(|t| {
                Message::Table(tv::TableMsg::PasteText(t.unwrap_or_default()))
            })
        }
        tv::TableMsg::PasteText(text) => on_paste(app, text),
        tv::TableMsg::Undo => {
            // 只有确实会执行撤销时才取消在途批次（空栈 / 未聚焦的按键不改批次状态）
            let applies = app.table.as_ref().is_some_and(|s| {
                s.view.focused && s.view.editing.is_none() && !s.view.undo.is_empty()
            });
            if applies {
                crate::table_ai::cancel_before_undo(app);
            }
            history_step(app, false);
            Task::none()
        }
        tv::TableMsg::Redo => {
            let applies = app.table.as_ref().is_some_and(|s| {
                s.view.focused && s.view.editing.is_none() && !s.view.redo.is_empty()
            });
            if applies {
                crate::table_ai::cancel_before_undo(app);
            }
            history_step(app, true);
            Task::none()
        }
        tv::TableMsg::StyleToggle(key) => apply_style(app, style_toggle_patch(app, key)),
        tv::TableMsg::SetFont(font) => {
            // default = 清除
            let task = apply_style(
                app,
                ops::StylePatch { font: ops::KeyOp::Set(font.filter(|f| f != "default")), ..Default::default() },
            );
            app.dismiss_popup();
            task
        }
        tv::TableMsg::SetSize(size) => {
            let task = apply_style(app, ops::StylePatch { size: ops::KeyOp::Set(size), ..Default::default() });
            app.dismiss_popup();
            task
        }
        tv::TableMsg::SetColor { bg, color } => {
            let patch = if bg {
                ops::StylePatch { bg: ops::KeyOp::Set(color), ..Default::default() }
            } else {
                ops::StylePatch { color: ops::KeyOp::Set(color), ..Default::default() }
            };
            // 取色器选色后弹层保持打开（连续比较）；关闭由外点 / Esc 承担
            apply_style(app, patch)
        }
        tv::TableMsg::ClearFormat => {
            let task = apply_style(app, clear_format_patch());
            app.dismiss_popup();
            task
        }
        tv::TableMsg::SelectOption { row_id, field_id, value } => {
            let changed = app
                .table
                .as_mut()
                .is_some_and(|s| select_option(s, &row_id, &field_id, value));
            if changed {
                crate::table_ai::note_source_edit(app, &row_id, &field_id);
            }
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::PopupDraft(v) => {
            app.table_popup_draft = v;
            Task::none()
        }
        _ => Task::none(),
    }
}

fn on_structure(app: &mut App, msg: tv::TableMsg) -> Task<Message> {
    match msg {
        tv::TableMsg::DuplicateRow(row_id) => {
            mutate_table(app, |s| ops::duplicate_row(&mut s.data, &row_id, nanoid::nanoid!()));
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::InsertRow { row_id, side } => {
            let mut added = None;
            mutate_table(app, |s| {
                let Some(new_id) = ops::insert_row_near(&mut s.data, &row_id, side, nanoid::nanoid!()) else {
                    return false;
                };
                added = Some(new_id);
                true
            });
            if let Some(id) = added {
                // 新空行即操作落点：选中跟着它，插入位置一眼可见
                with_session(app, |s| s.view.selection = Some(ops::TableSelection::Row(id.clone())));
                crate::table_ai::note_new_rows(app, &[id]);
            }
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::MoveRow { row_id, delta } => {
            mutate_table(app, |s| {
                let Some(from) = s.data.rows.iter().position(|r| r.id == row_id) else { return false };
                let target = if delta < 0 { from.saturating_sub(1) } else { from + 2 };
                ops::move_row(&mut s.data, &row_id, target)
            });
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::DeleteRows(ids) => {
            // 没命中任何行不算变更：不置脏也不留撤销步（否则自动保存会为一次空操作写盘）
            mutate_table(app, |s| {
                let before = s.data.rows.len();
                ops::remove_rows(&mut s.data, &ids);
                s.data.rows.len() != before
            });
            with_session(app, |s| {
                clear_invalid_selection(s);
                clamp_scroll(s);
            });
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::AddField { name, ftype } => {
            mutate_table(app, |s| {
                let n = if name.trim().is_empty() {
                    format!("字段{}", s.data.fields.len() + 1)
                } else {
                    name.trim().to_string()
                };
                let index = s.data.fields.len();
                ops::insert_field(&mut s.data, index, nanoid::nanoid!(), &n, &ftype);
                true
            });
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::InsertField { index, name } => {
            mutate_table(app, |s| {
                let idx = index.unwrap_or(s.data.fields.len());
                let n = if name.trim().is_empty() {
                    i18n::fmt("字段{p0}", &[("p0", &(idx + 1).to_string())])
                } else {
                    name.trim().to_string()
                };
                ops::insert_field(&mut s.data, idx, nanoid::nanoid!(), &n, "text");
                true
            });
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::DeleteField(field_id) => {
            // 字段已不存在 / 只剩一个字段而删不掉，都不算变更
            mutate_table(app, |s| {
                let before = s.data.fields.len();
                ops::remove_field(&mut s.data, &field_id);
                s.data.fields.len() != before
            });
            with_session(app, |s| {
                clear_invalid_selection(s);
                clamp_scroll(s);
            });
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::RenameField { field_id, name } => {
            let mut blocked = false;
            mutate_table(app, |s| {
                if ops::rename_field(&mut s.data, &field_id, &name) {
                    return true;
                }
                blocked = s.data.fields.iter().any(|f| f.id != field_id && f.name == name.trim());
                false
            });
            if blocked {
                app.notify(NoticeLevel::Warning, i18n::t("字段名已存在，且改名会让 AI 字段的模板引用歧义"));
            }
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::RetypeField { field_id, ftype } => {
            mutate_table(app, |s| ops::retype_field(&mut s.data, &field_id, &ftype));
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::OptionsAdd { field_id, name } => {
            let name = name.trim().to_string();
            if name.is_empty() {
                return Task::none();
            }
            mutate_table(app, |s| {
                let mut options = current_options(s, &field_id);
                options.push(name);
                ops::set_field_options(&mut s.data, &field_id, options)
            });
            app.table_popup_draft.clear();
            Task::none()
        }
        tv::TableMsg::OptionsRemove { field_id, index } => {
            mutate_table(app, |s| {
                let mut options = current_options(s, &field_id);
                if index >= options.len() {
                    return false;
                }
                options.remove(index);
                ops::set_field_options(&mut s.data, &field_id, options)
            });
            Task::none()
        }
        tv::TableMsg::ColumnAutoWidth(field_id) => {
            mutate_table(app, |s| {
                let targets: Vec<String> = match field_id {
                    Some(id) => vec![id],
                    None => s.data.fields.iter().map(|f| f.id.clone()).collect(),
                };
                let mut changed = false;
                for id in targets {
                    let Some(f) = s.data.fields.iter().find(|f| f.id == id).cloned() else { continue };
                    let w = ops::column_auto_width(&f, &s.data.rows);
                    changed |= ops::set_field_width(&mut s.data, &id, Some(w));
                }
                changed
            });
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::RowHeightAuto(row_id) => {
            mutate_table(app, |s| {
                let ids: Vec<String> = match row_id {
                    Some(id) => vec![id],
                    None => s.data.rows.iter().filter(|r| r.height.is_some()).map(|r| r.id.clone()).collect(),
                };
                ops::clear_row_heights(&mut s.data, &ids)
            });
            app.dismiss_popup();
            Task::none()
        }
        tv::TableMsg::SetCalc { field_id, calc } => {
            mutate_table(app, |s| ops::set_calc_type(&mut s.data, &field_id, calc.as_deref()));
            app.dismiss_popup();
            Task::none()
        }
        _ => Task::none(),
    }
}

fn on_ai(app: &mut App, msg: tv::TableMsg) -> Task<Message> {
    match msg {
        // AI 字段：生成 / 停止 / 配置
        tv::TableMsg::AiStart { field_id, filter } => {
            app.dismiss_popup();
            crate::table_ai::start_filtered(app, &field_id, filter)
        }
        tv::TableMsg::AiStartRows { field_id, rows } => {
            app.dismiss_popup();
            crate::table_ai::start_rows(app, &field_id, rows)
        }
        tv::TableMsg::AiStop => {
            crate::table_ai::stop(app);
            Task::none()
        }
        tv::TableMsg::AiOpenConfig { window, field_id } => {
            crate::table_ai::open_config(app, window, &field_id)
        }
        tv::TableMsg::AiCreateField { window, name } => {
            let mut added = None;
            mutate_table(app, |s| {
                let label = if name.trim().is_empty() {
                    "AI 字段".to_string()
                } else {
                    name.trim().to_string()
                };
                let id = nanoid::nanoid!();
                let index = s.data.fields.len();
                ops::insert_field(&mut s.data, index, id.clone(), &label, "ai");
                added = Some(id);
                true
            });
            let Some(field_id) = added else { return Task::none() };
            app.dismiss_popup();
            crate::table_ai::open_config(app, window, &field_id)
        }
        tv::TableMsg::AiCellDone { batch, field_id, row_id, input, result } => {
            crate::table_ai::on_cell_done(app, batch, field_id, row_id, input, result)
        }
        tv::TableMsg::AiSystemReady { gen, path, result } => {
            crate::table_ai::on_system_ready(app, gen, path, result)
        }
        tv::TableMsg::AiDraftSystemMode(mode) => {
            crate::table_ai::edit_draft(app, |draft| draft.system_mode = mode);
            Task::none()
        }
        tv::TableMsg::AiDraftSystemEdited(action) => {
            crate::table_ai::edit_draft(app, |draft| draft.system_text.perform(action));
            Task::none()
        }
        tv::TableMsg::AiDraftInput(event) => {
            crate::table_ai::on_prompt_input(app, event);
            Task::none()
        }
        tv::TableMsg::AiDraftNote(path) => {
            crate::table_ai::edit_draft(app, |draft| {
                draft.note = path;
                draft.system_mode = crate::table_ai::AiSystemMode::Note;
            });
            Task::none()
        }
        tv::TableMsg::AiDraftAutoNew(on) => {
            crate::table_ai::edit_draft(app, |draft| draft.auto_new = on);
            Task::none()
        }
        tv::TableMsg::AiDraftAutoSource(on) => {
            crate::table_ai::edit_draft(app, |draft| draft.auto_source = on);
            Task::none()
        }
        tv::TableMsg::AiDraftInsert(field_id) => {
            crate::table_ai::insert_ref(app, &field_id);
            Task::none()
        }
        tv::TableMsg::AiDraftToggleFields => {
            crate::table_ai::edit_draft(app, |draft| draft.show_fields = !draft.show_fields);
            Task::none()
        }
        tv::TableMsg::AiDraftModelPick { provider_id, model } => {
            crate::table_ai::edit_draft(app, |draft| {
                draft.provider_id = provider_id;
                draft.model = model;
                draft.show_models = false;
            });
            Task::none()
        }
        tv::TableMsg::AiDraftToggleModels => {
            crate::table_ai::edit_draft(app, |draft| draft.show_models = !draft.show_models);
            Task::none()
        }
        tv::TableMsg::AiSaveConfig => crate::table_ai::save_draft(app),
        _ => Task::none(),
    }
}

fn on_plugin(app: &mut App, msg: tv::TableMsg) -> Task<Message> {
    match msg {
        // 插件表格写：与本地编辑同一出口（同撤销栈、同置脏与保存链），结果按 request_id 回填
        tv::TableMsg::PluginSetCell { request_id, row_id, field_id, value } => {
            let result = plugin_set_cell(app, &row_id, &field_id, value);
            resolve_plugin_call(app, request_id, result.map(|()| serde_json::json!({})));
            Task::none()
        }
        tv::TableMsg::PluginAddRow { request_id } => {
            let result = plugin_add_row(app);
            resolve_plugin_call(
                app,
                request_id,
                result.map(|row_id| serde_json::json!({ "rowId": row_id })),
            );
            Task::none()
        }
        tv::TableMsg::PluginRemoveRow { request_id, row_id } => {
            let result = plugin_remove_row(app, &row_id);
            resolve_plugin_call(app, request_id, result.map(|()| serde_json::json!({})));
            Task::none()
        }
        tv::TableMsg::PluginSelectRow { request_id, row_id } => {
            let result = plugin_select_row(app, &row_id);
            resolve_plugin_call(app, request_id, result.map(|()| serde_json::json!({})));
            Task::none()
        }
        tv::TableMsg::PluginSetCellImage { request_id, row_id, field_id, images, display } => {
            let result = plugin_set_cell_image(app, &row_id, &field_id, images, display);
            resolve_plugin_call(app, request_id, result.map(|()| serde_json::json!({})));
            Task::none()
        }
        _ => Task::none(),
    }
}

/// 菜单弹层（锚 = 光标；flip_y 指定则向上翻转）。内联输入草稿随弹层打开清零
/// （弹层内容以空草稿回退显示当前值）。
fn open_table_popup(
    app: &mut App,
    window: iced::window::Id,
    state: crate::layout_view::PopupState,
    flip_y: Option<f32>,
) {
    let point = app.cursors.get(&window).copied().unwrap_or(Point::ORIGIN);
    app.table_popup_draft.clear();
    app.popup = Some((
        window,
        crate::layout_view::PopupOpen { point, flip_y, state, min_width: 0.0 },
    ));
}

/// 菜单弹层（锚 = 给定窗口坐标；单元格锚定的弹层用）。
fn open_table_popup_at(
    app: &mut App,
    window: iced::window::Id,
    state: crate::layout_view::PopupState,
    point: Point,
) {
    app.table_popup_draft.clear();
    app.popup = Some((
        window,
        crate::layout_view::PopupOpen { point, flip_y: None, state, min_width: 0.0 },
    ));
}

// ===== 载入 / 保存 =====

/// 切换被在途保存挡住时给用户的提示（open_table / switch_table 共用一份）。
const SWITCH_BUSY_NOTICE: &str = "表格正在保存或刚失败，稍后再切换";

/// 打开 .atb（open_file 按扩展名分流入口）：先把活动表格换出，再登记最近表格并载入。
pub fn open_table(app: &mut App, rel: &str) -> Task<Message> {
    if app.ui.last_table_file.as_deref() != Some(rel) && !swap_out_table(app) {
        app.notify(NoticeLevel::Info, SWITCH_BUSY_NOTICE);
        return Task::none();
    }
    app.ui.last_table_file = Some(rel.to_string());
    crate::open_route::doc_opened(app, rel, atelyx_core::open_files::DocKind::Table);
    // 清掉上一表会话：载入在途期间不留旧数据（防串表写盘）
    app.table = None;
    app.history_kind = atelyx_core::history::HistoryKind::Table;
    app.schedule_persist();
    load_table(app, rel)
}

/// 换出活动表格会话：本地仓库把会话搬进停放区（在途回执未归则拒绝切换，回执不得落空）；
/// 空间模式没有停放语义，会话随载入直接替换（补丁按文件在 App 级在途表结算）。
fn swap_out_table(app: &mut App) -> bool {
    if app.table.is_none() || !matches!(app.repo_kind, RepoKind::Local) {
        return true;
    }
    park_table(app)
}

/// 把活动表格整份放进 `App.tables`（本地仓库 + 有主面板的布局多实例用）。在途有回执未归时不搬（回执按
/// 活动会话结算，搬走会留下永久在途键）；脏会话照搬，装回时重排防抖。
pub(crate) fn park_table(app: &mut App) -> bool {
    if !matches!(app.repo_kind, RepoKind::Local) {
        return false;
    }
    let Some(session) = app.table.as_ref() else { return false };
    if !session.save_inflight.is_idle() {
        return false;
    }
    let Some(id) = app.open_files.find_by_path(&session.file).map(|d| d.id.clone()) else {
        return false;
    };
    let session = app.table.take().expect("表会话刚判存在");
    app.tables.insert(id, session);
    true
}

/// 把停放区的表格装回活动会话；返回是否装上。
pub(crate) fn install_table(app: &mut App, id: &str) -> bool {
    let Some(session) = app.tables.remove(id) else { return false };
    app.ui.last_table_file = Some(session.file.clone());
    let dirty = session.dirty;
    app.table = Some(session);
    app.history_kind = atelyx_core::history::HistoryKind::Table;
    app.history.clear();
    // 表格视图面随激活项换：挂载状态归壳侧会话选择，切回来要重发差额
    crate::plugin_actions::sync_table_surfaces(app);
    if dirty {
        app.debounce_tail();
    }
    true
}

/// 表格实例换入：已显示的文件只改激活项；否则换出当前会话，再装回停放区或读盘载入。
pub(crate) fn switch_table(app: &mut App, id: &str, path: &str) -> Task<Message> {
    let already_live = app.ui.last_table_file.as_deref() == Some(path);
    if already_live {
        app.open_files.activate(id);
        app.schedule_persist();
        return Task::none();
    }
    // 换不出当前会话（在途回执未归）就拒绝：随后装回目标会覆盖掉活动会话
    if !swap_out_table(app) {
        app.notify(NoticeLevel::Info, SWITCH_BUSY_NOTICE);
        return Task::none();
    }
    if install_table(app, id) {
        app.open_files.activate(id);
        app.schedule_persist();
        return Task::none();
    }
    open_table(app, path)
}

/// 载入 .atb（spawn_blocking + 缓存；回执 gen 守卫）。空间模式走服务端读取。
pub fn load_table(app: &App, rel: &str) -> Task<Message> {
    if matches!(app.repo_kind, crate::RepoKind::Space(_)) {
        return space_actions::space_load_table(app, rel);
    }
    let gen = app.epoch();
    let state = app.vault.clone();
    let rel_owned = rel.to_string();
    Task::perform(
        async move {
            let r = {
                let rel = rel_owned.clone();
                tokio::task::spawn_blocking(move || {
                    let (root, _, _) = state.session_snapshot()?;
                    let (_, mut table) = vault::read_table_file_cached(&state, &root, &rel)?;
                    for row in &mut table.rows {
                        ops::normalize_table_row(row);
                    }
                    Ok::<TableFile, String>(table)
                })
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
            };
            Message::Table(tv::TableMsg::Loaded(gen, rel_owned, r))
        },
        |m| m,
    )
}

fn on_loaded(app: &mut App, gen: u64, file: String, result: Result<TableFile, String>) -> Task<Message> {
    if gen != app.epoch() || app.ui.last_table_file.as_deref() != Some(file.as_str()) {
        return Task::none();
    }
    match result {
        Ok(table) => {
            app.table = Some(tv::TableSession::new(file.clone(), table));
            // 内容载入成功即登记最近打开（本地与空间模式同链回执）
            crate::recent_view::record(app, &file, crate::recent_view::RecentKind::Table);
            // 空间模式在场跟随：名册与协作者据此看到本端正在编辑该表格
            if matches!(app.repo_kind, crate::RepoKind::Space(_)) {
                space_actions::send_presence(app);
            }
            app.reload_history()
        }
        Err(e) => {
            app.notify(NoticeLevel::Error, i18n::fmt("打开表格失败：{e}", &[("e", &e.to_string())]));
            Task::none()
        }
    }
}

/// 应用历史回滚快照到当前表格会话（回滚前状态入撤销栈可撤销、作废 redo、清编辑/选中态）。
/// 会话不存在或文件不匹配返回 false（调用方放弃本次回滚）。
pub fn apply_history_snapshot(app: &mut App, table: TableFile) -> bool {
    let Some(s) = app.table.as_mut() else { return false };
    if s.file != app.ui.last_table_file.clone().unwrap_or_default() {
        return false;
    }
    push_undo(s);
    s.view.redo.clear();
    s.view.editing = None;
    s.view.edit_session = None;
    s.view.selection = None;
    s.view.bar_shown = false;
    s.view.lightbox = None;
    s.data = table;
    s.dirty = true;
    s.save_error = None;
    s.version += 1;
    s.rebuild_layout();
    clamp_scroll(s);
    // 回滚清空了选区：协作者据此撤销远端高亮
    space_actions::table_collab_sync(app);
    true
}

/// 提交一次表格落盘：与磁盘真源按补丁合并（基线 diff → id 合并 → 队列原子写）。
/// 文件缺失 / 外部替换为其他实体 → 全量重建；写盘成功回 cache。冻结快照随回执
/// 消息带回（不落共享状态），供回执侧判定「落盘期间无新编辑」——并发提交互不覆盖。
pub fn submit_table_save(app: &mut App, reason: tv::SaveReason) -> Task<Message> {
    let (gen, file, baseline, frozen) = {
        let Some(s) = app.table.as_ref() else { return Task::none() };
        if !s.dirty {
            return Task::none();
        }
        // 空间模式：基线 diff → 服务端补丁仲裁（id 不符回退全量），回执走 Space 消息
        if matches!(app.repo_kind, crate::RepoKind::Space(_)) {
            return space_actions::space_submit_table_save(app, reason);
        }
        (app.epoch(), s.file.clone(), s.saved.clone(), s.data.clone())
    };
    // 仓库根先取：取不到就不登记在途（登记了却发不出任务，该文件此后每笔都被守卫挡下）
    let Some(root) = app.vault.root().ok() else { return Task::none() };
    // 同键在途不并发提交：后一笔只有旧基线，慢盘下两笔补丁会按各自的旧基线互相覆盖
    let flush = matches!(reason, tv::SaveReason::Flush);
    let admission = app.table.as_mut().map(|s| s.save_inflight.begin(gen, &file, flush));
    match admission {
        Some(tv::SaveAdmission::Start) => {}
        // 回执里补发，收尾动作不会丢
        Some(tv::SaveAdmission::Queued) => return Task::none(),
        Some(tv::SaveAdmission::Deferred) => {
            if matches!(reason, tv::SaveReason::Manual) {
                app.notify(NoticeLevel::Info, i18n::t("正在写入，完成后自动保存新改动"));
            }
            return Task::none();
        }
        None => return Task::none(),
    }
    let queue = app.vault.writes.clone();
    let state = app.vault.clone();
    Task::perform(
        async move {
            let r = async {
                let path = vault::safe_join(&root, &file.clone(), false)?;
                let mut disk = match vault::read_table_file_cached(&state, &root, &file.clone()) {
                    // 磁盘被外部替换为其他实体：本端全量重建（等同文件缺失）
                    Ok((_, t)) if t.id == frozen.id => t,
                    _ => frozen.clone(),
                };
                if let Some(patch) = vault::compute_table_patch(&baseline, &frozen) {
                    vault::apply_table_patch(&mut disk, &patch);
                }
                // 内嵌标题随文件名（文件名是唯一真源；内容补丁不改名，此处按路径收取主名）
                disk.title = crate::layout_view::file_label(&file);
                disk.updated_at = now_secs() as i64;
                let json = serde_json::to_string_pretty(&disk).map_err(|e| e.to_string())?;
                queue.write(path.clone(), json).await?;
                vault::cache_put_table(&state, &path, &file, &disk);
                Ok(())
            }
            .await;
            Message::Table(tv::TableMsg::TableSaved(gen, file, reason, r, frozen))
        },
        |m| m,
    )
}

pub(crate) fn on_saved(
    app: &mut App,
    gen: u64,
    file: String,
    flush: bool,
    result: Result<(), String>,
    frozen: TableFile,
) -> Task<Message> {
    // 身份守卫：gen 过期回执作废；写盘成功先广播文件变更（切换文件后回执也须落地事件），
    // 再按当前会话身份决定是否结算
    if gen != app.epoch() {
        return Task::none();
    }
    if result.is_ok() {
        app.plugins.on_file_changed(&file, atelyx_core::plugin_runtime::FileChangeKind::Updated, None);
    }
    // 本笔回执只结清该键的在途标记；待续 Flush 的去留一律交给统一处置（成功才消费）
    let mut guard = {
        let Some(s) = app.table.as_mut() else { return Task::none() };
        std::mem::take(&mut s.save_inflight)
    };
    let queued_flush = guard.finish(gen, &file);
    let own = atelyx_core::ai::doc_edit::receipt_file_matches(
        app.table.as_ref().map(|s| s.file.as_str()),
        &file,
        &file,
    );
    match result {
        Err(e) => {
            // 失败面已不是当前文件：仍记账与提示（内容没写进去是用户要知道的事实），
            // 但不动当前文件的错误位与期限；Flush 失败的挂起项照旧回填
            let reset_backoff = if own {
                let Some(s) = app.table.as_mut() else { return Task::none() };
                s.save_error = Some(e.clone());
                s.failure_backoff_reset()
            } else {
                false
            };
            // 失败口径与笔记 / 空间链同一入口：冲突 / 只读这类不可恢复的失败不排重试、
            // 就地收口挂起动作，只留错误徽标与一次提示；可恢复的按轮次退避重排。
            if own {
                app.settle_history_restore(false);
            }
            let hint = if own {
                "保存失败".to_string()
            } else {
                format!("「{}」保存失败", crate::layout_view::file_label(&file))
            };
            let (_, rest) = app.apply_save_failure(
                guard,
                gen,
                &file,
                flush,
                &e,
                reset_backoff,
                &hint,
                own,
            );
            guard = rest;
            if let Some(s) = app.table.as_mut() {
                s.save_inflight = guard;
            }
            // 下一次期限已由统一入口排在 autosave_retry_deadline 上，链上不再另排一次
            // （两套定时器各打一拍会让同一笔重试重复下发）；不可恢复的失败什么都不排。
            Task::none()
        }
        Ok(()) => {
            // 旧文件的成功回执：只消费它自己的待续项，不得动当前文件的基线 / 错误位 / 脏态
            if !own {
                if queued_flush || flush {
                    guard.consume_flush(gen, &file);
                }
                if let Some(s) = app.table.as_mut() {
                    s.save_inflight = guard;
                }
                return Task::none();
            }
            // 只认磁盘事实：冻结快照与当前数据一致才算落盘；期间又有编辑则保持脏，下一轮补写
            let stable = app
                .table
                .as_ref()
                .is_some_and(|s| s.data.same_content(&frozen));
            let mut task = Task::none();
            {
                let Some(s) = app.table.as_mut() else { return Task::none() };
                s.save_error = None;
                if stable {
                    s.dirty = false;
                    s.saved = frozen.clone();
                }
            }
            // 落盘成功即结束失败序列：会话内退避基线 + 全局提示闸门都要清，
            // 只清会话会让残留的摘要吞掉此后任何同型失败
            if let Some(s) = app.table.as_mut() {
                s.clear_save_failure();
            }
            crate::clear_save_failure(&mut app.save_retry, &file);
            // 记版先挂上，再决定收尾动作：中途 return 会把已落盘的这一步漏出历史
            if stable {
                app.settle_history_restore(true);
                match serde_json::to_string(&frozen) {
                    Ok(content) => task = task.chain(record_table_history(app, content)),
                    // 序列化失败：宁缺版本也不把空串写入历史（结构体序列化失败为极端异常）
                    Err(e) => app.notify(NoticeLevel::Error, i18n::fmt("历史版本记录失败：{e}", &[("e", &e.to_string())])),
                }
            }
            // 守卫先放回：收尾可能立刻补发一笔 Flush，那一笔要在本会话的守卫上登记在途
            if let Some(s) = app.table.as_mut() {
                if queued_flush || flush {
                    guard.consume_flush(gen, &file);
                }
                s.save_inflight = guard;
            }
            // 在途期间排队的 Flush / 本笔就是 Flush：落稳才放行挂起动作，仍脏就再收一轮
            task = app.settle_doc_receipt_tail(task, queued_flush, flush, stable, |app| {
                submit_table_save(app, tv::SaveReason::Flush)
            });
            if !queued_flush && !flush && !stable {
                // 落盘期间又有编辑：补排一次自动保存（期限可能已随本笔回执清空）
                task = task.chain(retry_after(
                    crate::AUTOSAVE_DEBOUNCE,
                    tv::TableMsg::RetrySave(gen, file),
                ));
            }
            task
        }
    }
}

fn record_table_history(app: &App, content: String) -> Task<Message> {
    // 空间模式：历史已在保存链内经服务端记录，此处不再本地记版
    if matches!(app.repo_kind, crate::RepoKind::Space(_)) {
        return Task::none();
    }
    let Some(s) = app.table.as_ref() else { return Task::none() };
    let rel = s.file.clone();
    let gen = app.epoch();
    let state = app.vault.clone();
    let author = crate::history_author(app);
    Task::perform(
        async move {
            let r = tokio::task::spawn_blocking(move || {
                let (root, _, _) = state.session_snapshot()?;
                atelyx_core::history::record_version(
                    &root,
                    atelyx_core::history::HistoryKind::Table,
                    &rel,
                    &atelyx_core::history::RecordOpts::edit(content, author),
                )
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            Message::HistoryRecorded(gen, r.err())
        },
        |m| m,
    )
}

fn now_secs() -> u64 {
    crate::now_secs()
}

// ===== 交互 =====

fn with_session(app: &mut App, f: impl FnOnce(&mut tv::TableSession)) {
    if let Some(s) = app.table.as_mut() {
        f(s);
    }
}

/// 回填一次插件表格调用（成功值 / 可读失败原因）。
fn resolve_plugin_call(app: &App, request_id: u64, result: Result<serde_json::Value, String>) {
    app.plugins.resolve_shell_call(request_id, result);
}

/// 插件逐格写：只改指定字段（不整行替换），与本地编辑共用撤销栈与置脏口径。
fn plugin_set_cell(
    app: &mut App,
    row_id: &str,
    field_id: &str,
    value: serde_json::Value,
) -> Result<(), String> {
    {
        let Some(session) = app.table.as_ref() else {
            return Err("未打开表格，无法写入".to_string());
        };
        let Some(field) = session.data.fields.iter().find(|f| f.id == field_id) else {
            return Err(i18n::fmt("字段不存在：{field_id}", &[("field_id", field_id)]));
        };
        if field.field_type == "ai" {
            return Err(i18n::fmt("字段「{p0}」是 AI 字段，不能直接写入", &[("p0", &(field.name).to_string())]));
        }
        if !session.data.rows.iter().any(|r| r.id == row_id) {
            return Err(i18n::fmt("行不存在：{row_id}", &[("row_id", row_id)]));
        }
    }
    let next = (!value.is_null()).then_some(value);
    mutate_table(app, |s| {
        s.data
            .rows
            .iter_mut()
            .find(|r| r.id == row_id)
            .is_some_and(|row| ops::set_cell_value(row, field_id, next))
    });
    Ok(())
}

/// 插件向图片字段单元格写入图片引用：只接受 image 字段，值写成 `{ images, display? }`（走与本地
/// 编辑同一出口：撤销栈、置脏与保存链一致）。
fn plugin_set_cell_image(
    app: &mut App,
    row_id: &str,
    field_id: &str,
    images: Vec<String>,
    display: Option<String>,
) -> Result<(), String> {
    let Some(session) = app.table.as_ref() else {
        return Err("未打开表格，无法写入".to_string());
    };
    let Some(field) = session.data.fields.iter().find(|f| f.id == field_id) else {
        return Err(i18n::fmt("字段不存在：{field_id}", &[("field_id", field_id)]));
    };
    if field.field_type != "image" {
        return Err(i18n::fmt("字段不是图片类型：{field_id}", &[("field_id", field_id)]));
    }
    let mut value = serde_json::json!({ "images": images });
    if let Some(display) = display {
        value["display"] = serde_json::Value::String(display);
    }
    plugin_set_cell(app, row_id, field_id, value)
}

/// 插件新增行：返回宿主分配的新行 id（插件据此继续引用该行）。
fn plugin_add_row(app: &mut App) -> Result<String, String> {
    let mut id = String::new();
    if !mutate_table(app, |s| {
        id = ops::add_row(&mut s.data, nanoid::nanoid!());
        true
    }) {
        return Err("未打开表格，无法新增行".to_string());
    }
    Ok(id)
}

/// 插件删行：连带清掉失效选中并钳回滚动范围。
fn plugin_remove_row(app: &mut App, row_id: &str) -> Result<(), String> {
    {
        let Some(session) = app.table.as_ref() else {
            return Err("未打开表格，无法删除行".to_string());
        };
        if !session.data.rows.iter().any(|r| r.id == row_id) {
            return Err(i18n::fmt("行不存在：{row_id}", &[("row_id", row_id)]));
        }
    }
    mutate_table(app, |s| {
        ops::remove_rows(&mut s.data, &[row_id.to_string()]);
        true
    });
    with_session(app, |s| {
        clear_invalid_selection(s);
        clamp_scroll(s);
    });
    Ok(())
}

/// 插件选中行：与网格选中态联动；该行不在视口内时把它滚到视口中央。
fn plugin_select_row(app: &mut App, row_id: &str) -> Result<(), String> {
    let Some(session) = app.table.as_mut() else {
        return Err("未打开表格，无法选中行".to_string());
    };
    let Some(index) = session.data.rows.iter().position(|r| r.id == row_id) else {
        return Err(i18n::fmt("行不存在：{row_id}", &[("row_id", row_id)]));
    };
    session.view.selection = Some(ops::TableSelection::Row(row_id.to_string()));
    let target = scroll_target_for_row(session, index);
    if let Some(next) = target {
        session.view.scroll_y = next;
        clamp_scroll(session);
    }
    Ok(())
}

/// 该行滚到视口中央所需的目标滚动量；行已在视口内或视口尺寸未知 = `None`（不滚动）。
fn scroll_target_for_row(session: &tv::TableSession, index: usize) -> Option<f32> {
    let size = session.view.canvas_size;
    if size.height <= 0.0 {
        return None;
    }
    let layout = session.view.layout.as_ref()?;
    let (y, h) = (layout.row_y.get(index)?.to_owned(), layout.row_h.get(index)?.to_owned());
    let geo = tv::geo(session, size);
    let top = geo.content_y(geo.header_h());
    let bottom = geo.content_y(geo.rows_viewport_bottom());
    (y < top || y + h > bottom).then_some((y - size.height * 0.5 + h * 0.5).max(0.0))
}

/// 内容尺寸缩小时把滚动钳回有效范围（缩放 / 删行删列 / 历史回滚后调用），防整面滚出视口。
fn clamp_scroll(s: &mut tv::TableSession) {
    clamp_scroll_at(s, s.view.canvas_size);
}

/// 按指定画布尺寸钳滚动（滚轮 / 视口上报走本窗尺寸，避免多窗口互相覆盖）。
fn clamp_scroll_at(s: &mut tv::TableSession, size: Size) {
    let (max_x, max_y) = {
        let g = tv::geo(s, size);
        (g.max_scroll_x(), g.max_scroll_y())
    };
    s.view.scroll_x = s.view.scroll_x.clamp(0.0, max_x);
    s.view.scroll_y = s.view.scroll_y.clamp(0.0, max_y);
}

/// 中键平移起手：只动滚动量——不夺键盘焦点、不改选区、不提交在编辑的单元格；
/// 已有手势在途时让位。
fn on_pan_press(app: &mut App, pos: Point) -> Task<Message> {
    let Some(s) = app.table.as_mut() else { return Task::none() };
    if s.view.gesture_active() {
        return Task::none();
    }
    s.view.pan_drag = Some(tv::PanDrag { last: pos });
    Task::none()
}

fn on_press(app: &mut App, window: iced::window::Id, pos: Point, size: Size, origin: Point) -> Task<Message> {
    let Some(s) = app.table.as_mut() else { return Task::none() };
    // 中键平移到一半再按左键不叠加新手势：互清的代价是残留会话。
    // 按压仍落在表格面：保持键盘焦点（同批全局 Press 按 press_seen 判定）
    if s.view.pan_drag.is_some() {
        s.view.press_seen = true;
        return Task::none();
    }
    s.view.focused = true;
    s.view.press_seen = true;
    s.view.canvas_size = size;
    s.view.canvas_viewport = Some((window, size));
    s.view.canvas_origin = Some((window, origin));
    // 防御：按压落在编辑器矩形内 = 编辑器内部交互（移光标 / 拖选），画布不接管不提交
    // （正常路径下编辑器内按压被 text_editor 捕获、画布收不到；此分支兜底捕获行为变化）
    let in_editor = s
        .view
        .editing
        .as_ref()
        .and_then(|edit| s.cell_index(&edit.row_id, &edit.field_id))
        .is_some_and(|(ri, ci)| {
            let g = tv::geo(s, size);
            let cell = tv::cell_rect(&g, ri, ci);
            let editor = Rectangle::new(
                cell.position(),
                Size::new(cell.width.max(40.0), cell.height.max(24.0)),
            );
            editor.contains(pos)
        });
    if in_editor {
        return Task::none();
    }
    // 先收尾上一格编辑（失焦提交语义），再处理本次按压
    commit_edit(app);
    let Some(s) = app.table.as_mut() else { return Task::none() };
    s.view.bar_shown = false;
    let now = std::time::Instant::now();
    // 双击判定（同格 350ms 内、位移 < 4px）
    let double = s
        .view
        .last_press
        .take()
        .is_some_and(|(t, p)| {
            now.duration_since(t).as_millis() < crate::ui::timing::DOUBLE_CLICK_MS
                && (p.x - pos.x).abs() < crate::ui::timing::DOUBLE_CLICK_SLOP
                && (p.y - pos.y).abs() < crate::ui::timing::DOUBLE_CLICK_SLOP
        });
    s.view.last_press = Some((now, pos));
    let g = tv::geo(s, size);
    let action = match tv::hit_at(&g, pos) {
        tv::Hit::None => {
            s.view.selection = None;
            s.view.editing = None;
            CellAction::None
        }
        tv::Hit::Corner => {
            s.view.selection = Some(ops::TableSelection::All);
            s.view.editing = None;
            CellAction::None
        }
        tv::Hit::AddFieldCol => CellAction::AddFieldMenu,
        tv::Hit::Status(c) => CellAction::StatMenu { field_id: s.data.fields[c].id.clone() },
        tv::Hit::HeaderMenu(c) => CellAction::FieldMenu { field_id: s.data.fields[c].id.clone() },
        tv::Hit::NewRow => CellAction::NewRow,
        tv::Hit::Header(c) => {
            s.view.editing = None;
            s.view.selection = Some(ops::TableSelection::Column(s.data.fields[c].id.clone()));
            CellAction::None
        }
        tv::Hit::HeaderGrip(c) => {
            s.view.editing = None;
            s.view.selection = Some(ops::TableSelection::Column(s.data.fields[c].id.clone()));
            s.view.field_reorder = Some(tv::FieldReorder {
                field_id: s.data.fields[c].id.clone(),
                from: c,
                insert_at: c + 1,
                active: false,
                start: pos,
            });
            CellAction::None
        }
        tv::Hit::HeaderResize(c) => {
            let field = s.data.fields[c].clone();
            let start_w = field.width.unwrap_or_else(|| ops::field_default_width(&field.name));
            s.view.col_drag = Some(tv::ColDrag {
                field_id: field.id,
                start_x: pos.x,
                start_w,
                pushed: false,
                snapshot: None,
            });
            CellAction::None
        }
        tv::Hit::Gutter(r) => {
            s.view.editing = None;
            s.view.selection = Some(ops::TableSelection::Row(s.data.rows[r].id.clone()));
            CellAction::None
        }
        tv::Hit::GutterHandle(r) => {
            let row_id = s.data.rows[r].id.clone();
            let natural = g.cache.row_h[r] / s.view.zoom;
            s.view.row_drag = Some(tv::RowDrag {
                row_id,
                start_y: pos.y,
                start_h: Some(s.data.rows[r].height.unwrap_or(natural as f64)),
                pushed: false,
            });
            CellAction::None
        }
        tv::Hit::GutterGrip(r) => {
            s.view.editing = None;
            s.view.selection = Some(ops::TableSelection::Row(s.data.rows[r].id.clone()));
            s.view.reorder = Some(tv::RowReorder {
                row_id: s.data.rows[r].id.clone(),
                from: r,
                insert_at: r + 1,
                active: false,
                start: pos,
            });
            CellAction::None
        }
        tv::Hit::HScrollbar => {
            let bar = g.hscrollbar();
            let max = g.max_scroll_x();
            let gutter = g.gutter_w();
            // 滑块行程与 hscrollbar() 同口径：行程收在列区视口右缘内（竖条占位时左收）
            let track_w = (g.cols_viewport_right() - gutter).max(1.0);
            if let Some(bar) = bar {
                // 点在滑块外 = 滑块中心跳到点击处；随拖拽按 grab 偏移跟手
                let grab = if bar.contains(pos) {
                    pos.x - bar.x
                } else {
                    s.view.scroll_x = scroll_to(gutter, track_w, bar.width, bar.width / 2.0, max, pos.x);
                    bar.width / 2.0
                };
                s.view.hscroll_drag = Some(tv::HScrollDrag { grab });
            }
            CellAction::None
        }
        tv::Hit::VScrollbar => {
            let bar = g.vscrollbar();
            let max = g.max_scroll_y();
            let header = g.header_h();
            // 滑块行程与 vscrollbar() 同口径：轨道高 = 行区视口高（横条占位时上收）
            let track_h = (g.rows_viewport_bottom() - header).max(1.0);
            if let Some(bar) = bar {
                // 点在滑块外 = 滑块中心跳到点击处；随拖拽按 grab 偏移跟手
                let grab = if bar.contains(pos) {
                    pos.y - bar.y
                } else {
                    s.view.scroll_y = scroll_to(header, track_h, bar.height, bar.height / 2.0, max, pos.y);
                    bar.height / 2.0
                };
                s.view.vscroll_drag = Some(tv::VScrollDrag { grab });
            }
            CellAction::None
        }
        tv::Hit::Cell(r, c) => cell_press_plan(s, (r, c), pos, double),
    };
    exec_cell_action(app, window, action, origin)
}

/// 单元格按压计划（会话借用内只读判定，动作在借用外交付）。
fn cell_press_plan(
    s: &mut tv::TableSession,
    (r, c): (usize, usize),
    pos: Point,
    double: bool,
) -> CellAction {
    let row_id = s.data.rows[r].id.clone();
    let field_id = s.data.fields[c].id.clone();
    let field_type = s.data.fields[c].field_type.clone();
    if field_type == "image" {
        s.view.editing = None;
        let empty = serde_json::json!({ "images": [] });
        let v = s.data.rows[r].values.get(&field_id).unwrap_or(&empty);
        let cell = tv::cell_rect(&tv::geo(s, s.view.canvas_size), r, c);
        let images = ops::image_entries(v).len();
        // carousel 停留页在图片删减后可能越界，钳到现存末页（绘制侧同口径）
        let idx = s
            .view
            .carousel_index(&row_id, &field_id)
            .unwrap_or(0)
            .min(images.saturating_sub(1));
        let layout = tv::image_layout_of(cell, v, s.view.zoom, idx);
        let contains = |rect: &Option<Rectangle>| rect.as_ref().is_some_and(|b| b.contains(pos));
        if contains(&layout.mode_btn) {
            return CellAction::ToggleMode { row_id, field_id };
        }
        if contains(&layout.add_btn) || contains(&layout.empty_add) {
            return CellAction::ImportPick { row_id, field_id };
        }
        if contains(&layout.remove_btn) {
            return CellAction::RemoveImage { row_id, field_id, index: idx };
        }
        for (img_idx, _, rect) in layout.thumbs.iter().chain(layout.tiles.iter()) {
            if rect.contains(pos) {
                s.view.set_carousel_index(&row_id, &field_id, *img_idx);
                s.view.press = Some(tv::PressState {
                    start: pos,
                    active: false,
                    anchor: (r, c),
                    no_range: true,
                    img: Some(tv::ImagePress {
                        row_id,
                        field_id,
                        kind: tv::ImagePressKind::Thumb(*img_idx),
                        at: std::time::Instant::now(),
                        start: pos,
                    }),
                });
                return CellAction::None;
            }
        }
        if layout.main.is_some_and(|m| m.contains(pos)) && images > 0 {
            s.view.press = Some(tv::PressState {
                start: pos,
                active: false,
                anchor: (r, c),
                no_range: true,
                img: Some(tv::ImagePress {
                    row_id,
                    field_id,
                    kind: tv::ImagePressKind::Main,
                    at: std::time::Instant::now(),
                    start: pos,
                }),
            });
        }
        return CellAction::None;
    }
    if field_type == "singleSelect" {
        s.view.editing = None;
        s.view.selection =
            Some(ops::TableSelection::Cell { row_id: row_id.clone(), field_id: field_id.clone() });
        return CellAction::SelectMenu { row_id, field_id };
    }
    // 文本类：单击 = 选中（再点已选格弹样式工具条）；双击 = 进入编辑（原值起稿）
    let in_selection =
        ops::region_of(s.view.selection.as_ref(), &s.data.fields, &s.data.rows)
            .is_some_and(|region| region.contains(r, c));
    if double {
        s.view.bar_shown = false;
        // 起稿按字段类型取原值：number/duration 的值是 JSON Number（as_str 取不到），格式化为数字字符串
        let field = &s.data.fields[c];
        let v = s.data.rows[r].values.get(&field_id);
        let text = match field.field_type.as_str() {
            "number" | "duration" => v
                .and_then(serde_json::Value::as_f64)
                .map(|n| n.to_string())
                .unwrap_or_default(),
            _ => v.and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
        };
        return CellAction::BeginEdit { r, c, draft: text };
    }
    if in_selection {
        // 延迟弹出样式工具条（双击的第二击落在窗口内则不会弹，避免闪烁）
        s.view.press = Some(tv::PressState {
            start: pos,
            active: false,
            anchor: (r, c),
            no_range: false,
            img: None,
        });
        return CellAction::ShowBar { row_id, field_id };
    }
    s.view.selection = Some(ops::TableSelection::Cell { row_id: row_id.clone(), field_id: field_id.clone() });
    // 框选候选：位移超阈值进入范围选区（image 格已提前返回，不参与框选）
    s.view.press = Some(tv::PressState {
        start: pos,
        active: false,
        anchor: (r, c),
        no_range: false,
        img: None,
    });
    CellAction::None
}

enum CellAction {
    None,
    AddFieldMenu,
    ImportPick { row_id: String, field_id: String },
    SelectMenu { row_id: String, field_id: String },
    BeginEdit { r: usize, c: usize, draft: String },
    ShowBar { row_id: String, field_id: String },
    ToggleMode { row_id: String, field_id: String },
    RemoveImage { row_id: String, field_id: String, index: usize },
    FieldMenu { field_id: String },
    StatMenu { field_id: String },
    NewRow,
}

fn exec_cell_action(app: &mut App, window: iced::window::Id, action: CellAction, origin: Point) -> Task<Message> {
    match action {
        CellAction::None => Task::none(),
        CellAction::AddFieldMenu => {
            app.table_popup_draft.clear();
            open_table_popup(app, window, crate::layout_view::PopupState::TableAddField, None);
            Task::none()
        }
        CellAction::ImportPick { row_id, field_id } => {
            Task::perform(async move { (row_id, field_id) }, |(row_id, field_id)| {
                Message::Table(tv::TableMsg::ImageImportPick { row_id, field_id })
            })
        }
        CellAction::SelectMenu { row_id, field_id } => {
            // 弹层锚定单元格左下（窗口坐标 = 画布原点 + 格内偏移；对齐单元格选择弹层位置）
            let anchor = app.table.as_ref().and_then(|s| {
                let (ri, ci) = s.cell_index(&row_id, &field_id)?;
                let g = tv::geo(s, s.view.canvas_size);
                let cell = tv::cell_rect(&g, ri, ci);
                Some(Point::new(origin.x + cell.x, origin.y + cell.y + cell.height + 2.0))
            });
            let state = crate::layout_view::PopupState::TableSelectMenu { row_id, field_id };
            match anchor {
                Some(point) => open_table_popup_at(app, window, state, point),
                None => open_table_popup(app, window, state, None),
            }
            Task::none()
        }
        CellAction::BeginEdit { r, c, draft } => begin_edit_with(app, r, c, draft, true, false),
        CellAction::NewRow => {
            let mut added = None;
            mutate_table(app, |s| {
                added = Some(ops::add_row(&mut s.data, nanoid::nanoid!()));
                true
            });
            if let Some(id) = added {
                crate::table_ai::note_new_rows(app, &[id]);
            }
            Task::none()
        }
        CellAction::ShowBar { row_id, field_id } => {
            // 仍选中该格且未进入编辑 = 单击已选格（非双击首击），此时弹样式工具条
            let selected = app.table.as_ref().is_some_and(|s| {
                matches!(&s.view.selection, Some(ops::TableSelection::Cell { row_id: r, field_id: f }) if *r == row_id && *f == field_id)
            });
            if selected {
                Task::perform(
                    async move { tokio::time::sleep(std::time::Duration::from_millis(crate::ui::timing::DOUBLE_CLICK_MS as u64)).await },
                    move |()| Message::Table(tv::TableMsg::ShowBar { row_id, field_id }),
                )
            } else {
                Task::none()
            }
        }
        CellAction::ToggleMode { row_id, field_id } => {
            mutate_table(app, |s| {
                let Some(is_grid) = s
                    .data
                    .rows
                    .iter()
                    .find(|r| r.id == row_id)
                    .and_then(|r| r.values.get(&field_id))
                    .map(|v| ops::image_display(v) == Some("grid"))
                else {
                    return false;
                };
                let Some(row) = s.data.rows.iter_mut().find(|r| r.id == row_id) else {
                    return false;
                };
                let Some(v) = row.values.get_mut(&field_id) else {
                    return false;
                };
                if is_grid {
                    v.as_object_mut().map(|o| o.remove("display")).is_some()
                } else if let Some(obj) = v.as_object_mut() {
                    obj.insert("display".into(), serde_json::Value::String("grid".into()));
                    true
                } else {
                    false
                }
            });
            Task::none()
        }
        CellAction::RemoveImage { row_id, field_id, index } => {
            mutate_table(app, |s| {
                let Some(mut images) = row_images_of(s, &row_id, &field_id) else {
                    return false;
                };
                if index >= images.len() {
                    return false;
                }
                images.remove(index);
                write_row_images(s, &row_id, &field_id, images);
                true
            });
            Task::none()
        }
        CellAction::FieldMenu { field_id } => {
            open_table_popup(
                app,
                window,
                crate::layout_view::PopupState::TableFieldMenu { field_id },
                None,
            );
            Task::none()
        }
        CellAction::StatMenu { field_id } => {
            open_table_popup(
                app,
                window,
                crate::layout_view::PopupState::TableStatMenu { field_id },
                Some(app.cursors.get(&window).copied().unwrap_or(Point::ORIGIN).y),
            );
            Task::none()
        }
    }
}

fn on_context(app: &mut App, window: iced::window::Id, pos: Point, size: Size) -> Task<Message> {
    let point = app.cursors.get(&window).copied().unwrap_or(Point::ORIGIN);
    commit_edit(app);
    let Some(s) = app.table.as_mut() else { return Task::none() };
    s.view.focused = true;
    s.view.canvas_size = size;
    s.view.canvas_viewport = Some((window, size));
    s.view.bar_shown = false;
    let g = tv::geo(s, size);
    // 右键点在当前选区内保留选区，否则落单格 / 整行 / 整列
    let in_region = |r: usize, c: usize| {
        ops::region_of(s.view.selection.as_ref(), &s.data.fields, &s.data.rows)
            .is_some_and(|region| region.contains(r, c))
    };
    let state = match tv::hit_at(&g, pos) {
        tv::Hit::Corner => {
            s.view.selection = Some(ops::TableSelection::All);
            Some(crate::layout_view::PopupState::TableSelectAllMenu)
        }
        tv::Hit::Header(c) | tv::Hit::HeaderGrip(c) => {
            s.view.editing = None;
            s.view.selection = Some(ops::TableSelection::Column(s.data.fields[c].id.clone()));
            Some(crate::layout_view::PopupState::TableColumnMenu { field_id: s.data.fields[c].id.clone() })
        }
        tv::Hit::HeaderMenu(c) => {
            Some(crate::layout_view::PopupState::TableFieldMenu { field_id: s.data.fields[c].id.clone() })
        }
        // 行号列整列都是行菜单入口：行号、拖拽排序把手与行高把手右键同出该行菜单
        tv::Hit::Gutter(r) | tv::Hit::GutterGrip(r) | tv::Hit::GutterHandle(r) => {
            s.view.editing = None;
            s.view.selection = Some(ops::TableSelection::Row(s.data.rows[r].id.clone()));
            Some(crate::layout_view::PopupState::TableRowMenu { row_id: s.data.rows[r].id.clone() })
        }
        tv::Hit::Cell(r, c) => {
            if !in_region(r, c) {
                s.view.selection = Some(ops::TableSelection::Cell {
                    row_id: s.data.rows[r].id.clone(),
                    field_id: s.data.fields[c].id.clone(),
                });
            }
            Some(crate::layout_view::PopupState::TableCellMenu)
        }
        tv::Hit::Status(c) => {
            Some(crate::layout_view::PopupState::TableStatMenu { field_id: s.data.fields[c].id.clone() })
        }
        _ => None,
    };
    if let Some(state) = state {
        // 状态栏计算菜单向上弹出
        let flip = matches!(state, crate::layout_view::PopupState::TableStatMenu { .. }).then_some(point.y);
        app.popup = Some((
            window,
            crate::layout_view::PopupOpen { point, flip_y: flip, state, min_width: 0.0 },
        ));
    }
    Task::none()
}

/// 重绘上报的画布尺寸：首帧 / 面板或窗口改尺寸时由重绘事件带来。
/// 图片加载与滚动上限据此取当前可见区。
fn on_viewport(app: &mut App, window: iced::window::Id, size: Size, origin: Point) -> Task<Message> {
    let Some(s) = app.table.as_mut() else { return Task::none() };
    s.view.record_viewport(window, size, origin);
    clamp_scroll(s);
    Task::none()
}

fn on_move(app: &mut App, window: iced::window::Id, pos: Point, size: Size, origin: Point) -> Task<Message> {
    let Some(s) = app.table.as_mut() else { return Task::none() };
    s.view.hover = pos;
    // 每次画布悬停都回写原点：格式气泡的窗口锚点须与本窗口当前画布位置同源
    s.view.canvas_origin = Some((window, origin));
    if s.view.canvas_size != size {
        // 首帧悬停播种画布尺寸（打开表格后图片即按可见区加载，无需先按压）；
        // 尺寸变化收口滚动视口，旧滚动值一并钳回新上限
        s.view.canvas_size = size;
        s.view.canvas_viewport = Some((window, size));
        clamp_scroll(s);
    }
    // 中键平移：内容随光标同向移动（滚动量取反），越界钳在滚动上限
    if let Some(last) = s.view.pan_drag.map(|d| d.last) {
        let (max_x, max_y) = {
            let g = tv::geo(s, size);
            (g.max_scroll_x(), g.max_scroll_y())
        };
        s.view.scroll_x = pan_scroll(s.view.scroll_x, pos.x - last.x, max_x);
        s.view.scroll_y = pan_scroll(s.view.scroll_y, pos.y - last.y, max_y);
        if let Some(drag) = s.view.pan_drag.as_mut() {
            drag.last = pos;
        }
        return Task::none();
    }
    // 竖向滚动条拖拽（滑块按 grab 偏移跟手）
    let vscroll = s.view.vscroll_drag.as_ref().map(|d| d.grab).map(|grab| {
        let g = tv::geo(s, size);
        (grab, g.vscrollbar(), g.max_scroll_y(), g.header_h(), g.rows_viewport_bottom())
    });
    if let Some((grab, bar, max, header, viewport_bottom)) = vscroll {
        if let Some(bar) = bar {
            let track_h = (viewport_bottom - header).max(1.0);
            s.view.scroll_y = scroll_to(header, track_h, bar.height, grab, max, pos.y);
        }
        return Task::none();
    }
    // 横向滚动条拖拽（滑块按 grab 偏移跟手）
    let hscroll = s.view.hscroll_drag.as_ref().map(|d| d.grab).map(|grab| {
        let g = tv::geo(s, size);
        (grab, g.hscrollbar(), g.max_scroll_x(), g.gutter_w(), g.cols_viewport_right())
    });
    if let Some((grab, bar, max, gutter, viewport_right)) = hscroll {
        if let Some(bar) = bar {
            let track_w = (viewport_right - gutter).max(1.0);
            s.view.scroll_x = scroll_to(gutter, track_w, bar.width, grab, max, pos.x);
        }
        return Task::none();
    }
    // 先取会话快照（字段级读取），再做需要 &mut / &geo 的动作——避免借用交叠
    let col_drag = s
        .view
        .col_drag
        .as_ref()
        .map(|d| (d.field_id.clone(), d.start_x, d.start_w, d.pushed));
    if let Some((field_id, start_x, start_w, pushed)) = col_drag {
        let w = (start_w + ((pos.x - start_x) / s.view.zoom) as f64)
            .clamp(ops::MIN_COL_WIDTH, ops::MAX_COL_WIDTH);
        // 与当前列宽比较（拖回起点也要写回）；是否入撤销栈看是否离开过起点
        let current = s
            .data
            .fields
            .iter()
            .find(|field| field.id == field_id)
            .map(|field| field.width.unwrap_or_else(|| ops::field_default_width(&field.name)))
            .unwrap_or(start_w);
        let left_start = w != start_w;
        if !pushed && left_start {
            push_undo(s);
            s.view.col_drag.as_mut().expect("col_drag 已判存在").pushed = true;
        }
        if w == current {
            return Task::none();
        }
        // 快照在首次变化前建立；远端补丁 / 缩放让版本失配时就地重算
        let stale = s.view.col_drag.as_ref().is_some_and(|drag| {
            drag.snapshot
                .as_ref()
                .is_none_or(|snap| {
                    snap.version != s.version
                        || snap.zoom != s.view.zoom
                        || snap.layout_epoch != s.view.layout_epoch
                })
        });
        if stale {
            let snapshot = s.col_drag_snapshot(&field_id);
            if let Some(drag) = s.view.col_drag.as_mut() {
                drag.snapshot = snapshot;
            }
        }
        if ops::set_field_width(&mut s.data, &field_id, Some(w)) {
            s.touch_data_only();
            // 拖拽中只重算被拖列，不再整表重排；快照不可用时退回整表重建兜底
            if !s.apply_col_drag_layout() {
                s.rebuild_layout();
            }
        }
        return Task::none();
    }
    let row_drag = s
        .view
        .row_drag
        .as_ref()
        .map(|d| (d.row_id.clone(), d.start_y, d.start_h, d.pushed));
    if let Some((row_id, start_y, start_h, pushed)) = row_drag {
        let h = (start_h.unwrap_or(32.0) + ((pos.y - start_y) / s.view.zoom) as f64)
            .clamp(ops::MIN_ROW_HEIGHT, ops::MAX_ROW_HEIGHT);
        let changed = Some(h) != start_h;
        if !pushed && changed {
            push_undo(s);
            s.view.row_drag.as_mut().expect("row_drag 已判存在").pushed = true;
        }
        if (pushed || changed) && ops::set_row_height(&mut s.data, &row_id, Some(h)) {
            s.touch_data_only();
            // 行高只影响该行与后续行位置：就地更新，拖拽中不再整表重排
            if !s.apply_row_drag_layout(&row_id) {
                s.rebuild_layout();
            }
        }
        return Task::none();
    }
    let reorder = s.view.reorder.as_ref().map(|r| (r.active, r.start));
    if let Some((active, start)) = reorder {
        if !active && distance(pos, start) > tv::DRAG_THRESHOLD {
            s.view.reorder.as_mut().expect("reorder 已判存在").active = true;
        }
        let active = s.view.reorder.as_ref().is_some_and(|r| r.active);
        if active {
            let g = tv::geo(s, size);
            let cy = g.content_y(pos.y);
            let at = insert_at_index(&g.cache.row_y, &g.cache.row_h, cy);
            s.view.reorder.as_mut().expect("reorder 已判存在").insert_at = at;
        }
        return Task::none();
    }
    let field_reorder = s.view.field_reorder.as_ref().map(|r| (r.active, r.start));
    if let Some((active, start)) = field_reorder {
        if !active && distance(pos, start) > tv::DRAG_THRESHOLD {
            s.view.field_reorder.as_mut().expect("field_reorder 已判存在").active = true;
        }
        let active = s.view.field_reorder.as_ref().is_some_and(|r| r.active);
        if active {
            let g = tv::geo(s, size);
            let cx = g.content_x(pos.x);
            let at = insert_at_index(&g.cache.col_x, &g.cache.col_w, cx);
            s.view.field_reorder.as_mut().expect("field_reorder 已判存在").insert_at = at;
        }
        return Task::none();
    }
    if let Some(drag) = s.view.img_drag.as_mut() {
        drag.pos = pos;
        return Task::none();
    }
    if let Some(sw) = s.view.swipe.as_mut() {
        let dx = pos.x - sw.start_x;
        let edge = (sw.index == 0 && dx > 0.0) || (sw.index + 1 >= sw.count && dx < 0.0);
        sw.dx = if edge { dx * tv::IMAGE_EDGE_DAMPING } else { dx };
        return Task::none();
    }
    // 框选（image 字段不参与）：命中换算先做（不可变借用），再落选区
    let press_img = s
        .view
        .press
        .as_ref()
        .and_then(|p| p.img.as_ref().map(|i| (i.row_id.clone(), i.field_id.clone(), i.kind, i.at, i.start)));
    if let Some((row_id, field_id, kind, _at, start)) = press_img {
        let moved = distance(pos, start);
        let was_active = s.view.press.as_ref().is_some_and(|p| p.active);
        if !was_active && moved > tv::IMAGE_PRESS_CANCEL {
            let press = s.view.press.as_mut().expect("press 已判存在");
            press.active = true;
            if let tv::ImagePressKind::Main = kind {
                let idx = s.view.carousel_index(&row_id, &field_id).unwrap_or(0);
                let count = row_images_len(s, &row_id, &field_id);
                s.view.swipe = Some(tv::SwipeState {
                    row_id,
                    field_id,
                    index: idx,
                    count,
                    start_x: start.x,
                    dx: 0.0,
                });
            }
        }
        return Task::none();
    }
    let press_state = s.view.press.as_ref().map(|p| (p.start, p.active, p.anchor, p.no_range));
    let Some((start, mut active, anchor, no_range)) = press_state else { return Task::none() };
    if !active && distance(pos, start) > tv::DRAG_THRESHOLD {
        active = true;
        s.view.press.as_mut().expect("press 已判存在").active = true;
    }
    if active && !no_range {
        let g = tv::geo(s, size);
        let (Some(r), Some(c)) = (g.row_at(g.content_y(pos.y)), g.col_at(g.content_x(pos.x))) else {
            return Task::none();
        };
        let (ar, ac) = anchor;
        if r < s.data.rows.len()
            && c < s.data.fields.len()
            && ar < s.data.rows.len()
            && ac < s.data.fields.len()
        {
            s.view.selection = Some(ops::TableSelection::Range {
                anchor_row_id: s.data.rows[ar].id.clone(),
                anchor_field_id: s.data.fields[ac].id.clone(),
                row_id: s.data.rows[r].id.clone(),
                field_id: s.data.fields[c].id.clone(),
            });
        }
    }
    Task::none()
}

fn on_release(app: &mut App, pos: Point) -> Task<Message> {
    let Some(s) = app.table.as_mut() else { return Task::none() };
    s.view.hover = pos;
    // 两个滚动条都必须摘下：短路求值会让另一个滞留成永远在拖的状态
    let vscroll = s.view.vscroll_drag.take();
    let hscroll = s.view.hscroll_drag.take();
    if vscroll.is_some() || hscroll.is_some() {
        return Task::none();
    }
    if s.view.col_drag.take().is_some() || s.view.row_drag.take().is_some() {
        // 拖拽期间被拖列不实测（见 `rebuild_layout`）：松手后补一次重建，行高与行段回到实测口径
        s.rebuild_layout();
        clamp_scroll(s);
        return Task::none();
    }
    if let Some(reo) = s.view.reorder.take() {
        if reo.active {
            mutate_session(s, |s| ops::move_row(&mut s.data, &reo.row_id, reo.insert_at));
        }
        return Task::none();
    }
    if let Some(reo) = s.view.field_reorder.take() {
        if reo.active {
            mutate_session(s, |s| ops::move_field(&mut s.data, &reo.field_id, reo.insert_at));
        }
        return Task::none();
    }
    if let Some(drag) = s.view.img_drag.take() {
        commit_image_drag(s, drag);
        return Task::none();
    }
    if let Some(sw) = s.view.swipe.take() {
        // 翻页判定：|dx| ≥ 阈值，否则回弹（dx 归零即回弹）
        if sw.dx.abs() >= tv::IMAGE_SWIPE_THRESHOLD * s.view.zoom {
            let dir = if sw.dx < 0.0 { 1i32 } else { -1 };
            let next = (sw.index as i32 + dir).clamp(0, sw.count as i32 - 1) as usize;
            s.view.set_carousel_index(&sw.row_id, &sw.field_id, next);
        }
        return Task::none();
    }
    let Some(press) = s.view.press.take() else { return Task::none() };
    if press.active {
        return Task::none();
    }
    // 干净松手：主图/九宫格 = 灯箱；轮播缩略图已在按下时跳转
    let Some(img) = press.img else { return Task::none() };
    let idx = s.view.carousel_index(&img.row_id, &img.field_id).unwrap_or(0);
    let mut opened = false;
    match img.kind {
        tv::ImagePressKind::Main => {
            s.view.lightbox = Some(tv::Lightbox::new(img.row_id, img.field_id, idx));
            opened = true;
        }
        tv::ImagePressKind::Thumb(i) => {
            let is_grid = s
                .data
                .rows
                .iter()
                .find(|r| r.id == img.row_id)
                .and_then(|r| r.values.get(&img.field_id))
                .and_then(|v| ops::image_display(v))
                == Some("grid");
            if is_grid {
                s.view.lightbox = Some(tv::Lightbox::new(img.row_id, img.field_id, i));
                opened = true;
            }
        }
    }
    if opened {
        load_lightbox_original(app)
    } else {
        Task::none()
    }
}

fn on_wheel(app: &mut App, delta_y: f32, delta_x: f32) -> Task<Message> {
    let Some(s) = app.table.as_mut() else { return Task::none() };
    // 滚动上限按本窗画布尺寸算（首帧还没收到指针事件时也有正确尺寸）
    let size = s.view.viewport_size();
    if app.mods.control() {
        // Ctrl+滚轮缩放（winit 滚上为正 → 放大）：exp 曲线 + 两位小数
        let z = (s.view.zoom * (delta_y * 0.0015f32).exp()).clamp(tv::MIN_ZOOM, tv::MAX_ZOOM);
        s.view.zoom = (z * 100.0).round() / 100.0;
        s.rebuild_layout();
        clamp_scroll_at(s, size);
        return Task::none();
    }
    let (max_x, max_y) = {
        let g = tv::geo(s, size);
        (g.max_scroll_x(), g.max_scroll_y())
    };
    // winit 滚上 / 滚右为正：视口取负（内容随手势同向移动）
    if app.mods.shift() || app.mods.alt() {
        // Shift / Alt 横滚：普通鼠标只有纵向分量，退回 delta_y 驱动左右
        let d = if delta_x != 0.0 { delta_x } else { delta_y };
        s.view.scroll_x = (s.view.scroll_x - d).clamp(0.0, max_x);
    } else {
        s.view.scroll_y = (s.view.scroll_y - delta_y).clamp(0.0, max_y);
        s.view.scroll_x = (s.view.scroll_x - delta_x).clamp(0.0, max_x);
    }
    Task::none()
}

fn distance(a: Point, b: Point) -> f32 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}

/// 中键平移一步：内容跟手（滚动量反向），两端钳在有效范围内。
fn pan_scroll(scroll: f32, delta: f32, max: f32) -> f32 {
    (scroll - delta).clamp(0.0, max)
}

/// 滚动条跟手：按滑块行程比例换算滚动量（轴无关；track_origin = 行号列右缘 / 表头底缘）。
fn scroll_to(track_origin: f32, track_len: f32, bar_len: f32, grab: f32, max: f32, at: f32) -> f32 {
    let t = ((at - track_origin - grab) / (track_len - bar_len)).clamp(0.0, 1.0);
    t * max
}

/// 拖拽排序插入位：第一个「格中点越过 at」的下标；都不越过 = 末尾。
fn insert_at_index(starts: &[f32], sizes: &[f32], at: f32) -> usize {
    (0..sizes.len())
        .find(|&i| at < starts[i] + sizes[i] / 2.0)
        .unwrap_or(sizes.len())
}

// ===== 灯箱缩放 / 平移 =====

/// 滚轮缩放：以光标为锚点，倍率区间 [适应窗口, 上限]。
fn on_lightbox_zoom(app: &mut App, pos: Point, view: Size, delta_y: f32) -> Task<Message> {
    let Some(s) = app.table.as_mut() else { return Task::none() };
    let Some((w, h)) = s
        .view
        .lightbox
        .as_ref()
        .and_then(|lb| tv::lightbox_image(s, lb))
        .map(|c| c.size)
        .filter(|(w, h)| *w > 0.0 && *h > 0.0)
    else {
        return Task::none();
    };
    let Some(lb) = s.view.lightbox.as_mut() else { return Task::none() };
    lb.view.zoom_at(view, (w, h), pos, delta_y);
    Task::none()
}

/// 图片按压：双击复位；放大后按住即进入拖动。
fn on_lightbox_press(app: &mut App, pos: Point) -> Task<Message> {
    let Some(lb) = app.table.as_mut().and_then(|s| s.view.lightbox.as_mut()) else {
        return Task::none();
    };
    lb.view.press(pos);
    Task::none()
}

/// 拖动平移：按光标位移更新偏移（None = 松开）。
fn on_lightbox_pan(app: &mut App, pos: Option<Point>, view: Size) -> Task<Message> {
    let Some(s) = app.table.as_mut() else { return Task::none() };
    let img = s
        .view
        .lightbox
        .as_ref()
        .and_then(|lb| tv::lightbox_image(s, lb))
        .map(|c| c.size)
        .filter(|(w, h)| *w > 0.0 && *h > 0.0);
    let Some(lb) = s.view.lightbox.as_mut() else { return Task::none() };
    lb.view.drag_to(view, img, pos);
    Task::none()
}

// ===== 编辑会话 =====

fn selection_cell(s: &tv::TableSession) -> Option<(usize, usize)> {
    match s.view.selection.as_ref()? {
        ops::TableSelection::Cell { row_id, field_id } => s.cell_index(row_id, field_id),
        _ => None,
    }
}

/// 进入单元格编辑（双击 / 首字符；即编辑会话入口）。
/// `from_press` = 按压发起（双击）：同批全局 Press 会走「失焦提交」分支，置位编辑器内标志让其放行；
/// 键盘发起同批无 Press，不置位（否则标志残留吞掉下一次画布外点击的提交）。
/// `touched` = 起稿文本本身即用户输入（选中后敲字，初值就是敲下的字符）：置位后提交即落值；
/// 双击取原值起稿不置位（未输入 = 放弃会话，原值保留）。
fn begin_edit_with(
    app: &mut App,
    r: usize,
    c: usize,
    draft: String,
    from_press: bool,
    touched: bool,
) -> Task<Message> {
    let Some(s) = app.table.as_mut() else { return Task::none() };
    let (row_id, field_id) = (s.data.rows[r].id.clone(), s.data.fields[c].id.clone());
    s.view.edit_session = Some(tv::EditSession {
        row_id: row_id.clone(),
        field_id: field_id.clone(),
        snapshot: (s.data.fields.clone(), s.data.rows.clone()),
    });
    s.view.bar_shown = false;
    s.view.editor_inside = from_press;
    // 双击首击的框选候选随编辑开始作废（编辑中移动鼠标不得改选区）
    s.view.press = None;
    let mut content = if draft.is_empty() {
        text_editor::Content::new()
    } else {
        text_editor::Content::with_text(&draft)
    };
    // 起稿光标落内容尾部（Move 非编辑动作，不计 touched）
    content.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
    s.view.editing = Some(tv::CellEdit { row_id, field_id, content, touched });
    iced::widget::operation::focus(iced::widget::Id::new(tv::CELL_EDITOR_ID))
        .map(|()| Message::Table(tv::TableMsg::Noop))
}

/// 提交当前编辑（Enter / 失焦 / 打开关闭切仓库前的收尾）。
/// 提交语义：未输入 = 放弃会话（原值保留）；输入后删空 = 清值；有变化 = 起稿快照入撤销栈后落值；
/// 无变化 / 数字非法 = 丢弃会话，不动数据与撤销栈。
pub fn commit_edit(app: &mut App) {
    let Some(s) = app.table.as_mut() else { return };
    let Some(edit) = s.view.editing.take() else { return };
    let Some(session) = s.view.edit_session.take() else { return };
    if !edit.touched {
        return;
    }
    let text = edit.content.text();
    let Some(numeric) = s
        .data
        .fields
        .iter()
        .find(|f| f.id == edit.field_id)
        .map(|f| matches!(f.field_type.as_str(), "number" | "duration"))
    else {
        return;
    };
    let next = if numeric {
        let t = text.trim();
        if t.is_empty() {
            None
        } else {
            match t.parse::<f64>() {
                Ok(n) if n.is_finite() => Some(ops::number_value(n)),
                // 非法输入 = 放弃本次编辑；在途草稿可能已撑高行，重建布局回到已落值口径
                _ => {
                    s.rebuild_layout();
                    clamp_scroll(s);
                    return;
                }
            }
        }
    } else {
        (!text.is_empty()).then_some(serde_json::Value::String(text))
    };
    // 变化判定与 set_cell_value 同口径（空串 ≈ 缺键等归一化）：否则压入无差异的幽灵撤销步
    let changed = s
        .data
        .rows
        .iter()
        .find(|r| r.id == edit.row_id)
        .is_some_and(|row| !ops::cell_value_equal(row.values.get(&edit.field_id), next.as_ref()));
    if !changed {
        return;
    }
    push_snapshot(s, session.snapshot);
    let is_ai = s
        .data
        .fields
        .iter()
        .find(|f| f.id == edit.field_id)
        .is_some_and(atelyx_core::table_ai::is_ai);
    if let Some(row) = s.data.rows.iter_mut().find(|r| r.id == edit.row_id) {
        if ops::set_cell_value(row, &edit.field_id, next) {
            if is_ai {
                ops::clear_cell_ai_meta(row, &edit.field_id);
            }
            s.touch();
        }
    }
    let (row_id, field_id) = (edit.row_id, edit.field_id);
    crate::table_ai::note_source_edit(app, &row_id, &field_id);
}

/// Enter 提交并下移一行（保持同列选中）。
fn on_commit_enter(app: &mut App) -> Task<Message> {
    let plan = app.table.as_ref().and_then(|s| {
        let edit = s.view.editing.as_ref()?;
        let (r, c) = s.cell_index(&edit.row_id, &edit.field_id)?;
        Some((r, c, r + 1 < s.data.rows.len()))
    });
    let Some((r, c, has_next)) = plan else { return Task::none() };
    commit_edit(app);
    if !has_next {
        return Task::none();
    }
    let Some(s) = app.table.as_mut() else { return Task::none() };
    s.view.selection = Some(ops::TableSelection::Cell {
        row_id: s.data.rows[r + 1].id.clone(),
        field_id: s.data.fields[c].id.clone(),
    });
    Task::none()
}

/// Esc：取消编辑（草稿仅在编辑器中，数据未动；直接丢弃会话）；清编辑与选区。
/// 在途草稿可能已撑高行：重建布局回到已落值口径。
fn cancel_edit(app: &mut App) {
    let Some(s) = app.table.as_mut() else { return };
    s.view.edit_session = None;
    s.view.editing = None;
    s.view.selection = None;
    s.rebuild_layout();
    clamp_scroll(s);
}

// ===== 撤销 =====

// 快照式撤销，栈深 UNDO_DEPTH；选中 ≠ 会话——导航/单击不产生撤销单元。

/// 压入快照并维持栈深上限（快照内容须为变更前状态；提交变化时才入栈）。
fn push_snapshot(s: &mut tv::TableSession, snap: tv::TableSnapshot) {
    s.view.undo.push(snap);
    if s.view.undo.len() > tv::UNDO_DEPTH {
        s.view.undo.remove(0);
    }
}

fn push_undo(s: &mut tv::TableSession) {
    let snap = (s.data.fields.clone(), s.data.rows.clone());
    push_snapshot(s, snap);
}

/// 表格数据变更的唯一记账口：闭包返回「数据真的改了」——
/// true 才把变更前快照入栈并置脏，false 不触碰撤销栈与脏态。
fn mutate_table(app: &mut App, f: impl FnOnce(&mut tv::TableSession) -> bool) -> bool {
    let Some(s) = app.table.as_mut() else { return false };
    mutate_session(s, f)
}

/// 会话级记账口（已持有会话借用时直接用这一层）。
/// 快照在变更前取，确认有变更才入栈：无变更不压栈，满栈时也不会挤掉最旧一步。
fn mutate_session(s: &mut tv::TableSession, f: impl FnOnce(&mut tv::TableSession) -> bool) -> bool {
    let snapshot = (s.data.fields.clone(), s.data.rows.clone());
    if !f(s) {
        return false;
    }
    push_snapshot(s, snapshot);
    s.touch();
    true
}

/// 撤销 / 重做共用一条：从对应栈弹出快照，把当前内容压到反向栈，恢复数据。
/// 编辑会话中两边都不接（会与编辑器草稿错位；编辑态撤销后的重做交由重新进入编辑承担）。
fn history_step(app: &mut App, forward: bool) {
    if !app
        .table
        .as_ref()
        .is_some_and(|s| s.view.focused && s.view.editing.is_none())
    {
        return;
    }
    let Some(s) = app.table.as_mut() else { return };
    history_step_in(s, forward);
}

/// 会话级撤销 / 重做；返回是否真的移动了一步（空栈 = false）。
fn history_step_in(s: &mut tv::TableSession, forward: bool) -> bool {
    let Some(snap) = (if forward { s.view.redo.pop() } else { s.view.undo.pop() }) else {
        return false;
    };
    let current = (s.data.fields.clone(), s.data.rows.clone());
    if forward {
        push_snapshot(s, current);
    } else {
        s.view.redo.push(current);
    }
    ops::restore(&mut s.data, snap);
    s.dirty = true;
    s.save_error = None;
    s.version += 1;
    s.rebuild_layout();
    s.view.bar_shown = false;
    clear_invalid_selection(s);
    true
}

/// 行/字段增删后清失效选区（任一端 id 消失）。
fn clear_invalid_selection(s: &mut tv::TableSession) {
    let row_ok = |id: &str| s.data.rows.iter().any(|r| r.id == id);
    let field_ok = |id: &str| s.data.fields.iter().any(|f| f.id == id);
    let ok = match s.view.selection.clone() {
        Some(ops::TableSelection::Cell { row_id, field_id }) => row_ok(&row_id) && field_ok(&field_id),
        Some(ops::TableSelection::Range { anchor_row_id, anchor_field_id, row_id, field_id }) => {
            row_ok(&anchor_row_id) && field_ok(&anchor_field_id) && row_ok(&row_id) && field_ok(&field_id)
        }
        Some(ops::TableSelection::Row(id)) => row_ok(&id),
        Some(ops::TableSelection::Column(id)) => field_ok(&id),
        Some(ops::TableSelection::All) => true,
        None => true,
    };
    if !ok {
        s.view.selection = None;
    }
}

// ===== 剪贴板 =====

/// 键盘/菜单路径的动作门槛：画布持有焦点且不在单元格编辑态
/// （编辑态的剪贴板/撤销由编辑器部件与全局分派各自承担，不落选区路径）。
fn table_active(s: &tv::TableSession) -> bool {
    s.view.focused && s.view.editing.is_none()
}

fn on_copy(app: &mut App, cut: bool) -> Task<Message> {
    let Some(s) = app.table.as_ref().filter(|s| table_active(s)) else { return Task::none() };
    let Some(region) = ops::region_of(s.view.selection.as_ref(), &s.data.fields, &s.data.rows) else {
        return Task::none();
    };
    let tsv = ops::build_region_tsv(&s.data.fields, &s.data.rows, &region);
    if !cut {
        return iced::clipboard::write(tsv);
    }
    // 剪切先写后回读：写入被剪贴板占用吞掉时不能删内容（否则原内容丢失、剪贴板还是旧的）
    // 回执到来前选区可能已移动，冻结发起时的选区，只有它仍是当前选区才删。
    // region_of(None) 已在上面提前返回，此处 selection 必然存在
    let expected = tsv.clone();
    let Some(selection) = s.view.selection.clone() else { return Task::none() };
    iced::clipboard::write(tsv).chain(iced::clipboard::read().map(move |got| {
        Message::Table(tv::TableMsg::CutVerified {
            landed: crate::chat_input::clipboard_write_landed(&expected, got.as_deref()),
            selection: selection.clone(),
        })
    }))
}

/// 剪切回读结论落地：回读一致且选区未移动才清内容，否则保留并提示。
fn on_cut_verified(app: &mut App, landed: bool, selection: ops::TableSelection) -> Task<Message> {
    if !landed {
        app.notify(NoticeLevel::Warning, i18n::t("剪贴板被占用，未剪切（内容已保留）"));
        return Task::none();
    }
    // 回执前用户已换了选区：此刻清空会删掉另一处内容
    let unchanged = app.table.as_ref().is_some_and(|s| s.view.selection.as_ref() == Some(&selection));
    if !unchanged {
        return Task::none();
    }
    on_clear_selection(app)
}

/// 保存重试到点：仓库世代与文件仍是当前这份才补交一笔（自动保存顺延判定同链）。
fn on_retry_save(app: &mut App, gen: u64, file: &str) -> Task<Message> {
    if gen != app.epoch() || app.table.as_ref().map(|s| s.file.as_str()) != Some(file) {
        return Task::none();
    }
    if !app.table.as_ref().is_some_and(|s| s.dirty) {
        return Task::none();
    }
    submit_table_save(app, tv::SaveReason::AutoSave)
}

fn on_paste(app: &mut App, text: String) -> Task<Message> {
    let grid = ops::parse_tsv(&text);
    if grid.is_empty() {
        return Task::none();
    }
    let mut pasted_rows: Vec<String> = Vec::new();
    let mut pasted_fields: Vec<String> = Vec::new();
    let mut created_rows: Vec<String> = Vec::new();
    mutate_table(app, |s| {
        if !table_active(s) {
            return false;
        }
        let Some(region) = ops::region_of(s.view.selection.as_ref(), &s.data.fields, &s.data.rows) else {
            return false;
        };
        let cols = grid.iter().map(Vec::len).max().unwrap_or(0);
        let before = s.data.rows.len();
        if !ops::apply_paste_grid(
            &mut s.data.fields,
            &mut s.data.rows,
            region.row_start,
            region.col_start,
            &grid,
            || nanoid::nanoid!(),
        ) {
            return false;
        }
        created_rows = s.data.rows[before..].iter().map(|row| row.id.clone()).collect();
        pasted_rows = s.data.rows[region.row_start..]
            .iter()
            .take(grid.len())
            .map(|row| row.id.clone())
            .collect();
        pasted_fields = s.data.fields[region.col_start..]
            .iter()
            .take(cols)
            .map(|field| field.id.clone())
            .collect();
        true
    });
    if !created_rows.is_empty() {
        crate::table_ai::note_new_rows(app, &created_rows);
    }
    if !pasted_rows.is_empty() {
        crate::table_ai::note_source_rows(app, &pasted_rows, &pasted_fields);
    }
    Task::none()
}

fn on_clear_selection(app: &mut App) -> Task<Message> {
    let mut cleared_rows: Vec<String> = Vec::new();
    let mut cleared_fields: Vec<String> = Vec::new();
    mutate_table(app, |s| {
        if !table_active(s) {
            return false;
        }
        let Some(region) = ops::region_of(s.view.selection.as_ref(), &s.data.fields, &s.data.rows) else {
            return false;
        };
        let mut changed = false;
        for r in region.row_start..=region.row_end {
            for c in region.col_start..=region.col_end {
                let field = &s.data.fields[c];
                let field_id = field.id.clone();
                if field.field_type == "image" {
                    continue;
                }
                let is_ai = field.field_type == "ai";
                if ops::set_cell_value(&mut s.data.rows[r], &field_id, None) {
                    if is_ai {
                        ops::clear_cell_ai_meta(&mut s.data.rows[r], &field_id);
                    }
                    changed = true;
                    cleared_rows.push(s.data.rows[r].id.clone());
                    cleared_fields.push(field_id);
                }
            }
        }
        changed
    });
    cleared_rows.sort();
    cleared_rows.dedup();
    cleared_fields.sort();
    cleared_fields.dedup();
    if !cleared_rows.is_empty() {
        crate::table_ai::note_source_rows(app, &cleared_rows, &cleared_fields);
    }
    Task::none()
}

fn on_nav_key(app: &mut App, dir: tv::NavDir) -> Task<Message> {
    let Some(s) = app.table.as_ref().filter(|s| table_active(s)) else { return Task::none() };
    let (r, c) = match selection_cell(s) {
        Some(rc) => rc,
        None => return Task::none(),
    };
    let last_r = s.data.rows.len().saturating_sub(1);
    let last_c = s.data.fields.len().saturating_sub(1);
    let (nr, nc) = match dir {
        tv::NavDir::Up => (r.saturating_sub(1), c),
        tv::NavDir::Down => ((r + 1).min(last_r), c),
        tv::NavDir::Left => (r, c.saturating_sub(1)),
        tv::NavDir::Right => (r, (c + 1).min(last_c)),
        tv::NavDir::Home => (r, 0),
        tv::NavDir::End => (r, last_c),
    };
    if nr == r && nc == c {
        return Task::none();
    }
    let Some(s) = app.table.as_mut() else { return Task::none() };
    s.view.selection = Some(ops::TableSelection::Cell {
        row_id: s.data.rows[nr].id.clone(),
        field_id: s.data.fields[nc].id.clone(),
    });
    Task::none()
}

// ===== 样式 =====

fn style_toggle_patch(app: &App, key: tv::StyleKey) -> ops::StylePatch {
    let Some(s) = app.table.as_ref() else { return ops::StylePatch::default() };
    let Some(region) = ops::region_of(s.view.selection.as_ref(), &s.data.fields, &s.data.rows) else {
        return ops::StylePatch::default();
    };
    let summary = ops::style_summary(&s.data.fields, &s.data.rows, &region);
    // 全开 → 清除；mixed / 全关 → 统一置位
    let on = |state: &ops::OptState<bool>| matches!(state, ops::OptState::Value(Some(true)));
    let set = |on_now: bool| ops::KeyOp::Set(if on_now { None } else { Some(true) });
    match key {
        tv::StyleKey::Bold => ops::StylePatch { b: set(on(&summary.bold)), ..Default::default() },
        tv::StyleKey::Italic => ops::StylePatch { i: set(on(&summary.italic)), ..Default::default() },
        tv::StyleKey::Underline => ops::StylePatch { u: set(on(&summary.underline)), ..Default::default() },
        tv::StyleKey::Strike => ops::StylePatch { s: set(on(&summary.strike)), ..Default::default() },
    }
}

fn clear_format_patch() -> ops::StylePatch {
    ops::StylePatch {
        b: ops::KeyOp::Set(None),
        i: ops::KeyOp::Set(None),
        u: ops::KeyOp::Set(None),
        s: ops::KeyOp::Set(None),
        color: ops::KeyOp::Set(None),
        bg: ops::KeyOp::Set(None),
        font: ops::KeyOp::Set(None),
        size: ops::KeyOp::Set(None),
    }
}

fn apply_style(app: &mut App, patch: ops::StylePatch) -> Task<Message> {
    mutate_table(app, |s| {
        let Some(region) = ops::region_of(s.view.selection.as_ref(), &s.data.fields, &s.data.rows) else {
            return false;
        };
        ops::apply_style_patch(&s.data.fields, &mut s.data.rows, &region, &patch)
    });
    Task::none()
}

// ===== 图片管线 =====

fn pick_images(row_id: String, field_id: String) -> Task<Message> {
    Task::perform(
        async move {
            let files = rfd::AsyncFileDialog::new()
                .add_filter("图片", &["png", "jpg", "jpeg", "webp", "gif"])
                .pick_files()
                .await
                .unwrap_or_default();
            let mut picked = Vec::new();
            for f in files {
                let bytes = f.read().await;
                picked.push((f.file_name(), bytes));
            }
            Message::Table(tv::TableMsg::ImagesPicked { row_id, field_id, files: picked })
        },
        |m| m,
    )
}

/// 选图入库：逐张生成唯一附件名并经写盘队列落字节，全部落地后一次性写入单元格
/// （整批一步撤销；超限 / 非图片文件预检拒绝计数）。空间模式走服务端字节上传。
fn import_images(app: &mut App, row_id: String, field_id: String, files: Vec<(String, Vec<u8>)>) -> Task<Message> {
    let Some(s) = app.table.as_ref() else { return Task::none() };
    let table_id = s.data.id.clone();
    // 预检共用：超限 / 非法名计数，产出上传任务清单
    let mut skipped = 0usize;
    let mut jobs: Vec<(String, Vec<u8>)> = Vec::new();
    for (name, bytes) in files {
        if bytes.len() > tv::IMAGE_MAX_BYTES {
            skipped += 1;
            continue;
        }
        match vault::table_image_rel_path(&table_id, &name) {
            Ok(rel) => jobs.push((rel, bytes)),
            Err(_) => skipped += 1,
        }
    }
    if jobs.is_empty() {
        if skipped > 0 {
            app.notify(NoticeLevel::Warning, i18n::fmt("有 {skipped} 个文件未导入", &[("skipped", &skipped.to_string())]));
        }
        return Task::none();
    }
    if matches!(app.repo_kind, crate::RepoKind::Space(_)) {
        let Some(session) = space_actions::session_of(app) else { return Task::none() };
        if !session.role.can_write() {
            app.notify(NoticeLevel::Warning, i18n::t("只读身份，无法上传图片"));
            return Task::none();
        }
        let client = session.client;
        let space_id = session.space_id;
        return Task::perform(
            async move {
                let mut rels = Vec::new();
                let mut failed = skipped;
                for (rel, bytes) in jobs {
                    match client.put_file_bytes(&space_id, &rel, &bytes).await {
                        Ok(_) => rels.push(rel),
                        Err(_) => failed += 1,
                    }
                }
                Message::Table(tv::TableMsg::ImagesWritten { row_id, field_id, rels, failed })
            },
            |m| m,
        );
    }
    let Some(root) = app.vault.root().ok() else { return Task::none() };
    let queue = app.vault.writes.clone();
    Task::perform(
        async move {
            let mut rels = Vec::new();
            let mut failed = skipped;
            for (rel, bytes) in jobs {
                match vault::safe_join(&root, &rel.clone(), true) {
                    Ok(path) => {
                        if queue.write_bytes(path, bytes).await.is_ok() {
                            rels.push(rel);
                        } else {
                            failed += 1;
                        }
                    }
                    Err(_) => failed += 1,
                }
            }
            Message::Table(tv::TableMsg::ImagesWritten { row_id, field_id, rels, failed })
        },
        |m| m,
    )
}

/// 字段当前选项列表（缺省 = 空）。
fn current_options(s: &tv::TableSession, field_id: &str) -> Vec<String> {
    s.data
        .fields
        .iter()
        .find(|f| f.id == field_id)
        .and_then(|f| f.options.clone())
        .unwrap_or_default()
}

fn row_images_of(s: &tv::TableSession, row_id: &str, field_id: &str) -> Option<Vec<String>> {
    let row = s.data.rows.iter().find(|r| r.id == row_id)?;
    let v = row.values.get(field_id)?;
    Some(ops::image_entries(v).into_iter().map(str::to_string).collect())
}

fn row_images_len(s: &tv::TableSession, row_id: &str, field_id: &str) -> usize {
    s.data
        .rows
        .iter()
        .find(|r| r.id == row_id)
        .and_then(|r| r.values.get(field_id))
        .map(|v| ops::image_entries(v).len())
        .unwrap_or(0)
}

fn write_row_images(s: &mut tv::TableSession, row_id: &str, field_id: &str, images: Vec<String>) {
    let Some(row) = s.data.rows.iter_mut().find(|r| r.id == row_id) else { return };
    row.values.insert(field_id.to_string(), serde_json::json!({ "images": images }));
}

// ===== 拖拽图片落格 =====

/// 画布窗口内的指针位置 → 图片格目标（文件树拖拽与系统文件拖入共用）。
/// 网格被别的形态顶替（设置整页 / 插件表格面 / 灯箱 / 单元格编辑）时不接收：拖入会改到看不见的格。
fn image_drop_at(
    app: &App,
    window: iced::window::Id,
    window_pos: Point,
) -> Option<tv::ImageDropTarget> {
    if app.main_id == Some(window) && app.settings_open {
        return None;
    }
    if !crate::layout_view::window_shows_table(app, window) {
        return None;
    }
    let s = app.table.as_ref()?;
    if s.view.active_view.is_some() || s.view.lightbox.is_some() || s.view.editing.is_some() {
        return None;
    }
    let (origin_window, origin) = s.view.canvas_origin?;
    if origin_window != window {
        return None;
    }
    let local = Point::new(window_pos.x - origin.x, window_pos.y - origin.y);
    let (row_id, field_id) = tv::image_cell_at(s, s.view.canvas_size, local)?;
    Some(tv::ImageDropTarget { window, row_id, field_id })
}

fn set_image_drop(app: &mut App, target: Option<tv::ImageDropTarget>) {
    let Some(s) = app.table.as_mut() else { return };
    if s.view.image_drop != target {
        s.view.image_drop = target;
    }
}

/// 光标移动：文件树拖拽图片时落点跟随光标（非拖拽 / 非图片文件 / 画布外即清空）。
pub(crate) fn on_cursor_moved(app: &mut App, window: iced::window::Id, pos: Point) {
    // 系统文件拖入期间由心跳按系统光标刷新落点，指针消息不得覆盖
    if app.os_drag.is_some() {
        return;
    }
    let dragging = app
        .file_drag
        .as_ref()
        .is_some_and(|d| !d.is_dir && vault::image_ext_of(&d.from).is_some());
    let target = if dragging { image_drop_at(app, window, pos) } else { None };
    set_image_drop(app, target);
}

/// 清空图片格落点（拖拽取消 / 松开 / 拖出窗口）。
pub(crate) fn clear_image_drop(app: &mut App) {
    set_image_drop(app, None);
}

/// 系统文件拖入悬停刷新：拖拽期间收不到指针移动，按系统光标重算落点（由界面心跳驱动）。
pub(crate) fn refresh_os_hover(app: &mut App) {
    let Some(window) = app.os_drag else { return };
    let target = app.pointer_local(window).and_then(|pos| image_drop_at(app, window, pos));
    set_image_drop(app, target);
}

/// 系统文件拖入：落在图片格即读字节入库；未落格返回 None（交回对话面板的原路由）。
pub(crate) fn import_os_drop(
    app: &mut App,
    window: iced::window::Id,
    path: &std::path::Path,
) -> Option<Task<Message>> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    vault::image_ext_of(&name)?;
    let pos = app.pointer_local(window)?;
    let target = image_drop_at(app, window, pos)?;
    let (row_id, field_id) = (target.row_id, target.field_id);
    let path = path.to_path_buf();
    Some(Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                std::fs::read(&path).map_err(|e| i18n::fmt("读取图片失败：{e}", &[("e", &e.to_string())]))
            })
            .await
            .map_err(|e| e.to_string())?
        },
        move |result| match result {
            Ok(bytes) => Message::Table(tv::TableMsg::ImagesPicked {
                row_id,
                field_id,
                files: vec![(name, bytes)],
            }),
            Err(e) => Message::Table(tv::TableMsg::ImageDropFailed(e)),
        },
    ))
}

/// 文件树拖入：读取仓库内源文件字节，走同一条选图入库管线（附件复制进表目录、整批一步撤销）。
pub(crate) fn import_dragged_image(
    app: &App,
    target: &tv::ImageDropTarget,
    rel: &str,
) -> Task<Message> {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_string();
    let (row_id, field_id) = (target.row_id.clone(), target.field_id.clone());
    if matches!(app.repo_kind, crate::RepoKind::Space(_)) {
        let Some(session) = space_actions::session_of(app) else {
            return Task::done(Message::Table(tv::TableMsg::ImageDropFailed(
                "空间会话未就绪".into(),
            )));
        };
        let client = session.client;
        let space_id = session.space_id;
        let rel = rel.to_string();
        let (row_cb, field_cb) = (row_id, field_id);
        return Task::perform(
            async move { client.get_file_bytes(&space_id, &rel).await.map_err(|e| e.to_string()) },
            move |result| match result {
                Ok(bytes) => Message::Table(tv::TableMsg::ImagesPicked {
                    row_id: row_cb,
                    field_id: field_cb,
                    files: vec![(name, bytes)],
                }),
                Err(e) => Message::Table(tv::TableMsg::ImageDropFailed(e)),
            },
        );
    }
    let Some(root) = app.vault.root().ok() else {
        return Task::done(Message::Table(tv::TableMsg::ImageDropFailed("仓库未就绪".into())));
    };
    let rel = rel.to_string();
    let (row_cb, field_cb) = (row_id, field_id);
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                let path = vault::safe_join(&root, &rel, false)?;
                std::fs::read(&path).map_err(|e| i18n::fmt("读取图片失败：{e}", &[("e", &e.to_string())]))
            })
            .await
            .map_err(|e| e.to_string())?
        },
        move |result| match result {
            Ok(bytes) => Message::Table(tv::TableMsg::ImagesPicked {
                row_id: row_cb,
                field_id: field_cb,
                files: vec![(name, bytes)],
            }),
            Err(e) => Message::Table(tv::TableMsg::ImageDropFailed(e)),
        },
    )
}

/// 提交图片拖拽顺序：命中槽位重排（槽位下标 = 布局携带的真实图片下标）。
fn commit_image_drag(s: &mut tv::TableSession, drag: tv::ImageDrag) {
    let Some(images) = row_images_of(s, &drag.row_id, &drag.field_id) else { return };
    let Some((r, c)) = s.cell_index(&drag.row_id, &drag.field_id) else { return };
    let g = tv::geo(s, s.view.canvas_size);
    let cell = tv::cell_rect(&g, r, c);
    let v = match s.data.rows[r].values.get(&s.data.fields[c].id) {
        Some(v) => v.clone(),
        None => return,
    };
    let idx = s.view.carousel_index(&drag.row_id, &drag.field_id).unwrap_or(0);
    let layout = tv::image_layout_of(cell, &v, s.view.zoom, idx);
    let slots: Vec<(usize, &Rectangle)> = if layout.tiles.is_empty() {
        layout.thumbs.iter().map(|(i, _, r)| (*i, r)).collect()
    } else {
        layout.tiles.iter().map(|(i, _, r)| (*i, r)).collect()
    };
    if drag.from >= images.len() {
        return;
    }
    let mut target = drag.from;
    for (img_idx, rect) in &slots {
        if rect.contains(drag.pos) {
            target = *img_idx;
            break;
        }
    }
    if target == drag.from {
        return;
    }
    mutate_session(s, |s| {
        let mut next = images;
        let item = next.remove(drag.from);
        next.insert(target, item);
        write_row_images(s, &drag.row_id, &drag.field_id, next);
        true
    });
}

/// 长按激活检查（UiTick 心跳驱动）：缩略图按压超 400ms 未移动 = 进入图片拖拽排序
/// （主图长按不激活拖拽——主图干净松手即开灯箱，长按误触会吞掉灯箱）。
pub fn check_long_press(app: &mut App) {
    let Some(s) = app.table.as_mut() else { return };
    let press_info = s
        .view
        .press
        .as_ref()
        .and_then(|p| p.img.as_ref().map(|i| (i.row_id.clone(), i.field_id.clone(), i.kind, i.at)));
    let Some((row_id, field_id, kind, at)) = press_info else { return };
    if !matches!(kind, tv::ImagePressKind::Thumb(_)) {
        return;
    }
    if s.view.press.as_ref().is_some_and(|p| p.active) {
        return;
    }
    if at.elapsed().as_millis() < tv::IMAGE_LONG_PRESS_MS {
        return;
    }
    s.view.press.as_mut().expect("press 已判存在").active = true;
    let rel = row_images_of(s, &row_id, &field_id)
        .and_then(|list| match kind {
            tv::ImagePressKind::Thumb(i) => list.get(i).cloned(),
            tv::ImagePressKind::Main => None,
        })
        .unwrap_or_default();
    let from = match kind {
        tv::ImagePressKind::Thumb(i) => i,
        tv::ImagePressKind::Main => 0,
    };
    let pos = s.view.press.as_ref().map(|p| p.start).unwrap_or(Point::ORIGIN);
    s.view.img_drag = Some(tv::ImageDrag { row_id, field_id, rel, from, pos });
}

/// 按需读取灯箱当前原图（缩略图之外不常驻原图字节；打开 / 翻页各取一次）。
fn load_lightbox_original(app: &mut App) -> Task<Message> {
    let Some(rel) = ({
        let Some(s) = app.table.as_ref() else { return Task::none() };
        let Some(lb) = s.view.lightbox.as_ref() else { return Task::none() };
        tv::lightbox_rel(s, lb)
    }) else {
        return Task::none();
    };
    let rel_cb = rel.clone();
    if matches!(app.repo_kind, crate::RepoKind::Space(_)) {
        let Some(session) = space_actions::session_of(app) else { return Task::none() };
        let client = session.client;
        let space_id = session.space_id;
        // 请求发起即记账当前路径：同一路径的在途请求不重复发起，换图后旧回执不得落地
        mark_lightbox_original_request(app, &rel);
        return Task::perform(
            async move {
                if rel.starts_with("data:") {
                    atelyx_core::table_xlsx::decode_data_url(&rel)
                        .ok_or_else(|| "图片数据解码失败".to_string())
                } else {
                    client.get_file_bytes(&space_id, &rel).await.map_err(|e| e.to_string())
                }
            },
            move |result| Message::Table(tv::TableMsg::LightboxImageLoaded { rel: rel_cb, result }),
        );
    }
    let Some(root) = app.vault.root().ok() else { return Task::none() };
    mark_lightbox_original_request(app, &rel);
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                if rel.starts_with("data:") {
                    atelyx_core::table_xlsx::decode_data_url(&rel)
                        .ok_or_else(|| "图片数据解码失败".to_string())
                } else {
                    let path = vault::safe_join(&root, &rel, false)?;
                    std::fs::read(&path).map_err(|e| i18n::fmt("读取图片失败：{e}", &[("e", &e.to_string())]))
                }
            })
            .await
            .map_err(|e| e.to_string())?
        },
        move |result| Message::Table(tv::TableMsg::LightboxImageLoaded { rel: rel_cb, result }),
    )
}

/// 登记一次原图请求：清掉旧图与错误，记住请求路径供回执 / 重试守卫。
/// 同一张图的自动重试保留已用次数（上限按整张图计，不按单次请求计）。
fn mark_lightbox_original_request(app: &mut App, rel: &str) {
    if let Some(s) = app.table.as_mut() {
        if let Some(lb) = s.view.lightbox.as_mut() {
            if lb.original_rel.as_deref() != Some(rel) {
                lb.reset_original_attempts();
            }
            lb.original = None;
            lb.original_error = None;
            lb.original_rel = Some(rel.to_string());
        }
    }
}

/// 失败后的定时重试：一次性延时任务投递，不依赖 UI 心跳。
fn retry_after(delay: std::time::Duration, msg: tv::TableMsg) -> Task<Message> {
    Task::perform(tokio::time::sleep(delay), move |_| Message::Table(msg))
}

/// 原图读取失败后的定时重试（当前图未变、仍未就绪且次数未用尽才发起）。
fn retry_lightbox_original(app: &mut App) -> Task<Message> {
    let Some(s) = app.table.as_ref() else { return Task::none() };
    let Some(lb) = s.view.lightbox.as_ref() else { return Task::none() };
    if lb.original.is_some() || lb.original_error.is_none() {
        return Task::none();
    }
    if lb.original_retry_delay().is_none() {
        return Task::none();
    }
    let current = tv::lightbox_rel(s, lb);
    if lb.original_rel.as_deref() != current.as_deref() {
        return Task::none();
    }
    load_lightbox_original(app)
}

/// 数据被远端补丁 / 历史回滚替换后校正灯箱：当前图变了就丢掉旧原图并重读；图没了就关灯箱。
pub(crate) fn refresh_lightbox_after_data_change(app: &mut App) -> Task<Message> {
    let Some(current) = ({
        let Some(s) = app.table.as_ref() else { return Task::none() };
        let Some(lb) = s.view.lightbox.as_ref() else { return Task::none() };
        tv::lightbox_rel(s, lb)
    }) else {
        if let Some(s) = app.table.as_mut() {
            s.view.lightbox = None;
        }
        return Task::none();
    };
    let same = app
        .table
        .as_ref()
        .and_then(|s| s.view.lightbox.as_ref())
        .is_some_and(|lb| lb.original_rel.as_deref() == Some(current.as_str()));
    if same {
        return Task::none();
    }
    load_lightbox_original(app)
}

/// 灯箱右键菜单动作（表格与文件预览共用同一份菜单，落点按当前打开的灯箱分流）。
pub(crate) fn lightbox_menu_action(app: &mut App, action: crate::lightbox::MenuAction) -> Task<Message> {
    match action {
        crate::lightbox::MenuAction::Download => download_lightbox_image(app),
        crate::lightbox::MenuAction::Copy => copy_lightbox_image(app),
    }
}

/// 下载灯箱当前图到系统 Downloads（文件名 = 附件名；重名自动加序号）。
fn download_lightbox_image(app: &App) -> Task<Message> {
    let Some((rel, repo)) = lightbox_media(app) else { return Task::none() };
    Task::perform(
        async move {
            let bytes = crate::lightbox::read_bytes(repo, rel.clone()).await?;
            tokio::task::spawn_blocking(move || crate::lightbox::save_download(&rel, &bytes))
                .await
                .map_err(|e| e.to_string())?
        },
        |r| Message::Table(tv::TableMsg::Downloaded(r)),
    )
}

/// 复制灯箱当前图到系统剪贴板（原图全分辨率；动图取首帧）。
fn copy_lightbox_image(app: &App) -> Task<Message> {
    let Some((rel, repo)) = lightbox_media(app) else { return Task::none() };
    Task::perform(
        async move {
            let bytes = crate::lightbox::read_bytes(repo, rel).await?;
            tokio::task::spawn_blocking(move || crate::lightbox::copy_to_clipboard(&bytes))
                .await
                .map_err(|e| e.to_string())?
        },
        |r| Message::Table(tv::TableMsg::Copied(r)),
    )
}

/// 当前表格灯箱图与字节来源（无灯箱 = None）。
fn lightbox_media(app: &App) -> Option<(String, crate::lightbox::Repo)> {
    let s = app.table.as_ref()?;
    let lb = s.view.lightbox.as_ref()?;
    let rel = tv::lightbox_rel(s, lb)?;
    Some((rel, crate::lightbox::repo_of(app)?))
}

/// 导出 xlsx（core 纯逻辑 + I/O；单图解析失败跳过不阻断）。空间模式图片在服务端，不传仓库根。
fn export_xlsx(app: &App, path: Option<std::path::PathBuf>) -> Task<Message> {
    let Some(s) = app.table.as_ref() else { return Task::none() };
    let Some(target) = path else { return Task::none() };
    let root = match app.repo_kind {
        crate::RepoKind::Space(_) => None,
        crate::RepoKind::Local => app.vault.root().ok(),
    };
    let table = s.data.clone();
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                atelyx_core::table_xlsx::export_table_xlsx(&table, root.as_deref(), &target)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r)
        },
        |r| Message::Table(tv::TableMsg::Exported(r)),
    )
}

/// 导出 SRT（core 纯逻辑 + 写盘；列与偏移取自弹窗当前选择）。
fn export_srt(app: &App, path: Option<std::path::PathBuf>) -> Task<Message> {
    let Some(s) = app.table.as_ref() else { return Task::none() };
    let Some(dialog) = s.view.srt_export.as_ref() else { return Task::none() };
    let (Some(text_field), Some(duration_field)) = (dialog.text_field.clone(), dialog.duration_field.clone()) else {
        return Task::none();
    };
    let Some(target) = path else { return Task::none() };
    let offset = dialog.offset_text.clone();
    let table = s.data.clone();
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || {
                atelyx_core::table_srt::export_table_srt(&table, &text_field, &duration_field, &offset, &target)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r)
        },
        |r| Message::Table(tv::TableMsg::SrtExported(r)),
    )
}

/// 导入 SRT：按弹窗选择建行（条目间的空隙由 core 生成为空文案占位行）。
/// 目标列缺省时按语义名新建；勾选清空则先清掉现有行（整段导入仍是一次撤销步）。
fn import_srt(app: &mut App) -> Task<Message> {
    let Some(dialog) = app.table.as_ref().and_then(|s| s.view.srt_import.as_ref()) else {
        return Task::none();
    };
    let rows = atelyx_core::table_srt::import_rows(&dialog.parsed);
    let clear = dialog.clear_rows;
    let picked_text = dialog.text_field.clone();
    let picked_duration = dialog.duration_field.clone();
    let imported = rows.iter().filter(|r| !r.text.is_empty()).count();
    let mut with_text: Vec<String> = Vec::new();
    let changed = mutate_table(app, |s| {
        // 弹窗打开期间列可能被远端删掉：选中的 id 已不存在就按缺列处理（重建语义列）
        let picked_text = picked_text.filter(|id| s.data.fields.iter().any(|f| f.id == *id));
        let picked_duration = picked_duration.filter(|id| s.data.fields.iter().any(|f| f.id == *id));
        let text_id = picked_text.unwrap_or_else(|| ensure_srt_field(s, "台词", "text"));
        let duration_id = picked_duration.unwrap_or_else(|| ensure_srt_field(s, "时长", "duration"));
        if clear {
            s.data.rows.clear();
            // 整表换内容：选区 / 编辑会话 / 样式条都指向已不存在的行
            s.view.selection = None;
            s.view.editing = None;
            s.view.bar_shown = false;
        }
        for r in &rows {
            let mut values = serde_json::Map::new();
            if !r.text.is_empty() {
                values.insert(text_id.clone(), serde_json::Value::String(r.text.clone()));
            }
            values.insert(duration_id.clone(), serde_json::json!(r.duration_secs));
            let id = nanoid::nanoid!();
            if !r.text.is_empty() {
                with_text.push(id.clone());
            }
            s.data.rows.push(vault::TableRow { id, values, height: None, styles: None, ai: None });
        }
        true
    });
    if !changed {
        return Task::none();
    }
    if let Some(s) = app.table.as_mut() {
        s.view.srt_import = None;
    }
    // 空文案占位行不触发 AI 自动生成（它们只是节奏占位，没有可计算内容）
    crate::table_ai::note_new_rows(app, &with_text);
    app.notify(NoticeLevel::Success, i18n::fmt("已导入 {n} 条字幕", &[("n", &imported.to_string())]));
    Task::none()
}

/// 导入需要的列在表里没有时新建（重名加序号，返回新字段 id）。
fn ensure_srt_field(s: &mut tv::TableSession, base: &str, field_type: &str) -> String {
    let mut name = base.to_string();
    let mut n = 2;
    while s.data.fields.iter().any(|f| f.name == name) {
        name = format!("{base}{n}");
        n += 1;
    }
    let id = nanoid::nanoid!();
    s.data.fields.push(vault::TableField {
        id: id.clone(),
        name,
        field_type: field_type.to_string(),
        options: None,
        width: None,
        calc_type: None,
        ai: None,
    });
    id
}

// ===== 图片句柄缓存 =====

/// 确保当前绘制到的图片已发起加载（打开 / 滚动 / 缩放 / 翻页后调用）。
/// 失败条目按固定间隔重试（可见的到期即重新发起，离屏的等重新可见）。
pub fn ensure_image_loads(app: &mut App) -> Option<Task<Message>> {
    // 先按会话身份自愈在途标记：回执被 lib 侧守卫（切表 / 改名换入另一份文件）丢弃时
    // 没人回头清理它，留着会让这些图此后永不再发加载请求
    prune_stale_inflight(app);
    let s = app.table.as_ref()?;
    if !s.data.fields.iter().any(|field| field.field_type == "image") {
        return None;
    }
    let view = &s.view;
    let size = view.viewport_size();
    if size.width < 1.0 || size.height < 1.0 {
        return None;
    }
    let visible = tv::visible_image_rels(s, size);
    if visible.is_empty() {
        return None;
    }
    let now = Instant::now();
    let mut rels: Vec<String> = Vec::new();
    for rel in visible {
        if view.images.contains_key(&rel) || view.image_inflight.contains_key(&rel) {
            continue;
        }
        if let Some(failed_at) = view.image_failed.get(&rel) {
            if now.duration_since(*failed_at) < tv::IMAGE_RETRY_INTERVAL {
                continue;
            }
        }
        rels.push(rel);
    }
    if rels.is_empty() {
        return None;
    }
    let gen = app.epoch();
    // 发起身份与回执消息共用同一份（异步块里会移走一份，在途标记用留存的另一份）
    let file = s.file.clone();
    let table_id = s.data.id.clone();
    let origin = tv::ImageInflight { file: file.clone(), table_id: table_id.clone() };
    let inflight = rels.clone();
    // 空间模式：逐张走服务端字节读取（无文件指纹，dataURL 同样解码即用）
    let task = if matches!(app.repo_kind, crate::RepoKind::Space(_)) {
        let session = space_actions::session_of(app)?;
        let client = session.client;
        let space_id = session.space_id;
        Task::perform(
            async move {
                let mut fetched: Vec<(String, Result<Vec<u8>, String>)> = Vec::new();
                for rel in rels {
                    let result = if rel.starts_with("data:") {
                        atelyx_core::table_xlsx::decode_data_url(&rel)
                            .ok_or_else(|| "图片数据解码失败".to_string())
                    } else {
                        client.get_file_bytes(&space_id, &rel).await.map_err(|e| e.to_string())
                    };
                    fetched.push((rel, result));
                }
                // 解码与缩放走线程池（不占异步执行线程）
                let results: ImageLoadBatch = tokio::task::spawn_blocking(move || {
                    fetched
                        .into_iter()
                        .map(|(rel, bytes)| (rel, (0, 0), bytes.and_then(loaded_image)))
                        .collect()
                })
                .await
                .unwrap_or_default();
                (gen, file, table_id, results)
            },
            |(gen, file, table_id, results)| {
                Message::TableImagesLoaded(gen, file, table_id, results)
            },
        )
    } else {
        let root = app.vault.root().ok()?;
        Task::perform(
        async move {
            let results: ImageLoadBatch =
                tokio::task::spawn_blocking(move || {
                    let mut out = Vec::new();
                    for rel in rels {
                        // 遗留 dataURL 内嵌图：解码即用（无文件指纹）；路径引用经 safe_join 读仓库附件
                        if rel.starts_with("data:") {
                            let result = atelyx_core::table_xlsx::decode_data_url(&rel)
                                .ok_or_else(|| "图片数据解码失败".to_string())
                                .and_then(loaded_image);
                            out.push((rel, (0, 0), result));
                            continue;
                        }
                        let Ok(path) = vault::safe_join(&root, &rel, false) else {
                            out.push((rel, (0, 0), Err("非法图片路径".to_string())));
                            continue;
                        };
                        let fp = std::fs::metadata(&path)
                            .ok()
                            .and_then(|m| {
                                Some((
                                    m.modified()
                                        .ok()?
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .ok()?
                                        .as_nanos(),
                                    m.len(),
                                ))
                            })
                            .unwrap_or((0, 0));
                        let result = std::fs::read(&path)
                            .map_err(|e| e.to_string())
                            .and_then(loaded_image);
                        out.push((rel, fp, result));
                    }
                    out
                })
                .await
                .unwrap_or_default();
            (gen, file, table_id, results)
        },
        |(gen, file, table_id, results)| Message::TableImagesLoaded(gen, file, table_id, results),
        )
    };
    if let Some(s) = app.table.as_mut() {
        for rel in inflight {
            // 已发起本次重试：失败时间戳作废，避免重试 tick 在同一张图上反复扫
            s.view.image_failed.remove(&rel);
            s.view.image_inflight.insert(rel, origin.clone());
        }
    }
    Some(task)
}

/// 丢弃不属于当前会话身份的缩略图在途标记（按发起时的文件 + 表 id 匹配）。
///
/// 供图片批次回执的身份守卫在丢弃前调用（丢弃发生在 lib 侧）：不清的话该图此后再不
/// 发加载请求。当前由 `ensure_image_loads` 在每次补拉前自愈，守卫侧调用是更早的时机。
pub(crate) fn prune_stale_inflight(app: &mut App) {
    let Some(s) = app.table.as_mut() else { return };
    let file = s.file.clone();
    let table_id = s.data.id.clone();
    s.view
        .image_inflight
        .retain(|_, origin| origin.file == file && origin.table_id == table_id);
}

/// UI tick 兜底：失败条目到期就摘掉重试标记并重新发起（可见的立即拉，离屏的等重新可见）。
/// 没有到期项 = 无任务，不扫可见区。
fn retry_failed_images(app: &mut App) -> Option<Task<Message>> {
    let s = app.table.as_ref()?;
    if s.view.image_failed.is_empty() {
        return None;
    }
    let now = Instant::now();
    let due = s
        .view
        .image_failed
        .values()
        .any(|failed_at| now.duration_since(*failed_at) >= tv::IMAGE_RETRY_INTERVAL);
    if !due {
        return None;
    }
    if let Some(s) = app.table.as_mut() {
        s.view
            .image_failed
            .retain(|_, failed_at| now.duration_since(*failed_at) < tv::IMAGE_RETRY_INTERVAL);
    }
    ensure_image_loads(app)
}

/// 载入结果：只产出单元格缩略图（原图字节用完即丢，灯箱打开时另行按需读取）。
fn loaded_image(bytes: Vec<u8>) -> Result<tv::LoadedImage, String> {
    let thumb = image_thumb::thumbnail(&bytes, image_thumb::THUMB_MAX_EDGE)?;
    let size = (thumb.source.0 as f32, thumb.source.1 as f32);
    Ok(tv::LoadedImage { size, thumb })
}

#[cfg(test)]
mod tests {
    use super::*;
    use atelyx_core::vault::{TableField, TableFile, TableRow};

    fn session(values: &[&str]) -> tv::TableSession {
        let field = TableField {
            id: "f1".to_string(),
            name: "正文".to_string(),
            field_type: "text".to_string(),
            options: None,
            width: Some(120.0),
            calc_type: None,
            ai: None,
        };
        let rows = values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let mut cell = serde_json::Map::new();
                cell.insert("f1".to_string(), serde_json::Value::String(v.to_string()));
                TableRow { id: format!("r{i}"), values: cell, height: None, styles: None, ai: None }
            })
            .collect();
        tv::TableSession::new(
            "t.atb".to_string(),
            TableFile {
                schema: String::new(),
                id: "t".to_string(),
                title: String::new(),
                fields: vec![field],
                rows,
                created_at: 0,
                updated_at: 0,
            },
        )
    }

    fn cell_text(s: &tv::TableSession) -> &str {
        s.data.rows[0].values.get("f1").and_then(|v| v.as_str()).unwrap_or("")
    }

    /// 在途标记按发起身份清理：改名 / 换表后旧标记不再挡住新表的同名图片。
    #[test]
    fn stale_inflight_is_pruned_by_identity() {
        let mut s = session(&["a"]);
        s.view.image_inflight.insert(
            "imgs/a.png".to_string(),
            tv::ImageInflight { file: s.file.clone(), table_id: s.data.id.clone() },
        );
        s.view.image_inflight.insert(
            "imgs/b.png".to_string(),
            tv::ImageInflight { file: "旧名.atb".to_string(), table_id: s.data.id.clone() },
        );
        s.view.image_inflight.insert(
            "imgs/c.png".to_string(),
            tv::ImageInflight { file: s.file.clone(), table_id: "另一张表".to_string() },
        );
        let file = s.file.clone();
        let table_id = s.data.id.clone();
        s.view
            .image_inflight
            .retain(|_, origin| origin.file == file && origin.table_id == table_id);
        assert!(s.view.image_inflight.contains_key("imgs/a.png"));
        assert!(!s.view.image_inflight.contains_key("imgs/b.png"), "旧文件的在途标记要清");
        assert!(!s.view.image_inflight.contains_key("imgs/c.png"), "旧表的在途标记要清");
    }

    /// 真实接线：AutoSave 在途时 Flush 入队 → 失败回执（统一入口）→ 待续项仍在队列 →
    /// 重试成功只消费一次。走的是 on_saved 里同一串调用（finish → apply_save_failure → consume_flush）。
    #[test]
    fn auto_save_inflight_flush_queued_survives_failure_and_delivers_once() {
        let mut s = session(&["a"]);
        let mut book = crate::SaveFailureBook::new();
        // ① AutoSave 起笔：登记在途
        assert_eq!(s.save_inflight.begin(1, "t.atb", false), tv::SaveAdmission::Start);
        // ② Flush 到来：同键在途 → 入队，不下发第二笔
        assert_eq!(s.save_inflight.begin(1, "t.atb", true), tv::SaveAdmission::Queued);
        // ③ AutoSave 失败回执：守卫只摘在途键，待续项留给统一处置判断
        assert!(s.save_inflight.finish(1, "t.atb"), "回执应看到排队过的 Flush");
        s.save_error = Some("磁盘忙".to_string());
        let (mut keys, mut queued) = std::mem::take(&mut s.save_inflight).into_parts();
        let plan = crate::apply_failed_save(
            &mut book,
            &mut keys,
            &mut queued,
            1,
            "t.atb",
            false,
            "磁盘忙：设备未就绪",
            s.failure_backoff_reset(),
            true,
        );
        assert!(plan.retry_in.is_some(), "可恢复失败要排重试");
        s.save_inflight = crate::table_view::SaveInflight::from_parts(keys, queued);
        assert!(s.save_inflight.finish(1, "t.atb"), "待续项没被失败回执丢掉");
        // ④ 重试成功回执：消费一次，之后不再交付
        s.save_inflight.consume_flush(1, "t.atb");
        assert_eq!(s.save_inflight.begin(1, "t.atb", false), tv::SaveAdmission::Start, "重试可提交");
        assert!(!s.save_inflight.finish(1, "t.atb"), "同一待续项只交付一次");
    }

    /// 提示闸门与笔记 / 空间链同口径：同一条错误在「改内容 → 再失败」后不再重复提示，
    /// 只有错误性质变化才重新出声。
    #[test]
    fn failure_notice_survives_content_change() {
        let mut s = session(&["a"]);
        let mut book = crate::SaveFailureBook::new();
        let msg = "磁盘忙：设备未就绪";
        let first = crate::apply_failed_save(
            &mut book,
            &mut Vec::new(),
            &mut Vec::new(),
            1,
            "t.atb",
            false,
            msg,
            s.failure_backoff_reset(),
            true,
        );
        assert!(first.notify, "首轮要提示");
        let again = crate::apply_failed_save(
            &mut book,
            &mut Vec::new(),
            &mut Vec::new(),
            1,
            "t.atb",
            false,
            msg,
            s.failure_backoff_reset(),
            true,
        );
        assert!(!again.notify, "重试轮静默");
        // 用户继续编辑：退避回到首档，但这条错误已经提示过
        s.touch();
        let after_edit = crate::apply_failed_save(
            &mut book,
            &mut Vec::new(),
            &mut Vec::new(),
            1,
            "t.atb",
            false,
            msg,
            s.failure_backoff_reset(),
            true,
        );
        assert_eq!(after_edit.retry_in, Some(std::time::Duration::from_secs(1)), "退避从首档起");
        assert!(!after_edit.notify, "同一错误改内容后再失败不重复提示");
        // 错误性质变化：重新提示一次
        let other = crate::apply_failed_save(
            &mut book,
            &mut Vec::new(),
            &mut Vec::new(),
            1,
            "t.atb",
            false,
            "文件已被外部修改，本次保存未写入",
            s.failure_backoff_reset(),
            true,
        );
        assert!(other.notify, "错误性质变了要重新提示");
        assert!(other.retry_in.is_none(), "冲突不排重试");
    }

    /// 落盘成功结束失败序列：之后再次失败按退避首档重新提示。
    #[test]
    fn save_success_ends_failure_sequence() {
        let mut s = session(&["a"]);
        let mut book = crate::SaveFailureBook::new();
        for _ in 0..2 {
            crate::plan_save_failure(&mut book, "t.atb", "磁盘忙：设备未就绪", false);
        }
        s.failure_backoff_reset();
        s.clear_save_failure();
        let plan = crate::plan_save_failure(&mut book, "t.atb", "磁盘忙：设备未就绪", false);
        assert_eq!(plan.retry_in, Some(std::time::Duration::from_secs(4)), "成功前已累加到第 3 次");
        crate::clear_save_failure(&mut book, "t.atb");
        let plan = crate::plan_save_failure(&mut book, "t.atb", "磁盘忙：设备未就绪", false);
        assert_eq!(plan.retry_in, Some(std::time::Duration::from_secs(1)), "成功后复位");
        assert!(plan.notify, "新的一轮失败要提示");
    }

    /// 撤销 / 重做同样是内容变更：失败退避随新内容回到首档。
    #[test]
    fn history_step_resets_failure_sequence() {
        let mut s = session(&["a", "b"]);
        mutate_session(&mut s, |s| ops::set_cell_value(&mut s.data.rows[0], "f1", Some("c".into())));
        assert!(s.failure_backoff_reset());
        assert!(!s.failure_backoff_reset(), "同一版本内不再重置");
        s.touch();
        assert!(s.failure_backoff_reset(), "撤销后的内容变更是新的退避起点");
    }

    /// 失效行上的单选改值（弹层打开期间行被删除）：不能留下无变更的撤销步。
    #[test]
    fn select_option_stale_row_leaves_no_undo_entry() {
        let mut s = session(&["a"]);
        assert!(!select_option(&mut s, "gone", "f1", Some("b".to_string())));
        assert!(!s.dirty, "数据没动不置脏");
        assert!(s.view.undo.is_empty(), "没改动不留撤销步");
        assert_eq!(cell_text(&s), "a");
    }

    /// 记账口契约：闭包报告有变更才入栈并 touch；报告无变更不触碰撤销栈与脏态。
    #[test]
    fn mutate_session_touches_only_reported_changes() {
        let mut s = session(&["a"]);
        let version = s.version;
        assert!(!mutate_session(&mut s, |_| false));
        assert!(!s.dirty);
        assert_eq!(s.version, version);
        assert!(s.view.undo.is_empty());

        assert!(mutate_session(&mut s, |s| {
            ops::set_cell_value(&mut s.data.rows[0], "f1", Some("b".into()))
        }));
        assert!(s.dirty);
        assert_eq!(s.version, version + 1);
        assert_eq!(s.view.undo.len(), 1);

        assert!(!mutate_session(&mut s, |_| false));
        assert_eq!(s.view.undo.len(), 1, "无变更不新增撤销步");
    }

    /// 中键平移：内容跟手（滚动量反向），两端钳在有效范围内。
    #[test]
    fn pan_scroll_follows_pointer_and_clamps() {
        // 向右拖 30 → 视图左移（滚动量减 30）
        assert_eq!(pan_scroll(100.0, 30.0, 400.0), 70.0);
        // 拖到两端不越界
        assert_eq!(pan_scroll(10.0, 30.0, 400.0), 0.0);
        assert_eq!(pan_scroll(390.0, -30.0, 400.0), 400.0);
        // 内容不足一屏（max = 0）时不动
        assert_eq!(pan_scroll(0.0, -50.0, 0.0), 0.0);
    }

    /// 滚动条跟手：滑块行程两端对应滚动上下限（轴无关算式）。
    #[test]
    fn scroll_to_maps_track_position_to_offset() {
        let (origin, track, bar, grab, max) = (10.0, 100.0, 20.0, 10.0, 400.0);
        assert_eq!(scroll_to(origin, track, bar, grab, max, 20.0), 0.0);
        assert_eq!(scroll_to(origin, track, bar, grab, max, 100.0), 400.0);
        assert_eq!(scroll_to(origin, track, bar, grab, max, 60.0), 200.0);
    }

    /// 拖拽排序插入位取格中点：全不越过 = 末尾。
    #[test]
    fn insert_at_index_uses_cell_midpoints() {
        let starts = [0.0, 32.0, 80.0];
        let sizes = [32.0, 48.0];
        assert_eq!(insert_at_index(&starts, &sizes, 10.0), 0);
        assert_eq!(insert_at_index(&starts, &sizes, 40.0), 1);
        assert_eq!(insert_at_index(&starts, &sizes, 100.0), 2);
    }

    /// 删不存在的行 / 字段不算变更：不置脏、不留撤销步（自动保存不该为空操作写盘）。
    #[test]
    fn deleting_missing_rows_or_fields_reports_no_change() {
        let mut s = session(&["a"]);
        let removed = mutate_session(&mut s, |s| {
            let before = s.data.rows.len();
            ops::remove_rows(&mut s.data, &["nope".to_string()]);
            s.data.rows.len() != before
        });
        assert!(!removed);
        assert!(!s.dirty);
        assert!(s.view.undo.is_empty());
        let gone = mutate_session(&mut s, |s| {
            let before = s.data.fields.len();
            ops::remove_field(&mut s.data, "nope");
            s.data.fields.len() != before
        });
        assert!(!gone);
        assert!(!s.dirty);
        assert!(s.view.undo.is_empty());
        // 正例：删存在的字段仍算变更
        let field = s.data.fields[0].id.clone();
        let deleted = mutate_session(&mut s, |s| {
            let before = s.data.fields.len();
            ops::remove_field(&mut s.data, &field);
            s.data.fields.len() != before
        });
        assert!(deleted);
        assert!(s.dirty);
        assert_eq!(s.view.undo.len(), 1);
    }

    /// 无变更的记账不压栈：撤销栈满时也不能挤掉最旧一步。
    #[test]
    fn mutate_session_noop_keeps_full_undo_stack() {
        let mut s = session(&["a"]);
        for i in 0..tv::UNDO_DEPTH {
            let mut snap = (s.data.fields.clone(), s.data.rows.clone());
            snap.0[0].name = format!("step{i}");
            push_snapshot(&mut s, snap);
        }
        assert!(!mutate_session(&mut s, |_| false));
        assert_eq!(s.view.undo.len(), tv::UNDO_DEPTH);
        assert_eq!(s.view.undo[0].0[0].name, "step0", "最旧一步不能被无变更操作挤掉");
    }

    /// 撤销 / 重做共用一条：两步改动可来回，到底后空栈不再移动。
    #[test]
    fn history_step_undo_redo_round_trip() {
        let mut s = session(&["a"]);
        assert!(mutate_session(&mut s, |s| {
            ops::set_cell_value(&mut s.data.rows[0], "f1", Some("b".into()))
        }));
        assert!(mutate_session(&mut s, |s| {
            ops::set_cell_value(&mut s.data.rows[0], "f1", Some("c".into()))
        }));
        assert_eq!(cell_text(&s), "c");

        assert!(history_step_in(&mut s, false));
        assert_eq!(cell_text(&s), "b");
        assert_eq!(s.view.redo.len(), 1);
        assert_eq!(s.view.undo.len(), 1);

        assert!(history_step_in(&mut s, true));
        assert_eq!(cell_text(&s), "c");
        assert_eq!(s.view.undo.len(), 2);
        assert!(s.view.redo.is_empty());

        assert!(history_step_in(&mut s, false));
        assert!(history_step_in(&mut s, false));
        assert_eq!(cell_text(&s), "a");
        assert!(!history_step_in(&mut s, false), "空白撤销栈不再移动");
    }
}
