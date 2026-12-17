use super::directory::{Directory, Route};
use crate::network::peer::Peer;
use crate::network::tcp_server::TcpServer;
use crate::packet::data::magic_numbers::MagicNumbers;
use crate::packet::data_packet::DataPacket;
use crate::packet::data_transmission::DataTransmit;
use crate::packet::protocol::serialize::Serialize;
use crate::service::context::data_service_context::DataServiceContext;
use crate::service::handler::context::{ConnectionControl, HandlerContext};
use crate::service::handler::{image_packet_handler, text_packet_handler};
use crate::service::ShouldInterruptFunctionType;
use log::{info, trace, warn};
use std::io::ErrorKind::{TimedOut, WouldBlock};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread::sleep;
use std::time::Duration;

pub type OnPacketReceivedFunctionType<T, R> =
    Arc<Box<dyn (Fn(&T, Option<&Peer>) -> R) + Send + Sync>>;

const TCP_ACCEPT_WAIT_MILLIS: u64 = 10;

pub struct DataService {}

impl DataService {
    pub fn new() -> Self {
        Self {}
    }

    // ADG1 | group (big endian) | sender session | recipient session.
    // A legacy listener sees an oversized frame and closes before any content.
    pub fn send_scoped(
        dir: &Directory,
        route: &Route,
        peer: &Peer,
        kind: MagicNumbers,
        data: &Vec<u8>,
        timeout: Duration,
    ) -> io::Result<()> {
        let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "设备或频段已变化");
        if route.cross() || !dir.outgoing(peer.host(), route) {
            return Err(denied());
        }
        let mut stream = connect(peer, peer.port(), timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let mut hello = b"ADG1".to_vec();
        hello.extend_from_slice(&dir.me.group.to_be_bytes());
        hello.extend_from_slice(dir.me.session.as_bytes());
        hello.extend_from_slice(route.to.session.as_bytes());
        stream.write_all(&hello)?;
        let mut ok = [0; 4];
        stream.read_exact(&mut ok)?;
        if &ok != b"ADOK" || !dir.outgoing(peer.host(), route) {
            return Err(denied());
        }
        Self::send_packet(stream, kind, data)
    }

    fn accept_scope(stream: &mut TcpStream, dir: &Directory, host: &str) -> Option<Route> {
        let mut header = [0u8; 72];
        stream.set_read_timeout(Some(Duration::from_secs(4))).ok()?;
        stream.read_exact(&mut header[..4]).ok()?;
        if &header[..4] != b"ADG1" {
            return None;
        }
        stream.read_exact(&mut header[4..]).ok()?;
        let source = dir.find(host, false)?;
        if header[4..8] != dir.me.group.to_be_bytes()
            || &header[8..40] != source.identity.session.as_bytes()
            || &header[40..] != dir.me.session.as_bytes()
        {
            return None;
        }
        stream.write_all(b"ADOK").ok()?;
        Some(Route {
            from: source.identity,
            to: dir.me.clone(),
        })
    }

    pub fn send_once_with_retry(
        peer: &Peer,
        port: u16,
        magic_number: MagicNumbers,
        data: &Vec<u8>,
        connect_timeout: Duration,
    ) -> Result<(), io::Error> {
        let stream = connect(peer, port, connect_timeout)?;
        info!("Connection established with {}.", peer.to_string());

        Self::send_packet(stream, magic_number, data)
    }

    fn send_packet(
        stream: TcpStream,
        magic_number: MagicNumbers,
        data: &Vec<u8>,
    ) -> io::Result<()> {
        let mut dt = DataTransmit::from(stream)?;

        // Wrap with data packet.
        let data_packet = DataPacket::new(magic_number.value(), data);
        let result = dt.send_data_progress_with_retry(&data_packet.serialize(), |_| ());
        let _ = dt.close();

        match result {
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub fn data_session<State, F>(
        peer: &Peer,
        port: u16,
        connect_timeout: Duration,
        session: &mut F,
        reconnect_try_count: u32,
        mut state: State,
    ) -> Result<(), io::Error>
    where
        F: FnMut(&mut DataTransmit, &mut State) -> Result<(), io::Error>,
    {
        let mut tries = 0;
        while tries < reconnect_try_count {
            let stream = connect(peer, port, connect_timeout)?;
            info!("Data session established with {}.", peer.to_string());

            let mut dt = DataTransmit::from(stream)?;

            match session(&mut dt, &mut state) {
                Ok(_) => {
                    let _ = dt.close();
                    return Ok(());
                }
                Err(e) => {
                    warn!("Data session error: {:?}. Retrying...", e);
                    tries += 1;
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::Other,
            "Failed to establish data session.",
        ))
    }

    fn dispatch_data_packet(
        tt: &mut DataTransmit,
        packet: &DataPacket,
        socket_addr: SocketAddr,
        data_service_context: &DataServiceContext,
    ) -> ConnectionControl {
        let context = HandlerContext::new(tt, packet, socket_addr, data_service_context);
        match MagicNumbers::from(packet.magic_number()) {
            Some(MagicNumbers::Text) => text_packet_handler::handle(context),
            Some(MagicNumbers::Image) => image_packet_handler::handle(context),
            None => {
                warn!("Unknown magic number.");
                ConnectionControl::CloseConnection
            }
        }
    }

    fn handle_peer(mut stream: TcpStream, context: DataServiceContext) {
        let socket_addr = match stream.peer_addr() {
            Ok(addr) => addr,
            Err(_) => {
                warn!("Failed to get peer address.");
                return;
            }
        };
        let discovery = context.discovery_service();
        let host = socket_addr.ip().to_string();
        let scope = if let Some(dir) = discovery.directory() {
            let Some(route) = Self::accept_scope(&mut stream, dir, &host) else {
                return;
            };
            Some((dir, route))
        } else {
            None
        };
        let mut tt = match DataTransmit::from(stream) {
            Ok(transmit) => transmit,
            Err(error) => {
                warn!("Failed to configure clipboard connection: {error}");
                return;
            }
        };

        loop {
            let raw_data = match tt.read_data_progress_with_retry(|portion| {
                trace!(
                    "Received data {:.2}% from {}.",
                    portion * 100.0,
                    socket_addr
                );
            }) {
                Ok(s) => s,
                Err(_) => break,
            };

            let data_packet = match DataPacket::deserialize(&raw_data) {
                Ok(p) => p,
                Err(e) => {
                    warn!("Failed to deserialize data ({:?}).", e);
                    break;
                }
            };

            trace!(
                "Received data packet from {}, magic_nubmer={}.",
                socket_addr,
                data_packet.magic_number()
            );
            if scope
                .as_ref()
                .is_some_and(|(dir, route)| dir.incoming(&host, route).is_none())
            {
                break;
            }
            match Self::dispatch_data_packet(&mut tt, &data_packet, socket_addr, &context) {
                ConnectionControl::CloseConnection => break,
                ConnectionControl::Default => (),
            }
        }

        info!("Session with {} is ended.", socket_addr);
    }

    pub fn run(
        context: DataServiceContext,
        should_interrupt: ShouldInterruptFunctionType,
    ) -> Result<(), io::Error> {
        let server_socket = TcpServer::create_and_listen(&context.host(), context.port())?;

        info!("Data service online and ready for connections.");

        for stream in server_socket.incoming() {
            if should_interrupt() {
                info!("Data service is interrupted by caller.");
                break;
            }
            match stream {
                Ok(s) => {
                    let thread_context = context.clone();
                    std::thread::spawn(move || {
                        Self::handle_peer(s, thread_context);
                    });
                }
                Err(ref e) if e.kind() == WouldBlock || e.kind() == TimedOut => {
                    sleep(Duration::from_millis(TCP_ACCEPT_WAIT_MILLIS));
                    continue;
                }
                Err(e)
                    if e.kind() == io::ErrorKind::Interrupted
                        || e.kind() == io::ErrorKind::ConnectionAborted =>
                {
                    continue
                }
                Err(e) => {
                    // Let the host recreate a broken listener after a network
                    // or session transition; don't silently stop receiving.
                    return Err(e);
                }
            }
        }

        Ok(())
    }
}

fn connect(peer: &Peer, port: u16, timeout: Duration) -> Result<TcpStream, io::Error> {
    let addr = format!("{}:{}", peer.host(), port);
    let socket_addr = match addr.parse::<SocketAddr>() {
        Ok(addr) => addr,
        Err(e) => return Err(io::Error::new(io::ErrorKind::Other, e)),
    };
    TcpStream::connect_timeout(&socket_addr, timeout)
}
