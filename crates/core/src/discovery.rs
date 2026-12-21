//! Finds the Pi on the LAN: mDNS/DNS-SD browse of `_audiorelay._udp.local`,
//! plus a listener for the UDP broadcast beacon the Pi sends every second
//! (for routers that block multicast between Wi-Fi and Ethernet).

use crate::proto::{self, Kind};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Found {
    pub addr: SocketAddrV4,
    pub name: String,
    /// Protocol version announced by the Pi (beacon only; 0 = unknown).
    pub proto: u8,
    pub via: &'static str,
    pub at: Instant,
}

/// A broadcast beacon comes every half second: a receiver silent for this
/// long is gone.
const BEACON_TTL: Duration = Duration::from_secs(8);

#[derive(Default)]
struct Seen {
    list: Vec<Found>,
    /// Name of the receiver the user chose (None: any).
    preferred: Option<String>,
}

impl Seen {
    fn insert(&mut self, f: Found) {
        match self.list.iter_mut().find(|e| e.addr == f.addr || e.name.eq_ignore_ascii_case(&f.name)) {
            Some(e) => *e = f,
            None => self.list.push(f),
        }
    }
    fn alive(&mut self) -> Vec<Found> {
        // mDNS answers come once: only the connection attempt tells when
        // such a receiver is gone (see `forget`).
        self.list.retain(|e| e.via != "broadcast" || e.at.elapsed() < BEACON_TTL);
        let mut v = self.list.clone();
        v.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        v
    }
    fn pick(&mut self) -> Option<Found> {
        let v = self.alive();
        match &self.preferred {
            Some(p) => v.into_iter().find(|e| e.name.eq_ignore_ascii_case(p)),
            None => v.into_iter().next(),
        }
    }
}

pub struct Discovery {
    found: Arc<Mutex<Seen>>,
    stop: Arc<AtomicBool>,
    _mdns: Option<mdns_sd::ServiceDaemon>,
}

impl Discovery {
    /// Starts both listeners in background threads.
    pub fn start() -> Discovery {
        let found: Arc<Mutex<Seen>> = Arc::new(Mutex::new(Seen::default()));
        let stop = Arc::new(AtomicBool::new(false));

        // Broadcast beacon.
        {
            let found = found.clone();
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("beacon".into())
                .spawn(move || beacon_listener(found, stop))
                .ok();
        }

        // mDNS.
        let mdns = mdns_sd::ServiceDaemon::new().ok();
        if let Some(d) = &mdns {
            if let Ok(rx) = d.browse(proto::SERVICE_TYPE) {
                let found = found.clone();
                let stop = stop.clone();
                std::thread::Builder::new()
                    .name("mdns".into())
                    .spawn(move || {
                        while !stop.load(Ordering::Relaxed) {
                            match rx.recv_timeout(Duration::from_millis(500)) {
                                Ok(mdns_sd::ServiceEvent::ServiceResolved(s)) => {
                                    let v4 = s.get_addresses_v4();
                                    // Prefer private LAN addresses.
                                    let ip = v4.iter().copied().find(|ip| ip.is_private()).or_else(|| v4.iter().copied().next());
                                    if let Some(ip) = ip {
                                        let name = s.fullname.split("._").next().unwrap_or("").replace("\\.", ".");
                                        let mut f = found.lock().unwrap();
                                        // A beacon for the same receiver is fresher news.
                                        if !f.list.iter().any(|e| e.via == "broadcast" && e.name.eq_ignore_ascii_case(&name) && e.at.elapsed() < BEACON_TTL) {
                                            f.insert(Found { addr: SocketAddrV4::new(ip, s.port), name, proto: 0, via: "mDNS", at: Instant::now() });
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(mdns_sd::RecvTimeoutError::Timeout) => {}
                                Err(_) => break,
                            }
                        }
                    })
                    .ok();
            }
        }
        Discovery { found, stop, _mdns: mdns }
    }

    /// The receiver to connect to: the one the user chose when it is
    /// there, otherwise (no choice made) the first one by name.
    pub fn current(&self) -> Option<Found> {
        self.found.lock().unwrap().pick()
    }

    /// Every receiver seen lately, sorted by name.
    pub fn all(&self) -> Vec<Found> {
        self.found.lock().unwrap().alive()
    }

    /// Chooses a receiver by name (None: any).
    pub fn set_preferred(&self, name: Option<String>) {
        self.found.lock().unwrap().preferred = name.filter(|n| !n.trim().is_empty());
    }

    pub fn preferred(&self) -> Option<String> {
        self.found.lock().unwrap().preferred.clone()
    }

    /// Forgets the current choice's address (after a failed connection) so
    /// that a fresh announcement is awaited.
    pub fn forget(&self) {
        let mut f = self.found.lock().unwrap();
        if let Some(cur) = f.pick() {
            f.list.retain(|e| e.addr != cur.addr);
        }
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(d) = &self._mdns {
            let _ = d.shutdown();
        }
    }
}

fn beacon_listener(found: Arc<Mutex<Seen>>, stop: Arc<AtomicBool>) {
    let sock = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match UdpSocket::bind(("0.0.0.0", proto::BEACON_PORT)) {
            Ok(s) => break s,
            Err(_) => std::thread::sleep(Duration::from_secs(2)),
        }
    };
    sock.set_read_timeout(Some(Duration::from_millis(500))).ok();
    let mut buf = [0u8; 512];
    while !stop.load(Ordering::Relaxed) {
        let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
        let Ok((h, mut r)) = proto::read_header(&buf[..n]) else { continue };
        if h.kind != Kind::Beacon as u8 {
            continue;
        }
        let Ok((ver, port, name)) = proto::read_beacon(&mut r) else { continue };
        let IpAddr::V4(ip) = from.ip() else { continue };
        found.lock().unwrap().insert(Found { addr: SocketAddrV4::new(ip, port), name: name.to_string(), proto: ver, via: "broadcast", at: Instant::now() });
    }
}

/// Parses a manual `host:port` or `host` override.
pub fn parse_manual(s: &str) -> Option<SocketAddr> {
    use std::net::ToSocketAddrs;
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(ip) = s.parse::<Ipv4Addr>() {
        return Some(SocketAddr::from((ip, proto::DEFAULT_PORT)));
    }
    let with_port = if s.contains(':') { s.to_string() } else { format!("{s}:{}", proto::DEFAULT_PORT) };
    with_port.to_socket_addrs().ok()?.find(|a| a.is_ipv4())
}

#[cfg(test)]
mod seen_tests {
    use super::*;

    fn found(name: &str, last: u8) -> Found {
        Found { addr: SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, last), 47800), name: name.into(), proto: 1, via: "broadcast", at: Instant::now() }
    }

    #[test]
    fn chooses_by_name_or_first() {
        let mut s = Seen::default();
        s.insert(found("phone", 2));
        s.insert(found("audiorelay", 3));
        s.insert(found("phone", 4)); // same receiver, new address
        assert_eq!(s.alive().len(), 2);
        assert_eq!(s.pick().unwrap().name, "audiorelay");
        s.preferred = Some("Phone".into());
        assert_eq!(s.pick().unwrap().addr.ip().octets()[3], 4);
        s.preferred = Some("absent".into());
        assert!(s.pick().is_none());
    }
}
