//! mDNS / DNS-SD discovery, complementing the legacy UDP broadcast scan.
//!
//! Desktop mDNS and UDP share one scoped directory and expiry policy.
//! Why have both:
//! * UDP broadcast is fast and simple but limited to the same broadcast
//!   domain and gets dropped by routers / some access points with strict
//!   client isolation.
//! * mDNS uses link-local multicast (224.0.0.251 / FF02::FB on udp/5353),
//!   which most home/office wifi networks explicitly permit. It also makes
//!   AnyDrop visible to standard Bonjour browsers (`dns-sd -B`, avahi-browse,
//!   macOS Finder, etc.) which is handy for debugging.
//!
//! Running both gives us a strict superset of either alone's coverage.

use super::directory::{Directory, Entry};
use crate::network::peer::Peer;
use crate::service::discovery_service::PeerCollectionType;
use crate::util::network::local_ipv4_addresses;
use log::{info, warn};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// DNS-SD service type for AnyDrop instances on the local link.
pub const SERVICE_TYPE: &str = "_anydrop._udp.local.";

/// Run the mDNS responder + browser until `should_interrupt` returns `true`.
///
/// Blocks the calling thread. Intended to be run from a dedicated worker.
pub fn run(
    peers: PeerCollectionType,
    directory: Option<Arc<Directory>>,
    data_port: u16,
    group_id: u32,
    display_name: String,
    device_id: String,
    should_interrupt: Box<dyn Fn() -> bool + Send>,
) -> Result<(), String> {
    let daemon = ServiceDaemon::new().map_err(|e| format!("mdns daemon: {}", e))?;

    // .local. hostname for the A/AAAA records the daemon publishes.
    let os_host = hostname::get()
        .ok()
        .and_then(|h| h.into_string().ok())
        .unwrap_or_else(|| "anydrop".to_string());
    let host_name = format!("{}.local.", trim_dots(&os_host));

    // TXT records: tiny, ASCII, lowercase keys per RFC 6763 §6.4.
    let mut props: HashMap<String, String> = HashMap::new();
    props.insert("v".into(), env!("CARGO_PKG_VERSION").into());
    props.insert("g".into(), group_id.to_string());
    props.insert("dn".into(), display_name.clone());
    props.insert("did".into(), device_id.clone());

    if let Some(dir) = &directory {
        props.insert("sid".into(), dir.me.session.clone());
        props.insert("cross".into(), if dir.visible { "1" } else { "0" }.into());
    }
    let instance = sanitize_instance(&display_name);

    let info = ServiceInfo::new(
        SERVICE_TYPE,
        &instance,
        &host_name,
        "", // empty: daemon auto-enumerates non-loopback interface IPs
        data_port,
        Some(props),
    )
    .map_err(|e| format!("mdns info: {}", e))?
    .enable_addr_auto();

    if let Err(e) = daemon.register(info) {
        warn!("mdns: register failed: {}", e);
    } else {
        info!(
            "mdns: registered '{}' on '{}' port {} (group {})",
            instance, host_name, data_port, group_id
        );
    }

    let rx = match daemon.browse(SERVICE_TYPE) {
        Ok(rx) => rx,
        Err(error) => {
            let _ = daemon.shutdown();
            return Err(format!("mdns browse: {error}"));
        }
    };

    // Drain events until we're told to stop. We use try_recv + a short sleep
    // so the loop stays responsive to shutdown without blocking on a channel
    // wait the daemon never satisfies during quiet periods.
    while !should_interrupt() {
        let mut drained = false;
        while let Ok(ev) = rx.try_recv() {
            drained = true;
            match ev {
                ServiceEvent::ServiceResolved(svc) => {
                    handle_resolved(svc, group_id, &peers, directory.as_deref());
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    if let Some(dir) = &directory {
                        dir.remove_mobile(&fullname);
                    }
                    info!("mdns: service removed: {}", fullname);
                }
                _ => {}
            }
        }
        if rx.is_disconnected() {
            let _ = daemon.shutdown();
            return Err("mdns event channel disconnected".into());
        }
        if !drained {
            thread::sleep(Duration::from_millis(200));
        }
    }

    let _ = daemon.shutdown();
    info!("mdns: discovery loop stopped");
    Ok(())
}

/// Apply a resolved mDNS service to our shared peer set.
fn handle_resolved(
    svc: mdns_sd::ServiceInfo,
    expected_group: u32,
    peers: &PeerCollectionType,
    directory: Option<&Directory>,
) {
    let Some(group) = svc
        .get_property_val_str("g")
        .and_then(|g| g.parse::<u32>().ok())
    else {
        return;
    };
    if directory.is_none() && group != expected_group {
        return;
    }

    let display = svc
        .get_property_val_str("dn")
        .map(str::to_string)
        .unwrap_or_else(|| svc.get_fullname().to_string());
    let device_id = svc
        .get_property_val_str("did")
        .map(str::to_string)
        .unwrap_or_default();
    let port = svc.get_port();
    let addrs = svc.get_addresses().clone();

    // Filter ourselves: if the announcement resolves to any of our own
    // interface IPs, it's our own broadcast bouncing back.
    let mine = local_ipv4_addresses().unwrap_or_default();
    if addrs
        .iter()
        .any(|a| matches!(a, IpAddr::V4(v) if mine.contains(v)))
    {
        return;
    }

    for addr in addrs {
        let IpAddr::V4(v4) = addr else {
            continue; // IPv6 elided for now — the rest of the stack is v4
        };
        if v4.is_loopback() || v4.is_unspecified() {
            continue; // never treat 127.0.0.1 / 0.0.0.0 as a peer
        }
        let peer = Peer::from(&v4, port, Some(&display)).with_device_id(device_id.clone());
        if let Some(dir) = directory {
            let mut entry = Entry::new(
                peer,
                group,
                svc.get_property_val_str("sid").unwrap_or_default(),
                svc.get_property_val_str("cross") == Some("1"),
            );
            if svc.get_property_val_str("cap") == Some("clipboardText") {
                entry = entry.mobile(svc.get_fullname());
            }
            dir.observe(entry);
        } else if let Ok(mut peers) = peers.lock() {
            peers.replace(peer);
        }
    }
}

fn trim_dots(s: &str) -> String {
    s.trim_end_matches(".local")
        .trim_end_matches('.')
        .to_string()
}

/// DNS-SD instance names go into a single DNS label, so dots and slashes are
/// not legal. Replace anything we can't trust with '-'; mdns-sd handles the
/// uniqueness-suffix dance if multiple peers pick the same display name.
fn sanitize_instance(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '.' | '/' | '\0' => '-',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "AnyDrop".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_skips_the_entire_announcement_if_one_address_is_local() {
        let peers = PeerCollectionType::default();
        let resolve = |addresses: &str| {
            let info = ServiceInfo::new(
                SERVICE_TYPE,
                "peer",
                "peer.local.",
                addresses,
                9819,
                &[("g", "0")][..],
            )
            .unwrap();
            handle_resolved(info, 0, &peers, None);
        };

        resolve("127.0.0.1,192.0.2.30");
        assert!(peers.lock().unwrap().is_empty());

        resolve("192.0.2.30");
        assert_eq!(peers.lock().unwrap().len(), 1);
    }
}
