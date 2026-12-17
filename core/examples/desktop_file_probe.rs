//! Native desktop receive integration probe, confined to the loopback address.
//! args: PORT DISCOVERY_PORT GROUP FILE [FILE ...] [pending]; use an isolated debug AnyDrop instance.
use anydrop::{
    network::peer::Peer,
    proto::discovery_packet::DiscoveryPacket,
    service::{
        directory::{Directory, Entry},
        discovery_service::DiscoveryService,
    },
    transfer::{self, scope::Access, TransferStatus},
};
use protobuf::Message;
use std::net::{Ipv4Addr, UdpSocket};
use std::{
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    let port: u16 = args.get(1).ok_or("port required")?.parse()?;
    let discovery: u16 = args.get(2).ok_or("discovery port required")?.parse()?;
    let group = args.get(3).ok_or("group required")?.parse()?;
    let directory = Directory::new("native-file-test".into(), group, port, true);
    let listener = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_read_timeout(Some(Duration::from_secs(3)))?;
    DiscoveryService::unicast_discovery_to(
        Ipv4Addr::LOCALHOST,
        discovery,
        listener.local_addr()?.port(),
        group,
        "Native receive test",
        &directory.me.device,
        Some(&directory),
    )?;
    let mut bytes = [0; 4096];
    let (n, source) = listener.recv_from(&mut bytes)?;
    let response = DiscoveryPacket::parse_from_bytes(&bytes[..n])?;
    if !source.ip().is_loopback() || response.data_port() != u32::from(port) {
        return Err("unexpected probe target".into());
    }
    let host = Ipv4Addr::LOCALHOST.to_string();
    let peer = Peer::new(&host, port, None).with_device_id(response.device_id());
    let target = Entry::new(
        peer,
        response.group_identifier(),
        response.session(),
        response.cross_group(),
    );
    let selected = (response.group_identifier() != group).then(|| target.identity.clone());
    directory.observe(target);
    let (_, route) = directory.target(&[host], selected.as_ref())?;
    let pending = args.last().is_some_and(|s| s == "pending");
    let end = args.len() - usize::from(pending);
    let paths: Vec<_> = args[4..end].iter().map(PathBuf::from).collect();
    if paths.is_empty() {
        return Err("file required".into());
    }
    let (tx, rx) = mpsc::channel();
    let server = transfer::start_scoped_server(
        "127.0.0.1:0".parse()?,
        "Native receive test".into(),
        |_| {},
        move |p| {
            let _ = tx.send(p);
        },
        |_| {},
        Some(Access {
            directory,
            ask_text: Box::new(|_, _, _, _| {}),
            copy_text: Box::new(|_| false),
        }),
    )?;
    let id = server.send_scoped(format!("127.0.0.1:{port}").parse()?, paths, route)?;
    let started = Instant::now();
    let mut awaiting = false;
    while started.elapsed() < Duration::from_secs(if pending { 3 } else { 15 }) {
        if let Ok(p) = rx.recv_timeout(Duration::from_millis(100)) {
            awaiting |= p.status == TransferStatus::AwaitingAccept;
            if pending
                && matches!(
                    p.status,
                    TransferStatus::InProgress | TransferStatus::ItemDone | TransferStatus::AllDone
                )
            {
                return Err("Auto-received while disabled".into());
            }
            if p.status == TransferStatus::Error {
                return Err(p.error.unwrap_or_default().into());
            }
            if p.status == TransferStatus::AllDone {
                println!("Native file reception completed: {} bytes", p.total_done);
                server.close();
                return Ok(());
            }
        }
    }
    server.cancel_transfer(id);
    server.close();
    if pending && awaiting {
        println!("Native auto-receive disabled: offer stayed pending, no file bytes sent");
        Ok(())
    } else {
        Err("Timed out waiting for native acceptance".into())
    }
}
