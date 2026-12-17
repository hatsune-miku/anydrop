//! The public group number filters auto-sync. Only the main window can
//! address a different group, with an explicit selection for this request.
use super::{
    clipboard, group_peers, popup_suppressed_by_game, AppHandle, Backend, Directory, Identity,
    PeerGroup,
};
use anydrop::{service::directory::Entry, transfer::scope};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tauri::{Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};

pub(super) fn peers(entries: Vec<Entry>, cross: bool) -> Vec<PeerGroup> {
    let mut groups = group_peers(entries.iter().map(|e| e.peer.clone()));
    for group in &mut groups {
        if let Some(e) = entries
            .iter()
            .find(|e| group.hosts.contains(e.peer.host()) && e.compatible())
        {
            group.identity = Some(e.identity.clone());
            if cross {
                group.name = format!("other:{}:{}", e.identity.group, e.identity.session);
            }
        }
    }
    if cross {
        groups.sort_by_key(|p| p.identity.as_ref().map(|id| id.group));
    }
    groups
}

pub(super) fn access(app: &AppHandle, directory: Arc<Directory>) -> scope::Access {
    let ask = app.clone();
    let copy = app.clone();
    let active = Arc::new(AtomicBool::new(false));
    let current = directory.clone();
    scope::Access {
        directory,
        ask_text: Box::new(move |name, group, bytes, answer| {
            if popup_suppressed_by_game(&ask) || active.swap(true, Ordering::SeqCst) {
                let _ = answer.send(false);
                return;
            }
            let guard = active.clone();
            let name: String = name.chars().filter(|c| !c.is_control()).take(96).collect();
            let message = format!(
                "频段 {group:03} · {name}\n收到文本请求，{bytes} 字节。接收后将替换剪贴板内容。"
            );
            ask.dialog()
                .message(message)
                .title("AnyDrop · 跨频段文本")
                .buttons(MessageDialogButtons::OkCancelCustom(
                    "接收并复制".into(),
                    "拒绝".into(),
                ))
                .show(move |ok| {
                    guard.store(false, Ordering::SeqCst);
                    let _ = answer.send(ok);
                });
        }),
        copy_text: Box::new(move |text| {
            let backend = copy.state::<Backend>();
            current.open()
                && !backend.installing.load(Ordering::SeqCst)
                && clipboard::write_text(&backend.clipboard, &text).is_ok()
        }),
    }
}

#[tauri::command]
pub(super) async fn send_group_text(
    window: tauri::WebviewWindow,
    backend: State<'_, Backend>,
    hosts: Vec<String>,
    selected: Identity,
    text: String,
) -> Result<(), String> {
    if window.label() != "main" || backend.installing.load(Ordering::SeqCst) {
        return Err("当前不可发送".into());
    }
    let dir = backend.directory()?;
    let (entry, route) = dir.target(&hosts, Some(&selected))?;
    let target = format!("{}:{}", entry.peer.host(), entry.peer.port())
        .parse()
        .map_err(|_| "无效地址")?;
    scope::send_text(dir, target, route, text).await
}
