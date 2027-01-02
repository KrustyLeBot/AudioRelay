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
    /// Headset plugged into it (None: mDNS, or receiver too old to tell).
    pub headset: Option<bool>,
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
    /// Receiver last handed out by `current` (None with a fixed address).
    given: Option<SocketAddrV4>,
    /// Since when the connected receiver has had no headset.
    bare_since: Option<Instant>,
}

/// The connected receiver must be without headset for this long before
/// another one is preferred: it may just be reopening it.
const BARE_DELAY: Duration = Duration::from_secs(3);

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
            // `min_by_key` keeps the first by name among equals.
            None => v.into_iter().min_by_key(|e| match e.headset {
                Some(true) => 0,
                None => 1,
                Some(false) => 2,
            }),
        }
    }
    fn leave_for(&mut self, has_headset: bool, now: Instant) -> Option<Found> {
        if has_headset || self.preferred.is_some() {
            self.bare_since = None;
            return None;
        }
        let since = *self.bare_since.get_or_insert(now);
        if now.duration_since(since) < BARE_DELAY {
            return None;
        }
        let given = self.given?;
        let to = self.pick().filter(|f| f.headset == Some(true) && f.addr != given)?;
        self.bare_since = None;
        Some(to)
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
                                            f.insert(Found { addr: SocketAddrV4::new(ip, s.port), name, proto: 0, via: "mDNS", headset: None, at: Instant::now() });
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
    /// there, otherwise (no choice made) one with a headset plugged in, then
    /// the first one by name.
    pub fn current(&self) -> Option<Found> {
        let mut s = self.found.lock().unwrap();
        let f = s.pick();
        if let Some(f) = &f {
            s.given = Some(f.addr);
        }
        f
    }

    /// To call with each statistics packet of the connected receiver: tells
    /// when to leave it because it has no headset and another receiver has
    /// one. Never when the user chose the receiver.
    pub fn leave_for(&self, has_headset: bool) -> Option<Found> {
        self.found.lock().unwrap().leave_for(has_headset, Instant::now())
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
        let Ok((ver, port, name, headset)) = proto::read_beacon(&mut r) else { continue };
        let IpAddr::V4(ip) = from.ip() else { continue };
        found.lock().unwrap().insert(Found { addr: SocketAddrV4::new(ip, port), name: name.to_string(), proto: ver, via: "broadcast", headset, at: Instant::now() });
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
        Found { addr: SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, last), 47800), name: name.into(), proto: 1, via: "broadcast", headset: None, at: Instant::now() }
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

    #[test]
    fn headset_first() {
        let mut s = Seen::default();
        s.insert(Found { headset: Some(false), ..found("nas", 2) });
        s.insert(found("old", 3));
        assert_eq!(s.pick().unwrap().name, "old");
        s.insert(Found { headset: Some(true), ..found("phone", 4) });
        assert_eq!(s.pick().unwrap().name, "phone");
        // The user's choice wins.
        s.preferred = Some("nas".into());
        assert_eq!(s.pick().unwrap().name, "nas");
    }

    #[test]
    fn leaves_a_receiver_without_headset() {
        let mut s = Seen::default();
        let t = Instant::now();
        let later = t + BARE_DELAY;
        s.insert(Found { headset: Some(false), ..found("nas", 2) });
        s.given = s.pick().map(|f| f.addr);
        // Nowhere better to go.
        assert!(s.leave_for(false, t).is_none());
        assert!(s.leave_for(false, later).is_none());
        // The headset moves to the phone.
        s.insert(Found { headset: Some(true), ..found("phone", 4) });
        assert_eq!(s.leave_for(false, later).unwrap().name, "phone");
        // A headset that comes back in time keeps the connection.
        assert!(s.leave_for(false, t).is_none());
        assert!(s.leave_for(true, later).is_none());
        assert!(s.leave_for(false, later).is_none());
        // Never away from the user's choice, nor to the same receiver.
        s.preferred = Some("nas".into());
        assert!(s.leave_for(false, later + BARE_DELAY).is_none());
        s.preferred = None;
        s.given = s.pick().map(|f| f.addr);
        assert!(s.leave_for(false, t).is_none());
        assert!(s.leave_for(false, later).is_none());
    }
}
