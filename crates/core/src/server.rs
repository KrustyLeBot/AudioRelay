//! Server side shared by the Raspberry Pi service and the Android app:
//! the network thread (handshake, authentication, clock-sync pings, client
//! table) that feeds received audio to the real-time audio code through a
//! lock-free queue.

use crate::auth::{self, Key};
use crate::proto::{self, Kind, RejectReason};
use crate::spsc;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

pub const MAX_CLIENTS: usize = 4;

/// Lock-free per-client values written by the net thread, read by audio.
#[derive(Default)]
pub struct ClientShared {
    pub active: AtomicBool,
    pub session: AtomicU32,
    pub offset_us: AtomicI64,
    pub offset_valid: AtomicBool,
    pub capture_us: AtomicU32,
    pub paused: AtomicBool,
}

/// State shared between the network thread and the audio code.
#[derive(Default)]
pub struct NetShared {
    pub clients: [ClientShared; MAX_CLIENTS],
    pub stop: AtomicBool,
}

/// Client table changes, sent to the audio code.
pub enum NetEvent {
    ClientUp { slot: usize, addr: SocketAddr, session: u32, name: String },
    ClientDown { slot: usize },
}

#[derive(Debug, Clone)]
pub struct NetSettings {
    pub key: Option<Key>,
    pub name: String,
    pub frames_per_packet: u16,
    /// Restarts the whole receiver when a PC asks for it. Called by the
    /// network thread, so it works even if the audio code is stuck.
    /// None: not possible here, and the PC is told so.
    pub on_restart: Option<fn()>,
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    use std::io::Read;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    } else {
        // Fallback: time-based (only used if /dev/urandom is missing).
        let t = fallback_seed().to_le_bytes();
        for (i, x) in b.iter_mut().enumerate() {
            *x = t[i % 8] ^ (i as u8).wrapping_mul(151);
        }
    }
    b
}


fn fallback_seed() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

struct Pending {
    addr: SocketAddr,
    client_id: u64,
    nonce_c: [u8; proto::NONCE_LEN],
    nonce_s: [u8; proto::NONCE_LEN],
    name: String,
    at: u64,
}

struct ClientEntry {
    addr: SocketAddr,
    client_id: u64,
    session: u32,
    last_seen: u64,
}

/// Runs until `shared.stop` is set. `now` is the monotonic clock in µs used
/// for every timestamp (it must match the audio code's clock).
pub fn net_thread<T: From<NetEvent>>(
    sock: UdpSocket,
    settings: NetSettings,
    shared: &NetShared,
    mut queue: spsc::Producer,
    cmd: mpsc::Sender<T>,
    now_us: fn() -> u64,
    log: fn(&str),
) {
    sock.set_read_timeout(Some(Duration::from_millis(100))).ok();
    let mut pending: Vec<Pending> = Vec::new();
    let mut clients: [Option<ClientEntry>; MAX_CLIENTS] = Default::default();
    let mut out = [0u8; proto::MAX_PACKET];
    let mut buf = [0u8; spsc::SLOT_BYTES];
    let mut last_housekeeping = 0u64;
    let mut last_unknown_reply = 0u64;
    let fpp = settings.frames_per_packet;

    while !shared.stop.load(Ordering::Relaxed) {
        let res = sock.recv_from(&mut buf);
        let now = now_us();
        if now - last_housekeeping > 500_000 {
            last_housekeeping = now;
            pending.retain(|p| now - p.at < 5_000_000);
            for (i, c) in clients.iter_mut().enumerate() {
                if let Some(e) = c {
                    if now - e.last_seen > 3_000_000 {
                        log(&format!("Client {} timed out", e.addr));
                        *c = None;
                        shared.clients[i].active.store(false, Ordering::Release);
                        let _ = cmd.send(NetEvent::ClientDown { slot: i }.into());
                    }
                }
            }
        }
        let (len, from) = match res {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Ok((h, mut r)) = proto::read_header(&buf[..len]) else { continue };
        let kind = Kind::from_u8(h.kind);
        if h.version != proto::PROTOCOL_VERSION {
            if !matches!(kind, Some(Kind::Reject) | Some(Kind::Beacon)) {
                let n = proto::write_reject(&mut out, RejectReason::VersionMismatch);
                let _ = sock.send_to(&out[..n], from);
            }
            continue;
        }
        let find = |clients: &[Option<ClientEntry>; MAX_CLIENTS]| {
            clients.iter().position(|c| c.as_ref().is_some_and(|c| c.session == h.session && c.addr == from))
        };
        match kind {
            Some(Kind::Audio) => {
                if let Some(i) = find(&clients) {
                    clients[i].as_mut().unwrap().last_seen = now;
                    if let Some(slot) = queue.slot() {
                        slot.data[..len].copy_from_slice(&buf[..len]);
                        slot.len = len;
                        slot.arrival = now;
                        slot.tag = i as u32;
                        queue.commit();
                    }
                } else if now - last_unknown_reply > 200_000 {
                    last_unknown_reply = now;
                    let n = proto::write_reject(&mut out, RejectReason::UnknownSession);
                    let _ = sock.send_to(&out[..n], from);
                }
            }
            Some(Kind::Ping) => {
                let Ok(p) = proto::read_ping(&mut r) else { continue };
                if let Some(i) = find(&clients) {
                    clients[i].as_mut().unwrap().last_seen = now;
                    let c = &shared.clients[i];
                    c.offset_us.store(p.offset_us, Ordering::Relaxed);
                    c.offset_valid.store(p.flags & proto::PING_OFFSET_VALID != 0, Ordering::Relaxed);
                    c.capture_us.store(p.capture_us, Ordering::Relaxed);
                    c.paused.store(p.flags & proto::PING_PAUSED != 0, Ordering::Relaxed);
                    let pong = proto::Pong { t1: p.t1, t2: now, t3: now_us() };
                    let n = proto::write_pong(&mut out, h.session, &pong);
                    let _ = sock.send_to(&out[..n], from);
                } else {
                    let n = proto::write_reject(&mut out, RejectReason::UnknownSession);
                    let _ = sock.send_to(&out[..n], from);
                }
            }
            Some(Kind::Hello) => {
                let Ok(m) = proto::read_hello(&mut r) else { continue };
                if settings.key.is_none() {
                    let n = proto::write_reject(&mut out, RejectReason::NoPassword);
                    let _ = sock.send_to(&out[..n], from);
                    continue;
                }
                pending.retain(|p| p.addr != from);
                let nonce_s = random_bytes();
                pending.push(Pending { addr: from, client_id: m.client_id, nonce_c: m.nonce, nonce_s, name: m.name.to_string(), at: now });
                let n = proto::write_challenge(&mut out, &proto::Challenge { nonce: nonce_s, server_name: &settings.name });
                let _ = sock.send_to(&out[..n], from);
            }
            Some(Kind::Auth) => {
                let Ok(m) = proto::read_auth(&mut r) else { continue };
                let Some(pi) = pending.iter().position(|p| p.addr == from && p.client_id == m.client_id) else { continue };
                let p = pending.swap_remove(pi);
                let key = settings.key.unwrap();
                if !auth::mac_eq(&m.mac, &auth::client_mac(&key, &p.nonce_c, &p.nonce_s, p.client_id)) {
                    log(&format!("Wrong password from {from}"));
                    let n = proto::write_reject(&mut out, RejectReason::BadPassword);
                    let _ = sock.send_to(&out[..n], from);
                    continue;
                }
                // Same PC reconnecting: reuse its slot. Otherwise a free one.
                let slot_i = clients
                    .iter()
                    .position(|c| c.as_ref().is_some_and(|c| c.client_id == p.client_id))
                    .or_else(|| clients.iter().position(|c| c.is_none()));
                let Some(si) = slot_i else {
                    let n = proto::write_reject(&mut out, RejectReason::TooManyClients);
                    let _ = sock.send_to(&out[..n], from);
                    continue;
                };
                let mut session = u32::from_le_bytes(random_bytes());
                if session == 0 {
                    session = 1;
                }
                clients[si] = Some(ClientEntry { addr: from, client_id: p.client_id, session, last_seen: now });
                let c = &shared.clients[si];
                c.session.store(session, Ordering::Relaxed);
                c.offset_valid.store(false, Ordering::Relaxed);
                c.paused.store(false, Ordering::Relaxed);
                c.active.store(true, Ordering::Release);
                let _ = cmd.send(NetEvent::ClientUp { slot: si, addr: from, session, name: p.name.clone() }.into());
                let w = proto::Welcome {
                    mac: auth::server_mac(&key, &p.nonce_s, &p.nonce_c, session),
                    frames_per_packet: fpp,
                    mic_rate: proto::SAMPLE_RATE,
                    server_build: crate::BUILD,
                };
                let n = proto::write_welcome(&mut out, session, &w);
                let _ = sock.send_to(&out[..n], from);
                log(&format!("PC connected: {} ({from})", p.name));
            }
            Some(Kind::Restart) => {
                let (Some(key), Ok(mac)) = (settings.key, proto::read_restart(&mut r)) else { continue };
                if find(&clients).is_none() {
                    let n = proto::write_reject(&mut out, RejectReason::UnknownSession);
                    let _ = sock.send_to(&out[..n], from);
                    continue;
                }
                if !auth::mac_eq(&mac, &auth::restart_mac(&key, h.session)) {
                    log(&format!("Restart request from {from} refused"));
                    continue;
                }
                let n = proto::write_restart_ack(&mut out, h.session, settings.on_restart.is_some());
                let Some(restart) = settings.on_restart else {
                    let _ = sock.send_to(&out[..n], from);
                    continue;
                };
                // Nobody will be there to answer a second request.
                for _ in 0..3 {
                    let _ = sock.send_to(&out[..n], from);
                    std::thread::sleep(Duration::from_millis(10));
                }
                log(&format!("Restart asked by the PC {from}"));
                restart();
            }
            Some(Kind::Bye) => {
                if let Some(i) = find(&clients) {
                    log(&format!("PC disconnected: {from}"));
                    clients[i] = None;
                    shared.clients[i].active.store(false, Ordering::Release);
                    let _ = cmd.send(NetEvent::ClientDown { slot: i }.into());
                }
            }
            _ => {}
        }
    }
}

