//! 文件图片预览：文件面板点击图片文件时用共享灯箱查看，同目录图片左右翻页。
//! 只读查看图片字节（原图 + 缩略图），不进入笔记 / 表格会话。

use std::path::PathBuf;

use iced::widget::image::Handle;
use iced::{Point, Size, Task};

use crate::lightbox::{Host, MenuAction, Picture, Spec, ViewState};
use crate::ui::notify::Level as NoticeLevel;
use crate::App;
use crate::Message;
use crate::ui::i18n;

/// 打开中的一个图片预览：目录内图片清单 + 当前页 + 缩放平移态。
pub struct Preview {
    pub window: iced::window::Id,
    /// 同目录图片清单（树序；翻页按它走）。
    pub files: Vec<String>,
    pub index: usize,
    pub view: ViewState,
    pub image: Option<Image>,
    /// 读取失败原因（显示在灯箱占位层）。
    pub error: Option<String>,
}

/// 已就绪的当前图：缩略图先出图，原图按需解码后覆盖。
pub struct Image {
    pub thumb: Handle,
    pub original: Handle,
    pub size: (f32, f32),
}

/// 解码结果（线程池产出：缩略图像素 + 原图字节）。
#[derive(Clone)]
pub struct Loaded {
    thumb: atelyx_core::image_thumb::Thumb,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub enum Msg {
    Loaded { rel: String, result: Result<Loaded, String> },
    Close,
    Nav(i32),
    Zoom { pos: Point, view: Size, delta_y: f32 },
    Press(Point),
    Pan { pos: Option<Point>, view: Size },
    /// 打开灯箱右键菜单（复制 / 下载图片）。
    OpenMenu(iced::window::Id),
    Downloaded(Result<PathBuf, String>),
    Copied(Result<(), String>),
}

impl std::fmt::Debug for Loaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Loaded").field("thumb", &self.thumb).field("bytes", &self.bytes.len()).finish()
    }
}

/// 打开图片预览（文件面板点击图片文件的落点）：同目录图片按树序成清单，当前项定位到该图。
pub fn open(app: &mut App, rel: &str) -> Task<Message> {
    // 点击发生在哪个窗口就在哪个窗口预览（撕裂窗口各自呈现）；无光标记录才落主窗
    let Some(window) = app.last_cursor_window.or(app.main_id) else { return Task::none() };
    let folder = rel.rsplit_once('/').map(|(dir, _)| dir.to_string()).unwrap_or_default();
    let mut files: Vec<String> = app
        .children
        .get(&folder)
        .map(|entries| folder_images(entries, &app.file_sort))
        .unwrap_or_default();
    let index = match files.iter().position(|f| f == rel) {
        Some(i) => i,
        // 目录清单未展开到该目录：只预览这一张
        None => {
            files = vec![rel.to_string()];
            0
        }
    };
    app.image_preview = Some(Preview {
        window,
        files,
        index,
        view: ViewState::default(),
        image: None,
        error: None,
    });
    load(app)
}

/// 灯箱消息收口。
pub fn on_msg(app: &mut App, msg: Msg) -> Task<Message> {
    match msg {
        Msg::Loaded { rel, result } => {
            let Some(p) = app.image_preview.as_mut() else { return Task::none() };
            // 翻页 / 关闭后旧图回执作废（当前项仍是发起时那张才落地）
            if p.files.get(p.index).map(String::as_str) != Some(rel.as_str()) {
                return Task::none();
            }
            match result {
                Ok(loaded) => {
                    let thumb = loaded.thumb;
                    p.image = Some(Image {
                        thumb: Handle::from_rgba(thumb.width, thumb.height, thumb.rgba),
                        original: Handle::from_bytes(loaded.bytes),
                        size: (thumb.source.0 as f32, thumb.source.1 as f32),
                    });
                    p.error = None;
                }
                Err(e) => {
                    p.image = None;
                    p.error = Some(e);
                }
            }
            Task::none()
        }
        Msg::Close => {
            app.image_preview = None;
            Task::none()
        }
        Msg::Nav(delta) => {
            let Some(p) = app.image_preview.as_mut() else { return Task::none() };
            let count = p.files.len();
            if count == 0 {
                return Task::none();
            }
            p.index = (p.index as i32 + delta).rem_euclid(count as i32) as usize;
            p.view.reset();
            load(app)
        }
        Msg::Zoom { pos, view, delta_y } => {
            let Some(p) = app.image_preview.as_mut() else { return Task::none() };
            let Some(img) = p.image.as_ref().map(|i| i.size) else { return Task::none() };
            p.view.zoom_at(view, img, pos, delta_y);
            Task::none()
        }
        Msg::Press(pos) => {
            if let Some(p) = app.image_preview.as_mut() {
                p.view.press(pos);
            }
            Task::none()
        }
        Msg::Pan { pos, view } => {
            let Some(p) = app.image_preview.as_mut() else { return Task::none() };
            let img = p.image.as_ref().map(|i| i.size);
            p.view.drag_to(view, img, pos);
            Task::none()
        }
        Msg::OpenMenu(window) => {
            app.popup = Some((
                window,
                crate::layout_view::PopupOpen {
                    point: app.cursors.get(&window).copied().unwrap_or(Point::ORIGIN),
                    flip_y: None,
                    state: crate::layout_view::PopupState::LightboxMenu { preview: true },
                    min_width: 0.0,
                },
            ));
            Task::none()
        }
        Msg::Downloaded(result) => {
            match result {
                Ok(path) => app.notify(NoticeLevel::Success, format!("已保存到 {}", path.display())),
                Err(e) => app.notify(NoticeLevel::Error, e),
            }
            Task::none()
        }
        Msg::Copied(result) => {
            match result {
                Ok(()) => app.notify(NoticeLevel::Success, i18n::t("已复制图片到剪贴板")),
                Err(e) => app.notify(NoticeLevel::Error, e),
            }
            Task::none()
        }
    }
}

/// 灯箱右键菜单动作（当前预览图；菜单与表格共用，落点由入口分流）。
pub fn menu_action(app: &mut App, action: MenuAction) -> Task<Message> {
    let Some(p) = app.image_preview.as_ref() else { return Task::none() };
    let Some(rel) = p.files.get(p.index).cloned() else { return Task::none() };
    let Some(repo) = crate::lightbox::repo_of(app) else { return Task::none() };
    match action {
        MenuAction::Download => Task::perform(
            async move {
                let bytes = crate::lightbox::read_bytes(repo, rel.clone()).await?;
                tokio::task::spawn_blocking(move || crate::lightbox::save_download(&rel, &bytes))
                    .await
                    .map_err(|e| e.to_string())?
            },
            |r| Message::ImagePreview(Msg::Downloaded(r)),
        ),
        MenuAction::Copy => Task::perform(
            async move {
                let bytes = crate::lightbox::read_bytes(repo, rel).await?;
                tokio::task::spawn_blocking(move || crate::lightbox::copy_to_clipboard(&bytes))
                    .await
                    .map_err(|e| e.to_string())?
            },
            |r| Message::ImagePreview(Msg::Copied(r)),
        ),
    }
}

/// 同目录图片清单（与文件树同一排序）：只取非目录的图片文件。
fn folder_images(entries: &[atelyx_core::vault::DirChild], sort: &str) -> Vec<String> {
    let mut entries = entries.to_vec();
    atelyx_core::vault::sort_children(&mut entries, sort);
    entries
        .into_iter()
        .filter(|c| !c.is_dir && atelyx_core::vault::image_ext_of(&c.rel).is_some())
        .map(|c| c.rel)
        .collect()
}

/// 读取当前页图片（打开 / 翻页）。
fn load(app: &mut App) -> Task<Message> {
    let Some(rel) = app.image_preview.as_ref().and_then(|p| p.files.get(p.index).cloned()) else {
        return Task::none();
    };
    let repo = crate::lightbox::repo_of(app);
    let Some(p) = app.image_preview.as_mut() else { return Task::none() };
    p.image = None;
    p.error = None;
    let Some(repo) = repo else {
        p.error = Some("仓库不可用，无法读取图片".into());
        return Task::none();
    };
    let rel_cb = rel.clone();
    Task::perform(
        async move {
            let bytes = crate::lightbox::read_bytes(repo, rel).await?;
            tokio::task::spawn_blocking(move || {
                let thumb = atelyx_core::image_thumb::thumbnail(
                    &bytes,
                    atelyx_core::image_thumb::THUMB_MAX_EDGE,
                )?;
                Ok(Loaded { thumb, bytes })
            })
            .await
            .map_err(|e| e.to_string())?
        },
        move |result| Message::ImagePreview(Msg::Loaded { rel: rel_cb, result }),
    )
}

/// 窗口内灯箱覆盖层（预览只在其来源窗口出现）。
pub fn overlay<'a>(app: &'a App, window: iced::window::Id) -> Option<iced::Element<'a, Message>> {
    let p = app.image_preview.as_ref()?;
    if p.window != window {
        return None;
    }
    let picture = p.image.as_ref().map(|i| Picture {
        base: &i.thumb,
        detail: Some(&i.original),
        size: i.size,
        drawn: None,
    });
    let placeholder = if picture.is_some() {
        None
    } else if let Some(e) = p.error.as_deref() {
        Some(e)
    } else {
        Some("图片加载中")
    };
    Some(crate::lightbox::overlay(Spec {
        host: Host::Preview(window),
        view: p.view,
        picture,
        placeholder,
        error: None,
        nav: Some((p.index, p.files.len())),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn child(rel: &str, is_dir: bool) -> atelyx_core::vault::DirChild {
        atelyx_core::vault::DirChild { rel: rel.to_string(), is_dir, mtime: 0 }
    }

    /// 翻页清单只收同层图片文件，目录与非图片不参与，顺序与文件树同源（自然序）。
    #[test]
    fn folder_images_filters_and_sorts() {
        let entries = vec![
            child("pic/10.png", false),
            child("pic/sub", true),
            child("pic/2.jpg", false),
            child("pic/notes.md", false),
            child("pic/1.webp", false),
        ];
        assert_eq!(
            folder_images(&entries, "name-asc"),
            vec!["pic/1.webp", "pic/2.jpg", "pic/10.png"]
        );
    }
}
