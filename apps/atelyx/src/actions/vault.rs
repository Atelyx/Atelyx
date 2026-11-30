//! 仓库打开与元数据刷新。
use std::time::Instant;
use iced::Task;
use iced::widget::text_editor;
use atelyx_core::vault;
use atelyx_core::open_files::DocKind;
use atelyx_core::plugin_runtime::FileChangeKind;
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::canvas_actions;
use crate::canvas_chat;
use crate::layout_view;
use crate::open_route;
use crate::plugin_actions;
use crate::recent_view;
use crate::space_actions;
use crate::table_actions;
use crate::{App, FollowUp, Message, PendingAfterFlush, RepoKind, collect_md_files};

impl App {
    /// 仓库与文件生命周期：选仓切仓、打开文件与载入回执、文件操作回执、文件计数、最近仓库维护。
    pub(crate) fn handle_vault(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::PickVault => self.gate(PendingAfterFlush::PickVault),
            Message::VaultPicked(Ok(path)) => {
                // 系统目录选择器选定：记为最近切仓目标，过 gate（选择器打开期间的输入先落盘）
                self.vault_switch_target = Some(path.clone());
                self.gate(PendingAfterFlush::SelectVault { path, from_boot: false })
            }
            Message::VaultPicked(Err(e)) => {
                self.notify(NoticeLevel::Error, e);
                Task::none()
            }
            Message::SelectVault { path, from_boot } => {
                // 记录目标：flush 回放时据此丢弃被更晚点选取代的切换
                self.vault_switch_target = Some(path.clone());
                self.gate(PendingAfterFlush::SelectVault { path, from_boot })
            }
            Message::OpenFile(rel) => self.gate(PendingAfterFlush::OpenFile(rel)),
            Message::FileLoaded(gen, rel, Ok(text)) => {
                if gen != self.epoch() || self.ui.last_note_file.as_deref() != Some(rel.as_str()) {
                    return Task::none();
                }
                // 内容载入成功即登记最近打开（本地与空间模式同链回执）
                recent_view::record(self, &rel, recent_view::RecentKind::Note);
                // UTF-8 BOM 是编码标记不是正文：载入即剥。留着会让首行标题 / 列表全部退化成段落，
                // 且渲染与编辑面各自按不同起点切正文，落点与光标整体错位
                let text = text.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(text);
                // 磁盘事实（去 BOM）：基线与合流祖先用它，合并结果只进编辑面
                let disk = text.clone();
                // 同文件重载（协作文档还挂在本文件）：CRDT 文档可能已含对端尚未落盘的差分，
                // 直接用回读文本覆盖正文会让两侧分叉——随后本端输入会把这些差分当删除广播出去
                let text = if self.note_collab_file.as_deref() == Some(rel.as_str()) {
                    match self.note_collab.as_ref().and_then(|nc| nc.current_text()) {
                        Some(doc_text) if doc_text != text => {
                            // 本端有未落盘改动时草稿优先：重载不得回退正在输入的内容
                            if self.dirty {
                                self.notify(NoticeLevel::Info, i18n::t("笔记有未保存改动，已保留本端内容"));
                                return Task::none();
                            }
                            let base = self.space_note_flushed.clone().unwrap_or_default();
                            if atelyx_core::merge3::merge3_conflict(&base, &doc_text, &text) {
                                self.notify(NoticeLevel::Warning, i18n::t("该笔记有并发修改，已保留本端内容"));
                                return Task::none();
                            }
                            atelyx_core::merge3::merge3(
                                &base,
                                &doc_text,
                                &text,
                                atelyx_core::merge3::ConflictSide::Ours,
                            )
                        }
                        _ => text,
                    }
                } else {
                    text
                };
                self.note_text = text.clone();
                // 基线只认磁盘：CRDT 独有的差分不算落盘事实，下一笔合流会以磁盘为祖先再并进来
                self.note_base = disk.clone();
                self.reset_note_rows();
                // 空间模式：载入成功即磁盘基线（三方合流的祖先）
                self.space_note_flushed =
                    matches!(self.repo_kind, RepoKind::Space(_)).then(|| disk.clone());
                self.source_editor = text_editor::Content::with_text(&self.note_text);
                self.edit.reset(0);
                self.dirty = false;
                self.props.loading = false;
                self.note_load_error = None;
                self.reset_props();
                self.backlinks.clear();
                // 换文件即换索引面：上一篇的「索引不可用」不得挂到新文件上
                self.backlinks_error = None;
                self.history.clear();
                self.reset_note_media();
                self.refresh_preview();
                self.refresh_edit();
                self.notify(NoticeLevel::Success, i18n::t("已打开"));
                // 同文件重载合流后把文档静默对齐到正文（远端已在文档里的差分保持在场，不重播上行）
                if self.note_collab_file.as_deref() == Some(rel.as_str()) {
                    let aligned = self.note_text.clone();
                    if let Some(nc) = self.note_collab.as_mut() {
                        nc.align_silent(&aligned);
                    }
                }
                // 空间模式：笔记接入协作文档（内容已就位，基线通告 + 握手 + 身份帧）
                if matches!(self.repo_kind, RepoKind::Space(_)) {
                    space_actions::collab_note_loaded(self, &rel);
                }
                self.refresh_backlinks().chain(self.reload_history()).chain(self.after_any_flush())
            }
            Message::FileLoaded(gen, rel, Err(e)) => {
                // 只有当前文件、当前世代的载入失败才清编辑面：过期回执（快速连点文件 /
                // 切仓库）不得把已打开笔记的正文清空
                if gen != self.epoch() || self.ui.last_note_file.as_deref() != Some(rel.as_str()) {
                    return Task::none();
                }
                // 载入失败必须清空编辑器：last_note_file 已指向新文件，残留旧内容
                // 会让 Ctrl+S 把旧内容写进新路径；空间合流基线与协作绑定同样不得残留
                self.note_text.clear();
                self.note_base.clear();
                self.source_editor = text_editor::Content::new();
                self.edit.reset(0);
                self.edit_doc = None;
                self.edit_meta.clear();
                self.dirty = false;
                self.preview_doc = None;
                self.reset_note_rows();
                self.props.loading = false;
                self.reset_props();
                self.space_note_flushed = None;
                self.note_collab = None;
                self.note_collab_file = None;
                self.note_collab_channel = None;
                self.remote_cursors.clear();
                self.note_load_error = Some(e.clone());
                self.notify(NoticeLevel::Error, e);
                // 载入失败同样收尾：「放弃改动」后挂起的关窗 / 切换不得因一次重读失败继续悬挂
                self.after_any_flush()
            }
            Message::FileCount(gen, Ok(n)) => {
                if gen != self.epoch() {
                    return Task::none();
                }
                self.file_count = Some(n);
                Task::none()
            }
            Message::FileCount(_, Err(e)) => {
                self.file_count = None;
                self.notify(NoticeLevel::Error, i18n::fmt("统计文件失败：{e}", &[("e", &e.to_string())]));
                Task::none()
            }
            Message::FileTreeRefresh => {
                // 磁盘无监听：刷新钮同时认领外部换掉的图片（含空间来源；画布引用整批重读）
                let images = self
                    .reload_changed_images(true)
                    .chain(canvas_actions::reload_image_refs(self));
                self.refresh_file_tree().chain(images)
            }
            Message::RemoveVaultAsk(root) => {
                // 进弹层确认 pane（与删除确认同形）：条目留在当前菜单内二段确认
                self.remove_vault_confirm = Some(root);
                self.popup_pane = 1;
                Task::none()
            }
            Message::RemoveVaultConfirm(root) => {
                self.dismiss_popup();
                self.remove_vault_confirm = None;
                self.global.remove_vault(&root);
                self.save_global()
            }
            Message::RemoveVaultCancel => {
                self.remove_vault_confirm = None;
                self.popup_pane = 0;
                Task::none()
            }
            Message::OpDone(gen, dir, Ok(final_rel), mut follow) => {
                if gen != self.epoch() {
                    return Task::none();
                }
                self.dismiss_popup();
                // 重命名去重判定：实际落点与请求名不同 = 发生了去重，提醒条告知，
                // 且「打开中笔记跟随」必须按实际落点（否则指向幽灵路径）
                if let FollowUp::Renamed { to, .. } = &mut follow {
                    if *to != final_rel {
                        let old_name = to.rsplit('/').next().unwrap_or(to);
                        let new_name = final_rel.rsplit('/').next().unwrap_or(&final_rel);
                        self.rename_notice = Some(layout_view::RenameNotice {
                            text: i18n::fmt("「{old_name}」已存在，已重命名为「{new_name}」", &[("old_name", old_name), ("new_name", new_name)]),
                            at: Instant::now(),
                            at_title: self.rename_origin_at_title,
                        });
                        *to = final_rel;
                    }
                }
                if let FollowUp::Renamed { to, announce, .. } = &follow {
                    if *announce {
                        let dir = atelyx_core::vault::parent_rel(to);
                        self.notify(
                            NoticeLevel::Success,
                            if dir.is_empty() {
                                "已移到根目录".to_string()
                            } else {
                                let name = dir.rsplit('/').next().unwrap_or(&dir);
                                i18n::fmt("已移到「{name}」", &[("name", name)])
                            },
                        );
                    }
                } else {
                    self.notify(NoticeLevel::Success, i18n::t("完成"));
                }
                // 宿主发起的文件操作成功后广播（改名按去重后的实际落点；原地改名不重复告知）
                match &follow {
                    FollowUp::Created { rel } => {
                        self.plugins.on_file_changed(rel, FileChangeKind::Created, None);
                    }
                    FollowUp::Renamed { from, to, .. } if from != to => {
                        self.plugins.on_file_changed(
                            to,
                            FileChangeKind::Renamed,
                            Some(from.as_str()),
                        );
                    }
                    FollowUp::Deleted { rel, .. } => {
                        self.plugins.on_file_changed(rel, FileChangeKind::Deleted, None);
                    }
                    _ => {}
                }
                let follow_task = self.apply_follow(&follow);
                // 引用同步代写了打开中的笔记（rewritten 键 = 落盘后路径，与跟随后的
                // last_note_file 比对）：磁盘正文已变，重读对齐——改名/移动的 gate 已先
                // flush，此刻无未落盘输入可丢
                let mut reload_note: Option<String> = None;
                if let FollowUp::Renamed { rewritten, .. } = &follow {
                    if let Some(f) = self.ui.last_note_file.clone() {
                        if rewritten.contains(&f) {
                            reload_note = Some(f);
                        }
                    }
                }
                // 目录改名/移动：children 缓存按前缀跟随（展开集已在 apply_follow 换路，
                // 缓存不跟随会让移动后的已展开目录显示「展开但空」）
                if let FollowUp::Renamed { from, to, .. } = &follow {
                    self.follow_children_cache(from, to);
                }
                // 空间模式 children 切片自整树缓存：结构变更后必须先拉新树，
                // 否则切片复用旧树（新建文件不显示）；Renamed 的源/目标目录已含在整树内
                let mut refresh = if matches!(self.repo_kind, RepoKind::Space(_)) {
                    space_actions::refresh_space_tree(self)
                } else {
                    self.load_children(&dir)
                };
                if !matches!(self.repo_kind, RepoKind::Space(_)) {
                    if let FollowUp::Renamed { from, .. } = &follow {
                        let from_dir = atelyx_core::vault::parent_rel(from);
                        if from_dir != dir {
                            refresh = refresh.chain(self.load_children(&from_dir));
                        }
                    }
                }
                // 改名会换掉表格会话路径：在途图片回执按旧路径丢弃，这里按新路径补拉
                let images = table_actions::ensure_image_loads(self).unwrap_or_default();
                let mut next = refresh
                    .chain(images)
                    .chain(follow_task)
                    .chain(self.refresh_note_files())
                    .chain(self.refresh_tag_vocab())
                    .chain(self.refresh_backlinks());
                if matches!(follow, FollowUp::Renamed { .. }) {
                    next = next.chain(self.load_vault_meta());
                }
                if let Some(rel) = reload_note {
                    next = next.chain(self.load_note(&rel));
                }
                next
            }
            Message::OpDone(gen, _, Err(e), _) => {
                if gen != self.epoch() {
                    return Task::none();
                }
                self.notify(NoticeLevel::Error, e);
                Task::none()
            }
            _ => Task::none(),
        }
    }


    /// 反链扫描：指纹增量刷新 wiki 索引后查询当前笔记（spawn_blocking，回执 gen 守卫）。
    pub(crate) fn refresh_backlinks(&self) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::refresh_space_backlinks(self);
        }
        let Some(rel) = self.ui.last_note_file.clone() else { return Task::none() };
        let gen = self.epoch();
        let state = self.vault.clone();
        let title = rel.rsplit('/').next().unwrap_or(&rel).trim_end_matches(".md").to_string();
        let rel_for_cb = rel.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let (root, exclude, _) = state.session_snapshot()?;
                    let mut guard = state.wiki.lock().map_err(|e| e.to_string())?;
                    let index = guard.get_or_insert_with(Default::default);
                    vault::refresh_wiki_index(&root, &exclude, index)?;
                    Ok(vault::query_wiki_backlinks(index, &title, &rel))
                })
                .await
                .map_err(|e| e.to_string())?
            },
            move |result| Message::BacklinksLoaded(gen, rel_for_cb, result),
        )
    }


    /// 标签词汇表扫描（spawn_blocking；候选按 count 降序）。
    pub(crate) fn refresh_tag_vocab(&self) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::refresh_space_tags(self);
        }
        let gen = self.epoch();
        let state = self.vault.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let (root, exclude, _) = state.session_snapshot()?;
                    let mut guard = state.tags.lock().map_err(|e| e.to_string())?;
                    let index = guard.get_or_insert_with(Default::default);
                    vault::refresh_tag_index(&root, &exclude, index)?;
                    Ok(vault::aggregate_tag_counts(index))
                })
                .await
                .map_err(|e| e.to_string())?
            },
            move |result| Message::TagVocabLoaded(gen, result),
        )
    }


    /// 全仓库笔记清单（双链候选数据源；树序）。空间模式由整树回执填充，此处直通。
    pub(crate) fn refresh_note_files(&self) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return Task::none();
        }
        let gen = self.epoch();
        let state = self.vault.clone();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let (root, exclude, _) = state.session_snapshot()?;
                    let tree = vault::list_vault_tree(&root, &exclude)?;
                    let mut files = Vec::new();
                    collect_md_files(&tree, &mut files);
                    Ok(files)
                })
                .await
                .map_err(|e| e.to_string())?
            },
            move |result| Message::NoteFilesLoaded(gen, result),
        )
    }


    /// 文件操作成功后对「打开中的笔记」的跟随：改名换前缀、删除清空；目录改名/移动同步展开集。
    /// 删除掉活动项而同类还有别的打开项时换入最近激活项（返回载入任务）。
    pub(crate) fn apply_follow(&mut self, follow: &FollowUp) -> Task<Message> {
        match follow {
            FollowUp::None => Task::none(),
            FollowUp::Created { .. } => Task::none(),
            FollowUp::Renamed { from, to, .. } => {
                let remap = |p: &str| atelyx_core::path::remap_prefix(p, from, to);
                // 展开集路径跟随（目录改名/移动；文件路径不会成为展开键，前缀判空转无害）
                for d in &mut self.ui.file_explorer_expanded {
                    if let Some(next) = remap(d) {
                        *d = next;
                    }
                }
                // 集合与停放会话的路径随改名 / 移动更新（打开文件集合是路径唯一真源）
                self.open_files.rename_prefix(from, to);
                for s in self.tables.values_mut() {
                    if let Some(next) = remap(&s.file) {
                        s.file = next.clone();
                        s.data.title = layout_view::file_label(&next);
                    }
                }
                for s in self.canvases.values_mut() {
                    if let Some(next) = remap(&s.file) {
                        s.file = next.clone();
                        s.data.title = layout_view::file_label(&next);
                    }
                }
                if let Some(next) = self.ui.last_note_file.as_deref().and_then(remap) {
                    self.ui.last_note_file = Some(next);
                    self.schedule_persist();
                }
                if let Some(s) = &mut self.table {
                    if let Some(next) = remap(&s.file) {
                        s.file = next.clone();
                        // 会话内嵌标题跟随文件名（标题不由内容保存落盘，不置脏）
                        s.data.title = layout_view::file_label(&next);
                    }
                }
                if let Some(next) = self.ui.last_table_file.as_deref().and_then(remap) {
                    self.ui.last_table_file = Some(next);
                    self.schedule_persist();
                }
                if let Some(s) = &mut self.canvas {
                    if let Some(next) = remap(&s.file) {
                        s.file = next.clone();
                        // 会话内嵌标题跟随文件名（标题不由内容保存落盘，不置脏）
                        s.data.title = layout_view::file_label(&next);
                    }
                }
                if let Some(next) = self.ui.last_canvas_file.as_deref().and_then(remap) {
                    self.ui.last_canvas_file = Some(next);
                    self.schedule_persist();
                }
                // 打开中的插件文档跟随路径：插件按 host:doc.open 给的路径读文件，
                // 停旧路径会让它后续保存写到已不存在的位置
                let doc_next = self.doc_open.as_ref().and_then(|d| remap(&d.path));
                if let Some(next) = doc_next {
                    if let Some(doc) = self.doc_open.as_mut() {
                        let old = std::mem::replace(&mut doc.path, next.clone());
                        let (plugin_id, surface_id) = (doc.plugin_id.clone(), doc.surface_id.clone());
                        self.plugins.notify_doc_close(&plugin_id, &surface_id, &old);
                        self.plugins.notify_doc_open(&plugin_id, &surface_id, &next);
                    }
                    self.ui.last_doc_file = Some(next);
                    self.schedule_persist();
                }
                space_actions::collab_follow_rename(self, from, to);
                Task::none()
            }
            FollowUp::Deleted { rel, is_dir } => {
                // 集合按磁盘事实移除：被删的实例（含停放会话）不再属于打开文件
                let doomed: Vec<String> = self
                    .open_files
                    .items()
                    .iter()
                    .filter(|d| {
                        if *is_dir {
                            atelyx_core::path::under(&d.path, rel)
                        } else {
                            d.path == *rel
                        }
                    })
                    .map(|d| d.id.clone())
                    .collect();
                if !doomed.is_empty() {
                    self.notify(NoticeLevel::Info, i18n::t("文件已被删除，已从打开文件移除"));
                }
                for id in doomed {
                    self.notes.remove(&id);
                    self.tables.remove(&id);
                    self.canvases.remove(&id);
                    self.open_files.close(&id);
                }
                let hit = self.ui.last_note_file.as_deref().is_some_and(|f| {
                    if *is_dir {
                        atelyx_core::path::under(f, rel)
                    } else {
                        f == rel
                    }
                });
                if hit {
                    // 空间模式先摘协作绑定（离场帧 + presence 回收）再清编辑态
                    if matches!(self.repo_kind, RepoKind::Space(_)) {
                        space_actions::collab_unbind_note(self);
                    }
                    self.ui.last_note_file = None;
                    self.note_text.clear();
                    self.source_editor = text_editor::Content::new();
                    self.edit.reset(0);
                    self.edit_doc = None;
                    self.edit_meta.clear();
                    self.preview_doc = None;
                    self.dirty = false;
                    self.save_error = None;
                    self.schedule_persist();
                }
                let hit_table = self.ui.last_table_file.as_deref().is_some_and(|f| {
                    if *is_dir {
                        atelyx_core::path::under(f, rel)
                    } else {
                        f == rel
                    }
                });
                if hit_table {
                    self.ui.last_table_file = None;
                    self.table = None;
                    if matches!(self.repo_kind, RepoKind::Space(_)) {
                        space_actions::send_presence(self);
                    }
                    self.schedule_persist();
                }
                let hit_canvas = self.ui.last_canvas_file.as_deref().is_some_and(|f| {
                    if *is_dir {
                        atelyx_core::path::under(f, rel)
                    } else {
                        f == rel
                    }
                });
                if hit_canvas {
                    self.ui.last_canvas_file = None;
                    canvas_chat::detach_canvas(self);
                    self.canvas = None;
                    if matches!(self.repo_kind, RepoKind::Space(_)) {
                        space_actions::send_presence(self);
                    }
                    self.schedule_persist();
                }
                // 打开中的插件文档被删 / 所在目录被删：实例随磁盘事实关闭
                let hit_doc = self.doc_open.as_ref().is_some_and(|d| {
                    if *is_dir {
                        atelyx_core::path::under(&d.path, rel)
                    } else {
                        d.path == *rel
                    }
                });
                if hit_doc {
                    let _ = plugin_actions::close_doc(self);
                }
                // 活动项被删而同类还有打开项：换入最近激活项（否则面板顶着停放项的文件名显示空会话）
                let mut promote = Task::none();
                if self.ui.last_note_file.is_none() {
                    promote = promote.chain(self.promote_kind(DocKind::Note));
                }
                if self.ui.last_table_file.is_none() {
                    promote = promote.chain(self.promote_kind(DocKind::Table));
                }
                if self.ui.last_canvas_file.is_none() {
                    promote = promote.chain(self.promote_kind(DocKind::Canvas));
                }
                promote
            }
        }
    }


    /// 该类型还有打开项时换入最近激活的一个（无打开项 = 无动作）。
    fn promote_kind(&mut self, kind: DocKind) -> Task<Message> {
        let Some(path) = open_route::doc_path(self, &kind) else { return Task::none() };
        let Some(id) = self.open_files.find_by_path(&path).map(|d| d.id.clone()) else {
            return Task::none();
        };
        self.activate_instance(&id)
    }


    /// 目录改名/移动后的文件树子目录缓存按前缀换路（精确命中与 `from/` 前缀两种）。
    pub(crate) fn follow_children_cache(&mut self, from: &str, to: &str) {
        self.children = self
            .children
            .drain()
            .map(|(k, v)| match atelyx_core::path::remap_prefix(&k, from, to) {
                Some(next) => (next, v),
                None => (k, v),
            })
            .collect();
    }


    /// 仓库文件总数（排除隐藏/排除夹的树扫描；打开仓库后一次）。
    /// 空间模式由整树回执填充（count_tree_files），此处直通。
    pub(crate) fn count_files(&self) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return Task::none();
        }
        let Ok(root) = self.vault.root() else { return Task::none() };
        let Ok(exclude) = self.vault.exclude_folders() else { return Task::none() };
        let gen = self.epoch();
        Task::perform(
            async move {
                vault::list_vault_tree(&root, &exclude)
                    .map(|nodes| nodes.iter().filter(|n| !n.is_dir).count())
                    .map_err(|e| e.to_string())
            },
            move |result| Message::FileCount(gen, result),
        )
    }


    /// 读取仓库元数据（仓库配置 / 提示词标记 / 文件夹颜色；缺省回落不阻塞）。
    pub(crate) fn load_vault_meta(&self) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::load_space_meta(self);
        }
        let Some(root) = self.vault.root().ok() else { return Task::none() };
        let gen = self.epoch();
        Task::perform(
            async move {
                let config = vault::read_vault_config(&root)?;
                let prompts = vault::read_prompt_notes_file(&root).unwrap_or_default();
                let colors = vault::read_folder_colors_file(&root).unwrap_or_default();
                Ok((config, prompts, colors))
            },
            move |result| Message::VaultMetaLoaded(gen, result),
        )
    }


    /// 文件树结构刷新（工具栏刷新钮）：磁盘无监听，外部改动只能靠这里与切仓库感知。
    /// 本地 = 目录缓存整体重读（按当前展开集）+ 文件计数与笔记名册重取；
    /// 空间 = 整树重拉（服务端真源，切片缓存由回执重建）。
    fn refresh_file_tree(&mut self) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::refresh_space_tree(self);
        }
        if self.vault_root.is_none() {
            return Task::none();
        }
        let expanded = self.ui.file_explorer_expanded.clone();
        // 展开集外的目录缓存先丢弃（收起状态看不到，避免留下过期切片）；
        // 可见目录保留旧值到重读回执，刷新期间不闪空
        self.children.retain(|dir, _| expanded.contains(dir));
        let mut task = Task::none();
        for dir in expanded {
            task = task.chain(self.load_children(&dir));
        }
        task.chain(self.count_files()).chain(self.refresh_note_files())
    }


    /// 读 note 视图文件内容（仓库切换恢复与文件点击共用；根在发起时冻结，
    /// 任务在途时切换仓库不会让读盘落到新仓库路径）。
    pub(crate) fn load_note(&self, rel: &str) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::space_load_note(self, rel);
        }
        let Ok(root) = self.vault.root() else {
            return Task::none();
        };
        let gen = self.epoch();
        let rel = rel.to_string();
        let rel_for_cb = rel.clone();
        Task::perform(
            async move {
                let path = vault::safe_join(&root, &rel, false)?;
                let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                String::from_utf8(bytes)
                    .map_err(|_| "非 UTF-8 文本文件，暂不支持打开".to_string())
            },
            move |result| Message::FileLoaded(gen, rel_for_cb, result),
        )
    }


}
