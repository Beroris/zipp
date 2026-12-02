//! Finding devices with DNS-SD over mDNS (RFC 6762/6763).
//!
//! DNS-SD is what Bonjour on macOS and iOS and NSD on Android speak natively, so the mobile apps
//! can join later without raw multicast (which iOS only allows with a special entitlement).
//!
//! An advertisement *claims* a device ID; it doesn't prove one. Anyone on the network can
//! advertise any ID. That only affects what's listed: connecting pins the advertised ID in TLS,
//! so an impostor fails the handshake before anything is sent.
//!
//! Cost when idle: mdns-sd runs one thread that sleeps until a packet or a timer. It re-checks
//! the network adapters every [`IP_CHECK_SECS`] so a new network gets announced.

use crate::identity::DeviceId;
use crate::proto::DeviceKind;
use mdns_sd::{ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::sync::{Arc, Mutex};

pub const IP_CHECK_SECS: u32 = 20;

#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub id: DeviceId,
    pub name: String,
    pub kind: DeviceKind,
    pub addrs: Vec<SocketAddr>,
}

pub enum DiscoEvent {
    Found(Seen),
    Lost(DeviceId),
}

pub struct Announce {
    pub id: DeviceId,
    pub name: String,
    pub kind: DeviceKind,
    pub port: u16,
}

type Callback = Arc<dyn Fn(DiscoEvent) + Send + Sync>;

pub struct Discovery {
    daemon: ServiceDaemon,
    own: DeviceId,
    registered: Mutex<Option<String>>,
    /// mDNS full name → device, so a removal can be reported by ID.
    known: Arc<Mutex<HashMap<String, DeviceId>>>,
    on: Callback,
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn socket_addr(ip: &ScopedIp, port: u16) -> Option<SocketAddr> {
    match ip {
        ScopedIp::V4(v4) => {
            let a = match ip.to_ip_addr() {
                IpAddr::V4(a) => a,
                _ => return None,
            };
            let _ = v4;
            (!a.is_loopback() && !a.is_unspecified()).then(|| SocketAddr::from((a, port)))
        }
        ScopedIp::V6(v6) => {
            let a = *v6.addr();
            if a.is_loopback() || a.is_unspecified() {
                return None;
            }
            // Link-local addresses need the interface they were seen on.
            let link_local = (a.segments()[0] & 0xffc0) == 0xfe80;
            let scope = if link_local { v6.scope_id().index } else { 0 };
            Some(SocketAddr::V6(SocketAddrV6::new(a, port, 0, scope)))
        }
        _ => None,
    }
}

impl Discovery {
    pub fn start(own: DeviceId, on: impl Fn(DiscoEvent) + Send + Sync + 'static) -> Result<Discovery, String> {
        let daemon = ServiceDaemon::new().map_err(|e| e.to_string())?;
        let _ = daemon.set_ip_check_interval(IP_CHECK_SECS);
        let d = Discovery { daemon, own, registered: Mutex::new(None), known: Arc::new(Mutex::new(HashMap::new())), on: Arc::new(on) };
        d.browse()?;
        Ok(d)
    }

    fn browse(&self) -> Result<(), String> {
        let rx = self.daemon.browse(crate::SERVICE_TYPE).map_err(|e| e.to_string())?;
        let (own, known, on) = (self.own, self.known.clone(), self.on.clone());
        std::thread::Builder::new()
            .name("send-browse".into())
            .spawn(move || {
                while let Ok(ev) = rx.recv() {
                    match ev {
                        ServiceEvent::ServiceResolved(info) => {
                            let Some(id) = info.get_property_val_str("id").and_then(DeviceId::parse) else { continue };
                            if id == own {
                                continue;
                            }
                            let version: u16 = info.get_property_val_str("v").and_then(|v| v.parse().ok()).unwrap_or(0);
                            if version != crate::PROTOCOL_VERSION {
                                continue;
                            }
                            let name = crate::proto::clean_device_name(info.get_property_val_str("n").unwrap_or(""));
                            let kind = DeviceKind::from_code(info.get_property_val_str("t").and_then(|v| v.parse().ok()).unwrap_or(0));
                            let port = info.get_port();
                            let mut addrs: Vec<SocketAddr> = info.get_addresses().iter().filter_map(|ip| socket_addr(ip, port)).collect();
                            // IPv4 first: on home networks it's the address most likely to work.
                            addrs.sort_by_key(|a| (a.is_ipv6(), *a));
                            addrs.dedup();
                            if addrs.is_empty() {
                                continue;
                            }
                            known.lock().unwrap().insert(info.get_fullname().to_owned(), id);
                            on(DiscoEvent::Found(Seen { id, name, kind, addrs }));
                        }
                        ServiceEvent::ServiceRemoved(_, fullname) => {
                            let id = known.lock().unwrap().remove(&fullname);
                            if let Some(id) = id {
                                // Another advertisement may still name the same device.
                                let still = known.lock().unwrap().values().any(|v| *v == id);
                                if !still {
                                    on(DiscoEvent::Lost(id));
                                }
                            }
                        }
                        ServiceEvent::SearchStopped(_) => break,
                        _ => {}
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Asks the network again, for a "refresh" button. Devices that answer are reported again.
    pub fn refresh(&self) {
        let _ = self.daemon.stop_browse(crate::SERVICE_TYPE);
        let _ = self.browse();
    }

    /// Starts (or updates) advertising this device.
    pub fn announce(&self, a: &Announce) -> Result<(), String> {
        let label = a.id.instance_label();
        let id = a.id.to_text();
        let kind = a.kind.code().to_string();
        let version = crate::PROTOCOL_VERSION.to_string();
        let props = [("v", version.as_str()), ("id", id.as_str()), ("n", truncate(&a.name, 200)), ("t", kind.as_str())];
        let host = format!("{label}.local.");
        let info = ServiceInfo::new(crate::SERVICE_TYPE, &label, &host, "", a.port, &props[..]).map_err(|e| e.to_string())?.enable_addr_auto();
        let fullname = info.get_fullname().to_owned();
        self.daemon.register(info).map_err(|e| e.to_string())?;
        *self.registered.lock().unwrap() = Some(fullname);
        Ok(())
    }

    /// Stops advertising, saying goodbye so other devices drop us at once.
    pub fn withdraw(&self) {
        if let Some(name) = self.registered.lock().unwrap().take()
            && let Ok(rx) = self.daemon.unregister(&name)
        {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(500));
        }
    }

    pub fn shutdown(&self) {
        self.withdraw();
        if let Ok(rx) = self.daemon.shutdown() {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(500));
        }
    }
}
