//! PC side of the protocol: connection state machine, clock sync pings and
//! the lock-free handle the capture thread uses to send audio.
//!
//! Platform independent (std UDP sockets only), so it is shared by the
//! Windows app and the `audiorelay fakepc` test client.

use crate::auth::{self, Key};
use crate::clock::ClockSync;
use crate::proto::{self, AudioHeader, Kind, RejectReason};
use std::net::{SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Searching,
    Connecting(SocketAddrV4),
    Connected { addr: SocketAddrV4, server_name: String, server_build: u32 },
    NoPasswordSet,
    WrongPassword,
    PiRefusedNoPassword,
    /// (ours, theirs)
    VersionMismatch(u8, u8),
    TooManyClients,
}

impl State {
    pub fn is_connected(&self) -> bool {
        matches!(self, State::Connected { .. })
    }

    /// Short French description for the UI.
    pub fn label(&self) -> String {
        match self {
            State::Searching => "Recherche du récepteur (Pi ou Android)…".into(),
            State::Connecting(a) => format!("Connexion à {a}…"),
            State::Connected { addr, server_name, .. } => format!("Connecté à {server_name} ({})", addr.ip()),
            State::NoPasswordSet => "Mot de passe à saisir".into(),
            State::WrongPassword => "Mot de passe refusé par le récepteur".into(),
            State::PiRefusedNoPassword => "Le récepteur n'a pas de mot de passe : lancez « sudo audiorelay install » sur le Pi (ou choisissez-en un dans l'app Android)".into(),
            State::VersionMismatch(ours, theirs) => {
                if theirs < ours {
                    "Mettez à jour AudioRelay sur le récepteur (Pi : sudo audiorelay update, Android : nouvel APK)".into()
                } else {
                    "Mettez à jour AudioRelay sur ce PC".into()
                }
            }
            State::TooManyClients => "Le récepteur a déjà trop de PC connectés".into(),
        }
    }
}

/// Lock-free sending side, shared with the capture thread.
pub struct Link {
    pub sock: UdpSocket,
    /// Packed IPv4 + port of the Pi; 0 = not connected.
    dest: AtomicU64,
    session: AtomicU32,
    fpp: AtomicU32,
    pub key: Mutex<Option<Key>>,
    pub key_generation: AtomicU32,
    pub paused: AtomicBool,
    /// Set to drop the connection and look for the receiver again (the
    /// user chose another one).
    pub reconnect: AtomicBool,
    /// Set to ask the receiver to restart; `Handler::on_restart` gets the
    /// outcome.
    pub restart: AtomicBool,
    /// Compression choice (`codec::Mode`) and what is in use right now.
    pub compress_mode: std::sync::atomic::AtomicU8,
    pub compress: AtomicBool,
    /// Windows capture latency estimate (µs), reported to the Pi.
    pub capture_us: AtomicU32,
    /// Clock offset receiver − PC (µs) and whether it is known, for
    /// dating the microphone packets.
    pub offset_us: std::sync::atomic::AtomicI64,
    pub offset_valid: AtomicBool,
}

fn pack(a: SocketAddrV4) -> u64 {
    ((u32::from(*a.ip()) as u64) << 16) | a.port() as u64 | (1 << 63)
}

fn unpack(v: u64) -> Option<SocketAddrV4> {
    if v == 0 {
        return None;
    }
    Some(SocketAddrV4::new(((v >> 16) as u32).into(), (v & 0xFFFF) as u16))
}

impl Link {
    pub fn new(sock: UdpSocket, key: Option<Key>) -> Arc<Link> {
        Arc::new(Link {
            sock,
            dest: AtomicU64::new(0),
            session: AtomicU32::new(0),
            fpp: AtomicU32::new(0),
            key: Mutex::new(key),
            key_generation: AtomicU32::new(0),
            paused: AtomicBool::new(false),
            reconnect: AtomicBool::new(false),
            restart: AtomicBool::new(false),
            compress_mode: std::sync::atomic::AtomicU8::new(0),
            compress: AtomicBool::new(false),
            capture_us: AtomicU32::new(0),
            offset_us: std::sync::atomic::AtomicI64::new(0),
            offset_valid: AtomicBool::new(false),
        })
    }

    pub fn set_key(&self, key: Key) {
        *self.key.lock().unwrap() = Some(key);
        self.key_generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Frames per packet requested by the Pi (0 while not connected).
    pub fn frames_per_packet(&self) -> usize {
        self.fpp.load(Ordering::Acquire) as usize
    }

    pub fn is_connected(&self) -> bool {
        self.dest.load(Ordering::Acquire) != 0
    }

    /// Sends one upstream audio packet. No allocation, no lock.
    pub fn send_audio(&self, buf: &mut [u8], h: &AudioHeader, samples: &[i16]) -> bool {
        let Some(dest) = unpack(self.dest.load(Ordering::Acquire)) else { return false };
        if self.paused.load(Ordering::Relaxed) {
            return false;
        }
        let n = proto::write_audio(buf, Kind::Audio, self.session.load(Ordering::Acquire), h, samples);
        self.sock.send_to(&buf[..n], dest).is_ok()
    }

    /// Sends one upstream packet whose payload is already encoded.
    pub fn send_audio_raw(&self, buf: &mut [u8], h: &AudioHeader, payload: &[u8]) -> bool {
        let Some(dest) = unpack(self.dest.load(Ordering::Acquire)) else { return false };
        if self.paused.load(Ordering::Relaxed) {
            return false;
        }
        let n = proto::write_audio_raw(buf, Kind::Audio, self.session.load(Ordering::Acquire), h, payload);
        self.sock.send_to(&buf[..n], dest).is_ok()
    }

    fn set_connected(&self, dest: Option<SocketAddrV4>, session: u32, fpp: u32) {
        self.session.store(session, Ordering::Release);
        self.fpp.store(fpp, Ordering::Release);
        self.dest.store(dest.map(pack).unwrap_or(0), Ordering::Release);
    }
}

/// What became of a restart request (`Link::restart`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    /// The receiver is restarting; the connection comes back by itself.
    Accepted,
    /// The receiver cannot restart by itself (Android).
    Refused,
    /// No answer: link lost, or a receiver too old to know the request.
    NoAnswer,
    NotConnected,
}

pub trait Handler {
    /// Microphone packet from the Pi. `arrival` is the local clock (µs).
    fn on_mic(&mut self, h: &AudioHeader, payload: &[u8], arrival: u64);
    fn on_stats(&mut self, s: proto::Stats);
    fn on_state(&mut self, s: &State);
    fn on_restart(&mut self, _r: Restart) {}
}

pub struct ClientConfig {
    pub client_id: u64,
    pub name: String,
    /// Fixed Pi address, bypassing discovery.
    pub manual: Option<SocketAddr>,
}

const PING_INTERVAL_US: u64 = 250_000;
const SILENCE_TIMEOUT_US: u64 = 2_000_000;
const HANDSHAKE_TIMEOUT_US: u64 = 1_500_000;
/// A restart request is repeated until answered, then given up.
const RESTART_RETRY_US: u64 = 250_000;
const RESTART_TIMEOUT_US: u64 = 2_000_000;
/// systemd starts the service again after 2 s.
const RESTART_PAUSE_US: u64 = 2_500_000;

/// Runs the connection loop until `stop` is set. `discover` returns the Pi's
/// address when known (it must not block for long), `now` is the local
/// monotonic clock in µs (same base as capture timestamps).
pub fn run(
    link: Arc<Link>,
    cfg: ClientConfig,
    mut discover: impl FnMut(bool) -> Option<SocketAddrV4>,
    handler: &mut dyn Handler,
    stop: &AtomicBool,
    now: fn() -> u64,
) {
    link.sock.set_read_timeout(Some(Duration::from_millis(50))).ok();
    let mut buf = [0u8; proto::MAX_PACKET];
    let mut out = [0u8; proto::MAX_PACKET];
    let mut state = State::Searching;
    handler.on_state(&state);
    let mut clock = ClockSync::new();
    let mut nonce_c = [0u8; proto::NONCE_LEN];
    let mut server: Option<SocketAddrV4> = None;
    let mut session = 0u32;
    let mut last_send = 0u64;
    let mut last_rx = 0u64;
    let mut retry_at = 0u64;
    let mut key_gen_seen = u32::MAX;
    let mut nonce_counter = 0u64;
    let mut nonce_s_pending: Option<[u8; proto::NONCE_LEN]> = None;
    let mut server_name_pending = String::new();
    // Restart request on its way: (give up at, send again at).
    let mut restarting: Option<(u64, u64)> = None;

    let set_state = |s: State, state: &mut State, handler: &mut dyn Handler| {
        if *state != s {
            *state = s;
            handler.on_state(state);
        }
    };

    while !stop.load(Ordering::Relaxed) {
        let t = now();
        let key = *link.key.lock().unwrap();
        let key_gen = link.key_generation.load(Ordering::SeqCst);
        if key_gen != key_gen_seen {
            key_gen_seen = key_gen;
            // New password typed: retry immediately.
            if matches!(state, State::WrongPassword | State::NoPasswordSet) {
                retry_at = 0;
                set_state(State::Searching, &mut state, handler);
            }
        }

        if link.reconnect.swap(false, Ordering::Relaxed) {
            link.set_connected(None, 0, 0);
            clock.reset();
            link.offset_valid.store(false, Ordering::Relaxed);
            retry_at = 0;
            state = State::Connecting(SocketAddrV4::new(std::net::Ipv4Addr::UNSPECIFIED, 0));
            set_state(State::Searching, &mut state, handler);
        }

        if link.restart.swap(false, Ordering::Relaxed) {
            if state.is_connected() {
                restarting = Some((t + RESTART_TIMEOUT_US, t));
            } else {
                handler.on_restart(Restart::NotConnected);
            }
        }
        if let Some((end, next)) = restarting {
            if t >= end || !state.is_connected() {
                restarting = None;
                handler.on_restart(Restart::NoAnswer);
            } else if let (true, Some(k), Some(s)) = (t >= next, key, server) {
                let n = proto::write_restart(&mut out, session, &auth::restart_mac(&k, session));
                let _ = link.sock.send_to(&out[..n], s);
                restarting = Some((end, t + RESTART_RETRY_US));
            }
        }

        // Start a handshake when idle.
        let idle = matches!(state, State::Searching)
            || (!state.is_connected() && !matches!(state, State::Connecting(_)) && t >= retry_at);
        if idle && t >= retry_at {
            if key.is_none() {
                set_state(State::NoPasswordSet, &mut state, handler);
            } else {
                let target = cfg.manual.and_then(|a| match a {
                    SocketAddr::V4(v) => Some(v),
                    _ => None,
                });
                if let Some(addr) = target.or_else(|| discover(false)) {
                    server = Some(addr);
                    nonce_counter += 1;
                    nonce_c = make_nonce(cfg.client_id, t, nonce_counter);
                    let n = proto::write_hello(&mut out, &proto::Hello { client_id: cfg.client_id, nonce: nonce_c, name: &cfg.name });
                    let _ = link.sock.send_to(&out[..n], addr);
                    last_send = t;
                    set_state(State::Connecting(addr), &mut state, handler);
                } else {
                    set_state(State::Searching, &mut state, handler);
                }
            }
        }

        // Timeouts.
        match &state {
            State::Connecting(_) if t - last_send > HANDSHAKE_TIMEOUT_US => {
                discover(true);
                retry_at = t + 500_000;
                set_state(State::Searching, &mut state, handler);
            }
            State::Connected { .. } if t - last_rx > SILENCE_TIMEOUT_US => {
                link.set_connected(None, 0, 0);
                clock.reset();
                link.offset_valid.store(false, Ordering::Relaxed);
                discover(true);
                retry_at = t;
                set_state(State::Searching, &mut state, handler);
            }
            _ => {}
        }

        // Pings.
        if state.is_connected() && t - last_send >= PING_INTERVAL_US {
            let mut flags = 0;
            if clock.offset().is_some() {
                flags |= proto::PING_OFFSET_VALID;
            }
            if link.paused.load(Ordering::Relaxed) {
                flags |= proto::PING_PAUSED;
            }
            let p = proto::Ping {
                t1: now(),
                offset_us: clock.offset().unwrap_or(0),
                rtt_us: clock.rtt().unwrap_or(0) as u32,
                capture_us: link.capture_us.load(Ordering::Relaxed),
                flags,
            };
            let n = proto::write_ping(&mut out, session, &p);
            if let Some(s) = server {
                let _ = link.sock.send_to(&out[..n], s);
            }
            last_send = t;
        }

        // Receive.
        let Ok((n, from)) = link.sock.recv_from(&mut buf) else { continue };
        let arrival = now();
        let SocketAddr::V4(from) = from else { continue };
        if Some(from) != server {
            continue;
        }
        let Ok((h, mut r)) = proto::read_header(&buf[..n]) else { continue };
        if h.kind == Kind::Reject as u8 {
            let Ok((reason, theirs)) = proto::read_reject(&mut r) else { continue };
            match RejectReason::from_u8(reason) {
                Some(RejectReason::BadPassword) => {
                    link.set_connected(None, 0, 0);
                    retry_at = u64::MAX;
                    set_state(State::WrongPassword, &mut state, handler);
                }
                Some(RejectReason::NoPassword) => {
                    link.set_connected(None, 0, 0);
                    retry_at = arrival + 5_000_000;
                    set_state(State::PiRefusedNoPassword, &mut state, handler);
                }
                Some(RejectReason::VersionMismatch) => {
                    link.set_connected(None, 0, 0);
                    retry_at = arrival + 10_000_000;
                    set_state(State::VersionMismatch(proto::PROTOCOL_VERSION, theirs), &mut state, handler);
                }
                Some(RejectReason::TooManyClients) => {
                    link.set_connected(None, 0, 0);
                    retry_at = arrival + 5_000_000;
                    set_state(State::TooManyClients, &mut state, handler);
                }
                Some(RejectReason::UnknownSession) => {
                    // The Pi restarted: handshake again right away.
                    if state.is_connected() {
                        link.set_connected(None, 0, 0);
                        clock.reset();
                        link.offset_valid.store(false, Ordering::Relaxed);
                        retry_at = arrival;
                        set_state(State::Searching, &mut state, handler);
                    }
                }
                None => {}
            }
            continue;
        }
        if h.version != proto::PROTOCOL_VERSION {
            continue;
        }
        match Kind::from_u8(h.kind) {
            Some(Kind::Challenge) => {
                if !matches!(state, State::Connecting(_)) {
                    continue;
                }
                let (Ok(c), Some(k)) = (proto::read_challenge(&mut r), key) else { continue };
                let mac = auth::client_mac(&k, &nonce_c, &c.nonce, cfg.client_id);
                let n = proto::write_auth(&mut out, &proto::Auth { client_id: cfg.client_id, mac });
                let _ = link.sock.send_to(&out[..n], from);
                // Remember the server nonce to check the Welcome.
                nonce_s_pending = Some(c.nonce);
                server_name_pending = c.server_name.to_string();
                last_send = arrival;
            }
            Some(Kind::Welcome) => {
                if !matches!(state, State::Connecting(_)) {
                    continue;
                }
                let (Ok(w), Some(k)) = (proto::read_welcome(&mut r), key) else { continue };
                let Some(nonce_s) = nonce_s_pending else { continue };
                if !auth::mac_eq(&w.mac, &auth::server_mac(&k, &nonce_s, &nonce_c, h.session)) {
                    // Not our Pi (or tampering): ignore.
                    continue;
                }
                session = h.session;
                clock.reset();
                link.offset_valid.store(false, Ordering::Relaxed);
                link.set_connected(Some(from), session, w.frames_per_packet as u32);
                last_rx = arrival;
                last_send = 0; // ping right away
                let server_name = server_name_pending.clone();
                set_state(State::Connected { addr: from, server_name, server_build: w.server_build }, &mut state, handler);
            }
            Some(Kind::Pong) if h.session == session => {
                let Ok(p) = proto::read_pong(&mut r) else { continue };
                clock.add(p.t1, p.t2, p.t3, arrival);
                if let Some(o) = clock.offset() {
                    link.offset_us.store(o, Ordering::Relaxed);
                    link.offset_valid.store(true, Ordering::Relaxed);
                }
                last_rx = arrival;
            }
            Some(Kind::Mic) if h.session == session => {
                let Ok((ah, payload)) = proto::read_audio(&mut r) else { continue };
                last_rx = arrival;
                handler.on_mic(&ah, payload, arrival);
            }
            Some(Kind::Stats) if h.session == session => {
                if let Ok(s) = proto::read_stats(&mut r) {
                    last_rx = arrival;
                    handler.on_stats(s);
                }
            }
            Some(Kind::RestartAck) if h.session == session && restarting.is_some() => {
                let Ok(accepted) = proto::read_restart_ack(&mut r) else { continue };
                restarting = None;
                handler.on_restart(if accepted { Restart::Accepted } else { Restart::Refused });
                if accepted {
                    link.set_connected(None, 0, 0);
                    clock.reset();
                    link.offset_valid.store(false, Ordering::Relaxed);
                    retry_at = arrival + RESTART_PAUSE_US;
                    set_state(State::Searching, &mut state, handler);
                }
            }
            _ => {}
        }
    }
    if let (true, Some(s)) = (state.is_connected(), server) {
        let n = proto::write_bye(&mut out, session);
        let _ = link.sock.send_to(&out[..n], s);
    }
    link.set_connected(None, 0, 0);
}

/// Nonce from the OS RNG when available, mixed with ids and time.
fn make_nonce(client_id: u64, t: u64, counter: u64) -> [u8; proto::NONCE_LEN] {
    let mut seed = [0u8; 32];
    let rnd = random_seed();
    seed[..16].copy_from_slice(&rnd);
    seed[16..24].copy_from_slice(&client_id.to_le_bytes());
    seed[24..32].copy_from_slice(&(t ^ counter.rotate_left(32)).to_le_bytes());
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(seed);
    h[..proto::NONCE_LEN].try_into().unwrap()
}

fn random_seed() -> [u8; 16] {
    let mut b = [0u8; 16];
    // RandomState is seeded from the OS RNG on every platform std supports.
    use std::hash::{BuildHasher, Hasher};
    for (i, chunk) in b.chunks_mut(8).enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_usize(i);
        chunk.copy_from_slice(&h.finish().to_le_bytes());
    }
    b
}

/// Random 64-bit id for a new installation.
pub fn new_client_id() -> u64 {
    u64::from_le_bytes(random_seed()[..8].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_roundtrip() {
        let a: SocketAddrV4 = "192.0.2.10:47800".parse().unwrap();
        assert_eq!(unpack(pack(a)), Some(a));
        let z: SocketAddrV4 = "0.0.0.0:0".parse().unwrap();
        assert_eq!(unpack(pack(z)), Some(z));
        assert_eq!(unpack(0), None);
    }

    #[test]
    fn nonces_differ() {
        assert_ne!(make_nonce(1, 2, 3), make_nonce(1, 2, 4));
        assert_ne!(new_client_id(), new_client_id());
    }
}
