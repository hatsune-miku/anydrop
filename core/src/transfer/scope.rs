//! Scoped desktop transfers never fall back to an unscoped Hello. Verify the
//! destination on this connection before disclosing paths or text.
use super::{
    cert::client_config,
    protocol::ClientIntro,
    server::{read_msg, write_msg},
};
use crate::service::directory::{Directory, Route};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::oneshot;

pub const MAX_DIRECT_TEXT: usize = 64 * 1024;
pub struct Access {
    pub directory: Arc<Directory>,
    pub ask_text: Box<dyn Fn(String, u32, usize, oneshot::Sender<bool>) + Send + Sync>,
    pub copy_text: Box<dyn Fn(String) -> bool + Send + Sync>,
}

#[derive(Clone)]
pub(crate) struct Destination {
    pub directory: Arc<Directory>,
    pub route: Route,
}

impl Destination {
    pub fn valid(&self, addr: SocketAddr) -> bool {
        self.directory.outgoing(&addr.ip().to_string(), &self.route)
    }
    pub async fn check(
        &self,
        addr: SocketAddr,
        send: &mut quinn::SendStream,
        recv: &mut quinn::RecvStream,
    ) -> Result<(), String> {
        if !self.valid(addr) {
            return Err("目标已变化，请重新选择设备".into());
        }
        write_msg(
            send,
            &ClientIntro::Check {
                route: self.route.clone(),
            },
        )
        .await?;
        let ready: bool = tokio::time::timeout(Duration::from_secs(5), read_msg(recv))
            .await
            .map_err(|_| "设备确认超时")??;
        if !ready || !self.valid(addr) {
            return Err("对方已离线或切换频段".into());
        }
        Ok(())
    }
}

pub async fn send_text(
    directory: Arc<Directory>,
    target: SocketAddr,
    route: Route,
    text: String,
) -> Result<(), String> {
    let host = target.ip().to_string();
    if !route.cross() || !directory.outgoing(&host, &route) {
        return Err("目标已变化，请重新选择设备".into());
    }
    if text.is_empty() || text.len() > MAX_DIRECT_TEXT {
        return Err("文本不能为空或超过 64 KB".into());
    }
    let mut endpoint =
        quinn::Endpoint::client("0.0.0.0:0".parse().unwrap()).map_err(|e| e.to_string())?;
    endpoint.set_default_client_config(client_config()?);
    let conn = tokio::time::timeout(
        Duration::from_secs(6),
        endpoint
            .connect(target, "anydrop")
            .map_err(|e| e.to_string())?,
    )
    .await
    .map_err(|_| "连接超时")?
    .map_err(|e| e.to_string())?;
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
    write_msg(
        &mut send,
        &ClientIntro::Text {
            route: route.clone(),
            size: text.len(),
        },
    )
    .await?;
    let ready: bool = tokio::time::timeout(Duration::from_secs(125), read_msg(&mut recv))
        .await
        .map_err(|_| "对方未响应")??;
    if !ready {
        return Err("对方未接受文本".into());
    }
    if !directory.outgoing(&host, &route) {
        return Err("目标已变化，已取消发送".into());
    }
    send.write_all(text.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    send.finish().map_err(|e| e.to_string())?;
    let copied: bool = tokio::time::timeout(Duration::from_secs(10), read_msg(&mut recv))
        .await
        .map_err(|_| "未收到接收回执")??;
    if !copied {
        return Err("对方未能复制文本".into());
    }
    Ok(())
}

pub(crate) async fn receive_text(
    access: &Access,
    host: &str,
    route: &Route,
    size: usize,
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
) -> Result<(), String> {
    let dir = &access.directory;
    let sender = dir.incoming(host, route).ok_or("unknown sender")?;
    if !route.cross() || !(1..=MAX_DIRECT_TEXT).contains(&size) {
        return Err("invalid text offer".into());
    }
    let (tx, rx) = oneshot::channel();
    (access.ask_text)(
        format!("{} · {}", sender.peer.host_name(), host),
        route.from.group,
        size,
        tx,
    );
    let allowed = matches!(
        tokio::time::timeout(Duration::from_secs(120), rx).await,
        Ok(Ok(true))
    ) && dir.incoming(host, route).is_some();
    write_msg(send, &allowed).await?;
    if allowed {
        let body = tokio::time::timeout(Duration::from_secs(10), recv.read_to_end(size))
            .await
            .map_err(|_| "text timeout")?
            .map_err(|e| e.to_string())?;
        let copied = body.len() == size
            && dir.incoming(host, route).is_some()
            && String::from_utf8(body).is_ok_and(|text| (access.copy_text)(text));
        write_msg(send, &copied).await?;
    }
    let _ = send.finish();
    let _ = tokio::time::timeout(Duration::from_secs(3), send.stopped()).await;
    Ok(())
}
