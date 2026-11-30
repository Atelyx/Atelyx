//! 文件树条目操作。
use std::path::Path;
use std::time::Instant;
use iced::{Task};
use atelyx_core::vault;
use atelyx_core::layout::LayoutOp;
use crate::layout_view::RenameTarget;
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::layout_view;
use crate::space_actions;
use crate::{App, FilePress, FollowUp, Message, PendingAfterFlush, RepoKind, ancestor_dirs, dedupe_sibling, file_drop_check, full_rel, rename_focus_task, reveal_in_file_manager};

impl App {
    /// 文件树交互：展开与排序、拖拽、新建草稿、重命名、删除确认、在文件管理器显示与路径复制。
    pub(crate) fn handle_file_tree(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ToggleDir(rel) => {
                let expanded = &mut self.ui.file_explorer_expanded;
                if let Some(i) = expanded.iter().position(|d| d == &rel) {
                    expanded.remove(i);
                } else {
                    expanded.push(rel.clone());
                }
                self.schedule_persist();
                if !self.children.contains_key(&rel) {
                    return self.load_children(&rel);
                }
                Task::none()
            }
            Message::ChildrenLoaded(dir, gen, Ok(entries)) => {
                if gen != self.epoch() {
                    return Task::none();
                }
                self.children.insert(dir, entries);
                Task::none()
            }
            Message::ChildrenLoaded(_, _, Err(e)) => {
                self.notify(NoticeLevel::Error, i18n::fmt("读取目录失败：{e}", &[("e", &e.to_string())]));
                Task::none()
            }
            Message::SetSort(key) => {
                self.file_sort = key.clone();
                if matches!(self.repo_kind, RepoKind::Space(_)) {
                    return space_actions::space_set_sort(self, &key);
                }
                let Some(root) = self.vault.root().ok() else { return Task::none() };
                let patch = serde_json::json!({ "fileExplorerSort": key });
                let gen = self.epoch();
                Task::perform(
                    async move { vault::patch_vault_config(&root, &patch).map(|_| ()) },
                    move |result| Message::ConfigSaved(gen, result),
                )
            }
            Message::DuplicateEntry(rel, is_dir) => {
                self.dismiss_popup();
                self.duplicate_entry(&rel, is_dir)
            }
            Message::FileRowPress { window, rel, is_dir } => {
                // 拖拽会话 / 弹层 / 重命名输入期间不接纳新候选
                if self.file_drag.is_none() && self.popup.is_none() && self.rename.is_none() {
                    self.file_press = Some(FilePress { window, rel, is_dir });
                }
                Task::none()
            }
            Message::FileDragEnter { drop, rel, is_dir } => {
                let Some(d) = self.file_drag.as_ref() else { return Task::none() };
                let verdict = file_drop_check(&d.from, d.is_dir, &rel, is_dir);
                // 折叠目录悬停 = 自动展开候选（离开或换目标即作废；根落点区不是行，不参与）
                let collapsed =
                    !rel.is_empty() && !self.ui.file_explorer_expanded.iter().any(|e| e == &rel);
                let Some(d) = self.file_drag.as_mut() else { return Task::none() };
                d.hover = Some(drop);
                match verdict {
                    Ok(()) => {
                        self.file_drag_target = Some(rel.clone());
                        d.reject = None;
                        d.spring = collapsed.then(|| (rel, Instant::now()));
                    }
                    Err(why) => {
                        self.file_drag_target = None;
                        d.reject = Some((rel, why));
                        d.spring = None;
                    }
                }
                Task::none()
            }
            Message::FileDragExit { drop } => {
                // 只认当前悬停区的离开：相邻区（两侧缝 / 下方落点区）同指仓库根，
                // 按目标清除会被后到的离开误清
                let Some(d) = self.file_drag.as_mut() else { return Task::none() };
                if d.hover.as_ref() != Some(&drop) {
                    return Task::none();
                }
                d.hover = None;
                d.reject = None;
                d.spring = None;
                self.file_drag_target = None;
                Task::none()
            }
            Message::DraftStart(dir, kind) => {
                self.dismiss_popup();
                self.rename = Some(self.rename_state(
                    RenameTarget::Draft { dir, kind },
                    String::new(),
                ));
                rename_focus_task()
            }
            Message::RenameStartFile(rel) => {
                self.dismiss_popup();
                // 初值只给主名：后缀不进输入框（提交时按原名补回，见 rename_file_name）
                self.rename = Some(self.rename_state(
                    RenameTarget::File(rel.clone()),
                    layout_view::file_label(&rel),
                ));
                rename_focus_task()
            }
            Message::RenameStartFolder(dir) => {
                self.dismiss_popup();
                let name = dir.rsplit('/').next().unwrap_or(&dir).to_string();
                self.rename = Some(self.rename_state(RenameTarget::Folder(dir), name));
                rename_focus_task()
            }
            Message::DeleteAsk(rel) => {
                // 文件删除 = 直接进确认 pane（无标题行确认态）
                self.popup_pane = 1;
                self.delete_confirm = Some((rel, false, None));
                Task::none()
            }
            Message::FolderDeleteAsk(rel) => {
                // 文件夹删除 = 非强制删除先行：空目录直接删；非空返回条目数进确认 pane
                if matches!(self.repo_kind, RepoKind::Space(_)) {
                    return space_actions::space_delete_entry(self, &rel, true, false);
                }
                let Some(root) = self.vault.root().ok() else { return Task::none() };
                let gen = self.epoch();
                let rel_task = rel.clone();
                Task::perform(
                    async move { vault::delete_folder(&root, &rel_task, false).map(|r| (r.needs_confirm, r.item_count)) },
                    move |result| match result {
                        Ok((false, _)) => Message::OpDone(
                            gen,
                            atelyx_core::vault::parent_rel(&rel),
                            Ok(rel.clone()),
                            FollowUp::Deleted { rel, is_dir: true },
                        ),
                        Ok((true, n)) => Message::FolderCounted(rel, n),
                        Err(e) => Message::OpDone(gen, atelyx_core::vault::parent_rel(&rel), Err(e), FollowUp::None),
                    },
                )
            }
            Message::FolderCounted(rel, count) => {
                self.popup_pane = 1;
                self.delete_confirm = Some((rel, true, Some(count)));
                Task::none()
            }
            Message::DeleteCancel => {
                self.delete_confirm = None;
                self.popup_pane = 0;
                Task::none()
            }
            Message::DeleteEntry(rel, is_dir) => {
                // 删除命中打开中的文件：挂起输入先落盘（防未保存内容被静默清空）
                let hits = |open: &str| {
                    if is_dir {
                        atelyx_core::path::under(open, &rel)
                    } else {
                        open == rel
                    }
                };
                if space_actions::open_file_paths(self).iter().any(|f| hits(f)) {
                    self.gate(PendingAfterFlush::Delete { rel, is_dir })
                } else {
                    self.dismiss_popup();
                    self.delete_confirm = None;
                    self.delete_entry(&rel, is_dir)
                }
            }
            Message::RevealVaultAt(root) => {
                reveal_in_file_manager(Path::new(&root), true);
                Task::none()
            }
            Message::RevealEntry { rel, is_dir } => {
                let Some(root) = self.vault.root().ok() else { return Task::none() };
                let path = if rel.is_empty() {
                    root
                } else {
                    match vault::safe_join(&root, &rel, false) {
                        Ok(p) => p,
                        Err(e) => {
                            self.notify(NoticeLevel::Error, e);
                            return Task::none();
                        }
                    }
                };
                reveal_in_file_manager(&path, is_dir);
                Task::none()
            }
            Message::LocateInFiles(rel) => {
                // 逐级展开祖先目录（懒加载树按目录补子项），再激活文件视图标签
                let mut task = Task::none();
                for dir in ancestor_dirs(&rel) {
                    task = task.chain(self.expand_dir(&dir));
                }
                if let Some((panel_id, tab_id)) = layout_view::panel_tab_with_view_any(&self.ui, "files") {
                    task = task.chain(self.apply(LayoutOp::SetActive { panel_id, tab_id }));
                }
                task
            }
            Message::CopyEntryPath { rel, absolute } => {
                let text = if absolute {
                    let Some(root) = self.vault.root().ok() else { return Task::none() };
                    match vault::safe_join(&root, &rel, false) {
                        Ok(p) => p.to_string_lossy().into_owned(),
                        Err(e) => {
                            self.notify(NoticeLevel::Error, e);
                            return Task::none();
                        }
                    }
                } else {
                    rel
                };
                self.notify(NoticeLevel::Success, i18n::t("已复制路径"));
                iced::clipboard::write(text)
            }
            Message::ExpandAllToggle => {
                if self.expand_all {
                    // 收起全部：清空展开集
                    self.expand_all = false;
                    self.expand_pending = 0;
                    self.ui.file_explorer_expanded.clear();
                    self.schedule_persist();
                    Task::none()
                } else {
                    // 展开全部：从根递归加载（懒加载树逐层补齐）
                    self.expand_all = true;
                    self.expand_pending = 1;
                    self.load_children_for_expand("")
                }
            }
            Message::ExpandChildrenLoaded(dir, gen, Ok(entries)) => {
                if gen != self.epoch() || !self.expand_all {
                    return Task::none();
                }
                self.expand_pending = self.expand_pending.saturating_sub(1);
                if !dir.is_empty() && !self.ui.file_explorer_expanded.contains(&dir) {
                    self.ui.file_explorer_expanded.push(dir.clone());
                }
                self.children.insert(dir.clone(), entries.clone());
                let mut task = Task::none();
                for child in entries {
                    let (rel, is_dir) = (child.rel, child.is_dir);
                    if !is_dir {
                        continue;
                    }
                    // 已缓存目录直接进展开集；未缓存的才下发加载（缓存 ≠ 已展开）
                    if !self.ui.file_explorer_expanded.contains(&rel) {
                        self.ui.file_explorer_expanded.push(rel.clone());
                    }
                    if !self.children.contains_key(&rel) {
                        self.expand_pending += 1;
                        task = task.chain(self.load_children_for_expand(&rel));
                    }
                }
                if self.expand_pending == 0 {
                    self.schedule_persist();
                }
                task
            }
            Message::ExpandChildrenLoaded(_, gen, Err(e)) => {
                if gen != self.epoch() || !self.expand_all {
                    return Task::none();
                }
                self.expand_pending = self.expand_pending.saturating_sub(1);
                self.notify(NoticeLevel::Error, i18n::fmt("读取目录失败：{e}", &[("e", &e.to_string())]));
                Task::none()
            }
            Message::RenamePressInside => {
                self.rename_press_inside = true;
                Task::none()
            }
            _ => Task::none(),
        }
    }


    /// 删除文件/文件夹（不可恢复；菜单内已就地确认）。Ok 携带目标相对路径。
    /// 表格文件随删图片附件目录（按 tableId 划分；读不到 id 跳过，不拦截删除本身）。
    /// 空间模式：文件直删，文件夹直接落删（needsConfirm 的探测在菜单删除入口，不在此处）。
    pub(crate) fn delete_entry(&mut self, rel: &str, is_dir: bool) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            // 本入口即「用户已确认」（菜单内二段确认已过）：文件夹直接落删，不再探测
            return space_actions::space_delete_entry(self, rel, is_dir, true);
        }
        let Some(root) = self.vault.root().ok() else { return Task::none() };
        let gen = self.epoch();
        let parent = atelyx_core::vault::parent_rel(rel);
        let rel_for_task = rel.to_string();
        let rel_for_follow = rel.to_string();
        Task::perform(
            async move {
                // 删除前读取：附件目录按表 id 定位（文件夹递归收集其下 .atb），文件删掉后无从读取；
                // 收集在后台线程执行（大文件夹递归解析不阻塞 UI）
                let rel = rel_for_task.clone();
                let root_for_scan = root.clone();
                let attachment_dirs = tokio::task::spawn_blocking(move || vault::table_attachment_dirs(&root_for_scan, &rel, is_dir))
                    .await
                    .unwrap_or_default();
                let result = if is_dir {
                    vault::delete_folder(&root, &rel_for_task, true).map(|_| rel_for_task)
                } else {
                    vault::delete_vault_file(&root, &rel_for_task).map(|_| rel_for_task)
                };
                // 图片附件目录随表私有：删除后尽力清理（残留不拦截删除本身）
                if result.is_ok() {
                    vault::purge_table_attachments(attachment_dirs);
                }
                result
            },
            move |result| {
                Message::OpDone(
                    gen,
                    parent,
                    result,
                    FollowUp::Deleted { rel: rel_for_follow, is_dir },
                )
            },
        )
    }


    /// 递归展开用的目录读取（带世代守卫：在途任务不跨仓库落地）。
    fn load_children_for_expand(&mut self, rel: &str) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::space_load_children_for_expand(self, rel);
        }
        let Ok(root) = self.vault.root() else {
            return Task::none();
        };
        let Ok(exclude) = self.vault.exclude_folders() else {
            return Task::none();
        };
        let rel = rel.to_string();
        let rel_for_cb = rel.clone();
        let gen = self.epoch();
        Task::perform(
            async move { vault::read_dir_entries(&root, &rel, &exclude) },
            move |result| Message::ExpandChildrenLoaded(rel_for_cb, gen, result),
        )
    }


    /// 创建同目录副本（文件字节复制 + .atlx/.atb 重生成 id；文件夹递归复制含 id 重生成）。
    /// 目标名同名自动加序号，实际落点经 OpDone 回传。空间模式 = copy 端点 + id 重建。
    fn duplicate_entry(&mut self, rel: &str, is_dir: bool) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::space_duplicate_entry(self, rel, is_dir);
        }
        let Some(root) = self.vault.root().ok() else { return Task::none() };
        let gen = self.epoch();
        let parent = atelyx_core::vault::parent_rel(rel);
        let name = rel.rsplit('/').next().unwrap_or(rel).to_string();
        let rel = rel.to_string();
        let is_dir_for_task = is_dir;
        let parent_for_task = parent.clone();
        Task::perform(
            async move {
                let parent = parent_for_task;
                if is_dir_for_task {
                    // 副本场景源名必须视为已占用（exclude 传空串），否则首个候选 = 源名自复制
                    let target = dedupe_sibling(&root, &parent, &name, None, "")?;
                    vault::copy_folder(&root, &rel, &full_rel(&parent, &target))?;
                    Ok(full_rel(&parent, &target))
                } else {
                    let (stem, ext) = match name.rfind('.') {
                        Some(0) | None => (name.clone(), String::new()),
                        Some(i) => (name[..i].to_string(), name[i..].to_string()),
                    };
                    let target = dedupe_sibling(&root, &parent, &stem, Some(&ext), "")?;
                    let new_rel = full_rel(&parent, &target);
                    let src = vault::safe_join(&root, &rel, false)?;
                    let dst = vault::safe_join(&root, &new_rel, true)?;
                    std::fs::copy(&src, &dst).map_err(|e| i18n::fmt("复制文件失败：{e}", &[("e", &e.to_string())]))?;
                    vault::regenerate_file_id(&dst)?;
                    Ok(new_rel)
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


}
