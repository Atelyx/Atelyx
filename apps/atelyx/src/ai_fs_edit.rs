//! AI 文件系统操作出口：改名 / 移动 / 删除由壳执行——先落盘未保存内容，再动磁盘，
//! 并复用文件树改名的跟随语义收尾打开中的编辑面与引用同步。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use tokio::sync::oneshot;

use atelyx_core::ai::edit_host::FsOp;

use crate::space_actions;
use crate::ui::notify::Level as NoticeLevel;
use crate::{AiFsDone, App, Message, RepoKind};
use crate::ui::i18n;

/// 在途回执表：请求体（含 oneshot 发送端）只在表里，消息只带 id。
fn replies() -> &'static Mutex<HashMap<u64, oneshot::Sender<Result<String, String>>>> {
    static REPLIES: OnceLock<Mutex<HashMap<u64, oneshot::Sender<Result<String, String>>>>> =
        OnceLock::new();
    REPLIES.get_or_init(|| Mutex::new(HashMap::new()))
}

static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 登记回执，返回请求 id。
fn register_reply(tx: oneshot::Sender<Result<String, String>>) -> u64 {
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    replies().lock().unwrap_or_else(|e| e.into_inner()).insert(id, tx);
    id
}

/// 交出结果并摘除登记（接收端已放弃等待 = 模型已收到超时，结果丢弃）。
/// 被更晚的宿主操作取代时由 gate 回填可读错误，工具线程不悬挂。
pub(crate) fn settle(id: u64, result: Result<String, String>) {
    let Some(tx) = replies().lock().unwrap_or_else(|e| e.into_inner()).remove(&id) else {
        return;
    };
    let _ = tx.send(result);
}

/// 执行一次文件系统操作（壳 update 内调用）：脏面先 flush 放行，再动磁盘。
pub fn apply(
    app: &mut App,
    op: FsOp,
    reply: oneshot::Sender<Result<String, String>>,
) -> iced::Task<Message> {
    let id = register_reply(reply);
    // 已有 flush 动作在途：不排队（同一时刻只有一个放行动作，排队会与它的回执抢放行）
    if app.flush_pending.is_some() {
        settle(id, Err("宿主保存进行中，请稍后重试".to_string()));
        return iced::Task::none();
    }
    // 提交时的世代随挂起项一起保存：放行时容器已切换即作废（不得在另一容器上按相对路径动盘）
    let gen = app.epoch();
    app.gate(crate::PendingAfterFlush::AiFs { op, id, gen })
}

/// 挂起项被放行时是否仍可执行：提交时与放行时的仓库世代一致才算有效。
pub(crate) fn pending_is_live(app: &App, gen: u64) -> bool {
    gen == app.epoch()
}

/// flush 放行后的执行体：改磁盘 + 同步引用 + 收尾打开中的面。
pub(crate) fn execute(app: &mut App, op: FsOp, id: u64, gen: u64) -> iced::Task<Message> {
    // 放行前容器已切换：旧容器的相对路径在新容器上无意义（可能是同名文件）
    if !pending_is_live(app, gen) {
        settle(id, Err("仓库已切换，AI 操作已取消".to_string()));
        return iced::Task::none();
    }
    match op {
        FsOp::Move { from, to } => move_entry(app, from, to, id),
        FsOp::Delete { path, force } => delete_entry(app, path, force, id),
    }
}

/// 回执消息（盒装：载荷含跟随语义所需的全部字段）。
fn done(payload: AiFsDone) -> Message {
    Message::AiFsDone(Box::new(payload))
}
/// 改名 / 移动：本地经引用同步事务，空间走服务端 rename + 引用改写；成功后按 Renamed 跟随语义
/// 收尾打开中的编辑面（与文件树改名同一链），失败只回执不动状态。
fn move_entry(app: &mut App, from: String, to: String, id: u64) -> iced::Task<Message> {
    if from == to {
        settle(id, Err("源与目标相同，无需移动".to_string()));
        return iced::Task::none();
    }
    let gen = app.epoch();
    let parent = atelyx_core::vault::parent_rel(&from);
    match &app.repo_kind {
        RepoKind::Local => {
            let Ok(root) = app.vault.root() else {
                settle(id, Err("仓库未打开".to_string()));
                return iced::Task::none();
            };
            let Ok(exclude) = app.vault.exclude_folders() else {
                settle(id, Err("仓库配置读取失败".to_string()));
                return iced::Task::none();
            };
            let is_dir = atelyx_core::vault::safe_join(&root, &from, false)
                .map(|path| path.is_dir())
                .unwrap_or(false);
            let from_task = from.clone();
            let to_task = to.clone();
            let queue = app.vault.writes.clone();
            iced::Task::perform(
                async move {
                    if is_dir {
                        atelyx_core::vault_refs::rename_folder_synced(
                            &queue, &root, &exclude, &from_task, &to_task,
                        )
                        .await
                    } else {
                        atelyx_core::vault_refs::rename_note_synced(
                            &queue, &root, &exclude, &from_task, &to_task,
                        )
                        .await
                    }
                },
                move |result| match result {
                    Ok(sync) => done(AiFsDone {
                        id,
                        gen,
                        dir: parent.clone(),
                        from: from.clone(),
                        to: to.clone(),
                        rewritten: sync.rewritten,
                        deleted: None,
                        warning: None,
                        result: Ok(()),
                    }),
                    Err(e) => done(AiFsDone {
                        id,
                        gen,
                        dir: String::new(),
                        from,
                        to,
                        rewritten: Vec::new(),
                        deleted: None,
                        warning: None,
                        result: Err(e),
                    }),
                },
            )
        }
        RepoKind::Space(session) => {
            if !session.role.can_write() {
                settle(id, Err("只读身份，无法编辑".to_string()));
                return iced::Task::none();
            }
            let client = session.client.clone();
            let space_id = session.space_id.clone();
            let from_task = from.clone();
            let to_task = to.clone();
            iced::Task::perform(
                async move {
                    client
                        .rename_file(&space_id, &from_task, &to_task)
                        .await
                        .map_err(|e| e.to_string())?;
                    // 改名已落地：引用改写与树清单只是收尾，取不到清单记可见提示，
                    // 不改判为整体失败（否则模型收到「操作失败」而磁盘已改名，面与树停在旧路径）
                    match client.tree(&space_id).await {
                        Ok(tree) => Ok((
                            space_actions::rewrite_links_after_rename(
                                &client, &space_id, &tree, &from_task, &to_task,
                            )
                            .await,
                            None,
                        )),
                        Err(e) => Ok((Vec::new(), Some(i18n::fmt("引用同步失败（文件树读取）：{e}", &[("e", &e.to_string())])))),
                    }
                },
                move |result| match result {
                    Ok((rewritten, warning)) => done(AiFsDone {
                        id,
                        gen,
                        dir: parent.clone(),
                        from: from.clone(),
                        to: to.clone(),
                        rewritten,
                        deleted: None,
                        warning,
                        result: Ok(()),
                    }),
                    Err(e) => done(AiFsDone {
                        id,
                        gen,
                        dir: String::new(),
                        from,
                        to,
                        rewritten: Vec::new(),
                        deleted: None,
                        warning: None,
                        result: Err(e),
                    }),
                },
            )
        }
    }
}
/// 删除：本地按磁盘事实分派文件 / 目录（目录非空需 force），空间按树节点类型判定；
/// 成功后按 Deleted 跟随语义收尾打开中的面。
fn delete_entry(app: &mut App, path: String, force: bool, id: u64) -> iced::Task<Message> {
    let gen = app.epoch();
    let parent = atelyx_core::vault::parent_rel(&path);
    match &app.repo_kind {
        RepoKind::Local => {
            let Ok(root) = app.vault.root() else {
                settle(id, Err("仓库未打开".to_string()));
                return iced::Task::none();
            };
            let path_task = path.clone();
            iced::Task::perform(
                async move {
                    let abs = atelyx_core::vault::safe_join(&root, &path_task, false)?;
                    // 附件目录需在文件仍在盘上时收集（删掉后读不到表 id）；目录按整棵子树收集
                    let root_for_scan = root.clone();
                    let rel_for_scan = path_task.clone();
                    let is_dir = abs.is_dir();
                    let attachment_dirs = tokio::task::spawn_blocking(move || {
                        atelyx_core::vault::table_attachment_dirs(
                            &root_for_scan,
                            &rel_for_scan,
                            is_dir,
                        )
                    })
                    .await
                    .unwrap_or_default();
                    let removed = if abs.is_dir() {
                        let ack = atelyx_core::vault::delete_folder(&root, &path_task, force)?;
                        if !ack.deleted {
                            return Err(i18n::fmt("目录非空（force 可强制删除）：{path_task}", &[("path_task", &path_task.to_string())]));
                        }
                        (path_task, true)
                    } else if abs.is_file() {
                        atelyx_core::vault::delete_vault_file(&root, &path_task)
                            .map(|_| (path_task, false))?
                    } else {
                        return Err(i18n::fmt("路径不存在：{path_task}", &[("path_task", &path_task.to_string())]));
                    };
                    atelyx_core::vault::purge_table_attachments(attachment_dirs);
                    Ok::<(String, bool), String>(removed)
                },
                move |result| {
                    let deleted = result.as_ref().ok().cloned();
                    done(AiFsDone {
                        id,
                        gen,
                        dir: parent.clone(),
                        from: String::new(),
                        to: String::new(),
                        rewritten: Vec::new(),
                        deleted,
                        warning: None,
                        result: result.map(|_| ()),
                    })
                },
            )
        }
        RepoKind::Space(session) => {
            if !session.role.can_write() {
                settle(id, Err("只读身份，无法编辑".to_string()));
                return iced::Task::none();
            }
            let client = session.client.clone();
            let space_id = session.space_id.clone();
            let path_task = path.clone();
            iced::Task::perform(
                async move {
                    let tree = client.tree(&space_id).await.map_err(|e| e.to_string())?;
                    let is_dir = space_actions::tree_node_is_dir(&tree, &path_task)
                        .ok_or_else(|| i18n::fmt("路径不存在：{path_task}", &[("path_task", &path_task.to_string())]))?;
                    if is_dir {
                        let ack = client
                            .delete_folder(&space_id, &path_task, force)
                            .await
                            .map_err(|e| e.to_string())?;
                        if !ack.deleted {
                            return Err(i18n::fmt("目录非空（force 可强制删除）：{path_task}", &[("path_task", &path_task.to_string())]));
                        }
                        Ok((path_task, true))
                    } else {
                        client
                            .delete_file(&space_id, &path_task)
                            .await
                            .map(|_| (path_task, false))
                            .map_err(|e| e.to_string())
                    }
                },
                move |result| {
                    let deleted = result.as_ref().ok().cloned();
                    done(AiFsDone {
                        id,
                        gen,
                        dir: parent.clone(),
                        from: String::new(),
                        to: String::new(),
                        rewritten: Vec::new(),
                        deleted,
                        warning: None,
                        result: result.map(|_| ()),
                    })
                },
            )
        }
    }
}

/// 落盘回执：先交回工具线程（模型可见），再按跟随语义收尾打开中的面并刷新文件树。
/// warning = 主操作已落地但收尾步骤失败（如引用同步）：仍按成功收尾，提示另给。
pub(crate) fn on_done(app: &mut App, done: AiFsDone) -> iced::Task<Message> {
    let AiFsDone { id, gen, dir, from, to, rewritten, deleted, warning, result } = done;
    if gen != app.epoch() {
        settle(id, Err("仓库已切换，AI 操作已取消".to_string()));
        return iced::Task::none();
    }
    let (follow, ok_text) = match (&result, &deleted) {
        (Ok(()), Some((rel, is_dir))) => {
            let text = if *is_dir {
                i18n::fmt("已删除目录 {rel}", &[("rel", &rel.to_string())])
            } else {
                i18n::fmt("已删除 {rel}", &[("rel", &rel.to_string())])
            };
            (crate::FollowUp::Deleted { rel: rel.clone(), is_dir: *is_dir }, text)
        }
        (Ok(()), None) => (
            crate::FollowUp::Renamed {
                from: from.clone(),
                to: to.clone(),
                rewritten: rewritten.clone(),
                announce: false,
            },
            i18n::fmt("已移动 {from} → {to}", &[("from", &from.to_string()), ("to", &to.to_string())]),
        ),
        (Err(e), _) => {
            settle(id, Err(e.clone()));
            app.notify(NoticeLevel::Error, i18n::fmt("AI 文件操作失败：{e}", &[("e", &e.to_string())]));
            return iced::Task::none();
        }
    };
    if let Some(warning) = &warning {
        app.notify(NoticeLevel::Warning, format!("{ok_text}；{warning}"));
    }
    settle(id, Ok(ok_text));
    // 与文件树操作同一条收尾链：插件广播 → 打开中的面跟随 → 树 / 名册 / 反链刷新
    match &follow {
        crate::FollowUp::Renamed { from, to, .. } if from != to => {
            app.plugins.on_file_changed(
                to,
                atelyx_core::plugin_runtime::FileChangeKind::Renamed,
                Some(from.as_str()),
            );
        }
        crate::FollowUp::Deleted { rel, .. } => {
            app.plugins.on_file_changed(
                rel,
                atelyx_core::plugin_runtime::FileChangeKind::Deleted,
                None,
            );
        }
        _ => {}
    }
    let follow_task = app.apply_follow(&follow);
    let mut reload_note: Option<String> = None;
    if let crate::FollowUp::Renamed { rewritten, .. } = &follow {
        if let Some(f) = app.ui.last_note_file.clone() {
            if rewritten.contains(&f) {
                reload_note = Some(f);
            }
        }
    }
    if let crate::FollowUp::Renamed { from, to, .. } = &follow {
        app.follow_children_cache(from, to);
    }
    let mut next = if matches!(app.repo_kind, RepoKind::Space(_)) {
        space_actions::refresh_space_tree(app)
    } else {
        app.load_children(&dir)
    };
    // 跨目录移动：源目录与目标目录的子项都要重取（dir 是源目录）
    if !matches!(app.repo_kind, RepoKind::Space(_)) {
        if let crate::FollowUp::Renamed { to, .. } = &follow {
            let to_dir = atelyx_core::vault::parent_rel(to);
            if to_dir != dir {
                next = next.chain(app.load_children(&to_dir));
            }
        }
    }
    let mut next = next
        .chain(follow_task)
        .chain(app.refresh_note_files())
        .chain(app.refresh_tag_vocab())
        .chain(app.refresh_backlinks());
    if matches!(follow, crate::FollowUp::Renamed { .. }) {
        next = next.chain(app.load_vault_meta());
    }
    if let Some(rel) = reload_note {
        next = next.chain(app.load_note(&rel));
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回执登记表：交出结果后条目摘除（同一 id 的第二次回填不得再送达，防重复结算）。
    #[test]
    fn settle_delivers_once_and_drops_entry() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = register_reply(tx);
        settle(id, Ok("已移动 a → b".to_string()));
        assert_eq!(rx.blocking_recv().unwrap(), Ok("已移动 a → b".to_string()));
        // 已摘除：再交一次是空操作（接收端已取走，不会二次送达）
        settle(id, Err("重复回填".to_string()));
        assert!(replies().lock().unwrap().get(&id).is_none());
    }

    /// 被更晚动作取代时交出的失败原因要能被工具线程读到（不得悬挂等超时）。
    #[test]
    fn settle_reports_replaced_reason() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = register_reply(tx);
        settle(id, Err("被更晚的宿主操作取代，请重试".to_string()));
        let got = rx.blocking_recv().unwrap();
        assert!(got.is_err());
        assert!(got.unwrap_err().contains("取代"));
    }
}
