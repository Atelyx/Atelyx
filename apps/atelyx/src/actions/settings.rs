//! 设置页消息。
use iced::Task;
use atelyx_core::vault;
use crate::ui::i18n;
use crate::ui::notify::Level as NoticeLevel;
use crate::autostart;
use crate::settings_view;
use crate::space_actions;
use crate::ui;
use crate::update;
use crate::{App, Message, RepoKind};

impl App {
    /// 设置整页：整页开关与 tab、字号与字体、通用/编辑器/文件/工作区选项、快捷键录制、重建链接。
    pub(crate) fn handle_settings(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::RebuildLinks(m) => settings_view::editor::on_msg(self, m),
            Message::SettingsToggle => {
                self.settings_open = !self.settings_open;
                self.dismiss_popup();
                // 打开设置页刷新开机自启缓存（用户可能在系统侧改过启动项）
                if self.settings_open {
                    self.autostart_enabled = Some(autostart::enabled());
                }
                Task::none()
            }
            // 托盘「设置」：只打开不关闭，已打开时保持当前分区
            Message::SettingsOpen => {
                self.settings_open = true;
                self.dismiss_popup();
                self.autostart_enabled = Some(autostart::enabled());
                Task::none()
            }
            Message::SettingsTab(tab) => {
                // 切分区即取消快捷键录制（录制行不在新分区，防录制态悬挂吃键）
                self.shortcut_recording = None;
                self.settings_tab = tab.clone();
                // 协作页打开即拉设备会话列表（有登录身份才有内容）
                if tab == "collab" && self.global.last_identity.is_some() {
                    return space_actions::fetch_devices(self);
                }
                // 通用页打开即刷新开机自启缓存
                if tab == "general" {
                    self.autostart_enabled = Some(autostart::enabled());
                }
                // AI 页打开即拉 Agent 配置清单（并兜底选中首项）
                if tab == "ai" {
                    settings_view::ai::ensure_selection(self);
                    return settings_view::ai::load_agents(self);
                }
                // 插件页打开即刷新已装列表
                if tab == "plugins" {
                    return settings_view::plugins::update(self, settings_view::plugins::PluginsMsg::Refresh);
                }
                Task::none()
            }
            Message::Ai(msg) => settings_view::ai::update(self, msg),
            Message::Plugins(msg) => settings_view::plugins::update(self, msg),
            Message::FontSizeInput(v) => {
                let digits: String = v.chars().filter(|c| c.is_ascii_digit()).take(2).collect();
                // 合法档位实时生效并落盘；非法值不动当前生效字号
                if let Ok(size) = digits.parse::<u32>() {
                    if (12..=20).contains(&size) && size != self.global.font_size {
                        self.global.font_size = size;
                        ui::palette::set_ui_base(size);
                        // 编辑面块度量以行高换算落点，字号变更须随基字号重建
                        self.reset_note_metrics();
                        self.refresh_edit();
                        if let Some(t) = self.table.as_mut() {
                            t.rebuild_layout();
                        }
                        // 画布世界层字号由 fs_* 实时取基字号，内容缓存须显式作废
                        if let Some(c) = self.canvas.as_mut() {
                            c.redraw();
                        }
                        self.save_global_now();
                    }
                }
                self.font_size_draft = Some(digits);
                Task::none()
            }
            Message::FontSizeCommit => {
                // 清草稿 = 回退显示当前生效值
                self.font_size_draft = None;
                Task::none()
            }
            Message::FontPickerQuery(query) => {
                self.font_picker_query = query;
                Task::none()
            }
            Message::InterfaceFontSet(name) => {
                self.global.font_family = name.clone();
                ui::set_family(name.as_deref());
                self.dismiss_popup();
                // 族名变了，行段度量与编辑面块度量都要按新字体重算
                self.reset_note_metrics();
                self.refresh_edit();
                if let Some(t) = self.table.as_mut() {
                    t.rebuild_layout();
                }
                if let Some(c) = self.canvas.as_mut() {
                    c.redraw();
                }
                self.save_global_now();
                Task::none()
            }
            Message::ThemeSet(mode) => {
                if mode == ui::palette::theme_mode() {
                    return Task::none();
                }
                // 取色是进程单例：先换档再重建界面主题；画布网格与世界层缓存都压着旧底色
                ui::palette::set_theme_mode(mode);
                self.global.theme = mode.key().to_string();
                self.theme = ui::palette::app_theme();
                if let Some(c) = self.canvas.as_mut() {
                    c.theme_changed();
                }
                for c in self.canvases.values_mut() {
                    c.theme_changed();
                }
                self.save_global_now();
                Task::none()
            }
            Message::LanguageSet(pref) => {
                if pref == ui::i18n::preference() {
                    return Task::none();
                }
                // 语言是进程单例：界面每帧按当前语言取词，换档即整面刷新
                ui::i18n::set_preference(pref);
                self.global.language = pref.key().to_string();
                self.save_global_now();
                Task::none()
            }
            Message::AutoRestoreToggle => {
                self.global.auto_restore = !self.global.auto_restore;
                self.save_global_now();
                Task::none()
            }
            Message::AutoUpdateToggle => {
                self.global.auto_update = !self.global.auto_update;
                self.save_global_now();
                // 打开开关立即查一次，不必等下个轮询周期
                if self.global.auto_update && !cfg!(debug_assertions) {
                    return Task::done(Message::Update(update::UpdateMsg::Check { manual: false }));
                }
                Task::none()
            }
            Message::AutostartToggle => {
                let target = !self.autostart_enabled.unwrap_or_else(autostart::enabled);
                if let Err(e) = autostart::set_enabled(target) {
                    self.notify(NoticeLevel::Error, i18n::fmt("设置开机自启失败：{e}", &[("e", &e.to_string())]));
                }
                // 回读系统真实状态：写失败时开关不虚报
                self.autostart_enabled = Some(autostart::enabled());
                Task::none()
            }
            Message::SoftWrapToggle => {
                self.global.soft_wrap = !self.global.soft_wrap;
                self.save_global_now();
                Task::none()
            }
            Message::InPageTitleToggle => {
                self.global.in_page_title = !self.global.in_page_title;
                self.save_global_now();
                Task::none()
            }
            Message::ContentWidthInput(v) => {
                let digits: String = v.chars().filter(|c| c.is_ascii_digit()).take(5).collect();
                self.content_width_draft = Some(digits);
                Task::none()
            }
            Message::ContentWidthCommit => {
                if let Some(w) = self.content_width_draft.take().and_then(|d| d.parse::<u32>().ok()) {
                    if w <= 5000 && w != self.global.content_width {
                        self.global.content_width = w;
                        self.reset_note_metrics();
                        self.save_global_now();
                    }
                }
                Task::none()
            }
            Message::ExcludeFoldersInput(v) => {
                self.exclude_folders_draft = Some(v);
                Task::none()
            }
            Message::ExcludeFoldersCommit => {
                if let Some(draft) = self.exclude_folders_draft.take() {
                    let folders: Vec<String> = draft
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                    if folders != self.exclude_folders {
                        self.exclude_folders = folders.clone();
                        // 空清单删键（缺省 = 无排除，保持 config 干净）
                        let value = if folders.is_empty() {
                            serde_json::Value::Null
                        } else {
                            serde_json::json!(folders)
                        };
                        return self.patch_repo_config(serde_json::json!({ "excludeFolders": value }));
                    }
                }
                Task::none()
            }
            Message::AttachmentFolderInput(v) => {
                self.attachment_folder_draft = Some(v);
                Task::none()
            }
            Message::AttachmentFolderCommit => {
                let folder = self
                    .attachment_folder_draft
                    .take()
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let value = (!folder.is_empty()).then_some(folder);
                if value != self.attachment_folder {
                    self.attachment_folder = value.clone();
                    // 空值发 null = 删键（缺省 = 仓库根目录）
                    return self
                        .patch_repo_config(serde_json::json!({ "attachmentFolder": value }));
                }
                Task::none()
            }
            Message::EntryScenePick(id) => {
                self.dismiss_popup();
                if id != self.entry_scene_id {
                    self.entry_scene_id = id.clone();
                    // None 发 null = 删键（缺省 = 保持上次界面）
                    return self.patch_repo_config(serde_json::json!({ "entrySceneId": id }));
                }
                Task::none()
            }
            Message::SettingsNavCollapse => {
                self.settings_collapsed = !self.settings_collapsed;
                Task::none()
            }
            _ => Task::none(),
        }
    }


    /// 仓库级配置补丁落盘（本地 = patch_vault_config；空间 = 服务端 config.json 读改写）。
    pub(crate) fn patch_repo_config(&mut self, patch: serde_json::Value) -> Task<Message> {
        if matches!(self.repo_kind, RepoKind::Space(_)) {
            return space_actions::space_patch_config(self, patch);
        }
        let Some(root) = self.vault.root().ok() else { return Task::none() };
        let gen = self.epoch();
        Task::perform(
            async move { vault::patch_vault_config(&root, &patch).map(|_| ()) },
            move |result| Message::ConfigSaved(gen, result),
        )
    }


}
