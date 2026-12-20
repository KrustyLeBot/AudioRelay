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

pub struct Discovery {
    found: Arc<Mutex<Option<Found>>>,
    stop: Arc<AtomicBool>,
    _mdns: Option<mdns_sd::ServiceDaemon>,
}

impl Discovery {
    /// Starts both listeners in background threads.
    pub fn start() -> Discovery {
        let found: Arc<Mutex<Option<Found>>> = Arc::new(Mutex::new(None));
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
                                    let ip = v4
                                        .iter()
                                        .copied()
                                        .find(|ip| ip.is_private())
                                        .or_else(|| v4.iter().copied().next());
                                    if let Some(ip) = ip {
                                        let name = s
                                            .fullname
                                            .split("._")
                                            .next()
                                            .unwrap_or("")
                                            .replace("\\.", ".");
                                        *found.lock().unwrap() = Some(Found {
                                            addr: SocketAddrV4::new(ip, s.port),
                                            name,
                                            proto: 0,
                                            via: "mDNS",
                                            at: Instant::now(),
                                        });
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
        Discovery {
            found,
            stop,
            _mdns: mdns,
        }
    }

    /// Latest Pi seen (by either method).
    pub fn current(&self) -> Option<Found> {
        self.found.lock().unwrap().clone()
    }

    /// Forgets the current result (after a failed connection) so that a
    /// fresh announcement is awaited.
    pub fn forget(&self) {
        *self.found.lock().unwrap() = None;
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

fn beacon_listener(found: Arc<Mutex<Option<Found>>>, stop: Arc<AtomicBool>) {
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
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            continue;
        };
        let Ok((h, mut r)) = proto::read_header(&buf[..n]) else {
            continue;
        };
        if h.kind != Kind::Beacon as u8 {
            continue;
        }
        let Ok((ver, port, name)) = proto::read_beacon(&mut r) else {
            continue;
        };
        let IpAddr::V4(ip) = from.ip() else { continue };
        let mut f = found.lock().unwrap();
        // mDNS and beacon agree most of the time; keep whichever is newest.
        *f = Some(Found {
            addr: SocketAddrV4::new(ip, port),
            name: name.to_string(),
            proto: ver,
            via: "broadcast",
            at: Instant::now(),
        });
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
    let with_port = if s.contains(':') {
        s.to_string()
    } else {
        format!("{s}:{}", proto::DEFAULT_PORT)
    };
    with_port.to_socket_addrs().ok()?.find(|a| a.is_ipv4())
}
