//! 应用更新链路。
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use iced::Task;
use atelyx_core::markdown::LinkForm;
use crate::ui::i18n;
use crate::ui::notify::{Level as NoticeLevel, Notification, Progress as NoticeProgress};
use crate::ui;
use crate::update;
use crate::{App, Message, PendingAfterFlush};

impl App {
    /// 置换更新流程的常驻通知（同一时刻至多一条：先移除旧常驻条再置入）。
    /// 动作表以分配到的通知 id 合成（[稍后] 等关闭动作需要它）。
    fn set_update_notice(
        &mut self,
        level: NoticeLevel,
        text: String,
        progress: Option<NoticeProgress>,
        actions: impl FnOnce(u64) -> Vec<(String, Message)>,
    ) {
        self.dismiss_update_notice();
        self.notify_seq += 1;
        let id = self.notify_seq;
        let mut n = Notification::new(id, level, text);
        n.persistent = true;
        n.progress = progress;
        n.actions = actions(id);
        self.notifications.push(n);
        self.update_notice_id = Some(id);
    }


    /// 移除更新流程的常驻通知（置入新常驻条前同样先走这里）。
    fn dismiss_update_notice(&mut self) {
        self.notifications.retain(|n| !n.persistent);
        self.update_notice_id = None;
    }


    /// 更新流程：检查 / 下载 / 安装状态机。
    pub(crate) fn handle_update(&mut self, msg: update::UpdateMsg) -> Task<Message> {
        self.on_update(msg)
    }


    /// 更新流程消息处理（状态迁移语义在 update::UpdateState；此处只做任务发起与通知编排）。
    fn on_update(&mut self, msg: update::UpdateMsg) -> Task<Message> {
        use update::UpdateMsg;
        match msg {
            UpdateMsg::Check { manual } => {
                // 在途检查升级为手动来源：回执按手动口径反馈，不重复发请求
                if self.update_check_in_flight {
                    if manual {
                        self.update_manual_check = true;
                        self.update.start_check();
                    }
                    return Task::none();
                }
                let allowed = if manual {
                    self.update.start_check()
                } else {
                    !cfg!(debug_assertions) && self.update.can_auto_check(self.global.auto_update)
                };
                if !allowed {
                    return Task::none();
                }
                self.update_manual_check = manual;
                self.update_check_in_flight = true;
                Task::perform(atelyx_core::updater::latest_release(), |result| {
                    Message::Update(UpdateMsg::Checked(result))
                })
            }
            UpdateMsg::Checked(result) => {
                let manual = std::mem::take(&mut self.update_manual_check);
                self.update_check_in_flight = false;
                // 检查期间关掉了开关：自动结果不再打扰
                if !manual && !self.global.auto_update {
                    return Task::none();
                }
                match result {
                    Ok(release) => {
                        match self.update.apply_check(
                            env!("CARGO_PKG_VERSION"),
                            self.update_skipped.as_deref(),
                            release,
                            manual,
                        ) {
                            Some(update::CheckOutcome::Available { version }) => {
                                let skip = version.clone();
                                self.set_update_notice(
                                    NoticeLevel::Info,
                                    i18n::fmt("发现新版本 {version}", &[("version", &version.to_string())]),
                                    None,
                                    move |_| {
                                        vec![
                                            ("下载".into(), Message::Update(UpdateMsg::Download)),
                                            ("跳过".into(), Message::Update(UpdateMsg::Skip { version: skip })),
                                        ]
                                    },
                                );
                            }
                            // 有新版本但本机平台无安装包：手动检查转开发布页，静默检查同一版本只提示一次
                            Some(update::CheckOutcome::NoAsset { version, page }) => {
                                let reported =
                                    self.update_manual_only_notice.as_deref() == Some(version.as_str());
                                self.update_manual_only_notice = Some(version);
                                if manual {
                                    return self.open_link(&page, LinkForm::External);
                                }
                                if !reported {
                                    self.notify(NoticeLevel::Info, i18n::t("发现新版本，请到发布页下载"));
                                }
                            }
                            // 有安装包但缺摘录：不做应用内自动替换；手动检查直接转发布页，
                            // 静默检查同一版本只提示一次，常驻通知带发布页入口
                            Some(update::CheckOutcome::NoDigest { version, page }) => {
                                let reported =
                                    self.update_manual_only_notice.as_deref() == Some(version.as_str());
                                self.update_manual_only_notice = Some(version);
                                if manual {
                                    return self.open_link(&page, LinkForm::External);
                                }
                                if !reported {
                                    let page = page.clone();
                                    self.set_update_notice(
                                        NoticeLevel::Info,
                                        i18n::t("发现新版本，但更新包缺少校验摘录，请到发布页手动下载")
                                            .to_string(),
                                        None,
                                        move |_| {
                                            vec![(
                                                i18n::t("前往发布页").to_string(),
                                                Message::OpenLink(page, LinkForm::External),
                                            )]
                                        },
                                    );
                                }
                            }
                            Some(update::CheckOutcome::UpToDate) if manual => {
                                self.notify(NoticeLevel::Info, i18n::t("已是最新版本"));
                            }
                            Some(update::CheckOutcome::UpToDate) | None => {}
                        }
                    }
                    Err(e) => {
                        self.update.fail_check();
                        if manual {
                            self.notify(NoticeLevel::Error, e);
                        }
                    }
                }
                Task::none()
            }
            UpdateMsg::Skip { version } => {
                // 只处理当前可下载版本；被更高版本替换后的迟到消息直接丢弃
                let current = match &self.update {
                    update::UpdateState::Available { version, .. } => Some(version.clone()),
                    _ => None,
                };
                if current.as_deref() == Some(version.as_str()) {
                    self.update_skipped = Some(version);
                    self.update = update::UpdateState::Idle;
                    self.dismiss_update_notice();
                }
                Task::none()
            }
            UpdateMsg::Download => {
                // 地址与摘要只在 Available 态持有，先取出再迁移状态
                let Some((version, url, sha256)) = (match &self.update {
                    update::UpdateState::Available { version, download_url, sha256 } => {
                        Some((version.clone(), download_url.clone(), sha256.clone()))
                    }
                    _ => None,
                }) else {
                    return Task::none();
                };
                if self.update.start_download().is_none() {
                    return Task::none();
                }
                self.dismiss_update_notice();
                let cancel = update::cancel_flag();
                self.update_cancel = Some(Arc::clone(&cancel));
                *self.update_progress.lock().expect("进度暂存锁失效") = (0, 0);
                self.set_update_notice(
                    NoticeLevel::Info,
                    i18n::fmt("正在下载 {version}", &[("version", &version.to_string())]),
                    Some(NoticeProgress { received: 0, total: 0 }),
                    |_| vec![("取消".into(), Message::Update(UpdateMsg::Cancel))],
                );
                let dir = self.update_download_dir.clone();
                let progress = Arc::clone(&self.update_progress);
                Task::perform(
                    async move {
                        // 进度回调在任务线程执行，只写暂存不碰 App；心跳派发的 ProgressTick 读走
                        atelyx_core::updater::download(
                            &dir,
                            &url,
                            Some(sha256.as_str()),
                            cancel,
                            Arc::new(move |received, total| {
                                *progress.lock().expect("进度暂存锁失效") = (received, total);
                            }),
                        )
                        .await
                    },
                    |result| Message::Update(UpdateMsg::Downloaded(result)),
                )
            }
            UpdateMsg::ProgressTick => {
                if !matches!(self.update, update::UpdateState::Downloading { .. }) {
                    return Task::none();
                }
                let (received, total) = *self.update_progress.lock().expect("进度暂存锁失效");
                self.update.set_progress(received, total);
                let progress = Some(NoticeProgress { received, total });
                for n in &mut self.notifications {
                    if n.persistent {
                        n.progress = progress;
                    }
                }
                Task::none()
            }
            UpdateMsg::Downloaded(result) => {
                // 取消后迟到的回执：状态已离开 Downloading，静默丢弃
                if !matches!(self.update, update::UpdateState::Downloading { .. }) {
                    self.update_cancel = None;
                    return Task::none();
                }
                self.update.finish_download(result.clone());
                self.update_cancel = None;
                self.dismiss_update_notice();
                match result {
                    Ok(_) => self.set_update_notice(
                        NoticeLevel::Success,
                        "新版本已就绪".into(),
                        None,
                        |id| {
                            vec![
                                ("立即安装".into(), Message::Update(UpdateMsg::Install)),
                                ("稍后".into(), Message::Ui(ui::UiMsg::NotifyDismiss(id))),
                            ]
                        },
                    ),
                    Err(e) => self.notify(NoticeLevel::Error, i18n::fmt("下载失败：{e}", &[("e", &e.to_string())])),
                }
                Task::none()
            }
            UpdateMsg::Cancel => {
                let was_downloading = matches!(self.update, update::UpdateState::Downloading { .. });
                if let Some(flag) = &self.update_cancel {
                    flag.store(true, Relaxed);
                }
                self.update_cancel = None;
                self.update.cancel();
                if was_downloading {
                    self.dismiss_update_notice();
                }
                Task::none()
            }
            UpdateMsg::Install => self.gate(PendingAfterFlush::InstallUpdate),
        }
    }


}
