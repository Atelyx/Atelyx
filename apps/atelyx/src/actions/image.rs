//! 图片加载与缓存。
use std::time::Instant;
use iced::Task;
use crate::chat_actions;
use crate::image_cache;
use crate::markdown_view;
use crate::plugin_actions;
use crate::space_actions;
use crate::{App, ImageRetry, Message, RepoKind};

impl App {
    /// 图片载入回执与失败重试到点。
    pub(crate) fn handle_image(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ImageLoaded(gen, key, result) => {
                self.note_images_inflight.remove(&key);
                if gen != self.epoch() {
                    return Task::none();
                }
                match result {
                    Ok(loaded) => {
                        self.note_images_failed.remove(&key);
                        let image_cache::LoadedImage { bytes, stamp } = loaded;
                        // 本地文件来源记下内容指纹：同路径被换掉后刷新 / 聚焦据此作废旧句柄
                        match stamp {
                            Some(stamp) => {
                                self.note_image_stamps.insert(key.clone(), stamp);
                            }
                            None => {
                                self.note_image_stamps.remove(&key);
                            }
                        }
                        // 画布 contain / cover 需要原图尺寸，装载点顺手记下（解码失败不入表）
                        let size = crate::canvas_actions::image_dimensions(&bytes);
                        if size.0 > 0 && size.1 > 0 {
                            self.note_image_sizes.insert(key.clone(), size);
                        }
                        self.note_images.insert(key, iced::widget::image::Handle::from_bytes(bytes));
                        self.note_image_epoch = self.note_image_epoch.wrapping_add(1);
                        Task::none()
                    }
                    // 失败按退避重排一次重试：内容可能只是还没就绪（插件刚落盘的缩略图、
                    // 异步写完的附件）。用尽次数后回落占位并停手，避免滚动反复发起。
                    Err(_) => {
                        let retry = match self.note_images_failed.get(&key) {
                            Some(previous) => ImageRetry {
                                attempts: previous.attempts + 1,
                                retry_at: Instant::now() + ImageRetry::backoff(previous.attempts + 1),
                            },
                            None => ImageRetry {
                                attempts: 1,
                                retry_at: Instant::now() + ImageRetry::backoff(1),
                            },
                        };
                        let wait = retry.retry_at.saturating_duration_since(Instant::now());
                        let exhausted = retry.exhausted();
                        self.note_images_failed.insert(key, retry);
                        if exhausted {
                            Task::none()
                        } else {
                            Task::perform(async move { tokio::time::sleep(wait).await }, move |_| {
                                Message::ImageRetryDue(gen)
                            })
                        }
                    }
                }
            }
            Message::ImageRetryDue(gen) => {
                if gen == self.epoch() {
                    crate::plugin_actions::ensure_images(self)
                } else {
                    Task::none()
                }
            }
            _ => Task::none(),
        }
    }


    /// 外部改动后的图片重载：按指纹丢弃旧句柄，再按当前可见内容重新发起载入
    /// （笔记正文、对话附件与插件界面图片共用这一条缓存）。磁盘无监听，外部替换只在
    /// 文件树刷新与窗口重新获得焦点两处被认领。
    pub(crate) fn reload_changed_images(&mut self, include_space: bool) -> Task<Message> {
        self.drop_stale_images(include_space);
        let srcs = self
            .preview_doc
            .as_ref()
            .or(self.edit_doc.as_ref())
            .map(|doc| markdown_view::collect_image_srcs(&doc.source, &doc.blocks))
            .unwrap_or_default();
        self.ensure_image_srcs(srcs);
        let chat = chat_actions::ensure_chat_images(self);
        chat.chain(plugin_actions::ensure_images(self))
    }


    /// 该内容键的图片是否可以发起载入：未失败，或失败已过退避且仍有重试余量。
    pub(crate) fn can_load_image(&self, key: &str) -> bool {
        match self.note_images_failed.get(key) {
            None => true,
            Some(retry) => !retry.exhausted() && Instant::now() >= retry.retry_at,
        }
    }


    /// 图片载入前的统一门禁：已有句柄、本帧不可载入（失败退避未到 / 重试耗尽）、已在途都不重复
    /// 发起。笔记图片与插件界面图片两条载入链共用，门禁只有这一处。
    pub(crate) fn begin_image_load(&mut self, key: &str) -> bool {
        if self.note_images.contains_key(key) || !self.can_load_image(key) {
            return false;
        }
        self.note_images_inflight.insert(key.to_string())
    }


    /// 一组图片 src 的按需载入：缺句柄且未在途/未失败的 src 发起读盘（仓库相对路径）或
    /// 公网策略下载（http/https）任务，任务经 update 收尾统一链出。失败不重试（失败集）。
    pub(crate) fn ensure_image_srcs(&mut self, srcs: Vec<String>) {
        if srcs.is_empty() {
            return;
        }
        let gen = self.epoch();
        let root = self.vault.root().ok();
        let mut tasks = Vec::new();
        for src in srcs {
            if !self.begin_image_load(&src) {
                continue;
            }
            let task = match (&root, src.starts_with("http://") || src.starts_with("https://")) {
                // 空间模式：仓库内路径走服务端字节读取
                (_, true) => {
                    let url = src.clone();
                    Task::perform(
                        async move {
                            atelyx_core::remote_image::fetch_external_image(&url)
                                .await
                                .map(image_cache::LoadedImage::remote)
                        },
                        move |r| Message::ImageLoaded(gen, src.clone(), r),
                    )
                }
                (_, false) if matches!(self.repo_kind, RepoKind::Space(_)) => {
                    space_actions::space_load_image(self, gen, src.clone())
                }
                (Some(root), false) => {
                    let root = root.clone();
                    let path = src.clone();
                    Task::perform(
                        async move { image_cache::read_vault(&root, &path) },
                        move |r| Message::ImageLoaded(gen, src.clone(), r),
                    )
                }
                // 无仓库时仓库内图片无落点：保持占位
                (None, false) => {
                    self.note_images_inflight.remove(&src);
                    continue;
                }
            };
            tasks.push(task);
        }
        if !tasks.is_empty() {
            let batch = Task::batch(tasks);
            self.image_loads = Some(match self.image_loads.take() {
                Some(prev) => prev.chain(batch),
                None => batch,
            });
        }
    }


}
