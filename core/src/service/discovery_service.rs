use super::directory::{Directory, Entry};
use crate::extension::ip_to_u32::ConvertIpU32;
use crate::network::peer::Peer;
use crate::proto::discovery_packet::DiscoveryPacket;
use crate::service::ShouldInterruptFunctionType;
use crate::util::network::local_ipv4_addresses;
use log::{debug, error, info};
use protobuf::Message;
use std::collections::HashSet;
use std::io;
use std::io::ErrorKind::{TimedOut, WouldBlock};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DISCOVERY_TIMEOUT_MILLIS: u64 = 1000;
const MAX_DISCOVERY_PACKET_BYTES: usize = 4096;

pub type PeerCollectionType = Arc<Mutex<HashSet<Peer>>>;
fn advertise(packet: &mut DiscoveryPacket, directory: Option<&Directory>) {
    if let Some(dir) = directory {
        packet.set_session(dir.me.session.clone());
        packet.set_cross_group(dir.visible);
        packet.set_data_port(dir.port.into());
    }
}

pub fn broadcast_addresses_for_local_addresses(
    local_addresses: &HashSet<Ipv4Addr>,
) -> HashSet<Ipv4Addr> {
    let mut broadcast_addresses = HashSet::new();
    broadcast_addresses.insert(Ipv4Addr::BROADCAST);

    for local_addr in local_addresses {
        // Skip loopback, unspecified, and link-local (169.254.0.0/16, APIPA):
        // link-local addresses are auto-assigned on disconnected / virtual
        // adapters with no real route, so broadcasting to them always fails.
        if local_addr.is_loopback() || local_addr.is_unspecified() || local_addr.is_link_local() {
            continue;
        }

        let octets = local_addr.octets();
        broadcast_addresses.insert(Ipv4Addr::new(octets[0], octets[1], octets[2], 255));

        if octets[0] == 10 {
            broadcast_addresses.insert(Ipv4Addr::new(10, 255, 255, 255));
        } else if octets[0] == 172 && (16..=31).contains(&octets[1]) {
            broadcast_addresses.insert(Ipv4Addr::new(172, octets[1], 255, 255));
        } else if octets[0] == 192 && octets[1] == 168 {
            broadcast_addresses.insert(Ipv4Addr::new(192, 168, octets[2], 255));
        } else if octets[0] == 169 && octets[1] == 254 {
            broadcast_addresses.insert(Ipv4Addr::new(169, 254, 255, 255));
        }
    }

    broadcast_addresses
}

pub struct DiscoveryService {
    directory: OnceLock<Arc<Directory>>,
    peer_set_ptr: PeerCollectionType,
}

impl DiscoveryService {
    pub fn new() -> Self {
        Self {
            directory: OnceLock::new(),
            peer_set_ptr: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn create_broadcast_socket(port: u16) -> Result<UdpSocket, io::Error> {
        match UdpSocket::bind(format!("0.0.0.0:{}", port)) {
            Ok(s) => {
                s.set_read_timeout(Some(Duration::from_millis(DISCOVERY_TIMEOUT_MILLIS)))?;
                s.set_broadcast(true)?;
                Ok(s)
            }
            Err(e) => {
                error!("Failed to bind UDP socket: {}", e);
                Err(e)
            }
        }
    }

    pub fn use_directory(&self, directory: Arc<Directory>) {
        assert!(self.directory.set(directory).is_ok());
    }

    pub fn directory(&self) -> Option<&Arc<Directory>> {
        self.directory.get()
    }

    pub fn peers(&self) -> PeerCollectionType {
        self.peer_set_ptr.clone()
    }

    fn send_discovery_packet(
        socket: &UdpSocket,
        packet: &DiscoveryPacket,
        target: SocketAddrV4,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let serialized = packet.write_to_bytes()?;
        if serialized.len() > MAX_DISCOVERY_PACKET_BYTES {
            return Err("Discovery packet is too large".into());
        }

        socket.send_to(serialized.as_slice(), target)?;
        Ok(())
    }

    pub fn peer_lookup(&self, socker_address: &SocketAddr) -> Option<Peer> {
        if let Some(dir) = self.directory() {
            return dir
                .find(&socker_address.ip().to_string(), false)
                .map(|e| e.peer);
        }
        if let Ok(locked) = self.peer_set_ptr.lock() {
            for peer in locked.iter() {
                if *peer.host() == socker_address.ip().to_string() {
                    return Some(peer.clone());
                }
            }
        }
        None
    }

    // Suppress: `std::` can't be omitted but IDEA thinks it can.
    #[allow(unused_qualifications)]
    pub fn handle_new_peer(
        local_addresses: HashSet<Ipv4Addr>,
        server_socket: &UdpSocket,
        peers: PeerCollectionType,
        directory: Option<Arc<Directory>>,
        packet: DiscoveryPacket,
        group_identifier: u32,
        hostname: &str,
        device_id: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let sender_address = packet.address();
        let sender_address_ipv4 = Ipv4Addr::from(sender_address);
        if local_addresses.contains(&sender_address_ipv4) {
            return Err("Received packet from self".into());
        }

        if let Some(dir) = &directory {
            let port = u16::try_from(packet.data_port()).unwrap_or_default();
            let peer = Peer::from(
                &sender_address_ipv4,
                port,
                Some(&packet.host_name().to_string()),
            )
            .with_device_id(packet.device_id());
            if !dir.observe(Entry::new(
                peer,
                packet.group_identifier(),
                packet.session(),
                packet.cross_group(),
            )) {
                return Ok(());
            }
        } else if packet.group_identifier() != group_identifier {
            // Group identity mismatch.
            debug!(
                "Dropped packet from different group (mine={}, theirs={}).",
                group_identifier,
                packet.group_identifier()
            );
            return Err("Group identity mismatch".into());
        }

        debug!(
            "Received discovery packet from {} - {}",
            packet.host_name(),
            sender_address
        );

        if packet.need_response() {
            // Send a single response directed at the actual UDP source.
            // Previously we looped over every local address and sent one
            // response per NIC, which polluted the remote peer set with all
            // our virtual-adapter IPs.  One response is enough: the receiver
            // learns our reachable IP from the UDP source of this response,
            // exactly as we do on our end.
            debug!("Responding to discovery request from {}", sender_address);
            let mut response_packet = DiscoveryPacket::new();
            advertise(&mut response_packet, directory.as_deref());
            response_packet.set_address(0); // see broadcast_discovery_request
            response_packet.set_server_port(packet.server_port());
            response_packet.set_group_identifier(group_identifier);
            response_packet.set_need_response(false);
            response_packet.set_host_name(hostname.to_string());
            response_packet.set_device_id(device_id.to_string());

            match Self::send_discovery_packet(
                server_socket,
                &response_packet,
                SocketAddrV4::new(sender_address_ipv4, packet.server_port() as u16),
            ) {
                Ok(_) => {
                    debug!("Sent response to {}", sender_address);
                }
                Err(e) => {
                    error!("Failed to send response: {}", e);
                    return Err(e);
                }
            }
        }

        if directory.is_some() {
            return Ok(());
        }
        debug!("Adding peer {} to peer set.", sender_address);
        if let Ok(mut locked) = peers.lock() {
            locked.insert(
                Peer::from(
                    &sender_address_ipv4,
                    packet.server_port() as u16,
                    Some(&packet.host_name().to_string()),
                )
                .with_device_id(packet.device_id()),
            );
            debug!("Added peer {} to peer set.", sender_address);
        }

        Ok(())
    }

    /// Unicast a single discovery request straight at a known peer.
    ///
    /// Used to symmetrize discovery in topologies where broadcast/multicast
    /// only propagates one way — typically Wi-Fi ↔ Ethernet across mesh
    /// nodes, where the Wi-Fi side often drops link-local broadcasts and
    /// mDNS multicast bound for the wired backbone. Unicast doesn't have
    /// this problem: it follows the regular IP routing table, which works
    /// in both directions.
    ///
    /// The packet sets `need_response = true`, so the recipient adds us to
    /// their peer set *and* sends an immediate unicast response back —
    /// closing the discovery loop even when neither side's broadcast can
    /// reach the other.
    pub fn unicast_discovery_to(
        target_ip: Ipv4Addr,
        target_port: u16,
        our_server_port: u16,
        group_identifier: u32,
        hostname: &str,
        device_id: &str,
        directory: Option<&Directory>,
    ) -> Result<(), io::Error> {
        // Ephemeral source port — outgoing-only socket, the response comes
        // back to our server_port (which the recipient reads from the
        // packet) not to this socket.
        let client_socket = match UdpSocket::bind("0.0.0.0:0") {
            Ok(s) => s,
            Err(e) => return Err(e),
        };

        let mut packet = DiscoveryPacket::new();
        advertise(&mut packet, directory);
        packet.set_address(0);
        packet.set_server_port(our_server_port as u32);
        packet.set_group_identifier(group_identifier);
        packet.set_need_response(true);
        packet.set_host_name(hostname.to_string());
        packet.set_device_id(device_id.to_string());

        if let Err(e) = Self::send_discovery_packet(
            &client_socket,
            &packet,
            SocketAddrV4::new(target_ip, target_port),
        ) {
            return Err(io::Error::new(io::ErrorKind::Other, format!("{}", e)));
        }
        Ok(())
    }

    pub fn broadcast_discovery_request(
        client_port: u16,
        server_port: u16,
        group_identifier: u32,
        hostname: &str,
        device_id: &str,
        directory: Option<&Directory>,
    ) -> Result<(), io::Error> {
        let client_socket = Self::create_broadcast_socket(client_port)?;
        let broadcast_addresses = match local_ipv4_addresses() {
            Ok(addresses) => broadcast_addresses_for_local_addresses(&addresses),
            Err(e) => {
                error!("Failed to get broadcast addresses: {}", e);
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("Failed to get broadcast addresses: {}", e),
                ));
            }
        };

        let mut broadcast_packet = DiscoveryPacket::new();
        // address = 0: receivers derive our reachable IP from the UDP source
        // reported by recv_from (OS routing table choice) rather than from
        // this field.  Advertising local addresses here was the root cause of
        // the multi-virtual-NIC pollution bug (one broadcast per NIC, all
        // NIC IPs ending up in the remote peer set).  The field is kept in
        // the proto for wire compatibility; updated receivers ignore it.
        advertise(&mut broadcast_packet, directory);
        broadcast_packet.set_address(0);
        broadcast_packet.set_server_port(server_port as u32);
        broadcast_packet.set_group_identifier(group_identifier);
        broadcast_packet.set_need_response(true);
        broadcast_packet.set_host_name(hostname.to_string());
        broadcast_packet.set_device_id(device_id.to_string());

        for broadcast_addr_ipv4 in &broadcast_addresses {
            let result = Self::send_discovery_packet(
                &client_socket,
                &broadcast_packet,
                SocketAddrV4::new(*broadcast_addr_ipv4, server_port),
            );
            if result.is_ok() {
                debug!("Broadcast discovery to {}", broadcast_addr_ipv4);
            } else {
                // Best-effort: a single dead/unroutable broadcast address among
                // many is normal (disconnected adapters, etc.), not an error.
                debug!("Failed to broadcast to {}", broadcast_addr_ipv4);
            }
        }
        Ok(())
    }

    pub fn run(
        client_port: u16,
        server_port: u16,
        peer_set_ptr: PeerCollectionType,
        directory: Option<Arc<Directory>>,
        should_interrupt: ShouldInterruptFunctionType,
        group_identifier: u32,
        hostname: String,
        device_id: String,
    ) -> Result<(), io::Error> {
        let server_socket = Self::create_broadcast_socket(server_port)?;
        let mut buf = [0u8; MAX_DISCOVERY_PACKET_BYTES];

        // Broadcast discovery request twice to ensure that we are discovered.
        for _ in 0..2 {
            let _ = Self::broadcast_discovery_request(
                client_port,
                server_port,
                group_identifier,
                &hostname,
                &device_id,
                directory.as_deref(),
            );
        }

        info!("Discovery service online and ready for connections.");
        let mut last_broadcast = std::time::Instant::now();

        loop {
            if should_interrupt() {
                break;
            }
            if directory.is_some() && last_broadcast.elapsed() >= Duration::from_secs(3) {
                last_broadcast = std::time::Instant::now();
                let _ = Self::broadcast_discovery_request(
                    client_port,
                    server_port,
                    group_identifier,
                    &hostname,
                    &device_id,
                    directory.as_deref(),
                );
            }
            let (packet_size, src_addr) = match server_socket.recv_from(&mut buf) {
                Ok(r) => r,
                Err(e) if e.kind() == WouldBlock || e.kind() == TimedOut => {
                    if should_interrupt() {
                        info!("Discovery service interrupted by caller.");
                        break;
                    }
                    continue;
                }
                Err(e)
                    if e.kind() == io::ErrorKind::Interrupted
                        || e.kind() == io::ErrorKind::ConnectionReset =>
                {
                    continue
                }
                Err(e) => {
                    // Recreate the socket through the host's supervisor. A
                    // permanently invalid socket otherwise loops forever.
                    return Err(e);
                }
            };

            if let Ok(local_addresses) = local_ipv4_addresses() {
                let mut packet = match DiscoveryPacket::parse_from_bytes(&buf[..packet_size]) {
                    Ok(x) => x,
                    Err(e) => {
                        error!("Failed to parse discovery packet ({})", e);
                        continue;
                    }
                };

                // Only the isolated native integration fixture runs both ends on loopback.
                #[cfg(debug_assertions)]
                let test_loopback = std::env::var_os("ANYDROP_TEST_CONFIG_DIR").is_some()
                    && std::env::var_os("ANYDROP_TEST_LOOPBACK").is_some();
                #[cfg(not(debug_assertions))]
                let test_loopback = false;
                let mut local_addresses = local_addresses;
                if test_loopback {
                    local_addresses.remove(&Ipv4Addr::LOCALHOST);
                }
                // Override the peer address in the packet with the actual UDP
                // source IP reported by the OS.  Peers advertise all their
                // local addresses in the packet payload (one broadcast per
                // NIC), so a machine with many virtual adapters would inject
                // all of its NIC IPs into our peer set.  The real source IP
                // chosen by the kernel routing table is the one interface that
                // is genuinely reachable from us, which is the only address we
                // should ever try for data connections.
                if let SocketAddr::V4(v4_src) = src_addr {
                    // Reject the entire loopback range, even addresses that
                    // aren't explicitly assigned to a local interface.
                    if (v4_src.ip().is_loopback()
                        && !(test_loopback && *v4_src.ip() == Ipv4Addr::LOCALHOST))
                        || v4_src.ip().is_unspecified()
                    {
                        continue;
                    }
                    packet.set_address(v4_src.ip().to_u32());
                }

                let _ = Self::handle_new_peer(
                    local_addresses,
                    &server_socket,
                    peer_set_ptr.clone(),
                    directory.clone(),
                    packet,
                    group_identifier,
                    &hostname,
                    &device_id,
                );
            } else {
                error!("Failed to scan local addresses.");
                if should_interrupt() {
                    info!("Discovery service interrupted by caller.");
                    break;
                }
            }
        }

        Ok(())
    }
}
