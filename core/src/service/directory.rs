//! One directory per running service. Session IDs are public routing data,
//! never credentials. Changing group/visibility creates a new session.
use crate::network::peer::Peer;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Identity {
    pub device: String,
    pub group: u32,
    pub session: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Route {
    pub from: Identity,
    pub to: Identity,
}

impl Route {
    pub fn cross(&self) -> bool {
        self.from.group != self.to.group
    }
}

#[derive(Clone)]
pub struct Entry {
    pub peer: Peer,
    pub identity: Identity,
    pub visible: bool,
    seen: Instant,
    mobile_service: Option<String>,
}

impl Entry {
    pub fn new(peer: Peer, group: u32, session: &str, visible: bool) -> Self {
        let identity = Identity {
            device: peer.device_id().clone(),
            group,
            session: session.into(),
        };
        Self {
            peer,
            identity,
            visible,
            seen: Instant::now(),
            mobile_service: None,
        }
    }
    pub fn mobile(mut self, name: &str) -> Self {
        self.mobile_service = Some(name.to_owned());
        self.visible = false;
        self
    }
    pub fn compatible(&self) -> bool {
        !self.identity.device.is_empty()
            && self.identity.session.len() == 32
            && self.identity.session.bytes().all(|b| b.is_ascii_hexdigit())
            && self.peer.port() != 0
    }
}

#[derive(Default)]
struct Entries {
    local: HashMap<String, Entry>,
    other: HashMap<String, Entry>,
}

pub struct Directory {
    pub me: Identity,
    pub visible: bool,
    pub port: u16,
    entries: Mutex<Entries>,
    closed: AtomicBool,
}

impl Directory {
    pub fn new(device: String, group: u32, port: u16, visible: bool) -> Arc<Self> {
        Arc::new(Self {
            me: Identity {
                device,
                group,
                session: format!("{:032x}", rand::random::<u128>()),
            },
            visible,
            port,
            entries: Mutex::default(),
            closed: AtomicBool::new(false),
        })
    }
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
    pub fn open(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }

    pub fn observe(&self, entry: Entry) -> bool {
        if !self.open() || entry.identity.device == self.me.device {
            return false;
        }
        let mut entries = self.entries.lock().unwrap();
        let key = entry.peer.host().clone();
        let cross = entry.identity.group != self.me.group;
        // Invalidate every interface of a moved device, including when the
        // new announcement is ineligible. An address may also change owners.
        let keep = |host: &String, v: &mut Entry| {
            *host != key
                && (entry.identity.device.is_empty()
                    || entry.identity.device != v.identity.device
                    || entry.identity == v.identity)
        };
        entries.local.retain(keep);
        entries.other.retain(keep);
        if cross && !(self.visible && entry.visible && entry.compatible()) {
            return false;
        }
        let map = if cross {
            &mut entries.other
        } else {
            &mut entries.local
        };
        if map.len() >= 512 {
            return false;
        }
        map.insert(key, entry);
        true
    }

    pub fn remove_mobile(&self, service: &str) {
        self.entries
            .lock()
            .unwrap()
            .local
            .retain(|_, e| e.mobile_service.as_deref() != Some(service));
    }
    fn fresh(e: &Entry) -> bool {
        e.mobile_service.is_some() || e.seen.elapsed() < TTL
    }
    pub fn list(&self, cross: bool) -> Vec<Entry> {
        if !self.open() {
            return vec![];
        }
        let mut entries = self.entries.lock().unwrap();
        let map = if cross {
            &mut entries.other
        } else {
            &mut entries.local
        };
        map.retain(|_, e| Self::fresh(e));
        map.values().cloned().collect()
    }
    pub fn find(&self, host: &str, cross: bool) -> Option<Entry> {
        if !self.open() {
            return None;
        }
        let entries = self.entries.lock().unwrap();
        let map = if cross {
            &entries.other
        } else {
            &entries.local
        };
        map.get(host)
            .filter(|e| Self::fresh(e) && e.compatible())
            .cloned()
    }
    pub fn incoming(&self, host: &str, route: &Route) -> Option<Entry> {
        if route.to != self.me {
            return None;
        }
        self.find(host, route.cross())
            .filter(|e| e.identity == route.from)
    }
    pub fn outgoing(&self, host: &str, route: &Route) -> bool {
        route.from == self.me
            && self
                .find(host, route.cross())
                .is_some_and(|e| e.identity == route.to)
    }
    pub fn target(
        &self,
        hosts: &[String],
        selected: Option<&Identity>,
    ) -> Result<(Entry, Route), String> {
        let cross = selected.is_some();
        let mut targets = Vec::new();
        for host in hosts {
            let e = self
                .find(host, cross)
                .ok_or("设备已离线、频段已变化或对方需要升级 AnyDrop")?;
            if selected.is_some_and(|id| id != &e.identity)
                || targets
                    .first()
                    .is_some_and(|first: &Entry| first.identity != e.identity)
            {
                return Err("目标已变化，请重新选择设备".into());
            }
            targets.push(e);
        }
        let ips: Vec<Ipv4Addr> = targets
            .iter()
            .filter_map(|e| e.peer.host().parse().ok())
            .collect();
        let first = targets.first().ok_or("没有可用地址")?;
        let ip = if ips.len() > 1 {
            crate::util::network::pick_best_peer(
                &ips,
                first.peer.port(),
                Duration::from_millis(500),
            )
            .ok_or("没有可用地址")?
            .ip()
            .to_string()
        } else {
            ips.first().ok_or("没有可用地址")?.to_string()
        };
        let entry = targets
            .into_iter()
            .find(|e| *e.peer.host() == ip)
            .ok_or("设备已离线")?;
        let route = Route {
            from: self.me.clone(),
            to: entry.identity.clone(),
        };
        Ok((entry, route))
    }
}
