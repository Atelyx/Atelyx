//! 仓库 / 全局配置回执与外观写入。
use iced::Task;
use atelyx_core::{credentials, vault};
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::chat_actions;
use crate::color_picker_actions;
use crate::settings_view;
use crate::space_actions;
use crate::{App, Message, RepoKind};

impl App {
    /// 仓库与全局配置落地：config、提示词标记、文件夹颜色、Agent 清单、全局配置回执与启动提示。
    pub(crate) fn handle_config(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ConfigSaved(gen, Err(e)) => {
                if gen != self.epoch() {
                    return Task::none();
                }
                self.notify(NoticeLevel::Error, i18n::fmt("保存配置失败：{e}", &[("e", &e.to_string())]));
                Task::none()
            }
            Message::ConfigSaved(gen, Ok(())) => {
                if gen != self.epoch() {
                    return Task::none();
                }
                // 供应商删除挂起的密钥链清理：配置落盘成功才执行（失败保留原状）
                if let Some((scope, id)) = self.ai.provider_key_delete_pending.take() {
                    if let Err(e) = credentials::delete_provider_key(&scope, &id) {
                        self.notify(NoticeLevel::Warning, i18n::fmt("密钥链清理失败：{e}", &[("e", &e.to_string())]));
                    }
                }
                Task::none()
            }
            Message::ColorPicker(msg) => color_picker_actions::update(self, msg),
            Message::CollabColorSet(color) => {
                self.global.collab_color = Some(color);
                // 换色后立即刷新笔记 / 表格在场身份，对端不必等到下一次选区事件
                space_actions::collab_after_caret(self);
                space_actions::table_collab_sync(self);
                space_actions::canvas_collab_sync(self);
                self.save_global_now();
                Task::none()
            }
            Message::FolderColorSet(rel, color) => self.set_folder_color(&rel, color),
            Message::FolderColorsLoaded(gen, result) => {
                if gen == self.epoch() {
                    match result {
                        Ok(colors) => self.folder_colors = colors,
                        Err(e) => self.notify(NoticeLevel::Error, i18n::fmt("保存文件夹颜色失败：{e}", &[("e", &e.to_string())])),
                    }
                }
                Task::none()
            }
            Message::VaultMetaLoaded(gen, Ok((config, prompts, colors))) => {
                if gen != self.epoch() {
                    return Task::none();
                }
                // 配置基线先整份留存（设置-AI 的展示与提交基线），字段抽取沿用既有会话态
                self.repo_config = config.clone();
                self.arm_commit = None;
                self.file_sort = config
                    .file_explorer_sort
                    .unwrap_or_else(|| "mtime-desc".to_string());
                self.exclude_folders = config.exclude_folders.unwrap_or_default();
                self.attachment_folder = config.attachment_folder;
                self.entry_scene_id = config.entry_scene_id;
                self.prompt_notes = prompts;
                self.folder_colors = colors;
                // Agent 名册随容器装载（会话的 agentId / 提示词 / 工具集不依赖打开设置页）
                let mut task = settings_view::ai::load_agents(self);
                // 会话真源装载（进仓 / 切仓 / 进空间；同源幂等）：空间后端是阻塞 HTTP，
                // 装载落在自建线程上并回执；本地同步完成
                task = task.chain(match &self.repo_kind {
                    RepoKind::Space(_) => chat_actions::load_space_sessions(self),
                    RepoKind::Local => {
                        match self.vault_root.clone() {
                            Some(root) => chat_actions::load_vault(self, &root),
                            None => chat_actions::detach_vault(self),
                        }
                        Task::none()
                    }
                });
                task
            }
            Message::VaultMetaLoaded(_, Err(_)) => Task::none(),
            Message::AgentsLoaded(gen, result) => {
                if gen == self.epoch() {
                    match result {
                        Ok(agents) => {
                            // 内置 Agent 缺失即补：本地写盘（种子补齐落 agents.json），
                            // 空间仅内存补齐（种子不是用户操作，不改团队共享清单）
                            let disk_len = agents.len();
                            let seeded = atelyx_core::vault::ensure_builtin_agents(agents);
                            // 以「种子是否新增条目」判定（比较磁盘名单而非内存——内存可能只是还没跟上
                            // 最近一次保存的回执），避免每次改名都追加一次相同内容的写盘
                            let added = seeded.len() > disk_len;
                            self.agents = seeded;
                            settings_view::ai::ensure_selection(self);
                            // 本地缺失写盘；空间不动团队共享清单（种子仅在内存生效）。
                            // 先更新内存再写：写后回执名单齐备，种子不再新增，不会二次保存
                            if added {
                                if let crate::RepoKind::Local = self.repo_kind {
                                    let agents = self.agents.clone();
                                    return settings_view::ai::save_agents_pub(self, agents);
                                }
                            }
                        }
                        Err(e) => self.notify(NoticeLevel::Error, i18n::fmt("Agent 配置读取失败：{e}", &[("e", &e.to_string())])),
                    }
                }
                Task::none()
            }
            Message::GlobalSaved(Err(e)) => {
                self.notify(NoticeLevel::Error, i18n::fmt("最近仓库列表保存失败：{e}", &[("e", &e.to_string())]));
                Task::none()
            }
            Message::GlobalSaved(Ok(())) => Task::none(),
            Message::StartupNotice(text) => {
                self.notify(NoticeLevel::Error, text);
                Task::none()
            }
            _ => Task::none(),
        }
    }


    /// 设置/清除文件夹图标颜色（None = 恢复默认即删键；回执重读对齐）。
    fn set_folder_color(&mut self, rel: &str, color: Option<String>) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::space_set_folder_color(self, rel, color);
        }
        let Some(root) = self.vault.root().ok() else { return Task::none() };
        let rel = rel.to_string();
        let gen = self.epoch();
        let writes = self.vault.writes.clone();
        Task::perform(
            async move {
                // 读改写在写盘队列执行序内完成：连续换色不会互相覆盖（后提交者胜）
                writes
                    .bulk(move || {
                        let mut colors = vault::read_folder_colors_file(&root)?;
                        match color {
                            Some(c) => colors.insert(rel, c),
                            None => colors.remove(&rel),
                        };
                        vault::write_folder_colors_file(&root, &colors)?;
                        Ok(colors)
                    })
                    .await
            },
            move |result| Message::FolderColorsLoaded(gen, result),
        )
    }


}
